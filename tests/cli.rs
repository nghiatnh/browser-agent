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
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "stdout must stay empty on failure");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("agent-browser"),
        "the message must name the binary: {stderr}"
    );
    assert!(
        stderr.contains("install.sh"),
        "the message must say how to fix it: {stderr}"
    );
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
    for flag in [
        "--prompt",
        "--max-steps",
        "--timeout-secs",
        "--headed",
        "--look",
        "--log-file",
    ] {
        assert!(help.contains(flag), "`{flag}` missing from --help: {help}");
    }
}

#[test]
fn mcp_handshake_and_tools_list_need_no_api_key_or_daemon() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tempfile::tempdir().unwrap();
    let browser_bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("bin/agent-browser");
    let mut child = bin()
        .arg("mcp")
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("BG_BINARY", &browser_bin)
        .env("AGENT_BROWSER_SOCKET_DIR", dir.path())
        .env_remove("DEEPSEEK_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
        )
        .unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<serde_json::Value> = stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|err| panic!("bad line `{line}`: {err}"))
        })
        .collect();
    assert_eq!(lines.len(), 2, "stdout: {stdout}");
    assert_eq!(lines[0]["id"], 1);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "browser-agent");
    assert_eq!(lines[1]["id"], 2);
    assert_eq!(lines[1]["result"]["tools"].as_array().unwrap().len(), 18);
}
