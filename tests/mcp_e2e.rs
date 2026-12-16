//! End-to-end for the `browser-agent mcp` stdio server against the real
//! `agent-browser` daemon and Chrome.
//!
//! Gated: run with
//! `BROWSER_AGENT_E2E=1 cargo test --test mcp_e2e -- --ignored --test-threads=1`.
//! Every test gets its own temp socket dir, HOME and local HTTP fixture server.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::Duration;

const SESSION: &str = "mcp-e2e";

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

struct FixtureServer {
    addr: String,
}

impl FixtureServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let root = manifest_dir().join("tests/fixtures");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let root = root.clone();
                std::thread::spawn(move || serve_http(&mut stream, &root));
            }
        });
        Self {
            addr: format!("http://{addr}"),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.addr, path)
    }

    fn origin(&self) -> &str {
        &self.addr
    }
}

fn serve_http(stream: &mut TcpStream, root: &Path) {
    let Ok(clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" || header == "\n" {
            break;
        }
    }
    let raw_path = request_line.split_whitespace().nth(1).unwrap_or("/");
    let path = raw_path.split('?').next().unwrap_or("/");
    let rel = path.trim_start_matches('/');
    let safe = !rel.contains("..")
        && rel
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    let file = root.join(if rel.is_empty() { "form.html" } else { rel });
    let body = if safe {
        std::fs::read(&file).ok()
    } else {
        None
    };
    let (status, content_type, body) = match body {
        Some(body) => ("200 OK", "text/html; charset=utf-8", body),
        None => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found".to_vec(),
        ),
    };
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&body);
    let _ = stream.flush();
}

struct TestEnv {
    work: tempfile::TempDir,
    sock: PathBuf,
    home: PathBuf,
    server: FixtureServer,
}

impl TestEnv {
    fn new() -> Self {
        let work = tempfile::tempdir().unwrap();
        let sock = work.path().join("sock");
        let home = work.path().join("home");
        std::fs::create_dir_all(&sock).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        Self {
            work,
            sock,
            home,
            server: FixtureServer::start(),
        }
    }

    fn spawn_mcp(&self, extra: &[String]) -> McpChild {
        McpChild::spawn(self.work.path(), &self.sock, &self.home, SESSION, extra)
    }

    fn browser_bin(&self) -> PathBuf {
        manifest_dir().join("bin/agent-browser")
    }

    fn daemon_command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.browser_bin());
        command
            .current_dir(self.work.path())
            .env("AGENT_BROWSER_SOCKET_DIR", &self.sock)
            .env("HOME", &self.home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.args(args);
        command
    }

    fn close_daemon_now(&self) {
        let mut command = self.daemon_command(&["--session", SESSION, "close"]);
        let _ = command.stdout(Stdio::null()).stderr(Stdio::null()).status();
        for _ in 0..40 {
            let socket = self.sock.join(format!("{SESSION}.sock"));
            if std::os::unix::net::UnixStream::connect(&socket).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.close_daemon_now();
    }
}

struct McpChild {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    log_file: PathBuf,
}

impl McpChild {
    fn spawn(work: &Path, sock: &Path, home: &Path, session: &str, extra: &[String]) -> Self {
        let log_file = work.join(format!("mcp-{session}.log"));
        let browser_bin = manifest_dir().join("bin/agent-browser");
        let chrome = match std::env::var("BG_CHROME") {
            Ok(value) if !value.trim().is_empty() => value,
            _ => "/usr/bin/google-chrome".to_string(),
        };
        let mut command = Command::new(env!("CARGO_BIN_EXE_browser-agent"));
        command
            .arg("mcp")
            .arg("--session")
            .arg(session)
            .arg("--agent-browser")
            .arg(&browser_bin)
            .arg("--chrome")
            .arg(&chrome)
            .arg("--log-file")
            .arg(&log_file);
        for arg in extra {
            command.arg(arg);
        }
        command
            .current_dir(work)
            .env("AGENT_BROWSER_SOCKET_DIR", sock)
            .env("HOME", home)
            .env("BG_BINARY", &browser_bin)
            .env_remove("DEEPSEEK_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            log_file,
        }
    }

