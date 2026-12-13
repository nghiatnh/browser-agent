//! Probe: does `Page.startScreencast` actually deliver frames through
//! chromiumoxide's typed event handler on this Chrome build?
//!
//! ```bash
//! RUST_LOG=browser_agent=debug,chromiumoxide=debug cargo run --example vision_probe
//! ```

use browser_agent::browser::BrowserSession;
use browser_agent::config::{Config, LlmEndpoint};
use browser_agent::llm::{BrowserAction, LlmClient};
use browser_agent::vision::VisionPipeline;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("browser_agent=debug,chromiumoxide=debug")),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();

    let endpoint = LlmEndpoint {
        base_url: std::env::var("VISION_BASE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:1/v1".into()),
        api_key: std::env::var("VISION_API_KEY").unwrap_or_else(|_| "unused".into()),
        model: std::env::var("VISION_MODEL").unwrap_or_else(|_| "unused".into()),
    };
    let cfg = Config {
        prompt: "probe".into(),
        headless: true,
        max_steps: 1,
        screenshot_dir: PathBuf::from("target/probe_shots"),
        log_file: None,
        enable_vision: true,
        timeout: Duration::from_secs(120),
        brain: endpoint.clone(),
        eyes: endpoint.clone(),
        cdp_url: None,
        chrome_path: None,
        profile_dir: PathBuf::from("target/probe_profile"),
        viewport: (1280, 800),
    };

    let pipeline = Arc::new(VisionPipeline::new(LlmClient::new(endpoint)?, true));
    let mut session = BrowserSession::start(&cfg, Some(pipeline.clone())).await?;

    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://example.com".into());
    let url = if url.starts_with("http") || url.starts_with("file:") {
        url
    } else {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(&url);
        format!("file://{}", path.display())
    };
    session
        .execute(&BrowserAction::Navigate { url })
        .await?;

    let started = Instant::now();
    let mut saw_frame = false;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if session.has_screencast_frame() {
            saw_frame = true;
            break;
        }
        // scroll a bit to force new frames
        let _ = session
            .execute(&BrowserAction::Scroll { delta_y: 120.0 })
            .await;
    }
    eprintln!(
        "[probe] saw screencast frame: {saw_frame} after {:?}, vision inflight: {}",
        started.elapsed(),
        pipeline.inflight()
    );

    let timeline = pipeline.timeline(3000).await;
    eprintln!("[probe] timeline entries: {}", timeline.len());
    for (i, t) in timeline.iter().enumerate() {
        eprintln!("[probe]  {i}: {t}");
    }

    session.shutdown().await;
    Ok(())
}
