use serde::{Deserialize, Serialize};

use crate::protocol::TriggerSource;
use crate::types::{Language, RequestId};

/// Status of an individual translation card in the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ProviderCardStatus {
    Pending,
    Streaming,
    Completed { latency_ms: u64 },
    Failed { error: String },
}

/// Pure data snapshot of one engine card, ready to be rendered by Phase-2 Rune UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCardSnapshot {
    pub provider_id: String,
    pub provider_name: String,
    pub supports_streaming: bool,
    pub text: String,
    pub status: ProviderCardStatus,
}

/// Complete, serializable UI state snapshot for static rendering & headless Rune tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub request_id: Option<RequestId>,
    pub raw_input: String,
    pub cleaned_input: String,
    pub source_lang: Language,
    pub target_lang: Language,
    pub trigger: TriggerSource,
    pub is_ocr_busy: bool,
    pub cards: Vec<ProviderCardSnapshot>,
}

/// Predefined deterministic mock scenarios for Rune headless screenshot / element-tree verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MockScenario {
    Idle,
    TranslatingStreaming,
    MultiEngineCompleted,
    PartialError,
    OcrCaptureResult,
    LongTextOverflow,
}

impl MockScenario {
    pub fn all() -> &'static [MockScenario] {
        &[
            Self::Idle,
            Self::TranslatingStreaming,
            Self::MultiEngineCompleted,
            Self::PartialError,
            Self::OcrCaptureResult,
            Self::LongTextOverflow,
        ]
    }

    pub fn snapshot(self) -> AppSnapshot {
        match self {
            Self::Idle => AppSnapshot {
                request_id: None,
                raw_input: String::new(),
                cleaned_input: String::new(),
                source_lang: Language::Auto,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::ManualInput,
                is_ocr_busy: false,
                cards: Vec::new(),
            },
            Self::TranslatingStreaming => AppSnapshot {
                request_id: Some(RequestId(42)),
                raw_input: "Zero-copy streaming keeps latency imperceptible.".into(),
                cleaned_input: "Zero-copy streaming keeps latency imperceptible.".into(),
                source_lang: Language::En,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::SelectionCapture,
                is_ocr_busy: false,
                cards: vec![
                    ProviderCardSnapshot {
                        provider_id: "openai".into(),
                        provider_name: "OpenAI (gpt-4o-mini)".into(),
                        supports_streaming: true,
                        text: "零拷贝流式传输让延迟几乎不可".into(),
                        status: ProviderCardStatus::Streaming,
                    },
                    ProviderCardSnapshot {
                        provider_id: "google".into(),
                        provider_name: "Google Translate".into(),
                        supports_streaming: false,
                        text: "零拷贝流式传输使延迟几乎难以察觉。".into(),
                        status: ProviderCardStatus::Completed { latency_ms: 148 },
                    },
                ],
            },
            Self::MultiEngineCompleted => AppSnapshot {
                request_id: Some(RequestId(43)),
                raw_input: "Lightweight desktop translator powered by Rune.".into(),
                cleaned_input: "Lightweight desktop translator powered by Rune.".into(),
                source_lang: Language::En,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::ManualInput,
                is_ocr_busy: false,
                cards: vec![
                    ProviderCardSnapshot {
                        provider_id: "google".into(),
                        provider_name: "Google Translate".into(),
                        supports_streaming: false,
                        text: "由 Rune 驱动的轻量级桌面翻译工具。".into(),
                        status: ProviderCardStatus::Completed { latency_ms: 132 },
                    },
                    ProviderCardSnapshot {
                        provider_id: "openai".into(),
                        provider_name: "OpenAI (gpt-4o-mini)".into(),
                        supports_streaming: true,
                        text: "基于 Rune 构建的轻量级桌面翻译工具。".into(),
                        status: ProviderCardStatus::Completed { latency_ms: 410 },
                    },
                    ProviderCardSnapshot {
                        provider_id: "deepl".into(),
                        provider_name: "DeepL".into(),
                        supports_streaming: false,
                        text: "由 Rune 强力驱动的轻量桌面翻译器。".into(),
                        status: ProviderCardStatus::Completed { latency_ms: 225 },
                    },
                ],
            },
            Self::PartialError => AppSnapshot {
                request_id: Some(RequestId(44)),
                raw_input: "Resilient multi-engine orchestration.".into(),
                cleaned_input: "Resilient multi-engine orchestration.".into(),
                source_lang: Language::En,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::ManualInput,
                is_ocr_busy: false,
                cards: vec![
                    ProviderCardSnapshot {
                        provider_id: "google".into(),
                        provider_name: "Google Translate".into(),
                        supports_streaming: false,
                        text: "具备弹性的多引擎编排。".into(),
                        status: ProviderCardStatus::Completed { latency_ms: 118 },
                    },
                    ProviderCardSnapshot {
                        provider_id: "openai".into(),
                        provider_name: "OpenAI (gpt-4o-mini)".into(),
                        supports_streaming: true,
                        text: String::new(),
                        status: ProviderCardStatus::Failed {
                            error: "http status 401: invalid api key".into(),
                        },
                    },
                ],
            },
            Self::OcrCaptureResult => AppSnapshot {
                request_id: Some(RequestId(45)),
                raw_input: "Native OS OCR avoids bundling\nlarge inference models.".into(),
                cleaned_input: "Native OS OCR avoids bundling large inference models.".into(),
                source_lang: Language::En,
                target_lang: Language::ZhCn,
                trigger: TriggerSource::OcrCapture,
                is_ocr_busy: false,
                cards: vec![ProviderCardSnapshot {
                    provider_id: "google".into(),
                    provider_name: "Google Translate".into(),
                    supports_streaming: false,
                    text: "系统原生 OCR 避免了打包庞大的推理模型。".into(),
                    status: ProviderCardStatus::Completed { latency_ms: 165 },
                }],
            },
            Self::LongTextOverflow => {
                let repeated = "This is a long paragraph designed to test scrolling, wrapping, and layout stability in the Rune floating window. ".repeat(8);
                AppSnapshot {
                    request_id: Some(RequestId(46)),
                    raw_input: repeated.clone(),
                    cleaned_input: repeated.trim().to_string(),
                    source_lang: Language::En,
                    target_lang: Language::ZhCn,
                    trigger: TriggerSource::SelectionCapture,
                    is_ocr_busy: false,
                    cards: vec![ProviderCardSnapshot {
                        provider_id: "openai".into(),
                        provider_name: "OpenAI (gpt-4o-mini)".into(),
                        supports_streaming: true,
                        text: "这是一段用于测试 Rune 悬浮窗滚动、换行和布局稳定性的长文本段落。"
                            .repeat(8),
                        status: ProviderCardStatus::Completed { latency_ms: 680 },
                    }],
                }
            }
        }
    }
}
