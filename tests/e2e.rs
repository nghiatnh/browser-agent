//! End-to-end against the real `agent-browser` daemon and a real Chrome.
//!
//! Gated: run with `BROWSER_AGENT_E2E=1 cargo test --test e2e -- --ignored --test-threads=1`.
//! Each test gets its own socket directory, and the session is reset to one
//! blank tab before use, so tests never touch a real user session.

use browser_agent::agent::Driver;
use browser_agent::browser::BrowserDriver;
use browser_agent::config::{effective_env, Config, EnvMap, LlmEndpoint};
use browser_agent::llm::Action;
use browser_agent::observation::{Observation, TreeDelta};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn enabled() -> bool {
    std::env::var("BROWSER_AGENT_E2E").as_deref() == Ok("1")
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixture(name: &str) -> String {
    format!("file://{}/tests/fixtures/{name}", manifest_dir().display())
}

fn env_or(env: &EnvMap, key: &str, default: &str) -> String {
    env.get(key)
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

fn endpoint(env: &EnvMap, prefix: &str) -> LlmEndpoint {
    LlmEndpoint {
        base_url: env_or(
            env,
            &format!("{prefix}_BASE_URL"),
            &env_or(env, "DEEPSEEK_BASE_URL", "https://api.deepseek.com/v1"),
        ),
        api_key: env_or(
            env,
            &format!("{prefix}_API_KEY"),
            &env_or(env, "DEEPSEEK_API_KEY", ""),
        ),
        model: env_or(
            env,
            &format!("{prefix}_MODEL"),
            &env_or(env, "DEEPSEEK_MODEL", "deepseek-chat"),
        ),
    }
}

fn config(work: &Path, env: &EnvMap) -> Config {
    Config {
        prompt: "e2e".to_string(),
        max_steps: 5,
        timeout: Duration::from_secs(120),
        headed: false,
        look_enabled: true,
        log_file: None,
        session: "browser-agent-e2e".to_string(),
        browser_bin: manifest_dir().join("bin/agent-browser"),
        chrome: PathBuf::from(env_or(env, "BG_CHROME", "/usr/bin/google-chrome")),
        brain: endpoint(env, "DEEPSEEK"),
        eyes: endpoint(env, "VISION"),
        screenshot_dir: work.join("shots"),
    }
}

/// Refuses to skip silently: `--ignored` without the flag would otherwise look
/// like a green run while testing nothing.
async fn driver() -> Option<(tempfile::TempDir, BrowserDriver)> {
    if !enabled() {
        panic!("BROWSER_AGENT_E2E=1 is required: e2e tests must not pass without running");
    }
    let work = tempfile::tempdir().unwrap();
    let cfg = config(work.path(), &effective_env());
    if !cfg.browser_bin.is_file() {
        panic!(
            "{} is missing; run ./install.sh first",
            cfg.browser_bin.display()
        );
    }
    let driver = BrowserDriver::connect_in(work.path(), &cfg)
        .await
        .unwrap_or_else(|err| panic!("could not start the daemon: {err:#}"));
    Some((work, driver))
}

/// Ref of the first tree line whose text contains `needle`.
fn find_ref(observation: &Observation, needle: &str) -> String {
    let needle = needle.to_lowercase();
    let line = observation
        .tree
        .iter()
        .find(|line| line.to_lowercase().contains(&needle))
        .unwrap_or_else(|| {
            panic!(
                "no element matching `{needle}` in:\n{}",
                observation.tree.join("\n")
            )
        });
    browser_agent::observation::first_ref(line)
        .unwrap_or_else(|| panic!("`{needle}` has no ref: {line}"))
}

#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn fills_the_form_fixture_and_reads_the_result() {
    let Some((_work, mut driver)) = driver().await else {
        return;
    };
    let navigate = driver
        .act(&Action::Navigate {
            url: fixture("form.html"),
        })
        .await
        .unwrap();
    assert!(!navigate.failed, "{}", navigate.detail);
    assert!(navigate.url_changed);

    let observation = driver.observe(true).await.unwrap();
    assert!(
        observation.url.starts_with("file://"),
        "{}",
        observation.url
    );
    assert!(
        !observation.tabs.is_empty(),
        "an observation must carry the tab list in the same round trip"
    );
    let first = find_ref(&observation, "first name");
    let last = find_ref(&observation, "last name");
    let country = find_ref(&observation, "country");
    let submit = find_ref(&observation, "submit");

    for (element, text) in [(&first, "Ada"), (&last, "Lovelace")] {
        let outcome = driver
            .act(&Action::Fill {
                element: format!("@{element}"),
                text: text.to_string(),
            })
            .await
            .unwrap();
        assert!(!outcome.failed, "{}", outcome.detail);
    }
    let outcome = driver
        .act(&Action::Select {
            element: format!("@{country}"),
            value: "Japan".to_string(),
        })
        .await
        .unwrap();
    assert!(!outcome.failed, "{}", outcome.detail);

    let outcome = driver
        .act(&Action::Click {
            element: format!("@{submit}"),
        })
        .await
        .unwrap();
    assert!(!outcome.failed, "{}", outcome.detail);

    let outcome = driver.act(&Action::Read { selector: None }).await.unwrap();
    assert!(!outcome.failed, "{}", outcome.detail);
    assert!(
        outcome.detail.contains("Hello Ada Lovelace from Japan"),
        "the submitted form must echo the values: {}",
        outcome.detail
    );
}

#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn delta_snapshots_stay_consistent_and_full_is_always_available() {
    let Some((_work, mut driver)) = driver().await else {
        return;
    };
    driver
        .act(&Action::Navigate {
            url: fixture("form.html"),
        })
        .await
        .unwrap();

    let baseline = driver.observe(false).await.unwrap();
    assert!(!baseline.tree.is_empty(), "no tree for a page with a form");
    let delta = driver.observe(false).await.unwrap();
    assert_eq!(
        delta.tree, baseline.tree,
        "the page did not change, so the reconstructed tree must match"
    );
    assert!(
        matches!(
            delta.delta,
            TreeDelta::Unchanged | TreeDelta::Hunk { .. } | TreeDelta::Full(_)
        ),
        "delta kinds are the three documented ones"
    );

    let full = driver.observe(true).await.unwrap();
    assert!(
        matches!(full.delta, TreeDelta::Full(_)),
        "force_full must produce a whole tree, got {:?}",
        full.delta
    );
    assert_eq!(full.tree, baseline.tree);
    assert!(full.tree.len() >= baseline.tree.len());
}

