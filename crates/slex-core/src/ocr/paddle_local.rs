#![allow(clippy::suboptimal_flops)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use ndarray::Array4;
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::config::PaddleOcrModelVariant;
use crate::error::{CoreError, CoreResult};
use crate::ocr::OcrEngine;
use crate::ocr::paddle_models::{
    VariantModelPaths, VerifiedOrtDylib, inspect_models_snapshot, open_verified_ort_dylib,
};
use crate::types::{ImageData, OcrBlock, OcrResult, Rect};

const DET_LIMIT_SIDE_LEN: f32 = 960.0;
const DET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const DET_STD: [f32; 3] = [0.229, 0.224, 0.225];
const REC_IMG_HEIGHT: usize = 48;
const REC_MAX_WIDTH: usize = 3200;
const REC_MAX_BATCH_SIZE: usize = 6;
/// Upper bound (~24 MiB) on per-batch recognition output tensor logits to prevent OOM on dense screenshots.
const REC_BATCH_OUTPUT_BUDGET_FLOATS: usize = 6 * 1024 * 1024;
const REC_MIN_SCORE: f32 = 0.3;
const MAX_CANDIDATE_BOXES: usize = 512;

static ORT_ENV: Mutex<Option<(PathBuf, Arc<Environment>)>> = Mutex::new(None);

fn get_or_init_ort_env(verified: &VerifiedOrtDylib) -> CoreResult<Arc<Environment>> {
    let mut guard = ORT_ENV
        .lock()
        .map_err(|_| CoreError::Ocr("ONNX Runtime 初始化锁异常".into()))?;
    if let Some((_, env)) = guard.as_ref() {
        return Ok(Arc::clone(env));
    }
    let env = ort::init_from(verified.load_path())
        .map_err(|e| {
            CoreError::Ocr(format!(
                "加载 ONNX Runtime 动态库失败 ({}): {e}",
                verified.display_path().display()
            ))
        })?
        .with_name("slex-paddleocr")
        .build()
        .map_err(|e| CoreError::Ocr(format!("初始化 ONNX Runtime 环境失败: {e}")))?;
    let arc_env = Arc::new(env);
    *guard = Some((verified.display_path().to_path_buf(), Arc::clone(&arc_env)));
    drop(guard);
    Ok(arc_env)
}

#[derive(Debug, Clone)]
struct DetConfig {
    thresh: f32,
    box_thresh: f32,
    unclip_ratio: f32,
    max_candidates: usize,
}

impl DetConfig {
    const fn default_for(variant: PaddleOcrModelVariant) -> Self {
        Self {
            thresh: 0.2,
            box_thresh: match variant {
                PaddleOcrModelVariant::Small => 0.45,
                PaddleOcrModelVariant::Tiny => 0.4,
            },
            unclip_ratio: 1.4,
            max_candidates: MAX_CANDIDATE_BOXES,
        }
    }
}

struct LoadedPipeline {
    det_session: Session,
    rec_session: Session,
    det_cfg: DetConfig,
    char_dict: Vec<String>,
}

struct VariantSlot {
    generation: AtomicU64,
    pipeline: Arc<AsyncMutex<Option<(u64, LoadedPipeline)>>>,
}

impl VariantSlot {
    fn new() -> Self {
        Self {
            generation: AtomicU64::new(1),
            pipeline: Arc::new(AsyncMutex::new(None)),
        }
    }
}

/// Shared per-variant ONNX session registry owned by the backend `Scheduler`.
///
/// Multiple `PaddleOcrLocalEngine` instances referencing the same `PaddleOcrModelVariant` share
/// a single loaded pipeline, and model deletions / re-downloads bump the variant generation and
/// drop cached sessions immediately so stale weights are never retained in memory.
pub struct PaddleOcrModelRegistry {
    small: VariantSlot,
    tiny: VariantSlot,
}

impl Default for PaddleOcrModelRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl PaddleOcrModelRegistry {
    pub fn new() -> Self {
        Self {
            small: VariantSlot::new(),
            tiny: VariantSlot::new(),
        }
    }

    const fn slot(&self, variant: PaddleOcrModelVariant) -> &VariantSlot {
        match variant {
            PaddleOcrModelVariant::Small => &self.small,
            PaddleOcrModelVariant::Tiny => &self.tiny,
        }
    }

    /// Bumps the generation for `variant` and immediately drops any loaded session once idle.
    pub async fn invalidate(&self, variant: PaddleOcrModelVariant) {
        let slot = self.slot(variant);
        slot.generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = slot.pipeline.lock().await;
        *guard = None;
    }

    /// Holds the variant pipeline lock exclusively while bumping generation, dropping any cached
    /// session, and running an async filesystem mutation (e.g. model deletion) so no concurrent
    /// recognition task can reload stale files before deletion completes.
    pub async fn with_variant_exclusive<F, Fut, R>(
        &self,
        variant: PaddleOcrModelVariant,
        op: F,
    ) -> R
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = R>,
    {
        let slot = self.slot(variant);
        let mut guard = slot.pipeline.lock().await;
        slot.generation.fetch_add(1, Ordering::AcqRel);
        *guard = None;
        let result = op().await;
        drop(guard);
        result
    }

    #[cfg(test)]
    fn current_generation(&self, variant: PaddleOcrModelVariant) -> u64 {
        self.slot(variant).generation.load(Ordering::Acquire)
    }
}

/// Local offline PP-OCRv6 (`small` 7.7M or `tiny` 1.5M) OCR engine powered by ONNX Runtime.
pub struct PaddleOcrLocalEngine {
    pub id: String,
    pub name: String,
    pub variant: PaddleOcrModelVariant,
    pub models_dir: Option<PathBuf>,
    registry: Arc<PaddleOcrModelRegistry>,
}

impl PaddleOcrLocalEngine {
    pub const fn new(
        id: String,
        name: String,
        variant: PaddleOcrModelVariant,
        models_dir: Option<PathBuf>,
        registry: Arc<PaddleOcrModelRegistry>,
    ) -> Self {
        Self {
            id,
            name,
            variant,
            models_dir,
            registry,
        }
    }

