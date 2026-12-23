use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use slex_core::config::{OcrBackendConfig, OcrEngineConfig, TranslatorConfig, TranslatorKind};
use slex_core::{
    AppConfig, BackendCommand, BackendEvent, BackendHandle, MockScenario, OcrMode, Rect,
};
use slex_platform::MockPlatform;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "slex=info".into()),
        )
        .init();

    let mode = std::env::args().nth(1).unwrap_or_else(|| "demo".into());

    match mode.as_str() {
        "mock-scenarios" => {
            for scenario in MockScenario::all() {
                let snap = scenario.snapshot();
                println!("=== {scenario:?} ===");
                println!("{}", serde_json::to_string_pretty(&snap)?);
            }
        }
        "demo" => {
            run_demo_pipeline().await?;
        }
        other => {
            eprintln!("Unknown subcommand '{other}'. Use 'demo' or 'mock-scenarios'.");
            std::process::exit(2);
        }
    }

    Ok(())
}

async fn run_demo_pipeline() -> Result<(), Box<dyn std::error::Error>> {
    let platform = MockPlatform::new();
    platform.set_ocr_text("Slex is a light-\nweight translator\nbuilt in Rust.");
    let services = platform.into_services();

    let mut cfg = AppConfig::default();
    cfg.ocr.engines = vec![OcrEngineConfig {
        id: "system_native".into(),
        name: "System OCR".into(),
        enabled: true,
        kind: OcrBackendConfig::SystemNative {
            language_hint: Some("en".into()),
        },
    }];
    cfg.translators = vec![
        TranslatorConfig {
            id: "mock_llm".into(),
            name: "Mock Streaming LLM".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 15,
                chunk_delay_ms: 2,
                simulate_error: None,
            },
        },
        TranslatorConfig {
            id: "mock_fast".into(),
            name: "Mock Fast Engine".into(),
            enabled: true,
            kind: TranslatorKind::Mock {
                latency_ms: 5,
                chunk_delay_ms: 0,
                simulate_error: None,
            },
        },
    ];

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_cb = {
        let wake_count = Arc::clone(&wake_count);
        Arc::new(move || {
            wake_count.fetch_add(1, Ordering::Relaxed);
        })
    };

    let mut backend =
        BackendHandle::spawn(cfg, Some(services.core_ocr_engine(None)), Some(wake_cb))?;

    // Simulate: Screen capture -> Crop -> Native OCR -> Same-Operation Translation
    let frame = services.capture.capture_primary_screen()?;
    backend.send(BackendCommand::RunOcr {
        image: frame.image,
        crop: Some(Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        }),
        mode: OcrMode::TranslateAndShow,
        language_hint: None,
        engine_id: None,
        client_seq: 1,
        bypass_cache: false,
    })?;

    while let Some(ev) = backend.recv_event().await {
        match &ev {
            BackendEvent::ProviderDelta { .. } => {}
            _ => println!("[event] {ev:?}"),
        }
        match ev {
            BackendEvent::TranslationFinished { .. } | BackendEvent::OcrFailed { .. } => break,
            BackendEvent::OcrCompleted {
                text, mode, codes, ..
            } => {
                for (idx, code) in codes.iter().enumerate() {
                    println!(
                        "[code #{}] [{}] {}",
                        idx + 1,
                        code.format.label(),
                        code.content
                    );
                }
                if mode == OcrMode::SilentCopyToClipboard || text.trim().is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }

    println!(
        "Pipeline completed cleanly! UI wakeups triggered: {}",
        wake_count.load(Ordering::Relaxed)
    );
    let exited = backend.shutdown_and_wait(Duration::from_secs(2));
    assert!(exited, "backend worker exited within timeout");
    Ok(())
}