#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn a_popup_click_shows_up_as_a_second_tab() {
    let Some((_work, mut driver)) = driver().await else {
        return;
    };
    driver
        .act(&Action::Navigate {
            url: fixture("tabs.html"),
        })
        .await
        .unwrap();
    let observation = driver.observe(true).await.unwrap();
    let open = find_ref(&observation, "open popup");
    let outcome = driver
        .act(&Action::Click {
            element: format!("@{open}"),
        })
        .await
        .unwrap();
    assert!(!outcome.failed, "{}", outcome.detail);

    // The popup is a new target: either the click reports the tab change or the
    // next observation has more than one tab.
    let observation = driver.observe(true).await.unwrap();
    assert!(
        observation.tabs.len() >= 2,
        "expected the popup to be tracked as a tab, got {:?}",
        observation.tabs
    );
    assert!(outcome.tab_changed || observation.tabs.len() >= 2);
}

#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn a_click_that_navigates_reports_the_url_change() {
    let Some((_work, mut driver)) = driver().await else {
        return;
    };
    driver
        .act(&Action::Navigate {
            url: fixture("link.html"),
        })
        .await
        .unwrap();
    let observation = driver.observe(true).await.unwrap();
    let go = find_ref(&observation, "go to the popup page");
    let outcome = driver
        .act(&Action::Click {
            element: format!("@{go}"),
        })
        .await
        .unwrap();
    assert!(!outcome.failed, "{}", outcome.detail);
    assert!(
        outcome.url_changed,
        "a plain link click navigates: the batch must stop and refetch: {}",
        outcome.detail
    );
    let observation = driver.observe(true).await.unwrap();
    assert!(
        observation.url.ends_with("popup.html"),
        "expected the popup page, got {}",
        observation.url
    );
}

#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn look_answers_from_a_screenshot_and_keeps_no_image() {
    let Some((work, mut driver)) = driver().await else {
        return;
    };
    driver
        .act(&Action::Navigate {
            url: fixture("form.html"),
        })
        .await
        .unwrap();
    let observation = driver.observe(true).await.unwrap();
    let accept = find_ref(&observation, "accept");
    driver
        .act(&Action::Click {
            element: format!("@{accept}"),
        })
        .await
        .unwrap();

    let eyes_dir = driver
        .eyes()
        .map(|eyes| eyes.dir().to_path_buf())
        .expect("look must be enabled for this test");
    let leftover_shots = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .map(|name| name.to_string_lossy().starts_with("look-"))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    let answer = driver
        .look("what is the heading on this page?")
        .await
        .unwrap_or_else(|err| panic!("look failed with the configured eyes model: {err:#}"));
    assert!(!answer.trim().is_empty(), "look must return text");
    assert!(
        leftover_shots(&eyes_dir).is_empty(),
        "the screenshot must not survive the look: {:?}",
        leftover_shots(&eyes_dir)
    );
    // A second look in the same step is refused, so one step cannot burn the
    // whole budget on one page.
    assert!(
        driver.look("again?").await.is_err(),
        "look must be limited to one per step"
    );
    let _ = work;
}
