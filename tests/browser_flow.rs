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

/// Polls the screencast buffer: frames are pushed asynchronously.
async fn wait_for_frame(session: &BrowserSession) -> bool {
    for _ in 0..50 {
        if session.has_screencast_frame() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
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

/// Multi-tab: a `window.open` popup is adopted, becomes active (so the OAuth
/// flow can continue there), can be switched away from, and cannot be closed
/// down to zero tabs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn popup_becomes_active_and_tabs_switch_and_close() {
    if !enabled() {
        eprintln!("skipping fixture test (set BROWSER_AGENT_E2E=1)");
        return;
    }

    let mut session = BrowserSession::start(&test_config("tabs"), None)
        .await
        .unwrap();
    session
        .execute(&BrowserAction::Navigate {
            url: fixture("tabs.html"),
        })
        .await
        .unwrap();
    session.observe().await.unwrap();
    assert_eq!(session.tab_ids().len(), 1, "fixture starts with one tab");

    let open = session
        .snapshot()
        .elements
        .iter()
        .find(|e| e.text.eq_ignore_ascii_case("Open popup"))
        .map(|e| e.id)
        .unwrap_or_else(|| panic!("Open popup button missing: {:#?}", session.snapshot().elements));

    let outcome = session
        .execute(&BrowserAction::Click { element_id: open })
        .await
        .unwrap();
    assert!(
        outcome.tab_changed,
        "the popup must switch the active tab: {}",
        outcome.detail
    );
    assert!(
        outcome.detail.contains("popup opened tab [2]"),
        "unexpected detail: {}",
        outcome.detail
    );
    assert_eq!(session.tab_ids(), [1u32, 2u32].into_iter().collect());

    let tabs = session.tabs_info().await;
    let active = tabs.iter().find(|t| t.active).expect("no active tab");
    assert_eq!(active.id, 2);
    assert_eq!(active.url.trim_start_matches("file://"), fixture("popup.html").trim_start_matches("file://"));

    // The popup's DOM is what the agent now acts on.
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.observe().await.unwrap();
    let popup_text = session
        .execute(&BrowserAction::ReadText {
            scope: ReadScope::Page,
            element_id: None,
            max_chars: Some(2000),
        })
        .await
        .unwrap();
    assert!(
        popup_text.detail.contains("popup-marker"),
        "active tab text is not the popup: {}",
        popup_text.detail
    );

    // Back to the first tab.
    let outcome = session
        .execute(&BrowserAction::SwitchTab { tab_id: 1 })
        .await
        .unwrap();
    assert!(outcome.tab_changed);
    session.observe().await.unwrap();
    let main_text = session
        .execute(&BrowserAction::ReadText {
            scope: ReadScope::Page,
            element_id: None,
            max_chars: Some(2000),
        })
        .await
        .unwrap();
    assert!(
        main_text.detail.contains("main-page"),
        "switch_tab did not move to the first tab: {}",
        main_text.detail
    );

    // Closing an inactive tab does not disturb the active one.
    let outcome = session
        .execute(&BrowserAction::CloseTab { tab_id: Some(2) })
        .await
        .unwrap();
    assert!(!outcome.tab_changed, "closing an inactive tab must not switch");
    assert_eq!(session.tab_ids(), [1u32].into_iter().collect());

    // The last tab is protected.
    assert!(
        session
            .execute(&BrowserAction::CloseTab { tab_id: None })
            .await
            .is_err(),
        "closing the last tab must fail"
    );

    // new_tab brings its own tab and activates it.
    let outcome = session
        .execute(&BrowserAction::NewTab {
            url: Some(fixture("popup.html")),
        })
        .await
        .unwrap();
    assert!(outcome.tab_changed);
    // Tab ids are never reused: the closed [2] is gone, the new tab gets [3].
    assert_eq!(session.tab_ids(), [1u32, 3u32].into_iter().collect());
    session.observe().await.unwrap();
    assert!(session.snapshot().url.ends_with("popup.html"));

    session.shutdown().await;
}

/// The screencast (and therefore the vision timeline and the error-shot
/// buffer) must follow the active tab: it is stopped on the old page and
/// restarted on the new one, and a stale frame must not leak across tabs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screencast_follows_the_active_tab() {
    if !enabled() {
        eprintln!("skipping fixture test (set BROWSER_AGENT_E2E=1)");
        return;
    }

    let mut cfg = test_config("tabs_shot");
    cfg.enable_vision = true;
    let client = LlmClient::new(cfg.eyes.clone()).unwrap();
    let pipeline = Arc::new(VisionPipeline::new(client, true));
    let mut session = BrowserSession::start(&cfg, Some(pipeline)).await.unwrap();

    session
        .execute(&BrowserAction::Navigate {
            url: fixture("tabs.html"),
        })
        .await
        .unwrap();
    assert!(
        wait_for_frame(&session).await,
        "no frame on the first tab"
    );

    session.observe().await.unwrap();
    let open = session
        .snapshot()
        .elements
        .iter()
        .find(|e| e.text.eq_ignore_ascii_case("Open popup"))
        .map(|e| e.id)
        .expect("Open popup button");
    session
        .execute(&BrowserAction::Click { element_id: open })
        .await
        .unwrap();

    assert!(
        wait_for_frame(&session).await,
        "screencast did not restart on the popup tab"
    );
    let path = session.save_error_screenshot("tab switch").await.unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(&bytes[..2], &[0xFF, 0xD8], "not a JPEG frame");

    session
        .execute(&BrowserAction::SwitchTab { tab_id: 1 })
        .await
        .unwrap();
    assert!(
        wait_for_frame(&session).await,
        "screencast did not restart when switching back"
    );

    session.shutdown().await;
}