    fn load_pipeline(
        models_dir: &Path,
        variant: PaddleOcrModelVariant,
    ) -> CoreResult<LoadedPipeline> {
        let snapshot = inspect_models_snapshot(models_dir);
        if !snapshot.variant_status(variant).ready {
            return Err(CoreError::Ocr(format!(
                "本地模型 {} 尚未下载或完整性校验未通过，请在设置 → OCR 中点击「下载模型」",
                variant.short_label()
            )));
        }

        let paths = VariantModelPaths::for_variant(models_dir, variant);
        let det_yml = fs::read_to_string(&paths.det_yml)?;
        let det_cfg = parse_det_config(&det_yml, variant);

        let rec_yml = fs::read_to_string(&paths.rec_yml)?;
        let char_dict = parse_rec_character_dict(&rec_yml)?;

        // Open and verify the ORT dynamic library handle immediately before `ort::init_from`
        // so the verified file identity stays bound across the load call (no TOCTOU window).
        let verified_ort = open_verified_ort_dylib(models_dir)?;
        let env = get_or_init_ort_env(&verified_ort)?;
        drop(verified_ort);

        let intra_threads = std::thread::available_parallelism()
            .map_or(2, std::num::NonZero::get)
            .clamp(1, 4);

        let det_session = Session::builder(&env)
            .map_err(|e| CoreError::Ocr(format!("创建检测模型会话失败: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(|e| CoreError::Ocr(format!("设置检测模型优化级别失败: {e}")))?
            .with_intra_threads(intra_threads)
            .map_err(|e| CoreError::Ocr(format!("设置检测模型线程数失败: {e}")))?
            .commit_from_file(&paths.det_onnx)
            .map_err(|e| CoreError::Ocr(format!("加载检测 ONNX 模型失败: {e}")))?;

        let rec_session = Session::builder(&env)
            .map_err(|e| CoreError::Ocr(format!("创建识别模型会话失败: {e}")))?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(|e| CoreError::Ocr(format!("设置识别模型优化级别失败: {e}")))?
            .with_intra_threads(intra_threads)
            .map_err(|e| CoreError::Ocr(format!("设置识别模型线程数失败: {e}")))?
            .commit_from_file(&paths.rec_onnx)
            .map_err(|e| CoreError::Ocr(format!("加载识别 ONNX 模型失败: {e}")))?;

        Ok(LoadedPipeline {
            det_session,
            rec_session,
            det_cfg,
            char_dict,
        })
    }
}

#[async_trait]
impl OcrEngine for PaddleOcrLocalEngine {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    async fn recognize(
        &self,
        image: &ImageData,
        _language_hint: Option<&str>,
        cancel: CancellationToken,
    ) -> CoreResult<OcrResult> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let Some(models_dir) = self.models_dir.clone() else {
            return Err(CoreError::Ocr(
                "未配置安全的本地模型目录（可能配置文件加载失败），已禁止加载本地 PP-OCRv6 引擎"
                    .into(),
            ));
        };

        let start = Instant::now();
        let img_owned = image.clone();
        let variant = self.variant;
        let registry = Arc::clone(&self.registry);
        let slot = registry.slot(variant);

        // Acquire an owned mutex guard so the lock stays held for the entire lifetime of any
        // spawned blocking load/inference task even if this future is cancelled mid-flight.
        let mut guard = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            g = Arc::clone(&slot.pipeline).lock_owned() => g,
        };

        let expected_gen = slot.generation.load(Ordering::Acquire);
        let cancel_worker = cancel.clone();
        let registry_worker = Arc::clone(&registry);

        let infer_handle = tokio::task::spawn_blocking(move || -> CoreResult<(String, Vec<OcrBlock>)> {
            if cancel_worker.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let needs_load = guard
                .as_ref()
                .is_none_or(|(loaded_gen, _)| *loaded_gen != expected_gen);
            if needs_load {
                *guard = None;
                let loaded = Self::load_pipeline(&models_dir, variant)?;
                if cancel_worker.is_cancelled() {
                    return Err(CoreError::Cancelled);
                }
                *guard = Some((expected_gen, loaded));
            }
            let Some((loaded_gen, ref mut pipeline)) = *guard else {
                return Err(CoreError::Ocr("PP-OCRv6 推理管道未就绪".into()));
            };
            let res = run_pipeline(pipeline, &img_owned, &cancel_worker);
            if registry_worker.slot(variant).generation.load(Ordering::Acquire) != loaded_gen {
                *guard = None;
            }
            drop(guard);
            res
        });

        let (text, blocks) = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = infer_handle => res.map_err(|e| CoreError::Ocr(format!("本地 OCR 推理任务异常: {e}")))??,
        };

        Ok(OcrResult {
            text,
            blocks,
            detected_language: None,
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

fn run_pipeline(
    pipeline: &mut LoadedPipeline,
    image: &ImageData,
    cancel: &CancellationToken,
) -> CoreResult<(String, Vec<OcrBlock>)> {
    let (det_input, det_w, det_h) = preprocess_det(image);
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let input_tensor = Tensor::from_array(det_input)
        .map_err(|e| CoreError::Ocr(format!("构建检测输入张量失败: {e}")))?;
    let det_outputs = pipeline
        .det_session
        .run(ort::inputs![input_tensor])
        .map_err(|e| CoreError::Ocr(format!("文本检测推理失败: {e}")))?;

    let (det_shape, prob_slice) = det_outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| CoreError::Ocr(format!("解析检测概率图失败: {e}")))?;

    let det_dims: &[i64] = det_shape;
    if det_dims.len() != 4 || det_dims[0] != 1 || det_dims[1] != 1 {
        return Err(CoreError::Ocr(format!(
            "检测模型输出维度异常，期望 [1, 1, H, W]，实际 {det_dims:?}"
        )));
    }
    let out_h = usize::try_from(det_dims[2]).unwrap_or(0);
    let out_w = usize::try_from(det_dims[3]).unwrap_or(0);
    if out_h == 0 || out_w == 0 || out_h * out_w != prob_slice.len() {
        return Err(CoreError::Ocr(format!(
            "检测模型输出张量大小不匹配: shape={det_dims:?}, len={}, input=({det_w}x{det_h})",
            prob_slice.len()
        )));
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let boxes = db_postprocess(
        prob_slice,
        out_w,
        out_h,
        image.width(),
        image.height(),
        &pipeline.det_cfg,
        cancel,
    )?;
    if boxes.is_empty() {
        return Ok((String::new(), Vec::new()));
    }

    let expected_classes = pipeline.char_dict.len() + 1;
    // Derive the strict single-sample width cap from output class count so even a single ultra-wide
    // line stays strictly within `REC_BATCH_OUTPUT_BUDGET_FLOATS`.
    let max_single_width = ((REC_BATCH_OUTPUT_BUDGET_FLOATS / expected_classes.max(1))
        .saturating_sub(1)
        .saturating_mul(4))
    .clamp(32, REC_MAX_WIDTH);

    // Compute lightweight geometry descriptors first without allocating pixel buffers for all boxes.
    let mut descriptors: Vec<CropDescriptor> = Vec::with_capacity(boxes.len());
    for (orig_idx, quad) in boxes.iter().enumerate() {
        if let Some(desc) = describe_crop(image, orig_idx, *quad, max_single_width) {
            descriptors.push(desc);
        }
    }
    if descriptors.is_empty() {
        return Ok((String::new(), Vec::new()));
    }

    // Sort indices by resized width so each dynamic-width batch minimizes right-padding overhead.
    let mut order: Vec<usize> = (0..descriptors.len()).collect();
    order.sort_by_key(|&i| descriptors[i].resized_width);

    let mut recognized: Vec<Option<(String, Rect)>> = vec![None; descriptors.len()];

    let mut cursor = 0usize;
    while cursor < order.len() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        // Dynamically cap batch size using conservative upper bound `ceil(w / 4) + 1` time steps.
        let mut chunk_end = cursor + 1;
        while chunk_end < order.len() && chunk_end - cursor < REC_MAX_BATCH_SIZE {
            let next_max_w = descriptors[order[chunk_end]]
                .resized_width
                .clamp(32, max_single_width);
            let est_time_steps = next_max_w.div_ceil(4) + 1;
            let est_floats = (chunk_end - cursor + 1)
                .saturating_mul(est_time_steps)
                .saturating_mul(expected_classes);
            if est_floats > REC_BATCH_OUTPUT_BUDGET_FLOATS {
                break;
            }
            chunk_end += 1;
        }

        let chunk = &order[cursor..chunk_end];
        cursor = chunk_end;

        let max_w = chunk
            .iter()
            .map(|&i| descriptors[i].resized_width)
            .max()
            .unwrap_or(32)
            .clamp(32, max_single_width);
        let batch_n = chunk.len();

        let mut batch = Array4::<f32>::zeros((batch_n, 3, REC_IMG_HEIGHT, max_w));
        fill_rotated_crops_batch(image, &descriptors, chunk, &mut batch, cancel)?;

        let rec_tensor = Tensor::from_array(batch)
            .map_err(|e| CoreError::Ocr(format!("构建识别输入张量失败: {e}")))?;
        let rec_outputs = pipeline
            .rec_session
            .run(ort::inputs![rec_tensor])
            .map_err(|e| CoreError::Ocr(format!("文本识别推理失败: {e}")))?;

        let (shape, logits) = rec_outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| CoreError::Ocr(format!("解析识别输出张量失败: {e}")))?;

        let dims: &[i64] = shape;
        if dims.len() != 3 {
            return Err(CoreError::Ocr(format!(
                "识别输出维度异常，期望 3 维 [B, T, C]，实际 {dims:?}"
            )));
        }
        let out_batch = usize::try_from(dims[0]).unwrap_or(0);
        let time_steps = usize::try_from(dims[1]).unwrap_or(0);
        let num_classes = usize::try_from(dims[2]).unwrap_or(0);

        if out_batch != batch_n || time_steps == 0 || num_classes != expected_classes {
            return Err(CoreError::Ocr(format!(
                "识别模型与字典不匹配: 输出 shape={dims:?}, 期望 batch={batch_n}, classes={expected_classes}"
            )));
        }
        let expected_len = out_batch
            .checked_mul(time_steps)
            .and_then(|v| v.checked_mul(num_classes))
            .ok_or_else(|| CoreError::Ocr("识别输出张量尺寸溢出".into()))?;
        if logits.len() != expected_len {
            return Err(CoreError::Ocr(format!(
                "识别输出张量长度不匹配: actual={}, expected={expected_len}",
                logits.len()
            )));
        }

        for (b, &desc_idx) in chunk.iter().enumerate() {
            let start_off = b * time_steps * num_classes;
            let end_off = start_off + time_steps * num_classes;
            let (text, score) = ctc_decode(
                &logits[start_off..end_off],
                time_steps,
                num_classes,
                &pipeline.char_dict,
            );
            let trimmed = text.trim();
            if !trimmed.is_empty() && score >= REC_MIN_SCORE {
                recognized[desc_idx] = Some((trimmed.to_string(), descriptors[desc_idx].bounds));
            }
        }
    }

    let mut lines = Vec::new();
    let mut blocks = Vec::new();
    for item in recognized.into_iter().flatten() {
        lines.push(item.0.clone());
        blocks.push(OcrBlock {
            text: item.0,
            bounds: Some(item.1),
        });
    }

    Ok((lines.join("\n"), blocks))
}

/// Resizes `image` (max side <= 960, rounded to multiples of 32) and normalizes BGR NCHW tensor.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn preprocess_det(image: &ImageData) -> (Array4<f32>, usize, usize) {
    const INV_255: f32 = 1.0 / 255.0;
    const SCALE_B: f32 = INV_255 / DET_STD[0];
    const SCALE_G: f32 = INV_255 / DET_STD[1];
    const SCALE_R: f32 = INV_255 / DET_STD[2];
    const BIAS_B: f32 = -DET_MEAN[0] / DET_STD[0];
    const BIAS_G: f32 = -DET_MEAN[1] / DET_STD[1];
    const BIAS_R: f32 = -DET_MEAN[2] / DET_STD[2];

    let src_w = image.width() as usize;
    let src_h = image.height() as usize;
    let orig_w = src_w as f32;
    let orig_h = src_h as f32;
    let max_side = orig_w.max(orig_h);
    let ratio = if max_side > DET_LIMIT_SIDE_LEN {
        DET_LIMIT_SIDE_LEN / max_side
    } else {
        1.0
    };

    let target_w = (((orig_w * ratio) / 32.0).round() as usize).max(1) * 32;
    let target_h = (((orig_h * ratio) / 32.0).round() as usize).max(1) * 32;

    let scale_x = orig_w / target_w as f32;
    let scale_y = orig_h / target_h as f32;
    let max_sx = (src_w - 1) as f32;
    let max_sy = (src_h - 1) as f32;
    let row_stride = src_w * 4;
    let rgba = image.rgba();

    // Precompute horizontal bilinear offsets & fractions once for all rows.
    let mut x_table = Vec::with_capacity(target_w);
    for x in 0..target_w {
        let cx = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, max_sx);
        let x0 = cx as usize;
        let x1 = (x0 + 1).min(src_w - 1);
        let fx = cx - x0 as f32;
        x_table.push((x0 * 4, x1 * 4, fx));
    }