    fn log_tail(&self) -> String {
        std::fs::read_to_string(&self.log_file)
            .unwrap_or_default()
            .lines()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn send(&mut self, value: Value) {
        let stdin = self.stdin.as_mut().expect("stdin is still open");
        writeln!(stdin, "{}", serde_json::to_string(&value).unwrap()).unwrap();
        stdin.flush().unwrap();
    }

    fn read_line(&mut self) -> String {
        let mut line = String::new();
        let read = self.stdout.read_line(&mut line).unwrap();
        assert!(
            read > 0,
            "MCP server closed stdout before replying; log tail:\n{}",
            self.log_tail()
        );
        line
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }));
        let line = self.read_line();
        let trimmed = line.trim();
        let value: Value = serde_json::from_str(trimmed)
            .unwrap_or_else(|err| panic!("bad MCP stdout line `{trimmed}`: {err}"));
        if value.get("id") == Some(&json!(id)) {
            return value;
        }
        panic!("unexpected MCP message while waiting for id {id}: {value}");
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn initialize(&mut self) -> Value {
        let response = self.call(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "mcp-e2e", "version": "0"}
            }),
        );
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        self.notify("notifications/initialized", json!({}));
        response
    }

    fn tool(&mut self, name: &str, args: Value) -> (String, bool, Vec<Value>) {
        let response = self.call("tools/call", json!({"name": name, "arguments": args}));
        assert!(
            response.get("error").is_none(),
            "protocol error calling {name}: {response}"
        );
        let result = &response["result"];
        let content = result["content"].as_array().cloned().unwrap_or_default();
        let text = content
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        (text, is_error, content)
    }

    fn ok(&mut self, name: &str, args: Value) -> String {
        let (text, is_error, _) = self.tool(name, args);
        assert!(
            !is_error,
            "{name} failed: {text}\nlog tail:\n{}",
            self.log_tail()
        );
        text
    }

    fn err(&mut self, name: &str, args: Value) -> String {
        let (text, is_error, _) = self.tool(name, args);
        assert!(is_error, "{name} should fail but returned: {text}");
        text
    }

    fn finish(mut self) -> ExitStatus {
        drop(self.stdin.take());
        let mut line = String::new();
        loop {
            line.clear();
            let read = self.stdout.read_line(&mut line).unwrap();
            if read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            serde_json::from_str::<Value>(trimmed)
                .unwrap_or_else(|err| panic!("non-JSON stdout `{trimmed}`: {err}"));
        }
        let status = self.child.wait().unwrap();
        assert!(
            status.success(),
            "MCP server exited {status}; log tail:\n{}",
            self.log_tail()
        );
        status
    }
}

