use std::time::Instant;

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{CoreError, CoreResult};
use crate::http::read_error_body_bounded;
use crate::ocr::OcrEngine;
use crate::types::{ImageData, OcrBlock, OcrResult, Rect, validate_http_url};

/// Maximum `PaddleOCR` API JSON response payload size (16 MiB).
const MAX_API_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Validates `api_url` for `PaddleOCR` API usage.
///
/// When `has_token` is `true`, plaintext `http://` is restricted to loopback hosts (`localhost`,
/// `127.0.0.1`, `::1`) so credentials and screenshots are never accidentally sent in cleartext
/// over the public internet.
pub fn validate_paddle_api_url(api_url: &str, has_token: bool) -> CoreResult<String> {
    let canonical = validate_http_url(api_url).ok_or_else(|| {
        CoreError::Config("PaddleOCR API 需要有效的 http(s):// 接口地址".into())
    })?;
    if has_token
        && let Ok(parsed) = Url::parse(&canonical)
        && parsed.scheme() == "http"
    {
        let is_loopback = match parsed.host() {
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if !is_loopback {
            return Err(CoreError::Config(
                "携带 Access Token 的远程 PaddleOCR API 必须使用 https:// 地址（仅本地回环地址允许 http://）"
                    .into(),
            ));
        }
    }
    Ok(canonical)
}

/// Baidu AI Studio / `PaddleOCR` official serving API backend (`Kmfl2ycs0`).
///
/// Supports both standard PP-OCRv5 serving (`result.ocrResults[].prunedResult`) and
/// document-parsing endpoints (`result.layoutParsingResults[].markdown.text`).
pub struct PaddleOcrApiEngine {
    pub id: String,
    pub name: String,
    pub api_url: String,
    pub token: String,
    pub use_doc_orientation_classify: bool,
    pub use_doc_unwarping: bool,
    pub use_textline_orientation: bool,
    pub http: Client,
}

#[async_trait]
impl OcrEngine for PaddleOcrApiEngine {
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
        let start = Instant::now();
        let trimmed_token = self.token.trim();
        let canonical_url = validate_paddle_api_url(&self.api_url, !trimmed_token.is_empty())?;

        let img_owned = image.clone();
        let encode_handle = tokio::task::spawn_blocking(move || -> CoreResult<String> {
            let png_bytes = img_owned.to_png_bytes()?;
            Ok(base64::engine::general_purpose::STANDARD.encode(png_bytes))
        });
        let file_base64 = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = encode_handle => {
                res.map_err(|e| CoreError::Ocr(format!("image encoding task failed: {e}")))??
            }
        };

        let body = json!({
            "file": file_base64,
            "fileType": 1,
            "useDocOrientationClassify": self.use_doc_orientation_classify,
            "useDocUnwarping": self.use_doc_unwarping,
            "useTextlineOrientation": self.use_textline_orientation,
            "visualize": false,
        });

        let mut request = self.http.post(&canonical_url).json(&body);
        if !trimmed_token.is_empty() {
            let auth_value = HeaderValue::from_str(&format!("token {trimmed_token}"))
                .map_err(|e| CoreError::Config(format!("invalid PaddleOCR API token: {e}")))?;
            request = request.header(AUTHORIZATION, auth_value);
        }

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = request.send() => res.map_err(|e| CoreError::Network(e.to_string()))?,
        };

        let status = response.status();
        if !status.is_success() {
            let err_body = read_error_body_bounded(response, &cancel).await;
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            return Err(CoreError::HttpStatus {
                status: status.as_u16(),
                body: err_body,
            });
        }

        let raw_bytes = read_json_body_bounded(response, &cancel).await?;
        let val: Value = serde_json::from_slice(&raw_bytes)
            .map_err(|e| CoreError::Serialization(format!("PaddleOCR API JSON 解析失败: {e}")))?;

        let (text, blocks) = parse_paddle_api_response(&val)?;
        Ok(OcrResult {
            text,
            blocks,
            detected_language: None,
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

async fn read_json_body_bounded(
    response: reqwest::Response,
    cancel: &CancellationToken,
) -> CoreResult<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > MAX_API_RESPONSE_BYTES as u64
    {
        return Err(CoreError::Ocr(format!(
            "PaddleOCR API 响应体积超过上限 ({len} bytes > {MAX_API_RESPONSE_BYTES} bytes)"
        )));
    }
    let mut buf = Vec::new();
    let mut stream = response.bytes_stream();
    loop {
        let next_chunk = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            chunk = stream.next() => chunk,
        };
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| CoreError::Network(e.to_string()))?;
        if buf.len().saturating_add(chunk.len()) > MAX_API_RESPONSE_BYTES {
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 响应体积超过上限 ({MAX_API_RESPONSE_BYTES} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Parses a `PaddleOCR` / `PaddleX` serving API JSON response into `(full_text, blocks)`.
pub fn parse_paddle_api_response(val: &Value) -> CoreResult<(String, Vec<OcrBlock>)> {
    if let Some(code_val) = val.get("errorCode") {
        let code = match code_val {
            Value::Number(n) => n.as_i64().ok_or_else(|| {
                CoreError::Ocr(format!("PaddleOCR API 返回非法 errorCode: {code_val}"))
            })?,
            Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
                CoreError::Ocr(format!("PaddleOCR API 返回非法 errorCode 字符串: {s}"))
            })?,
            other => {
                return Err(CoreError::Ocr(format!(
                    "PaddleOCR API 返回非法 errorCode 类型: {other}"
                )));
            }
        };
        if code != 0 {
            let msg = val
                .get("errorMsg")
                .and_then(Value::as_str)
                .unwrap_or("unknown PaddleOCR API error");
            return Err(CoreError::Ocr(format!(
                "PaddleOCR API 错误 ({code}): {msg}"
            )));
        }
    }

    let result = val
        .get("result")
        .filter(|v| v.is_object())
        .ok_or_else(|| CoreError::Ocr("PaddleOCR API 响应缺少有效的 result 对象".into()))?;

    // 1. Standard PP-OCR serving response: result.ocrResults[].prunedResult
    if let Some(ocr_results_val) = result.get("ocrResults") {
        let ocr_results = ocr_results_val.as_array().ok_or_else(|| {
            CoreError::Ocr("PaddleOCR API 响应中 ocrResults 不是数组".into())
        })?;
        let mut blocks = Vec::new();
        let mut lines = Vec::new();

        for (page_idx, page) in ocr_results.iter().enumerate() {
            let pruned = page
                .get("prunedResult")
                .filter(|v| v.is_object())
                .ok_or_else(|| {
                    CoreError::Ocr(format!(
                        "PaddleOCR API 响应第 {page_idx} 页缺少 prunedResult 对象"
                    ))
                })?;
            let rec_texts = pruned
                .get("rec_texts")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    CoreError::Ocr(format!(
                        "PaddleOCR API 响应第 {page_idx} 页缺少 rec_texts 数组"
                    ))
                })?;

            let rec_boxes = pruned.get("rec_boxes").and_then(Value::as_array);
            let rec_polys = pruned.get("rec_polys").and_then(Value::as_array);
            let dt_polys = pruned
                .get("dt_polys")
                .and_then(Value::as_array)
                .filter(|polys| polys.len() == rec_texts.len());

            for (idx, text_val) in rec_texts.iter().enumerate() {
                let line = text_val.as_str().ok_or_else(|| {
                    CoreError::Ocr(format!(
                        "PaddleOCR API 响应第 {page_idx} 页 rec_texts[{idx}] 不是字符串"
                    ))
                })?;
                if line.is_empty() {
                    continue;
                }
                let bounds = rec_boxes
                    .and_then(|boxes| boxes.get(idx))
                    .and_then(parse_box_rect)
                    .or_else(|| {
                        rec_polys
                            .and_then(|polys| polys.get(idx))
                            .and_then(parse_poly_rect)
                    })
                    .or_else(|| {
                        dt_polys
                            .and_then(|polys| polys.get(idx))
                            .and_then(parse_poly_rect)
                    });
                lines.push(line.to_string());
                blocks.push(OcrBlock {
                    text: line.to_string(),
                    bounds,
                });
            }
        }

        return Ok((lines.join("\n"), blocks));
    }

    // 2. Fallback for PaddleOCR-VL / PP-StructureV3 AI Studio endpoints:
    //    result.layoutParsingResults[].markdown.text
    if let Some(layout_val) = result.get("layoutParsingResults") {
        let layout_results = layout_val.as_array().ok_or_else(|| {
            CoreError::Ocr("PaddleOCR API 响应中 layoutParsingResults 不是数组".into())
        })?;
        let mut pages = Vec::new();
        for (page_idx, page) in layout_results.iter().enumerate() {
            let md = page
                .pointer("/markdown/text")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    CoreError::Ocr(format!(
                        "PaddleOCR API 响应第 {page_idx} 页缺少 markdown.text 字符串"
                    ))
                })?;
            let trimmed = md.trim();
            if !trimmed.is_empty() {
                pages.push(trimmed.to_string());
            }
        }
        let text = pages.join("\n\n");
        let blocks = if text.is_empty() {
            Vec::new()
        } else {
            vec![OcrBlock {
                text: text.clone(),
                bounds: None,
            }]
        };
        return Ok((text, blocks));
    }

    Err(CoreError::Ocr(
        "PaddleOCR API 响应中未找到 ocrResults 或 layoutParsingResults 字段".into(),
    ))
}