    let plane_len = target_h * target_w;
    let mut buf = vec![0.0f32; 3 * plane_len];
    let (b_plane, rest) = buf.split_at_mut(plane_len);
    let (g_plane, r_plane) = rest.split_at_mut(plane_len);

    let process_strip = |y_start: usize,
                         b_strip: &mut [f32],
                         g_strip: &mut [f32],
                         r_strip: &mut [f32]| {
        let rows = b_strip.len() / target_w;
        for local_y in 0..rows {
            let y = y_start + local_y;
            let cy = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, max_sy);
            let y0 = cy as usize;
            let y1 = (y0 + 1).min(src_h - 1);
            let fy = cy - y0 as f32;

            let row0 = &rgba[y0 * row_stride..(y0 + 1) * row_stride];
            let row1 = &rgba[y1 * row_stride..(y1 + 1) * row_stride];

            let out_off = local_y * target_w;
            let b_out = &mut b_strip[out_off..out_off + target_w];
            let g_out = &mut g_strip[out_off..out_off + target_w];
            let r_out = &mut r_strip[out_off..out_off + target_w];

            for (x, &(x0_4, x1_4, fx)) in x_table.iter().enumerate() {
                let p00 = &row0[x0_4..x0_4 + 3];
                let p10 = &row0[x1_4..x1_4 + 3];
                let p01 = &row1[x0_4..x0_4 + 3];
                let p11 = &row1[x1_4..x1_4 + 3];

                let r00 = f32::from(p00[0]);
                let r01 = f32::from(p01[0]);
                let r_top = r00 + (f32::from(p10[0]) - r00) * fx;
                let r_bot = r01 + (f32::from(p11[0]) - r01) * fx;
                let r = r_top + (r_bot - r_top) * fy;

                let g00 = f32::from(p00[1]);
                let g01 = f32::from(p01[1]);
                let g_top = g00 + (f32::from(p10[1]) - g00) * fx;
                let g_bot = g01 + (f32::from(p11[1]) - g01) * fx;
                let g = g_top + (g_bot - g_top) * fy;

                let b00 = f32::from(p00[2]);
                let b01 = f32::from(p01[2]);
                let b_top = b00 + (f32::from(p10[2]) - b00) * fx;
                let b_bot = b01 + (f32::from(p11[2]) - b01) * fx;
                let b = b_top + (b_bot - b_top) * fy;

                b_out[x] = b * SCALE_B + BIAS_B;
                g_out[x] = g * SCALE_G + BIAS_G;
                r_out[x] = r * SCALE_R + BIAS_R;
            }
        }
    };

    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .clamp(1, 6);
    if threads > 1 && target_h >= 128 {
        let rows_per_thread = target_h.div_ceil(threads);
        let strip_elems = rows_per_thread * target_w;
        std::thread::scope(|s| {
            let mut y_start = 0usize;
            for ((b_chunk, g_chunk), r_chunk) in b_plane
                .chunks_mut(strip_elems)
                .zip(g_plane.chunks_mut(strip_elems))
                .zip(r_plane.chunks_mut(strip_elems))
            {
                let ys = y_start;
                y_start += b_chunk.len() / target_w;
                s.spawn(move || process_strip(ys, b_chunk, g_chunk, r_chunk));
            }
        });
    } else {
        process_strip(0, b_plane, g_plane, r_plane);
    }

    let tensor = Array4::from_shape_vec((1, 3, target_h, target_w), buf)
        .expect("preprocess_det buffer length matches (1, 3, target_h, target_w)");
    (tensor, target_w, target_h)
}

#[derive(Debug, Clone, Copy)]
struct Point2 {
    x: f32,
    y: f32,
}

type Quad = [Point2; 4];

