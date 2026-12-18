use std::time::Instant;

use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_foundation::{NSArray, NSData, NSDictionary, NSString};
use objc2_vision::{
    VNImageRequestHandler, VNRecognizeTextRequest, VNRequest, VNRequestTextRecognitionLevel,
};
use slex_core::{ImageData, OcrBlock, OcrResult};

use crate::error::{PlatformError, PlatformResult};
use crate::traits::NativeOcr;

pub struct MacNativeOcr;

impl NativeOcr for MacNativeOcr {
    fn engine_name(&self) -> &'static str {
        "macOS Vision OCR"
    }

    fn recognize_sync(
        &self,
        image: &ImageData,
        language_hint: Option<&str>,
    ) -> PlatformResult<OcrResult> {
        let start = Instant::now();
        let png_bytes = image.to_png_bytes()?;

        // Explicit autoreleasepool prevents Obj-C objects from leaking on Tokio blocking threads.
        autoreleasepool(|_| unsafe {
            let ns_data = NSData::with_bytes(&png_bytes);
            let options = NSDictionary::new();
            let handler = VNImageRequestHandler::initWithData_options(
                VNImageRequestHandler::alloc(),
                &ns_data,
                &options,
            );

            let request = VNRecognizeTextRequest::new();
            request.setRecognitionLevel(VNRequestTextRecognitionLevel::Accurate);
            request.setUsesLanguageCorrection(true);

            if let Some(hint) = language_hint.map(str::trim).filter(|s| !s.is_empty()) {
                let lang = NSString::from_str(hint);
                let langs = NSArray::from_retained_slice(&[lang]);
                request.setRecognitionLanguages(&langs);
            }

            let req_ref: &VNRequest = &request;
            let requests = NSArray::from_slice(&[req_ref]);
            handler
                .performRequests_error(&requests)
                .map_err(|e| PlatformError::OcrFailed(format!("Vision OCR failed: {e}")))?;

            let mut lines = Vec::new();
            let mut blocks = Vec::new();

            if let Some(results) = request.results() {
                for obs in results.iter() {
                    let candidates = obs.topCandidates(1);
                    if let Some(best) = candidates.firstObject() {
                        let s = best.string().to_string();
                        lines.push(s.clone());
                        blocks.push(OcrBlock {
                            text: s,
                            bounds: None,
                        });
                    }
                }
            }

            Ok(OcrResult {
                text: lines.join("\n"),
                blocks,
                detected_language: language_hint.map(ToString::to_string),
                latency_ms: start.elapsed().as_millis() as u64,
            })
        })
    }
}
