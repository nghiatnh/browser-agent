//! Manual smoke check of the CDP layer, no LLM involved.
//!
//! ```bash
//! RUST_LOG=browser_agent=debug,chromiumoxide=info cargo run --example smoke -- tests/fixtures/form.html
//! ```

use browser_agent::browser::BrowserSession;
use browser_agent::config::{Config, LlmEndpoint};
use browser_agent::llm::{BrowserAction, ReadScope};
use std::path::PathBuf;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("browser_agent=debug,chromiumoxide=info")),
        )
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .try_init();

    let target = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "tests/fixtures/form.html".to_string());
    let url = if target.starts_with("http") {
        target
    } else {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(&target);
        format!("file://{}", path.display())
    };

    let endpoint = LlmEndpoint {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "unused".into(),
        model: "unused".into(),
    };
    let cfg = Config {
        prompt: "smoke".into(),
        headless: true,
        max_steps: 1,
        screenshot_dir: PathBuf::from("target/smoke_shots"),
        log_file: None,
        enable_vision: false,
        timeout: Duration::from_secs(120),
        brain: endpoint.clone(),
        eyes: endpoint,
        cdp_url: std::env::var("CDP_URL").ok().filter(|v| !v.is_empty()),
        chrome_path: None,
        profile_dir: PathBuf::from("target/smoke_profile"),
        viewport: (1280, 800),
    };

    eprintln!("[smoke] starting browser");
    let mut session = BrowserSession::start(&cfg, None).await?;
    eprintln!("[smoke] browser started");

    session
        .execute(&BrowserAction::Navigate { url: url.clone() })
        .await?;
    eprintln!("[smoke] navigated to {url}");

    session.observe().await?;
    eprintln!("[smoke] observed:\n{}", session.snapshot().render());

    if std::env::var("SMOKE_CLICK_FIRST").as_deref() == Ok("1") {
        let id = session
            .snapshot()
            .elements
            .first()
            .map(|e| e.id)
            .ok_or_else(|| anyhow::anyhow!("no elements to click"))?;
        eprintln!("[smoke] clicking [{id}]");
        let outcome = session.execute(&BrowserAction::Click { element_id: id }).await?;
        eprintln!("[smoke] click outcome: {:?}", outcome);
        session.observe().await?;
        eprintln!("[smoke] re-observed:\n{}", session.snapshot().render());
    }

    let text = session
        .execute(&BrowserAction::ReadText {
            scope: ReadScope::Page,
            element_id: None,
            max_chars: Some(2000),
        })
        .await?;
    eprintln!("[smoke] page text: {}", text.detail);

    session.shutdown().await;
    eprintln!("[smoke] done");
    Ok(())
}
