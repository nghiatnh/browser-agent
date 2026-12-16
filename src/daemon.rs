//! Client for the `agent-browser` daemon socket.
//!
//! The CLI is only a client of a background daemon; talking to that daemon
//! directly avoids spawning a process per action. Protocol (measured on
//! v0.45.0, see `docs/wire.md`): one JSON line per request, one JSON line
//! back, `id` echoed.

use anyhow::{anyhow, bail, Context, Result};
use fs2::FileExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::{debug, info, warn};

use crate::config::{BrowserConfig, Config, EnvMap};

/// The wire protocol this build was written and tested against; the daemon
/// records the version it runs in `<session>.version`.
pub const EXPECTED_VERSION: &str = "0.45.0";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(20);
const SOCKET_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default)]
pub struct DaemonReply {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    pub code: Option<String>,
    pub warning: Option<String>,
}

impl DaemonReply {
    pub fn error_text(&self) -> String {
        match (&self.error, &self.code) {
            (Some(err), Some(code)) => format!("{err} (code: {code})"),
            (Some(err), None) => err.clone(),
            (None, Some(code)) => format!("failed (code: {code})"),
            (None, None) => "failed without an error message".to_string(),
        }
    }

    /// Typed accessor: `data` is present on success, absent on failure.
    pub fn data(&self) -> &Value {
        self.data.as_ref().unwrap_or(&Value::Null)
    }
}

#[derive(Debug)]
pub struct DaemonClient {
    reader: BufReader<UnixStream>,
    dir: PathBuf,
    session: String,
    next_id: u64,
    /// Set when a request timed out, the socket broke, or a reply did not match
    /// its request: the byte stream can no longer be trusted.
    poisoned: bool,
}

impl DaemonClient {
    pub async fn connect(cfg: &Config) -> Result<Self> {
        let env: EnvMap = std::env::vars().collect();
        let dir = socket_dir(&env);
        Self::connect_in(&dir, cfg).await
    }

    /// Connect using browser-only settings, without requiring LLM config.
    pub async fn connect_browser(dir: &Path, cfg: &BrowserConfig) -> Result<Self> {
        match Self::connect_at(dir, &cfg.session).await {
            Ok(client) => Ok(client),
            Err(err) => {
                info!(session = %cfg.session, reason = %err, "daemon socket unreachable, starting it");
                bootstrap(dir, cfg)
                    .await
                    .with_context(|| format!("starting agent-browser session {}", cfg.session))?;
                Self::connect_at(dir, &cfg.session).await
            }
        }
    }

    /// Connect to `<dir>/<session>.sock`, starting the daemon once if needed.
    pub async fn connect_in(dir: &Path, cfg: &Config) -> Result<Self> {
        Self::connect_browser(dir, &cfg.browser_config()).await
    }

    async fn connect_at(dir: &Path, session: &str) -> Result<Self> {
        let path = dir.join(format!("{session}.sock"));
        let stream = tokio::time::timeout(CONNECT_TIMEOUT, UnixStream::connect(&path))
            .await
            .map_err(|_| anyhow!("connecting to {} timed out", path.display()))?
            .with_context(|| {
                format!(
                    "connecting to {} (is the daemon running? try `agent-browser doctor`)",
                    path.display()
                )
            })?;
        check_version(dir, session)?;
        debug!(socket = %path.display(), "daemon socket connected");
        Ok(Self {
            reader: BufReader::new(stream),
            dir: dir.to_path_buf(),
            session: session.to_string(),
            next_id: 0,
            poisoned: false,
        })
    }

    pub async fn call(&mut self, action: &str, extra: Value) -> Result<DaemonReply> {
        let timeout = timeout_for(action);
        self.call_with_timeout(action, extra, timeout).await
    }