/// `DBNet` post-processing: threshold -> connected components -> box-region score -> min-area rotated rect -> unclip -> reading order.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation
)]
fn db_postprocess(
    prob: &[f32],
    w: usize,
    h: usize,
    orig_w: u32,
    orig_h: u32,
    cfg: &DetConfig,
    cancel: &CancellationToken,
) -> CoreResult<Vec<Quad>> {
    if prob.len() < w * h || w == 0 || h == 0 {
        return Ok(Vec::new());
    }

    // Compact L2-resident state mask: 0 = background (<= thresh), 1 = unvisited fg, 2 = visited fg.
    // Eliminates touching the 4x larger `prob` array during connected-component traversal.
    let total_px = w * h;
    let mut mask = vec![0u8; total_px];
    let thresh = cfg.thresh;
    for (m, &p) in mask.iter_mut().zip(prob[..total_px].iter()) {
        *m = u8::from(p > thresh);
    }

    let mut stack: Vec<(u32, u32)> = Vec::with_capacity(128);
    let mut boundary: Vec<Point2> = Vec::with_capacity(128);
    let mut hull_lower: Vec<Point2> = Vec::with_capacity(64);
    let mut hull_upper: Vec<Point2> = Vec::with_capacity(64);
    let mut row_extrema: Vec<(usize, usize)> = vec![(usize::MAX, 0); h];
    let mut touched_rows: Vec<usize> = Vec::with_capacity(64);
    let mut quads: Vec<Quad> = Vec::new();
    let scale_x = orig_w as f32 / w as f32;
    let scale_y = orig_h as f32 / h as f32;
    let max_boxes = cfg.max_candidates.min(MAX_CANDIDATE_BOXES);
    let wm1 = w - 1;
    let hm1 = h - 1;

    for sy in 0..h {
        if sy % 32 == 0 && cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let row_base = sy * w;
        let mut sx = 0usize;
        while sx < w {
            // Skip 8 empty/visited pixels at a time when possible.
            if sx + 8 <= w && mask[row_base + sx..row_base + sx + 8] == [0u8; 8] {
                sx += 8;
                continue;
            }
            let idx = row_base + sx;
            if mask[idx] != 1 {
                sx += 1;
                continue;
            }

            stack.clear();
            stack.push((sx as u32, sy as u32));

            let mut count = 0usize;
            let mut min_x = sx;
            let mut max_x = sx;
            let mut min_y = sy;
            let mut max_y = sy;
            boundary.clear();
            touched_rows.clear();

            // 8-connected scanline flood fill: processes entire horizontal runs at once and
            // records only per-row `(min_x, max_x)` extreme points (which strictly contain all
            // convex hull vertices, shrinking hull input by 20x-50x).
            while let Some((cx_u32, cy_u32)) = stack.pop() {
                let cx = cx_u32 as usize;
                let cy = cy_u32 as usize;
                let crow = cy * w;
                if mask[crow + cx] != 1 {
                    continue;
                }

                let mut x_left = cx;
                while x_left > 0 && mask[crow + x_left - 1] == 1 {
                    x_left -= 1;
                }
                let mut x_right = cx;
                while x_right < wm1 && mask[crow + x_right + 1] == 1 {
                    x_right += 1;
                }

                mask[crow + x_left..=crow + x_right].fill(2);
                count += x_right - x_left + 1;
                min_x = min_x.min(x_left);
                max_x = max_x.max(x_right);
                min_y = min_y.min(cy);
                max_y = max_y.max(cy);

                let ext = &mut row_extrema[cy];
                if ext.0 == usize::MAX {
                    touched_rows.push(cy);
                    *ext = (x_left, x_right);
                } else {
                    ext.0 = ext.0.min(x_left);
                    ext.1 = ext.1.max(x_right);
                }

                let scan_lo = x_left.saturating_sub(1);
                let scan_hi = (x_right + 1).min(wm1);
                if cy > 0 {
                    let ny = cy - 1;
                    let nrow = ny * w;
                    let mut in_run = false;
                    for nx in scan_lo..=scan_hi {
                        if mask[nrow + nx] == 1 {
                            if !in_run {
                                stack.push((nx as u32, ny as u32));
                                in_run = true;
                            }
                        } else {
                            in_run = false;
                        }
                    }
                }
                if cy < hm1 {
                    let ny = cy + 1;
                    let nrow = ny * w;
                    let mut in_run = false;
                    for nx in scan_lo..=scan_hi {
                        if mask[nrow + nx] == 1 {
                            if !in_run {
                                stack.push((nx as u32, ny as u32));
                                in_run = true;
                            }
                        } else {
                            in_run = false;
                        }
                    }
                }
            }

            for &ry in &touched_rows {
                let (lx, rx) = row_extrema[ry];
                row_extrema[ry] = (usize::MAX, 0);
                let fy = ry as f32;
                boundary.push(Point2 { x: lx as f32, y: fy });
                if rx != lx {
                    boundary.push(Point2 { x: rx as f32, y: fy });
                }
            }
            touched_rows.clear();

            sx += 1;

            if count < 4 || max_x <= min_x || max_y <= min_y {
                continue;
            }

            let rect_pts = min_area_rect(
                &mut boundary,
                &mut hull_lower,
                &mut hull_upper,
                min_x as f32,
                min_y as f32,
                max_x as f32,
                max_y as f32,
            );
            let det_min_side = dist(rect_pts[0], rect_pts[1]).min(dist(rect_pts[1], rect_pts[2]));
            if det_min_side < 3.0 {
                continue;
            }

            // Compute DB box score over the enclosing quad region in the probability map (including
            // interior pixels below `thresh`) to match PaddleOCR's `box_score_fast` semantics.
            let box_score = compute_quad_mean_score(prob, w, h, &rect_pts, min_x, max_x, min_y, max_y);
            if box_score < cfg.box_thresh {
                continue;
            }

            let unclipped = unclip_rect(&rect_pts, cfg.unclip_ratio);
            let unclipped_min_side =
                dist(unclipped[0], unclipped[1]).min(dist(unclipped[1], unclipped[2]));
            if unclipped_min_side < 5.0 {
                continue;
            }

            let mut mapped = [Point2 { x: 0.0, y: 0.0 }; 4];
            for (i, p) in unclipped.iter().enumerate() {
                mapped[i] = Point2 {
                    x: (p.x * scale_x).clamp(0.0, orig_w as f32),
                    y: (p.y * scale_y).clamp(0.0, orig_h as f32),
                };
            }
            let ordered = order_quad_points(mapped);
            let box_w = dist(ordered[0], ordered[1]).max(dist(ordered[2], ordered[3]));
            let box_h = dist(ordered[0], ordered[3]).max(dist(ordered[1], ordered[2]));
            if box_w >= 3.0 && box_h >= 3.0 {
                quads.push(ordered);
                if quads.len() >= max_boxes {
                    break;
                }
            }
        }
        if quads.len() >= max_boxes {
            break;
        }
    }

    sort_reading_order(&mut quads);
    Ok(quads)
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::too_many_arguments
)]
fn compute_quad_mean_score(
    prob: &[f32],
    w: usize,
    h: usize,
    quad: &Quad,
    min_x: usize,
    max_x: usize,
    min_y: usize,
    max_y: usize,
) -> f32 {
    let x_end = max_x.min(w - 1);
    let y_end = max_y.min(h - 1);

    // Precompute edge metadata once per quad so each scanline computes exact [x_lo, x_hi] with no divisions.
    let mut edges = [(0.0f32, 0.0f32, 0.0f32, 0.0f32, 0.0f32, false); 4];
    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) & 3];
        let (y_lo, y_hi) = if a.y <= b.y { (a.y, b.y) } else { (b.y, a.y) };
        let dy = b.y - a.y;
        let is_horiz = dy.abs() < 1e-6;
        let dx_dy = if is_horiz { 0.0 } else { (b.x - a.x) / dy };
        edges[i] = (y_lo, y_hi, a.x, a.y, dx_dy, is_horiz);
    }

    let mut sum = 0.0f32;
    let mut area_cnt = 0usize;

    for py in min_y..=y_end {
        let fy = py as f32;
        let mut x_left = f32::INFINITY;
        let mut x_right = f32::NEG_INFINITY;

        for (i, &(y_lo, y_hi, ax, ay, dx_dy, is_horiz)) in edges.iter().enumerate() {
            if fy >= y_lo - 1e-4 && fy <= y_hi + 1e-4 {
                if is_horiz {
                    let bx = quad[(i + 1) & 3].x;
                    x_left = x_left.min(ax.min(bx));
                    x_right = x_right.max(ax.max(bx));
                } else {
                    let x_int = ax + (fy - ay) * dx_dy;
                    x_left = x_left.min(x_int);
                    x_right = x_right.max(x_int);
                }
            }
        }

        if x_left > x_right {
            continue;
        }
        let xl = ((x_left - 1e-4).ceil().max(0.0) as usize).max(min_x);
        let xr = ((x_right + 1e-4).floor().max(0.0) as usize).min(x_end);
        if xl <= xr {
            let row = &prob[py * w + xl..=py * w + xr];
            let mut row_sum = 0.0f32;
            for &v in row {
                row_sum += v;
            }
            sum += row_sum;
            area_cnt += row.len();
        }
    }
    if area_cnt == 0 {
        return 0.0;
    }
    sum / area_cnt as f32
}

