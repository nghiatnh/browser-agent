//! The stdout/exit-code contract, checked on the real binary.
//!
//! These need no browser and no network: they fail before any LLM call. The
//! daemon-backed tests live in `tests/e2e.rs`.

use std::process::Command;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_browser-agent"))
}

#[test]
fn a_missing_browser_binary_exits_2_with_an_empty_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let out = bin()
        .args(["--prompt", "x"])
        .current_dir(dir.path())
        .env("PATH", "/nonexistent")
        .env("BG_BINARY", "/nonexistent/agent-browser")
        .env("HOME", dir.path())
        .env("DEEPSEEK_API_KEY", "sk-test")
        .env("AGENT_BROWSER_SOCKET_DIR", dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stdout.is_empty(), "stdout must stay empty on failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("agent-browser"), "the message must name the binary: {stderr}");
    assert!(stderr.contains("install.sh"), "the message must say how to fix it: {stderr}");
}

#[test]
fn a_missing_api_key_exits_2_with_an_empty_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let out = bin()
        .args(["--prompt", "x"])
        .current_dir(dir.path())
        .env("PATH", "/nonexistent")
        .env("HOME", dir.path())
        .env_remove("DEEPSEEK_API_KEY")
        .env("AGENT_BROWSER_SOCKET_DIR", dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("DEEPSEEK_API_KEY"), "{stderr}");
}

#[test]
fn a_missing_prompt_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let out = bin()
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("DEEPSEEK_API_KEY", "sk-test")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("prompt"));
}

#[test]
fn help_documents_the_flags_without_touching_stdout_contract() {
    let out = bin().arg("--help").output().unwrap();
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    for flag in ["--prompt", "--max-steps", "--timeout-secs", "--headed", "--look", "--log-file"] {
        assert!(help.contains(flag), "`{flag}` missing from --help: {help}");
    }
}