    /// Drop the broken connection and open a fresh one to the same session. The
    /// daemon keeps running; only our stream to it was unusable.
    pub async fn reconnect(&mut self) -> Result<()> {
        info!(session = %self.session, "reconnecting to the daemon");
        let fresh = Self::connect_at(&self.dir, &self.session).await?;
        self.reader = fresh.reader;
        self.poisoned = false;
        Ok(())
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub async fn call_with_timeout(
        &mut self,
        action: &str,
        extra: Value,
        timeout: Duration,
    ) -> Result<DaemonReply> {
        if self.poisoned {
            bail!("the daemon connection is out of sync; reconnect before sending `{action}`");
        }
        self.next_id += 1;
        let request_id = format!("{}-{}", std::process::id(), self.next_id);
        let mut request = json!({
            "id": request_id,
            "action": action,
        });
        if let (Some(obj), Some(patch)) = (request.as_object_mut(), extra.as_object()) {
            for (key, value) in patch {
                obj.insert(key.clone(), value.clone());
            }
        } else if !extra.is_null() {
            bail!("extra parameters for `{action}` must be a JSON object");
        }
        let mut line = serde_json::to_string(&request).context("serializing request")?;
        line.push('\n');

        let attempt = tokio::time::timeout(timeout, async {
            let stream = self.reader.get_mut();
            stream.write_all(line.as_bytes()).await?;
            stream.flush().await?;
            let mut response = String::new();
            let read = self.reader.read_line(&mut response).await?;
            if read == 0 {
                bail!("daemon closed the connection");
            }
            let value: Value = serde_json::from_str(response.trim())
                .with_context(|| format!("bad daemon response: {}", response.trim()))?;
            if let Some(id) = value.get("id").and_then(Value::as_str) {
                if id != request_id {
                    bail!(
                        "daemon answered request `{request_id}` with reply id `{id}`; \
                         the stream is out of sync"
                    );
                }
            }
            let reply = DaemonReply {
                success: value
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                data: value.get("data").cloned(),
                error: value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                code: value
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                warning: value
                    .get("warning")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            Ok::<DaemonReply, anyhow::Error>(reply)
        })
        .await;

        match attempt {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(err)) => {
                // A half-read line would corrupt the next reply.
                self.poisoned = true;
                Err(err)
            }
            Err(_) => {
                self.poisoned = true;
                Err(anyhow!("{action} timed out after {timeout:?}"))
            }
        }
    }
}

fn timeout_for(action: &str) -> Duration {
    match action {
        // A validated `wait` can ask for 60s, and Chrome needs room to answer.
        "wait" => Duration::from_secs(75),
        "snapshot" | "screenshot" | "navigate" | "read" => Duration::from_secs(60),
        _ => Duration::from_secs(30),
    }
}

/// A session created by another version may answer with a different envelope,
/// which would be silently misinterpreted; refuse instead.
fn check_version(dir: &Path, session: &str) -> Result<()> {
    let path = dir.join(format!("{session}.version"));
    let Ok(version) = std::fs::read_to_string(&path) else {
        // No record yet: the daemon writes it at startup, later calls re-check.
        return Ok(());
    };
    let version = version.trim();
    if version.is_empty() || version == EXPECTED_VERSION {
        return Ok(());
    }
    bail!(
        "session `{session}` is served by agent-browser {version}, but this build speaks the \
         {EXPECTED_VERSION} wire protocol; run ./install.sh, or pass another --session"
    )
}

/// `agent-browser`'s socket directory, same precedence as the CLI.
pub fn socket_dir(env: &EnvMap) -> PathBuf {
    let non_empty = |key: &str| env.get(key).filter(|v| !v.is_empty());
    if let Some(dir) = non_empty("AGENT_BROWSER_SOCKET_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(runtime) = non_empty("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("agent-browser");
    }
    if let Some(home) = non_empty("HOME") {
        return PathBuf::from(home).join(".agent-browser");
    }
    std::env::temp_dir().join("agent-browser")
}

/// Start the daemon by running `agent-browser open about:blank` once.
async fn bootstrap(dir: &Path, cfg: &BrowserConfig) -> Result<()> {
    if !cfg.browser_bin.is_file() {
        bail!(
            "{} is not a file: run ./install.sh or set --agent-browser",
            cfg.browser_bin.display()
        );
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating socket dir {}", dir.display()))?;

    let mut command = tokio::process::Command::new(&cfg.browser_bin);
    command
        .arg("--session")
        .arg(&cfg.session)
        .arg("--executable-path")
        .arg(&cfg.chrome);
    if cfg.headed {
        command.arg("--headed");
    }
    command.arg("open").arg("about:blank");
    command.env("AGENT_BROWSER_SOCKET_DIR", dir);
    command.stdout(std::process::Stdio::null());
    command.stderr(std::process::Stdio::piped());

    // The CLI starts the daemon and exits once the page is open; killing it
    // would leave the daemon without its parent, so we let it finish but cap
    // the wait.
    let output = tokio::time::timeout(BOOTSTRAP_TIMEOUT, command.output())
        .await
        .map_err(|_| anyhow!("`agent-browser open` did not finish within {BOOTSTRAP_TIMEOUT:?}"))?
        .context("running the agent-browser binary")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`agent-browser open` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }
    wait_for_socket(dir, &cfg.session, SOCKET_WAIT).await
}

async fn wait_for_socket(dir: &Path, session: &str, timeout: Duration) -> Result<()> {
    let path = dir.join(format!("{session}.sock"));
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        if tokio::net::UnixStream::connect(&path).await.is_ok() {
            info!(session, "daemon is up");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!(
        "socket {} did not appear within {timeout:?}; run `agent-browser doctor`",
        path.display()
    )
}

/// One run owns a session; a second run must fail fast instead of clicking
/// interleaved with the first one.
#[derive(Debug)]
pub struct SessionLock {
    file: std::fs::File,
}

impl SessionLock {
    pub fn acquire(dir: &Path, session: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating socket dir {}", dir.display()))?;
        let path = dir.join(format!("{session}.ba-lock"));
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        file.try_lock_exclusive().map_err(|_| {
            anyhow!(
                "another run is using session `{session}` (lock: {}); wait for it or pass --session",
                path.display()
            )
        })?;
        Ok(Self { file })
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            warn!("releasing session lock failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::net::UnixListener;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// Fake daemon on `<dir>/<session>.sock`; records every request.
    async fn spawn_fake_daemon(
        dir: &Path,
        session: &str,
        handler: impl Fn(Value) -> Value + Send + Sync + 'static,
    ) -> UnboundedReceiver<Value> {
        let path = dir.join(format!("{session}.sock"));
        let listener = UnixListener::bind(&path).unwrap();
        let (tx, rx) = unbounded_channel();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tx: UnboundedSender<Value> = tx.clone();
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: Value = serde_json::from_str(&line).unwrap();
                        let response = handler(request.clone());
                        let _ = tx.send(request);
                        let mut out = serde_json::to_string(&response).unwrap();
                        out.push('\n');
                        if write.write_all(out.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        rx
    }

    #[test]
    fn socket_dir_prefers_explicit_override() {
        assert_eq!(
            socket_dir(&env(&[("AGENT_BROWSER_SOCKET_DIR", "/tmp/x")])),
            PathBuf::from("/tmp/x")
        );
        assert_eq!(
            socket_dir(&env(&[("XDG_RUNTIME_DIR", "/run/u"), ("HOME", "/h")])),
            PathBuf::from("/run/u/agent-browser")
        );
        assert_eq!(
            socket_dir(&env(&[("HOME", "/h")])),
            PathBuf::from("/h/.agent-browser")
        );
        assert_eq!(
            socket_dir(&env(&[("AGENT_BROWSER_SOCKET_DIR", "")])),
            std::env::temp_dir().join("agent-browser")
        );
    }

    #[test]
    fn second_lock_on_the_same_session_fails_fast() {
        let dir = tempfile::tempdir().unwrap();
        let _first = SessionLock::acquire(dir.path(), "s").unwrap();
        let err = SessionLock::acquire(dir.path(), "s").unwrap_err();
        assert!(format!("{err:#}").contains("another run"));
    }

    #[tokio::test]
    async fn call_sends_one_json_line_and_parses_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut seen = spawn_fake_daemon(
            dir.path(),
            "s",
            |_| json!({"success": true, "data": {"ok": 1}}),
        )
        .await;
        let mut client = DaemonClient::connect_at(dir.path(), "s").await.unwrap();
        let reply = client
            .call("snapshot", json!({"interactive": true}))
            .await
            .unwrap();
        assert_eq!(reply.data().get("ok").and_then(Value::as_u64), Some(1));

        let sent = seen.recv().await.unwrap();
        assert_eq!(sent["action"], "snapshot");
        assert_eq!(sent["interactive"], true);
        assert!(sent["id"].is_string(), "id must be sent: {sent}");

        // The daemon echoes `id`; reusing one id for every request on the same
        // connection makes a late reply indistinguishable from the next one.
        client.call("url", json!({})).await.unwrap();
        let second = seen.recv().await.unwrap();
        assert_ne!(sent["id"], second["id"], "request ids must be unique");
    }

    #[tokio::test]
    async fn daemon_error_is_returned_not_panicked() {
        let dir = tempfile::tempdir().unwrap();
        let _seen = spawn_fake_daemon(
            dir.path(),
            "s",
            |_| json!({"success": false, "error": "Unknown ref: e9", "code": "stale_ref"}),
        )
        .await;
        let mut client = DaemonClient::connect_at(dir.path(), "s").await.unwrap();
        let reply = client
            .call("click", json!({"selector": "@e9"}))
            .await
            .unwrap();
        assert!(!reply.success);
        assert_eq!(reply.code.as_deref(), Some("stale_ref"));
        assert!(reply.error_text().contains("Unknown ref"));
    }

    #[tokio::test]
    async fn read_timeout_is_reported_as_an_error_not_a_hang() {
        let dir = tempfile::tempdir().unwrap();
        // A daemon that answers far too late: the client must surface the
        // timeout the caller asked for instead of waiting for the reply.
        let listener = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let id: Value = serde_json::from_str(&request).unwrap();
            let reply = json!({"id": id["id"], "success": true, "data": {"late": true}});
            let mut line = serde_json::to_string(&reply).unwrap();
            line.push('\n');
            let _ = write.write_all(line.as_bytes()).await;
        });
        let mut client = DaemonClient::connect_at(dir.path(), "s").await.unwrap();
        let started = std::time::Instant::now();
        let err = client
            .call_with_timeout("snapshot", json!({}), Duration::from_millis(100))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        assert!(
            format!("{err:#}").contains("100ms"),
            "the caller's timeout must be reported: {err:#}"
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "timed out only after {elapsed:?}, so the passed timeout was ignored"
        );
    }

    #[tokio::test]
    async fn a_reply_with_a_foreign_id_is_an_error_not_a_misattribution() {
        let dir = tempfile::tempdir().unwrap();
        let _seen = spawn_fake_daemon(
            dir.path(),
            "s",
            |_| json!({"id": "someone-else", "success": true, "data": {"ok": 1}}),
        )
        .await;
        let mut client = DaemonClient::connect_at(dir.path(), "s").await.unwrap();
        let err = client.call("url", json!({})).await.unwrap_err();
        assert!(format!("{err:#}").contains("out of sync"), "{err:#}");
        let again = client.call("url", json!({})).await.unwrap_err();
        assert!(format!("{again:#}").contains("reconnect"), "{again:#}");
    }

    #[tokio::test]
    async fn a_timeout_poisons_the_connection_until_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            // First connection: swallow the request, answer much later.
            if let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let _ = lines.next_line().await;
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let _ = write.write_all(b"{\"success\":true}\n").await;
            }
            // Second connection (after reconnect): answer immediately.
            if let Ok((stream, _)) = listener.accept().await {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).unwrap();
                    let reply = json!({"id": request["id"], "success": true, "data": {"url": "https://x/"}});
                    let mut out = serde_json::to_string(&reply).unwrap();
                    out.push('\n');
                    let _ = write.write_all(out.as_bytes()).await;
                }
            }
        });

        let mut client = DaemonClient::connect_at(dir.path(), "s").await.unwrap();
        let err = client
            .call_with_timeout("url", json!({}), Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        let refused = client.call("url", json!({})).await.unwrap_err();
        assert!(
            format!("{refused:#}").contains("out of sync"),
            "{refused:#}"
        );

        client.reconnect().await.unwrap();
        let reply = client.call("url", json!({})).await.unwrap();
        assert_eq!(reply.data()["url"], "https://x/");
    }

    #[tokio::test]
    async fn a_session_from_another_version_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let _listener = UnixListener::bind(dir.path().join("s.sock")).unwrap();
        std::fs::write(dir.path().join("s.version"), "0.44.0").unwrap();
        let err = DaemonClient::connect_at(dir.path(), "s").await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("0.44.0"), "{text}");
        assert!(text.contains(EXPECTED_VERSION), "{text}");

        std::fs::write(dir.path().join("s.version"), EXPECTED_VERSION).unwrap();
        assert!(DaemonClient::connect_at(dir.path(), "s").await.is_ok());
    }

    #[tokio::test]
    async fn connect_without_a_daemon_reports_where_it_looked() {
        let dir = tempfile::tempdir().unwrap();
        let err = DaemonClient::connect_at(dir.path(), "nope")
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("nope.sock"), "{text}");
    }

    #[tokio::test]
    async fn wait_for_socket_succeeds_when_the_daemon_shows_up_late() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late.sock");
        let spawn_dir = dir.path().to_path_buf();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _listener = UnixListener::bind(spawn_dir.join("late.sock")).unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        wait_for_socket(dir.path(), "late", Duration::from_secs(2))
            .await
            .unwrap();
        assert!(path.exists());
    }
}