#[allow(clippy::imprecise_flops)]
fn dist(a: Point2, b: Point2) -> f32 {
    let dx = a.x - b.x;
    let dy = a.y - b.y;
    (dx * dx + dy * dy).sqrt()
}

fn cross(o: Point2, a: Point2, b: Point2) -> f32 {
    (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x)
}

/// Computes the convex hull in-place into `lower` using Andrew's monotone chain, reusing scratch buffers.
fn convex_hull_into(pts: &mut [Point2], lower: &mut Vec<Point2>, upper: &mut Vec<Point2>) {
    lower.clear();
    upper.clear();
    if pts.len() <= 3 {
        lower.extend_from_slice(pts);
        return;
    }
    pts.sort_unstable_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    for &p in pts.iter() {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend_from_slice(upper);
}

/// Computes the minimum-area enclosing rotated rectangle of `pts`, reusing scratch buffers.
#[allow(clippy::too_many_arguments, clippy::imprecise_flops)]
fn min_area_rect(
    pts: &mut [Point2],
    hull: &mut Vec<Point2>,
    upper_scratch: &mut Vec<Point2>,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
) -> Quad {
    convex_hull_into(pts, hull, upper_scratch);
    if hull.len() < 3 {
        return [
            Point2 { x: min_x, y: min_y },
            Point2 { x: max_x, y: min_y },
            Point2 { x: max_x, y: max_y },
            Point2 { x: min_x, y: max_y },
        ];
    }

    let mut best_area = f32::INFINITY;
    let mut best_quad = [
        Point2 { x: min_x, y: min_y },
        Point2 { x: max_x, y: min_y },
        Point2 { x: max_x, y: max_y },
        Point2 { x: min_x, y: max_y },
    ];

    let n = hull.len();
    for i in 0..n {
        let p0 = hull[i];
        let p1 = hull[(i + 1) % n];
        let dx = p1.x - p0.x;
        let dy = p1.y - p0.y;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-6 {
            continue;
        }
        let inv_len = 1.0 / len;
        let ux = dx * inv_len;
        let uy = dy * inv_len;
        let vx = -uy;
        let vy = ux;

        let mut min_u = f32::INFINITY;
        let mut max_u = f32::NEG_INFINITY;
        let mut min_v = f32::INFINITY;
        let mut max_v = f32::NEG_INFINITY;

        for &p in hull.iter() {
            let u = p.x * ux + p.y * uy;
            let v = p.x * vx + p.y * vy;
            min_u = min_u.min(u);
            max_u = max_u.max(u);
            min_v = min_v.min(v);
            max_v = max_v.max(v);
        }

        let area = (max_u - min_u) * (max_v - min_v);
        if area < best_area {
            best_area = area;
            let to_world = |u: f32, v: f32| Point2 {
                x: u * ux + v * vx,
                y: u * uy + v * vy,
            };
            best_quad = [
                to_world(min_u, min_v),
                to_world(max_u, min_v),
                to_world(max_u, max_v),
                to_world(min_u, max_v),
            ];
        }
    }

    best_quad
}

/// Expands a rectangle outward by `DBNet` distance `d = area * unclip_ratio / perimeter`.
fn unclip_rect(rect: &Quad, unclip_ratio: f32) -> Quad {
    let e0 = dist(rect[0], rect[1]);
    let e1 = dist(rect[1], rect[2]);
    let area = e0 * e1;
    let perimeter = 2.0 * (e0 + e1);
    if perimeter < 1e-6 {
        return *rect;
    }
    let d = area * unclip_ratio / perimeter;

    let ux = if e0 > 1e-6 {
        (rect[1].x - rect[0].x) / e0
    } else {
        1.0
    };
    let uy = if e0 > 1e-6 {
        (rect[1].y - rect[0].y) / e0
    } else {
        0.0
    };
    let vx = if e1 > 1e-6 {
        (rect[2].x - rect[1].x) / e1
    } else {
        0.0
    };
    let vy = if e1 > 1e-6 {
        (rect[2].y - rect[1].y) / e1
    } else {
        1.0
    };

    [
        Point2 {
            x: rect[0].x - d * ux - d * vx,
            y: rect[0].y - d * uy - d * vy,
        },
        Point2 {
            x: rect[1].x + d * ux - d * vx,
            y: rect[1].y + d * uy - d * vy,
        },
        Point2 {
            x: rect[2].x + d * ux + d * vx,
            y: rect[2].y + d * uy + d * vy,
        },
        Point2 {
            x: rect[3].x - d * ux + d * vx,
            y: rect[3].y - d * uy + d * vy,
        },
    ]
}

/// Orders 4 points clockwise starting from top-left: `[TL, TR, BR, BL]`.
fn order_quad_points(mut pts: Quad) -> Quad {
    pts.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    let (tl, bl) = if pts[0].y <= pts[1].y {
        (pts[0], pts[1])
    } else {
        (pts[1], pts[0])
    };
    let (tr, br) = if pts[2].y <= pts[3].y {
        (pts[2], pts[3])
    } else {
        (pts[3], pts[2])
    };
    [tl, tr, br, bl]
}

fn quad_center_y(q: &Quad) -> f32 {
    0.25 * (q[0].y + q[1].y + q[2].y + q[3].y)
}

fn sort_reading_order(quads: &mut [Quad]) {
    quads.sort_by(|a, b| {
        quad_center_y(a)
            .total_cmp(&quad_center_y(b))
            .then_with(|| a[0].x.total_cmp(&b[0].x))
    });

    // Bubble-adjust adjacent boxes on the same text line using the unified quad center Y.
    for i in 0..quads.len() {
        for j in (1..=i).rev() {
            let prev = quads[j - 1];
            let curr = quads[j];
            let prev_h = dist(prev[0], prev[3]).max(1.0);
            let curr_h = dist(curr[0], curr[3]).max(1.0);
            let tol = 0.5 * prev_h.min(curr_h);
            let prev_cy = quad_center_y(&prev);
            let curr_cy = quad_center_y(&curr);
            if (curr_cy - prev_cy).abs() < tol && curr[0].x < prev[0].x {
                quads.swap(j - 1, j);
            } else {
                break;
            }
        }
    }
}

struct CropDescriptor {
    _orig_idx: usize,
    quad: Quad,
    rotate_90_ccw: bool,
    resized_width: usize,
    bounds: Rect,
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn describe_crop(
    image: &ImageData,
    orig_idx: usize,
    quad: Quad,
    max_width: usize,
) -> Option<CropDescriptor> {
    let crop_w = dist(quad[0], quad[1]).max(dist(quad[2], quad[3])).round() as usize;
    let crop_h = dist(quad[0], quad[3]).max(dist(quad[1], quad[2])).round() as usize;
    if crop_w < 2 || crop_h < 2 {
        return None;
    }

    let rotate_90_ccw = (crop_h as f32) / (crop_w as f32) >= 1.5;
    let (eff_w, eff_h) = if rotate_90_ccw {
        (crop_h, crop_w)
    } else {
        (crop_w, crop_h)
    };

    let resized_width = (((REC_IMG_HEIGHT as f32) * (eff_w as f32) / (eff_h as f32)).ceil()
        as usize)
        .clamp(1, max_width.max(32));

    let min_x = quad
        .iter()
        .map(|p| p.x)
        .fold(f32::INFINITY, f32::min)
        .max(0.0) as u32;
    let min_y = quad
        .iter()
        .map(|p| p.y)
        .fold(f32::INFINITY, f32::min)
        .max(0.0) as u32;
    let max_x = quad
        .iter()
        .map(|p| p.x)
        .fold(0.0f32, f32::max)
        .min(image.width() as f32) as u32;
    let max_y = quad
        .iter()
        .map(|p| p.y)
        .fold(0.0f32, f32::max)
        .min(image.height() as f32) as u32;

    let bounds = Rect {
        x: min_x,
        y: min_y,
        width: max_x.saturating_sub(min_x).max(1),
        height: max_y.saturating_sub(min_y).max(1),
    };

    Some(CropDescriptor {
        _orig_idx: orig_idx,
        quad,
        rotate_90_ccw,
        resized_width,
        bounds,
    })
}

/// Warps a batch of 4-point text boxes into `batch` in parallel across batch items.
fn fill_rotated_crops_batch(
    image: &ImageData,
    descriptors: &[CropDescriptor],
    chunk: &[usize],
    batch: &mut Array4<f32>,
    cancel: &CancellationToken,
) -> CoreResult<()> {
    let (_, _, _, max_w) = batch.dim();
    let sample_stride = 3 * REC_IMG_HEIGHT * max_w;
    let batch_slice = batch
        .as_slice_mut()
        .expect("recognition batch tensor is standard C-contiguous");

    if chunk.len() > 1 {
        std::thread::scope(|s| {
            for (sample_buf, &desc_idx) in batch_slice
                .chunks_exact_mut(sample_stride)
                .zip(chunk.iter())
            {
                let desc = &descriptors[desc_idx];
                s.spawn(move || {
                    if !cancel.is_cancelled() {
                        fill_rotated_crop_into_sample(image, desc, sample_buf, max_w);
                    }
                });
            }
        });
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
    } else if let Some(&desc_idx) = chunk.first() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        fill_rotated_crop_into_sample(image, &descriptors[desc_idx], batch_slice, max_w);
    }
    Ok(())
}

/// Warps a 4-point text box directly into `batch[batch_idx, :, :, 0..resized_width]` in BGR `[-1, 1]`.
#[cfg(test)]
fn fill_rotated_crop_into_batch(
    image: &ImageData,
    desc: &CropDescriptor,
    batch: &mut Array4<f32>,
    batch_idx: usize,
) {
    let (_, _, _, max_w) = batch.dim();
    let sample_stride = 3 * REC_IMG_HEIGHT * max_w;
    let sample_offset = batch_idx * sample_stride;
    let batch_slice = batch
        .as_slice_mut()
        .expect("recognition batch tensor is standard C-contiguous");
    fill_rotated_crop_into_sample(
        image,
        desc,
        &mut batch_slice[sample_offset..sample_offset + sample_stride],
        max_w,
    );
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn fill_rotated_crop_into_sample(
    image: &ImageData,
    desc: &CropDescriptor,
    sample_buf: &mut [f32],
    max_w: usize,
) {
    const REC_SCALE: f32 = 2.0 / 255.0;

    let quad = &desc.quad;
    let width = desc.resized_width.min(max_w);
    if width == 0 {
        return;
    }

    let src_w = image.width() as usize;
    let src_h = image.height() as usize;
    let max_sx = (src_w - 1) as f32;
    let max_sy = (src_h - 1) as f32;
    let rgba = image.rgba();

    let plane_stride = REC_IMG_HEIGHT * max_w;
    let (b_plane, rest) = sample_buf.split_at_mut(plane_stride);
    let (g_plane, r_plane) = rest.split_at_mut(plane_stride);

    let inv_h = 1.0 / REC_IMG_HEIGHT as f32;
    let inv_w = 1.0 / width as f32;
    let q0 = quad[0];
    let q1 = quad[1];
    let q2 = quad[2];
    let q3 = quad[3];

    for row_y in 0..REC_IMG_HEIGHT {
        let v_out = (row_y as f32 + 0.5) * inv_h;
        // Source coordinates (sx, sy) vary strictly linearly along each output scanline.
        let (start_x, start_y, end_x, end_y) = if desc.rotate_90_ccw {
            let norm_u = 1.0 - v_out;
            (
                q0.x + (q1.x - q0.x) * norm_u,
                q0.y + (q1.y - q0.y) * norm_u,
                q3.x + (q2.x - q3.x) * norm_u,
                q3.y + (q2.y - q3.y) * norm_u,
            )
        } else {
            (
                q0.x + (q3.x - q0.x) * v_out,
                q0.y + (q3.y - q0.y) * v_out,
                q1.x + (q2.x - q1.x) * v_out,
                q1.y + (q2.y - q1.y) * v_out,
            )
        };
        let dsx = (end_x - start_x) * inv_w;
        let dsy = (end_y - start_y) * inv_w;
        let sx0 = start_x + 0.5 * dsx;
        let sy0 = start_y + 0.5 * dsy;

        let row_off = row_y * max_w;
        let b_row = &mut b_plane[row_off..row_off + width];
        let g_row = &mut g_plane[row_off..row_off + width];
        let r_row = &mut r_plane[row_off..row_off + width];

        for col_x in 0..width {
            let cx = (sx0 + col_x as f32 * dsx).clamp(0.0, max_sx);
            let cy = (sy0 + col_x as f32 * dsy).clamp(0.0, max_sy);
            // `cx` and `cy` are clamped to `[0.0, max]`, so `as usize` equals `floor()` without calling `libm::floorf`.
            let x0 = cx as usize;
            let y0 = cy as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let y1 = (y0 + 1).min(src_h - 1);
            let fx = cx - x0 as f32;
            let fy = cy - y0 as f32;

            let p00 = (y0 * src_w + x0) * 4;
            let p10 = (y0 * src_w + x1) * 4;
            let p01 = (y1 * src_w + x0) * 4;
            let p11 = (y1 * src_w + x1) * 4;

            let r00 = f32::from(rgba[p00]);
            let r01 = f32::from(rgba[p01]);
            let r_top = r00 + (f32::from(rgba[p10]) - r00) * fx;
            let r_bot = r01 + (f32::from(rgba[p11]) - r01) * fx;
            let red = r_top + (r_bot - r_top) * fy;

            let g00 = f32::from(rgba[p00 + 1]);
            let g01 = f32::from(rgba[p01 + 1]);
            let g_top = g00 + (f32::from(rgba[p10 + 1]) - g00) * fx;
            let g_bot = g01 + (f32::from(rgba[p11 + 1]) - g01) * fx;
            let green = g_top + (g_bot - g_top) * fy;

            let b00 = f32::from(rgba[p00 + 2]);
            let b01 = f32::from(rgba[p01 + 2]);
            let b_top = b00 + (f32::from(rgba[p10 + 2]) - b00) * fx;
            let b_bot = b01 + (f32::from(rgba[p11 + 2]) - b01) * fx;
            let blue = b_top + (b_bot - b_top) * fy;

            b_row[col_x] = blue * REC_SCALE - 1.0;
            g_row[col_x] = green * REC_SCALE - 1.0;
            r_row[col_x] = red * REC_SCALE - 1.0;
        }
    }
}

/// Two-level SIMD-friendly argmax over `f32` slices (preserves exact first-index tie breaking).
#[inline]
fn argmax_f32(row: &[f32]) -> (usize, f32) {
    const BLOCK: usize = 64;
    let mut best_idx = 0usize;
    let mut best_val = f32::NEG_INFINITY;

    let (blocks, remainder) = row.as_chunks::<BLOCK>();
    let mut offset = 0usize;
    for block in blocks {
        let mut m = [f32::NEG_INFINITY; 8];
        for lane in block.as_chunks::<8>().0 {
            for k in 0..8 {
                if lane[k] > m[k] {
                    m[k] = lane[k];
                }
            }
        }
        let m01 = if m[0] > m[1] { m[0] } else { m[1] };
        let m23 = if m[2] > m[3] { m[2] } else { m[3] };
        let m45 = if m[4] > m[5] { m[4] } else { m[5] };
        let m67 = if m[6] > m[7] { m[6] } else { m[7] };
        let m03 = if m01 > m23 { m01 } else { m23 };
        let m47 = if m45 > m67 { m45 } else { m67 };
        let block_max = if m03 > m47 { m03 } else { m47 };

        if block_max > best_val {
            for (i, &v) in block.iter().enumerate() {
                if v > best_val {
                    best_val = v;
                    best_idx = offset + i;
                }
            }
        }
        offset += BLOCK;
    }

    for (i, &v) in remainder.iter().enumerate() {
        if v > best_val {
            best_val = v;
            best_idx = offset + i;
        }
    }

    (best_idx, best_val)
}

/// CTC greedy decoder: index 0 is blank; indices `1..=char_dict.len()` map to `char_dict`.
#[allow(clippy::cast_precision_loss)]
fn ctc_decode(
    logits: &[f32],
    time_steps: usize,
    num_classes: usize,
    char_dict: &[String],
) -> (String, f32) {
    let mut text = String::with_capacity(time_steps);
    let mut score_sum = 0.0f32;
    let mut char_count = 0usize;
    let mut prev_idx = 0usize;

    for t in 0..time_steps {
        let row = &logits[t * num_classes..(t + 1) * num_classes];
        let (best_idx, best_val) = argmax_f32(row);
        if best_idx != 0
            && best_idx != prev_idx
            && let Some(ch) = char_dict.get(best_idx - 1)
        {
            text.push_str(ch);
            score_sum += best_val;
            char_count += 1;
        }
        prev_idx = best_idx;
    }

    let avg_score = if char_count == 0 {
        0.0
    } else {
        score_sum / char_count as f32
    };
    (text, avg_score)
}

fn parse_det_config(yml: &str, variant: PaddleOcrModelVariant) -> DetConfig {
    let mut cfg = DetConfig::default_for(variant);
    let mut in_post = false;
    for raw_line in yml.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !raw_line.starts_with(' ') && !raw_line.starts_with('\t') {
            in_post = trimmed == "PostProcess:";
            continue;
        }
        if !in_post {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            match key {
                "thresh" => {
                    if let Ok(parsed) = val.parse::<f32>() {
                        cfg.thresh = parsed;
                    }
                }
                "box_thresh" => {
                    if let Ok(parsed) = val.parse::<f32>() {
                        cfg.box_thresh = parsed;
                    }
                }
                "unclip_ratio" => {
                    if let Ok(parsed) = val.parse::<f32>() {
                        cfg.unclip_ratio = parsed;
                    }
                }
                "max_candidates" => {
                    if let Ok(parsed) = val.parse::<usize>() {
                        cfg.max_candidates = parsed;
                    }
                }
                _ => {}
            }
        }
    }
    cfg
}

/// Parses `PostProcess.character_dict` from `PaddleOCR` `inference.yml` and appends trailing space.
fn parse_rec_character_dict(yml: &str) -> CoreResult<Vec<String>> {
    let mut dict = Vec::new();
    let mut in_dict = false;
    let mut dict_indent = 0usize;

    for raw_line in yml.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let indent = line.bytes().take_while(|&b| b == b' ').count();
        let content = &line[indent..];
        if content.is_empty() || content.starts_with('#') {
            continue;
        }

        if !in_dict {
            if content.trim_end_matches(' ') == "character_dict:" {
                in_dict = true;
                dict_indent = indent;
            }
            continue;
        }

        if indent < dict_indent {
            break;
        }
        if indent == dict_indent && !content.starts_with("- ") && content != "-" {
            break;
        }
        if let Some(item) = content.strip_prefix("- ") {
            dict.push(parse_yaml_scalar(item));
        } else if content == "-" {
            dict.push(String::new());
        }
    }

    if dict.is_empty() {
        return Err(CoreError::Ocr(
            "无法从识别模型 inference.yml 中解析 character_dict".into(),
        ));
    }
    // PaddleOCR CTCLabelDecode appends a trailing space character by default (`use_space_char: true`).
    dict.push(" ".to_string());
    Ok(dict)
}