impl Drop for McpChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_ref_in_text(text: &str, needle: &str) -> String {
    let needle = needle.to_lowercase();
    let line = text
        .lines()
        .find(|line| line.to_lowercase().contains(&needle))
        .unwrap_or_else(|| panic!("no element matching `{needle}` in:\n{text}"));
    let at = line
        .find("@e")
        .unwrap_or_else(|| panic!("no @e ref on line: {line}"));
    let reference: String = line[at + 1..]
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric())
        .collect();
    assert!(!reference.is_empty(), "empty ref on line: {line}");
    format!("@{reference}")
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_core_browser_tools_work_on_fixtures() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let list = mcp.call("tools/list", json!({}));
    assert_eq!(
        list["result"]["tools"].as_array().unwrap().len(),
        18,
        "{list}"
    );

    let form_url = env.server.url("/form.html");
    let nav = mcp.ok("browser_navigate", json!({"url": form_url}));
    assert!(nav.contains("navigate ok"), "{nav}");
    assert!(nav.contains("127.0.0.1"), "{nav}");
    assert!(
        nav.contains("DOM ("),
        "first navigation must show the full tree: {nav}"
    );
    let first = find_ref_in_text(&nav, "first name");
    let last = find_ref_in_text(&nav, "last name");
    let country = find_ref_in_text(&nav, "country");
    let submit = find_ref_in_text(&nav, "submit");

    let tabs = mcp.ok("browser_tabs", json!({"action": "list"}));
    assert!(tabs.contains("[t1]"), "{tabs}");

    mcp.ok("browser_fill", json!({"ref": first, "text": "Ada"}));
    mcp.ok("browser_fill", json!({"ref": last, "text": "Lovelace"}));
    mcp.ok("browser_select", json!({"ref": country, "value": "Japan"}));
    let click = mcp.ok("browser_click", json!({"ref": submit}));
    assert!(click.contains("click ok"), "{click}");

    let read = mcp.ok("browser_read", json!({}));
    assert!(
        read.contains("Hello Ada Lovelace from Japan"),
        "submitted form text missing: {read}"
    );

    let snapshot = mcp.ok("browser_snapshot", json!({}));
    assert!(
        snapshot.contains("unchanged since snapshot") || snapshot.contains("DOM CHANGE"),
        "second snapshot must be compact: {snapshot}"
    );
    let full = mcp.ok("browser_snapshot", json!({"full": true}));
    assert!(full.contains("DOM ("), "full snapshot expected: {full}");

    let async_url = env.server.url("/async.html");
    let nav = mcp.ok("browser_navigate", json!({"url": async_url}));
    let load = find_ref_in_text(&nav, "load products");
    let click = mcp.ok("browser_click", json!({"ref": load}));
    assert!(
        click.contains("Loading catalog...") || click.contains("Catalog loaded"),
        "an action observation must include visible status text: {click}"
    );
    let waited = mcp.ok(
        "browser_wait_for",
        json!({"text": "Catalog loaded", "timeout_ms": 5000}),
    );
    assert!(
        waited.contains("wait_for") && waited.contains("ok"),
        "{waited}"
    );
    assert!(
        waited.contains("Catalog loaded") && waited.contains("Northwind Atlas"),
        "wait_for observation must include the loaded text: {waited}"
    );
    let catalog = mcp.ok("browser_read", json!({}));
    assert!(
        catalog.contains("Northwind Atlas"),
        "wait_for must wait for the async catalog to load: {catalog}"
    );

    let reports_url = env.server.url("/reports.html");
    let nav = mcp.ok("browser_navigate", json!({"url": reports_url}));
    assert!(
        nav.contains("Fetching report...") || nav.contains("Report ready"),
        "navigate observation must include visible status text: {nav}"
    );

    let eval_script = "const __mcpRepeat = 41; __mcpRepeat + 1";
    let first = mcp.ok("browser_eval", json!({"script": eval_script}));
    assert!(first.contains("42"), "{first}");
    let second = mcp.ok("browser_eval", json!({"script": eval_script}));
    assert!(
        second.contains("42"),
        "repeated eval with top-level const must be in a fresh scope: {second}"
    );

    let err = mcp.err("browser_click", json!({"ref": "@e999999"}));
    assert!(
        err.contains("URL:") && err.contains("DOM"),
        "failed action errors must include a fresh observation: {err}"
    );

    let (text, is_error, content) = mcp.tool("browser_take_screenshot", json!({}));
    assert!(!is_error, "screenshot failed: {text}");
    let image = content
        .iter()
        .find(|block| block.get("type").and_then(Value::as_str) == Some("image"))
        .unwrap_or_else(|| panic!("no image block in screenshot result: {content:?}"));
    assert_eq!(image["mimeType"], "image/jpeg");
    assert!(
        image["data"].as_str().is_some_and(|data| !data.is_empty()),
        "screenshot data must not be empty"
    );

    let title = mcp.ok("browser_eval", json!({"script": "document.title"}));
    assert!(title.contains("Weekly Report"), "{title}");
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_read_returns_visible_text_only() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let url = env.server.url("/hidden.html");
    mcp.ok("browser_navigate", json!({"url": url}));
    let read = mcp.ok("browser_read", json!({}));
    assert!(read.contains("Visible heading"), "{read}");
    assert!(read.contains("Visible paragraph"), "{read}");
    assert!(!read.contains("Display none secret"), "{read}");
    assert!(!read.contains("Opacity zero secret"), "{read}");
    assert!(!read.contains("Collapsed tooltip secret"), "{read}");
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_waits_for_short_ui_transition_after_click() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let url = env.server.url("/settle.html");
    let nav = mcp.ok("browser_navigate", json!({"url": url}));
    assert!(nav.contains("Settle fixture"), "{nav}");
    let go = find_ref_in_text(&nav, "Go");
    let click = mcp.ok("browser_click", json!({"ref": go}));
    assert!(
        click.contains("Finished") && !click.contains("Working..."),
        "click observation must settle past the short transition: {click}"
    );
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_spa_state_change_returns_a_diff_not_a_full_tree() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let url = env.server.url("/spa.html");
    let nav = mcp.ok("browser_navigate", json!({"url": url}));
    let go = find_ref_in_text(&nav, "Go");
    let click = mcp.ok("browser_click", json!({"ref": go}));
    assert!(
        click.contains("DOM CHANGE since snapshot 1")
            && click.contains("Updated")
            && !click.contains("DOM ("),
        "a URL change that keeps most of the tree should be a diff: {click}"
    );
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_rejects_bad_args_without_killing_session() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let err = mcp.err("browser_click", json!({}));
    assert!(err.contains("ref"), "{err}");
    let snapshot = mcp.ok("browser_snapshot", json!({}));
    assert!(!snapshot.is_empty());
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_cookies_storage_state_and_persistence() {
    let env = TestEnv::new();
    let state_dir = env.work.path().join("states");
    let extra = vec![
        "--state-dir".to_string(),
        state_dir.to_string_lossy().to_string(),
    ];
    let mut mcp = env.spawn_mcp(&extra);
    mcp.initialize();
    let form_url = env.server.url("/form.html");
    let origin_url = env.server.url("/");
    mcp.ok("browser_navigate", json!({"url": form_url.clone()}));

    let set = mcp.ok(
        "browser_cookies",
        json!({"action": "set", "name": "sid", "value": "abc123", "url": origin_url.clone()}),
    );
    assert!(set.contains("cookies set ok"), "{set}");
    let got = mcp.ok("browser_cookies", json!({"action": "get"}));
    assert!(got.contains("sid") && got.contains("abc123"), "{got}");
    let cleared = mcp.ok("browser_cookies", json!({"action": "clear"}));
    assert!(cleared.contains("cleared"), "{cleared}");
    let got = mcp.ok("browser_cookies", json!({"action": "get"}));
    assert!(!got.contains("\"sid\""), "cookies should be empty: {got}");

    mcp.ok("browser_navigate", json!({"url": form_url.clone()}));
    mcp.ok(
        "browser_cookies",
        json!({"action": "set", "name": "sid", "value": "persist-token", "url": origin_url.clone()}),
    );
    let set = mcp.ok(
        "browser_storage",
        json!({"action": "set", "key": "theme", "value": "dark"}),
    );
    assert!(set.contains("storage set ok"), "{set}");
    let value = mcp.ok("browser_storage", json!({"action": "get", "key": "theme"}));
    assert_eq!(value.trim(), "dark");
    let all = mcp.ok("browser_storage", json!({"action": "get"}));
    assert!(all.contains("theme") && all.contains("dark"), "{all}");

    let saved = mcp.ok(
        "browser_storage_state",
        json!({"action": "save", "name": "e2e-auth"}),
    );
    assert!(saved.contains("state saved: e2e-auth"), "{saved}");
    let state_path = state_dir.join("e2e-auth.json");
    assert!(state_path.is_file(), "state file must be written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "state file must be private");
    }
    let show = mcp.ok(
        "browser_storage_state",
        json!({"action": "show", "name": "e2e-auth"}),
    );
    assert!(
        show.contains("sid") && show.contains(env.server.origin()),
        "{show}"
    );
    assert!(
        !show.contains("persist-token"),
        "cookie value leaked: {show}"
    );
    assert!(!show.contains("dark"), "storage value leaked: {show}");

    mcp.ok("browser_cookies", json!({"action": "clear"}));
    mcp.ok("browser_storage", json!({"action": "clear"}));
    let got = mcp.ok("browser_cookies", json!({"action": "get"}));
    assert!(!got.contains("persist-token"), "{got}");

    let loaded = mcp.ok(
        "browser_storage_state",
        json!({"action": "load", "name": "e2e-auth"}),
    );
    assert!(loaded.contains("state loaded: e2e-auth"), "{loaded}");
    let got = mcp.ok("browser_cookies", json!({"action": "get"}));
    assert!(got.contains("persist-token"), "cookie not restored: {got}");
    let value = mcp.ok("browser_storage", json!({"action": "get", "key": "theme"}));
    assert_eq!(value.trim(), "dark", "localStorage not restored");
    mcp.finish();

    let mut mcp2 = env.spawn_mcp(&[]);
    mcp2.initialize();
    let nav = mcp2.ok("browser_navigate", json!({"url": form_url}));
    assert!(nav.contains("First name"), "{nav}");
    let cookies = mcp2.ok("browser_cookies", json!({"action": "get"}));
    assert!(
        cookies.contains("persist-token"),
        "cookies must survive MCP restart: {cookies}"
    );
    let value = mcp2.ok(
        "browser_eval",
        json!({"script": "localStorage.getItem('theme')"}),
    );
    assert!(value.contains("dark"), "localStorage must survive: {value}");
    mcp2.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_storage_state_flag_preloads_cookies_and_storage() {
    let env = TestEnv::new();
    let state_path = env.work.path().join("preload.json");
    let state = json!({
        "cookies": [{
            "name": "pre",
            "value": "loaded",
            "domain": "127.0.0.1",
            "path": "/",
            "expires": -1,
            "httpOnly": false,
            "secure": false,
            "sameSite": "Lax"
        }],
        "origins": [{
            "origin": env.server.origin(),
            "localStorage": [{"name": "pref", "value": "on"}]
        }]
    });
    std::fs::write(&state_path, serde_json::to_string_pretty(&state).unwrap()).unwrap();

    let extra = vec![
        "--storage-state".to_string(),
        state_path.to_string_lossy().to_string(),
    ];
    let mut mcp = env.spawn_mcp(&extra);
    mcp.initialize();
    let form_url = env.server.url("/form.html");
    mcp.ok("browser_navigate", json!({"url": form_url}));
    let cookie = mcp.ok("browser_eval", json!({"script": "document.cookie"}));
    assert!(
        cookie.contains("pre=loaded"),
        "cookie not preloaded: {cookie}"
    );
    let pref = mcp.ok(
        "browser_eval",
        json!({"script": "localStorage.getItem('pref')"}),
    );
    assert!(pref.contains("on"), "localStorage not preloaded: {pref}");
    mcp.finish();

    let bad_env = TestEnv::new();
    let missing = bad_env.work.path().join("missing-state.json");
    let bad_extra = vec![
        "--storage-state".to_string(),
        missing.to_string_lossy().to_string(),
    ];
    let mut bad = bad_env.spawn_mcp(&bad_extra);
    bad.initialize();
    let text = bad.err("browser_snapshot", json!({}));
    assert!(
        text.to_lowercase().contains("storage state"),
        "missing storage state error must be clear: {text}"
    );
    let text = bad.err("browser_snapshot", json!({}));
    assert!(
        text.to_lowercase().contains("storage state"),
        "a broken storage state must keep failing: {text}"
    );
    assert!(
        !bad_env.sock.join(format!("{SESSION}.sock")).exists(),
        "a bad storage state must not start the browser"
    );
    bad.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_auth_vault_tools_list_show_delete() {
    let env = TestEnv::new();
    let login_url = env.server.url("/form.html");
    let mut save = env.daemon_command(&[
        "--session",
        SESSION,
        "auth",
        "save",
        "e2e-profile",
        "--url",
        &login_url,
        "--username",
        "Ada",
        "--password-stdin",
    ]);
    save.stdin(Stdio::piped());
    let mut child = save.spawn().unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "super-secret-pass").unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "auth save failed: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let list = mcp.ok("browser_auth", json!({"action": "list"}));
    assert!(list.contains("e2e-profile"), "{list}");
    let show = mcp.ok(
        "browser_auth",
        json!({"action": "show", "name": "e2e-profile"}),
    );
    assert!(
        show.contains("e2e-profile") && show.contains("Ada"),
        "{show}"
    );
    assert!(
        !show.contains("super-secret-pass"),
        "auth show must not expose passwords: {show}"
    );
    let deleted = mcp.ok(
        "browser_auth",
        json!({"action": "delete", "name": "e2e-profile"}),
    );
    assert!(deleted.contains("deleted"), "{deleted}");
    let list = mcp.ok("browser_auth", json!({"action": "list"}));
    assert!(!list.contains("e2e-profile"), "{list}");
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_handles_daemon_death_and_recovery() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let form_url = env.server.url("/form.html");
    mcp.ok("browser_navigate", json!({"url": form_url.clone()}));
    mcp.ok("browser_snapshot", json!({}));

    env.close_daemon_now();
    let err = mcp.err("browser_snapshot", json!({}));
    let lower = err.to_lowercase();
    assert!(
        lower.contains("browser error") || lower.contains("daemon"),
        "daemon death must surface as a tool error: {err}"
    );
    assert!(lower.contains("reset"), "{err}");

    let nav = mcp.ok("browser_navigate", json!({"url": form_url}));
    assert!(
        nav.contains("DOM (") && nav.contains("First name"),
        "recovery must bootstrap a fresh browser and return a full tree: {nav}"
    );
    let snapshot = mcp.ok("browser_snapshot", json!({}));
    assert!(snapshot.contains("URL:"), "{snapshot}");
    mcp.finish();
}

#[test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
fn mcp_wait_for_timeout_returns_tool_error() {
    let env = TestEnv::new();
    let mut mcp = env.spawn_mcp(&[]);
    mcp.initialize();
    let form_url = env.server.url("/form.html");
    mcp.ok("browser_navigate", json!({"url": form_url}));
    let err = mcp.err(
        "browser_wait_for",
        json!({"text": "never appears", "timeout_ms": 200}),
    );
    assert!(
        err.contains("timed out") || err.contains("wait_for"),
        "{err}"
    );
    let snapshot = mcp.ok("browser_snapshot", json!({}));
    assert!(!snapshot.is_empty());
    mcp.finish();
}