fn f64_to_u32_clamped(v: f64) -> Option<u32> {
    if !v.is_finite() {
        return None;
    }
    let clamped = v.max(0.0).min(f64::from(u32::MAX)).round();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(clamped as u32)
}

fn parse_box_rect(val: &Value) -> Option<Rect> {
    let arr = val.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let x1 = arr[0].as_f64().and_then(f64_to_u32_clamped)?;
    let y1 = arr[1].as_f64().and_then(f64_to_u32_clamped)?;
    let x2 = arr[2].as_f64().and_then(f64_to_u32_clamped)?;
    let y2 = arr[3].as_f64().and_then(f64_to_u32_clamped)?;
    if x2 <= x1 || y2 <= y1 {
        return None;
    }
    Some(Rect {
        x: x1,
        y: y1,
        width: x2 - x1,
        height: y2 - y1,
    })
}

fn parse_poly_rect(val: &Value) -> Option<Rect> {
    let pts = val.as_array()?;
    if pts.is_empty() {
        return None;
    }
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    for pt in pts {
        let coords = pt.as_array()?;
        if coords.len() < 2 {
            return None;
        }
        let x = coords[0].as_f64().and_then(f64_to_u32_clamped)?;
        let y = coords[1].as_f64().and_then(f64_to_u32_clamped)?;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    Some(Rect {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parses_standard_ocr_results_with_rec_boxes() {
        let payload = json!({
            "logId": "test-uuid",
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "ocrResults": [
                    {
                        "prunedResult": {
                            "rec_texts": ["PaddleOCR", "文字识别"],
                            "rec_scores": [0.99, 0.98],
                            "rec_boxes": [
                                [10, 20, 110, 45],
                                [10, 60, 150, 90]
                            ]
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "PaddleOCR\n文字识别");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0].bounds,
            Some(Rect {
                x: 10,
                y: 20,
                width: 100,
                height: 25
            })
        );
    }

    #[test]
    fn falls_back_to_dt_polys_when_rec_polys_is_null() {
        let payload = json!({
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "ocrResults": [
                    {
                        "prunedResult": {
                            "rec_texts": ["Hello"],
                            "rec_polys": null,
                            "dt_polys": [
                                [[32, 20], [145, 20], [145, 45], [32, 45]]
                            ]
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "Hello");
        assert_eq!(
            blocks[0].bounds,
            Some(Rect {
                x: 32,
                y: 20,
                width: 113,
                height: 25
            })
        );
    }

    #[test]
    fn rejects_malformed_pruned_result_and_string_or_invalid_error_codes() {
        // Missing rec_texts must error rather than silently returning empty text.
        let malformed = json!({
            "errorCode": 0,
            "result": { "ocrResults": [{ "prunedResult": {} }] }
        });
        assert!(parse_paddle_api_response(&malformed).is_err());

        // Legitimate empty recognition succeeds.
        let empty_ok = json!({
            "errorCode": 0,
            "result": { "ocrResults": [{ "prunedResult": { "rec_texts": [] } }] }
        });
        let (text, blocks) = parse_paddle_api_response(&empty_ok).unwrap();
        assert!(text.is_empty() && blocks.is_empty());

        // String non-zero errorCode is rejected.
        let str_err = json!({
            "errorCode": "1001",
            "errorMsg": "quota exceeded",
            "result": { "ocrResults": [] }
        });
        assert!(parse_paddle_api_response(&str_err).is_err());

        // Non-numeric errorCode type is rejected.
        let bool_err = json!({
            "errorCode": true,
            "result": { "ocrResults": [] }
        });
        assert!(parse_paddle_api_response(&bool_err).is_err());
    }

    #[test]
    fn enforces_https_for_remote_urls_with_token() {
        assert!(validate_paddle_api_url("https://aistudio.baidu.com/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://127.0.0.1:8080/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://localhost:8080/ocr", true).is_ok());
        assert!(validate_paddle_api_url("http://example.com/ocr", false).is_ok());
        assert!(validate_paddle_api_url("http://example.com/ocr", true).is_err());
    }

    #[test]
    fn parses_layout_parsing_results_fallback() {
        let payload = json!({
            "errorCode": 0,
            "errorMsg": "Success",
            "result": {
                "layoutParsingResults": [
                    {
                        "markdown": {
                            "text": "# Heading\n\nBody text"
                        }
                    }
                ]
            }
        });
        let (text, blocks) = parse_paddle_api_response(&payload).unwrap();
        assert_eq!(text, "# Heading\n\nBody text");
        assert_eq!(blocks.len(), 1);
    }

    #[tokio::test]
    async fn sends_exact_http_contract_to_mock_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                req_buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let header_str = String::from_utf8_lossy(&req_buf[..header_end]).to_string();
            let content_len: usize = header_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().ok())?
                })
                .unwrap_or(0);
            while req_buf.len() < header_end + content_len {
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                req_buf.extend_from_slice(&chunk[..n]);
            }
            let body_json: Value =
                serde_json::from_slice(&req_buf[header_end..header_end + content_len]).unwrap();

            assert!(header_str.starts_with("POST /ocr HTTP/1.1"));
            assert!(
                header_str
                    .lines()
                    .any(|l| l.eq_ignore_ascii_case("authorization: token secret-tok-123"))
            );
            assert_eq!(body_json["fileType"], 1);
            assert_eq!(body_json["useDocOrientationClassify"], true);
            assert_eq!(body_json["useDocUnwarping"], false);
            assert_eq!(body_json["useTextlineOrientation"], true);
            assert_eq!(body_json["visualize"], false);
            let b64 = body_json["file"].as_str().unwrap();
            let decoded_png = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .unwrap();
            assert!(ImageData::from_png_bytes(&decoded_png).is_ok());

            let resp_body = json!({
                "logId": "mock-id",
                "errorCode": 0,
                "errorMsg": "Success",
                "result": {
                    "ocrResults": [{
                        "prunedResult": {
                            "rec_texts": ["测试文本"],
                            "rec_boxes": [[1, 2, 10, 12]]
                        }
                    }]
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let engine = PaddleOcrApiEngine {
            id: "paddle_api".into(),
            name: "PaddleOCR API".into(),
            api_url: format!("http://{addr}/ocr"),
            token: "secret-tok-123".into(),
            use_doc_orientation_classify: true,
            use_doc_unwarping: false,
            use_textline_orientation: true,
            http: Client::builder().no_proxy().build().unwrap(),
        };
        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let res = engine
            .recognize(&img, None, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(res.text, "测试文本");
        assert_eq!(res.blocks.len(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_http_redirect_when_built_with_no_redirect_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://evil.example/ocr\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
        });

        let http = crate::http::build_http_client_no_redirect(&crate::config::NetworkConfig {
            proxy_mode: crate::config::ProxyMode::Direct,
            ..Default::default()
        })
        .unwrap();
        let engine = PaddleOcrApiEngine {
            id: "paddle_api".into(),
            name: "PaddleOCR API".into(),
            api_url: format!("http://{addr}/ocr"),
            token: "secret-tok".into(),
            use_doc_orientation_classify: false,
            use_doc_unwarping: false,
            use_textline_orientation: false,
            http,
        };
        let img = ImageData::new_rgba(4, 4, vec![255; 4 * 4 * 4]).unwrap();
        let err = engine
            .recognize(&img, None, CancellationToken::new())
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::HttpStatus { status: 307, .. }));
        server.await.unwrap();
    }
}