fn parse_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') | None => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    raw.to_string()
}

#[cfg(test)]
pub(crate) mod bench_hooks {
    use super::*;

    pub fn bench_preprocess_det(image: &ImageData) -> (usize, usize, f32) {
        let (t, w, h) = preprocess_det(image);
        (w, h, t[[0, 0, 0, 0]])
    }

    pub fn bench_db_postprocess(prob: &[f32], w: usize, h: usize, orig_w: u32, orig_h: u32) -> usize {
        let cfg = DetConfig::default_for(PaddleOcrModelVariant::Small);
        let cancel = CancellationToken::new();
        db_postprocess(prob, w, h, orig_w, orig_h, &cfg, &cancel)
            .map_or(0, |q| q.len())
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn bench_fill_crops(image: &ImageData, count: usize) -> f32 {
        let mut descs = Vec::with_capacity(count);
        for i in 0..count {
            let y = 40.0 + (i as f32) * 32.0;
            let quad = [
                Point2 { x: 40.0, y },
                Point2 { x: 520.0, y: y + 4.0 },
                Point2 { x: 520.0, y: y + 28.0 },
                Point2 { x: 40.0, y: y + 24.0 },
            ];
            if let Some(d) = describe_crop(image, i, quad, REC_MAX_WIDTH) {
                descs.push(d);
            }
        }
        let max_w = descs.iter().map(|d| d.resized_width).max().unwrap_or(32);
        let mut batch = Array4::<f32>::zeros((descs.len(), 3, REC_IMG_HEIGHT, max_w));
        let indices: Vec<usize> = (0..descs.len()).collect();
        let cancel = CancellationToken::new();
        fill_rotated_crops_batch(image, &descs, &indices, &mut batch, &cancel).unwrap();
        batch[[0, 0, 0, 0]]
    }

    pub fn bench_ctc_decode(logits: &[f32], time_steps: usize, num_classes: usize, dict: &[String]) -> (usize, f32) {
        let (text, score) = ctc_decode(logits, time_steps, num_classes, dict);
        (text.len(), score)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_det_yaml_parameters() {
        let yml = "Global:\n  model_name: PP-OCRv6_small_det\nPostProcess:\n  box_thresh: 0.45\n  max_candidates: 2000\n  thresh: 0.25\n  unclip_ratio: 1.5\n";
        let cfg = parse_det_config(yml, PaddleOcrModelVariant::Small);
        assert!((cfg.box_thresh - 0.45).abs() < 1e-6);
        assert!((cfg.thresh - 0.25).abs() < 1e-6);
        assert!((cfg.unclip_ratio - 1.5).abs() < 1e-6);
        assert_eq!(cfg.max_candidates, 2000);
    }

    #[test]
    fn parses_rec_yaml_character_dict_with_quotes_and_ideographic_space() {
        let yml = "PostProcess:\n  name: CTCLabelDecode\n  character_dict:\n  - '!'\n  - '\"'\n  - ''''\n  - \u{3000}\n  - A\n  - 中\nOther:\n  x: 1\n";
        let dict = parse_rec_character_dict(yml).unwrap();
        assert_eq!(dict, vec!["!", "\"", "'", "\u{3000}", "A", "中", " "]);
    }

    #[test]
    fn preprocess_det_preserves_bgr_channel_order_and_imagenet_norm() {
        // Pure red pixel (R=255, G=0, B=0) -> BGR = (0, 0, 255)
        let mut rgba = Vec::with_capacity(32 * 32 * 4);
        for _ in 0..(32 * 32) {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let img = ImageData::new_rgba(32, 32, rgba).unwrap();
        let (tensor, w, h) = preprocess_det(&img);
        assert_eq!((w, h), (32, 32));
        assert!((tensor[[0, 0, 16, 16]] - (0.0 - DET_MEAN[0]) / DET_STD[0]).abs() < 1e-4);
        assert!((tensor[[0, 1, 16, 16]] - (0.0 - DET_MEAN[1]) / DET_STD[1]).abs() < 1e-4);
        assert!((tensor[[0, 2, 16, 16]] - (1.0 - DET_MEAN[2]) / DET_STD[2]).abs() < 1e-4);
    }

    #[test]
    fn vertical_box_rotates_90_degrees_counter_clockwise() {
        // 10x30 vertical strip: top-right corner is pure Red, top-left is pure Green,
        // bottom-left is pure Blue, bottom-right is White.
        // After 90 deg CCW rotation (`np.rot90`), output top-left must be Red (source top-right)
        // and output bottom-left must be Green (source top-left).
        let w = 10u32;
        let h = 30u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let color = match (x < w / 2, y < h / 2) {
                    (true, true) => [0, 255, 0, 255],       // TL: Green
                    (false, true) => [255, 0, 0, 255],      // TR: Red
                    (true, false) => [0, 0, 255, 255],      // BL: Blue
                    (false, false) => [255, 255, 255, 255], // BR: White
                };
                rgba[idx..idx + 4].copy_from_slice(&color);
            }
        }
        let img = ImageData::new_rgba(w, h, rgba).unwrap();
        let quad = [
            Point2 { x: 0.0, y: 0.0 },
            Point2 { x: 9.0, y: 0.0 },
            Point2 { x: 9.0, y: 29.0 },
            Point2 { x: 0.0, y: 29.0 },
        ];
        let desc = describe_crop(&img, 0, quad, REC_MAX_WIDTH).unwrap();
        assert!(desc.rotate_90_ccw);

        let mut batch = Array4::<f32>::zeros((1, 3, REC_IMG_HEIGHT, desc.resized_width));
        fill_rotated_crop_into_batch(&img, &desc, &mut batch, 0);

        // Output top-left (y=0, x=0) should be Red -> BGR = (-1, -1, +1).
        assert!(batch[[0, 2, 1, 1]] > 0.8, "expected Red at output top-left");
        assert!(batch[[0, 1, 1, 1]] < -0.8);
        assert!(batch[[0, 0, 1, 1]] < -0.8);

        // Output bottom-left (y=46, x=1) should be Green -> BGR = (-1, +1, -1).
        assert!(batch[[0, 1, REC_IMG_HEIGHT - 2, 1]] > 0.8, "expected Green at output bottom-left");
        assert!(batch[[0, 2, REC_IMG_HEIGHT - 2, 1]] < -0.8);
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn argmax_f32_matches_scalar_reference_on_ties_nans_and_remainders() {
        for len in [1usize, 7, 8, 63, 64, 65, 127, 128, 129, 257, 1025] {
            let mut v: Vec<f32> = (0..len)
                .map(|i| -10.0 + ((i * 37) % 100) as f32 * 0.1)
                .collect();
            if len > 5 {
                v[len / 3] = 42.5;
                v[len - 2] = 42.5; // tie -> must return first index (len / 3)
                v[len / 2] = f32::NAN;
            }
            let (got_idx, got_val) = argmax_f32(&v);
            let mut exp_idx = 0usize;
            let mut exp_val = f32::NEG_INFINITY;
            for (i, &x) in v.iter().enumerate() {
                if x > exp_val {
                    exp_val = x;
                    exp_idx = i;
                }
            }
            assert_eq!((got_idx, got_val.to_bits()), (exp_idx, exp_val.to_bits()), "len={len}");
        }
    }

    #[test]
    fn decodes_ctc_with_blank_and_dedup() {
        let dict = vec!["A".into(), "B".into(), " ".into()];
        let logits = vec![
            0.9, 0.05, 0.03, 0.02, // 0
            0.05, 0.9, 0.03, 0.02, // 1 (A)
            0.05, 0.85, 0.05, 0.05, // 1 (dup A -> skipped)
            0.95, 0.02, 0.02, 0.01, // 0 (blank)
            0.02, 0.03, 0.92, 0.03, // 2 (B)
            0.01, 0.88, 0.05, 0.06, // 1 (A)
        ];
        let (text, score) = ctc_decode(&logits, 6, 4, &dict);
        assert_eq!(text, "ABA");
        assert!((score - (0.9 + 0.92 + 0.88) / 3.0).abs() < 1e-5);
    }

    #[test]
    fn db_postprocess_detects_synthetic_text_line_in_reading_order() {
        let w = 64usize;
        let h = 64usize;
        let mut prob = vec![0.0f32; w * h];
        // Line 1 (y: 8..16, x: 10..40)
        for y in 8..16 {
            for x in 10..40 {
                prob[y * w + x] = 0.9;
            }
        }
        // Line 2 (y: 36..44, x: 12..48)
        for y in 36..44 {
            for x in 12..48 {
                prob[y * w + x] = 0.85;
            }
        }
        let cfg = DetConfig::default_for(PaddleOcrModelVariant::Tiny);
        let quads =
            db_postprocess(&prob, w, h, 128, 128, &cfg, &CancellationToken::new()).unwrap();
        assert_eq!(quads.len(), 2);
        assert!(quads[0][0].y < quads[1][0].y);
    }

    #[tokio::test]
    async fn registry_invalidate_bumps_generation_and_fail_closed_without_models_dir() {
        let reg = Arc::new(PaddleOcrModelRegistry::new());
        assert_eq!(reg.current_generation(PaddleOcrModelVariant::Small), 1);
        reg.invalidate(PaddleOcrModelVariant::Small).await;
        assert_eq!(reg.current_generation(PaddleOcrModelVariant::Small), 2);
        assert_eq!(reg.current_generation(PaddleOcrModelVariant::Tiny), 1);

        let engine = PaddleOcrLocalEngine::new(
            "local".into(),
            "Local".into(),
            PaddleOcrModelVariant::Small,
            None,
            reg,
        );
        let img = ImageData::new_rgba(8, 8, vec![0; 8 * 8 * 4]).unwrap();
        let err = engine
            .recognize(&img, None, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("未配置安全的本地模型目录"));
    }
}
