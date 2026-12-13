//! End-to-end tests of the CDP action layer against local fixture pages.
//!
//! No LLM and no network: this exercises `som.js`, mouse/keyboard dispatch,
//! `select`, auto-scroll into view and `read_text` on a real headless Chrome.
//!
//! Gated by `BROWSER_AGENT_E2E=1` so a plain `cargo test` stays fast and does
//! not need a browser.

use browser_agent::browser::BrowserSession;
use browser_agent::config::{Config, LlmEndpoint};
use browser_agent::llm::{BrowserAction, LlmClient, ReadScope};
use browser_agent::vision::VisionPipeline;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    format!("file://{}", path.display())
}

fn test_config(profile: &str) -> Config {
    let endpoint = LlmEndpoint {
        base_url: "http://127.0.0.1:1/v1".to_string(),
        api_key: "unused".to_string(),
        model: "unused".to_string(),
    };
    Config {
        prompt: "fixture test".to_string(),
        headless: true,
        max_steps: 1,
        screenshot_dir: PathBuf::from("target/test_shots"),
        log_file: None,
        enable_vision: false,
        timeout: Duration::from_secs(120),
        brain: endpoint.clone(),
        eyes: endpoint,
        cdp_url: None,
        chrome_path: None,
        profile_dir: PathBuf::from(format!("target/test_profile_{profile}_{}", std::process::id())),
        viewport: (1280, 800),
    }
}

fn enabled() -> bool {
    std::env::var("BROWSER_AGENT_E2E").map(|v| v == "1").unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fills_form_and_reads_result() {
    if !enabled() {
        eprintln!("skipping fixture test (set BROWSER_AGENT_E2E=1)");
        return;
    }

    let mut session = BrowserSession::start(&test_config("form"), None).await.unwrap();
    session
        .execute(&BrowserAction::Navigate {
            url: fixture("form.html"),
        })
        .await
        .unwrap();
    session.observe().await.unwrap();

    let snapshot = session.snapshot().clone();
    let find = |needle: &str| {
        snapshot
            .elements
            .iter()
            .find(|e| e.placeholder == needle)
            .map(|e| e.id)
            .unwrap_or_else(|| panic!("element {needle:?} not in DOM: {:#?}", snapshot.elements))
    };
    let find_text = |needle: &str| {
        snapshot
            .elements
            .iter()
            .find(|e| e.text == needle)
            .map(|e| e.id)
            .unwrap_or_else(|| panic!("element {needle:?} not in DOM: {:#?}", snapshot.elements))
    };

    let accept = find_text("Accept");
    let first = find("First name");
    let last = find("Last name");
    let country = snapshot
        .elements
        .iter()
        .find(|e| e.tag == "select")
        .map(|e| e.id)
        .unwrap();
    let submit = find_text("Submit");

    session
        .execute(&BrowserAction::Click { element_id: accept })
        .await
        .unwrap();
    session
        .execute(&BrowserAction::Type {
            element_id: first,
            text: "Ada".into(),
            press_enter: false,
        })
        .await
        .unwrap();
    session
        .execute(&BrowserAction::Type {
            element_id: last,
            text: "Lovelace".into(),
            press_enter: false,
        })
        .await
        .unwrap();
    session
        .execute(&BrowserAction::SelectOption {
            element_id: country,
            value: "Japan".into(),
        })
        .await
        .unwrap();
    session
        .execute(&BrowserAction::Click { element_id: submit })
        .await
        .unwrap();

    let out = session
        .execute(&BrowserAction::ReadText {
            scope: ReadScope::Page,
            element_id: None,
            max_chars: Some(4000),
        })
        .await
        .unwrap();

    assert!(
        out.detail.contains("Hello Ada Lovelace from Japan"),
        "unexpected page text: {}",
        out.detail
    );

    session.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clicks_element_far_below_the_fold() {
    if !enabled() {
        eprintln!("skipping fixture test (set BROWSER_AGENT_E2E=1)");
        return;
    }

    let mut session = BrowserSession::start(&test_config("long"), None).await.unwrap();
    session
        .execute(&BrowserAction::Navigate {
            url: fixture("long.html"),
        })
        .await
        .unwrap();
    session.observe().await.unwrap();

    let snapshot = session.snapshot().clone();
    let deep = snapshot
        .elements
        .iter()
        .find(|e| e.text == "Deep button")
        .map(|e| e.id)
        .unwrap_or_else(|| panic!("deep button missing: {:#?}", snapshot.elements));
    let offscreen = snapshot
        .elements
        .iter()
        .find(|e| e.id == deep)
        .map(|e| e.onscreen)
        .unwrap();
    assert!(!offscreen, "deep button should start below the fold");

    session
        .execute(&BrowserAction::Click { element_id: deep })
        .await
        .unwrap();

    let out = session
        .execute(&BrowserAction::ReadText {
            scope: ReadScope::Page,
            element_id: None,
            max_chars: Some(4000),
        })
        .await
        .unwrap();
    assert!(
        out.detail.contains("deep-clicked"),
        "click did not reach the offscreen button: {}",
        out.detail
    );

    session.shutdown().await;
}

/// Acceptance criterion 3: the error screenshot must come from the screencast
/// `watch` buffer, with no extra `captureScreenshot` roundtrip. The vision API
/// here points at a dead port on purpose: frames must still flow to the buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn error_shot_is_taken_from_screencast_buffer() {
    if !enabled() {
        eprintln!("skipping fixture test (set BROWSER_AGENT_E2E=1)");
        return;
    }

    let mut cfg = test_config("shot");
    cfg.enable_vision = true;
    let client = LlmClient::new(cfg.eyes.clone()).unwrap();
    let pipeline = Arc::new(VisionPipeline::new(client, true));

    let mut session = BrowserSession::start(&cfg, Some(pipeline)).await.unwrap();
    session
        .execute(&BrowserAction::Navigate {
            url: fixture("form.html"),
        })
        .await
        .unwrap();

    // give the screencast a moment to push at least one frame
    for _ in 0..20 {
        if session.has_screencast_frame() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        session.has_screencast_frame(),
        "no screencast frame reached the watch channel"
    );

    let path = session
        .save_error_screenshot("fixture failure")
        .await
        .unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(
        bytes.len() > 1_000,
        "error shot looks empty: {} bytes",
        bytes.len()
    );
    assert_eq!(&bytes[..2], &[0xFF, 0xD8], "error shot is not a JPEG");

    session.shutdown().await;
}
