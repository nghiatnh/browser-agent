# browser-agent MCP Server Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add `browser-agent mcp`, a stdio MCP server exposing Playwright-style browser tools over the existing `agent-browser` daemon, with compact/delta observations and persistent auth/cookie/session support, while keeping the current `browser-agent --prompt` CLI unchanged.

**Architecture:** The existing Rust binary gets an `mcp` subcommand (detected before normal CLI parsing). A small newline-delimited JSON-RPC 2.0 stdio server has a reader loop that stays responsive to `ping`, a sequential worker that owns a lazily connected `BrowserDriver` session, and tool handlers that reuse existing daemon/socket, compact observation/delta, `wait_for`, stale-ref retry and error hints. Auth/cookie/storage/state tools call daemon socket actions; a few auth-vault operations fall back to one-shot `agent-browser` CLI only if needed. After tests pass, a Python MCP benchmark harness compares this server directly against Playwright MCP on the same tasks/model, then everything is committed and pushed.

**Tech Stack:** Rust 2021, tokio, serde/serde_json, clap, async-trait, existing tokio Unix socket daemon client; Python 3 only for the benchmark harness; existing `@playwright/mcp` for comparison.

**Spec:** `docs/superpowers/specs/2026-12-16-mcp-server-design.md`

## Global Constraints

- Keep existing CLI contract exactly: `browser-agent --prompt ...` stdout is only final answer; exit 0 success / exit 2 failure with empty stdout; all existing `tests/cli.rs` and `tests/e2e.rs` behavior preserved.
- MCP server must not require `DEEPSEEK_API_KEY`, must not initialize `LlmClient`/`Eyes`, and must not close the daemon/Chrome on exit.
- MCP stdout is exclusively newline-delimited JSON-RPC 2.0; tracing/logs go to stderr or `--log-file`.
- Do not add Python/Node runtime or new MCP SDK dependencies; no new crates required.
- Pin to `agent-browser v0.45.0` wire protocol; every newly used wire action must be measured via proxy and appended to `docs/wire.md` (no guessing).
- MCP default session is `browser-agent-mcp`; `--session`/`BG_SESSION` override; never clear cookies/localStorage/sessionStorage during session reset.
- Exact MCP tool names: `browser_navigate`, `browser_navigate_back`, `browser_snapshot`, `browser_click`, `browser_fill`, `browser_type`, `browser_select`, `browser_press`, `browser_scroll`, `browser_wait_for`, `browser_read`, `browser_eval`, `browser_tabs`, `browser_take_screenshot`, `browser_cookies`, `browser_storage`, `browser_storage_state`, `browser_auth` (18 tools).
- `browser_cookies`, `browser_storage`, `browser_storage_state`, `browser_auth` never log secret values; `browser_auth` never accepts a password in tool args; `browser_storage_state` accepts names matching `^[A-Za-z0-9._-]+$` only (no `/`, `\`, `..`), writes files with mode `0600`.
- Benchmark is same task + same model `deepseek-v4.1-flash` for both Playwright MCP and browser-agent MCP; talk2data runs use fresh cookie clones and never run two talk2data sessions concurrently.
- Final delivery commits and pushes to `origin main` (`nghiatnh/browser-agent`); never commit cookie/state files, `/tmp` scripts, logs, `.env`, or benchmark sockets.

## Review Focus

- Malformed, partial, or notification-only JSON-RPC input must never crash the server or emit a response for a notification.
- Invalid/missing tool args, typo fields, multiple `wait_for` conditions, `read` selector `@eN`, and path traversal state names must return `isError: true` tool text, never panic and never start Chrome.
- Daemon missing at startup vs daemon/Chrome dying mid-session: handshake + `tools/list` still work with no daemon; a tool call returns `isError`; the next call recovers by bootstrap + reset without stale observation baseline.
- `ping` must be answered promptly while a slow tool (e.g. `browser_wait_for` up to 60s) is running; tool calls themselves stay serialized.
- Missing/corrupt `--storage-state` file, cookie secrets, and process restart persistence: error clearly without silently skipping; no secrets in logs; cookies/storage survive MCP server restart and daemon restart.

---

### Task 1: Browser-only config and reusable driver helpers

**Files:**
- Modify: `src/config.rs`
- Modify: `src/daemon.rs`
- Modify: `src/browser.rs`
- Test: unit tests in `src/config.rs`, `src/browser.rs`

**Interfaces:**
- Consumes: existing `resolve_binary`, `find_in_path`, `EnvMap`, `SESSION_DEFAULT`, `CHROME_DEFAULT`, `DaemonClient`, `BrowserDriver`, `SessionLock`.
- Produces:
  - `pub struct BrowserConfig { pub session: String, pub browser_bin: PathBuf, pub chrome: PathBuf, pub headed: bool, pub screenshot_dir: PathBuf }`
  - `impl Config { pub fn browser_config(&self) -> BrowserConfig }`
  - `pub const MCP_SESSION_DEFAULT: &str = "browser-agent-mcp";`
  - `#[derive(Debug, Clone, Parser)] pub struct McpCli { session: Option<String>, headed: bool, agent_browser: Option<PathBuf>, chrome: Option<PathBuf>, log_file: Option<PathBuf>, storage_state: Option<PathBuf>, state_dir: Option<PathBuf> }` with flags `--session`, `--headed`, `--agent-browser`, `--chrome`, `--log-file`, `--storage-state`, `--state-dir`.
  - `pub struct McpConfig { pub browser: BrowserConfig, pub storage_state: Option<PathBuf>, pub state_dir: PathBuf }`
  - `pub fn resolve_mcp_config(cli: McpCli, env: &EnvMap, cwd: &Path) -> Result<McpConfig>`
  - `DaemonClient::connect_browser(dir: &Path, cfg: &BrowserConfig) -> Result<Self>`; existing `connect_in(dir, &Config)` delegates to it and existing `connect(&Config)` stays working.
  - `BrowserDriver::connect_with(dir: &Path, cfg: &BrowserConfig, eyes: Option<Eyes>) -> Result<Self>`; existing `connect_in(dir, &Config)` delegates to it.
  - `BrowserDriver::raw_call(&mut self, action: &str, params: Value) -> Result<DaemonReply>` (wraps existing `call`).
  - `BrowserDriver::capture_screenshot(&mut self, path: &Path, full_page: bool) -> Result<Vec<u8>>` (daemon `screenshot` → read bytes → remove temp file).

- [ ] **Step 1: Write failing config tests in `src/config.rs`**

Add tests:
- `mcp_config_resolves_without_llm_key_or_prompt`: env has `BG_BINARY` pointing to a temp file; call `resolve_mcp_config(McpCli::default(), &env, temp_dir)`; assert `browser.session == "browser-agent-mcp"`, `storage_state.is_none()`, `state_dir` ends with `browser-agent/states` when `XDG_STATE_HOME`/`HOME` set, and no `DEEPSEEK_API_KEY` is needed.
- `mcp_config_honors_session_env_state_dir_and_storage_state`: `BG_SESSION=shared`, `XDG_STATE_HOME=/tmp/xdg`, `McpCli { storage_state: Some("/tmp/auth.json".into()), state_dir: Some("/tmp/states".into()), .. }`; assert resolved fields match and `BG_SESSION` is overridden by explicit `--session`.
- `mcp_config_missing_browser_binary_names_install_hint`: PATH empty, BG_BINARY missing; error text contains `agent-browser` and `install.sh`.

- [ ] **Step 2: Run `cargo test config::tests::mcp_config -q` and verify compile/test failure**

Expected: unresolved `McpCli`, `McpConfig`, `resolve_mcp_config` errors.

- [ ] **Step 3: Implement config extraction and driver helpers**

In `src/config.rs` add `BrowserConfig`, `MCP_SESSION_DEFAULT`, `McpCli`, `McpConfig`, `resolve_mcp_config`. Default state dir precedence: `--state-dir` → `$XDG_STATE_HOME/browser-agent/states` → `$HOME/.local/share/browser-agent/states` → `std::env::temp_dir().join("browser-agent-states")`. MCP screenshot dir is `std::env::temp_dir().join("browser-agent-mcp")`. Session precedence: `--session` → `BG_SESSION` → `MCP_SESSION_DEFAULT`. Browser binary resolution reuses `resolve_binary` + `find_in_path`, with the same missing-binary error text as CLI. Chrome precedence: `--chrome` → `BG_CHROME` → `CHROME_DEFAULT`.

In `src/daemon.rs`, change `bootstrap` and `connect_in` internals to use `BrowserConfig`; add `connect_browser`; keep `connect_in(dir, &Config)` delegating via `cfg.browser_config()`.

In `src/browser.rs`, add `connect_with`, make `connect_in` delegate with `Eyes::new(cfg)`, add `raw_call` and `capture_screenshot`. `capture_screenshot` sends `{"action":"screenshot","path":path_str,"annotate":false,"fullPage":full_page,"selector":null}`, fails with `reply.error_text()` if unsuccessful, reads the file bytes, removes the temp file, returns bytes.

- [ ] **Step 4: Run all existing tests**

Run: `cargo test --quiet`
Expected: existing 103 unit + 4 CLI tests pass, plus the 3 new config tests.

- [ ] **Step 5: Commit**

```bash
git add src/config.rs src/daemon.rs src/browser.rs
git commit -m "refactor: expose browser-only config and driver helpers"
```

---

### Task 2: MCP protocol, stdio server loop, and tool schemas

**Files:**
- Create: `src/mcp/mod.rs`
- Create: `src/mcp/protocol.rs`
- Create: `src/mcp/tools.rs`
- Create: `src/mcp/session.rs`
- Modify: `src/lib.rs` (add `pub mod mcp;`)
- Modify: `src/main.rs` (detect `mcp` before normal `Cli::parse`)
- Test: unit tests in `src/mcp/protocol.rs`, `src/mcp/mod.rs`; new test in `tests/cli.rs`

**Interfaces:**
- Consumes: `McpCli`, `McpConfig`, `resolve_mcp_config`, `effective_env`, `socket_dir`, `SessionLock`, `BrowserDriver::connect_with` (session skeleton in Task 2, tools wired in Task 3).
- Produces:
  - `src/mcp/protocol.rs`:
    - `pub const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";`
    - `pub enum IncomingMessage { Request { id: Value, method: String, params: Value }, Notification { method: String, params: Value }, Invalid(Value) }` where `Invalid` holds a ready JSON-RPC error response with `id: null` (`-32700` parse error, `-32600` invalid request).
    - `pub fn parse_line(line: &str) -> IncomingMessage`
    - `pub fn initialize_result(requested_version: Option<&str>) -> Value`
    - `pub fn ok_response(id: Value, result: Value) -> Value`
    - `pub fn error_response(id: Value, code: i64, message: &str) -> Value`
  - `src/mcp/tools.rs`:
    - `pub struct ToolOutcome { pub content: Vec<Value>, pub is_error: bool }` with `text(String)`, `error(String)`, `image_base64(String, String, &str)`, `into_result(self) -> Value`.
    - `#[async_trait::async_trait] pub trait ToolExecutor: Send { async fn call_tool(&mut self, name: &str, args: Value) -> ToolOutcome; }`
    - `pub fn tool_names() -> Vec<&'static str>` (18 names) and `pub fn tool_definitions() -> Vec<Value>` with `name`, `description`, `inputSchema` (`type: object`, `properties`, `required`, `additionalProperties: false` where sensible) for all 18 tools.
  - `src/mcp/mod.rs`:
    - `pub async fn serve<E, R, W>(executor: E, reader: R, writer: W) -> Result<()>` where `E: ToolExecutor + 'static`, `R: AsyncBufRead + Unpin + Send + 'static`, `W: AsyncWrite + Unpin + Send + 'static`.
    - `pub async fn serve_stdin(cfg: McpConfig, socket_dir: PathBuf) -> Result<()>`.
  - `src/mcp/session.rs`:
    - `pub struct McpSession { cfg: McpConfig, socket_dir: PathBuf, lock: Option<SessionLock>, driver: Option<BrowserDriver>, snapshot_count: usize }` with `pub fn new(cfg: McpConfig, socket_dir: PathBuf) -> Self`; `impl ToolExecutor for McpSession` returns `ToolOutcome::error(...)` until Task 3 wires tools.
  - CLI: `browser-agent mcp --help` exits 0; first arg `mcp` bypasses `Cli`/`.env` LLM requirement.

- [ ] **Step 1: Write failing protocol tests and stdio tests**

Protocol unit tests:
- `initialize_negotiates_supported_version_or_latest`: requested `2025-03-26` echoes it; `1999-01-01` returns `2025-06-18`; result has `capabilities.tools.listChanged == false` and `serverInfo.name == "browser-agent"`.
- `notifications_are_parsed_without_an_id`: `notifications/initialized` and `notifications/cancelled` parse as `Notification`.
- `malformed_json_and_bad_shape_are_protocol_errors`: garbage → `Invalid` response `error.code == -32700`, `id == null`; JSON array/string → `-32600`.
- `tools_definition_lists_exact_18_names_and_object_schemas`: assert exact sorted names from Global Constraints and every schema has `type == "object"`.

Stdio tests in `src/mcp/mod.rs` with a `FakeExecutor`:
- `mcp_session_handles_initialize_list_ping_and_tool_call`: spawn `serve` over `tokio::io::duplex(65536)`, send initialize, tools/list, ping, tools/call; assert responses and result content.
- `unknown_method_and_invalid_json_do_not_kill_the_server`: send unknown method → `-32601`, then ping still answered.
- `ping_is_answered_while_a_slow_tool_call_runs`: `BlockingExecutor` notifies `started`, waits on `release`; send slow `tools/call` id 2, wait for `started`, send `ping` id 3, assert response id 3 arrives under 500ms before releasing slow call; release; response id 2 arrives.

CLI test in `tests/cli.rs`:
- `mcp_handshake_and_tools_list_need_no_api_key_or_daemon`: spawn binary with args `["mcp"]`, `env_remove("DEEPSEEK_API_KEY")`, temp `HOME`/`AGENT_BROWSER_SOCKET_DIR`, `BG_BINARY` pointing to `manifest_dir/bin/agent-browser` (file need not run); write `initialize`, `notifications/initialized`, `tools/list` lines, close stdin; assert exit 0, stdout every line parses JSON, exactly 2 responses, tools list has 18 tools.

- [ ] **Step 2: Run tests to see them fail**

Run: `cargo test mcp --quiet` and `cargo test --test cli mcp_handshake -- --exact`
Expected: unresolved modules/commands fail.

- [ ] **Step 3: Implement protocol, schemas, server loop, and main dispatch**

`serve` architecture: spawn stdout writer task draining `mpsc::channel<Value>` and flushing each line; spawn worker task owning `executor` and receiving `ToolCall { id, name, arguments }` over an mpsc channel, replying on the same `out_tx`. Main loop reads lines from `reader.lines()` sequentially, skips empty lines, handles `initialize`/`ping`/`tools/list` immediately, sends `tools/call` to worker, responds `-32602` if params/name not a string or arguments not an object, logs `notifications/cancelled` and ignores all notifications, writes protocol errors via `out_tx`, and on EOF aborts worker, drops `out_tx`, awaits writer join, returns `Ok(())`.

`tools/call` response: `ToolOutcome::into_result()` → `{"content":[...], "isError": true?}` (omit `isError` when false). Tool params for `tools/call` are `{"name": "...", "arguments": {...}}`; arguments default `{}`.

`src/main.rs`: before `Cli::parse()`, if `std::env::args().nth(1).as_deref() == Some("mcp")`, parse `McpCli::parse_from(["browser-agent mcp", ...rest...])`, call `effective_env()`, `init_tracing(cli.log_file.as_deref())?`, `resolve_mcp_config(cli, &env)?`, `socket_dir(&env)`, `mcp::serve_stdin(cfg, socket_dir).await`. Errors still print stderr and exit 2; stdout remains empty.

`tool_definitions()` descriptions: each tool states required args and refs syntax `@eN` (accept `eN` too); interaction tools say they return updated page observation; `browser_wait_for` says exactly one condition, `timeout_ms` default 15000 max 60000, no bare ms wait; `browser_read` says selector is CSS only; `browser_storage_state` says names are restricted to `[A-Za-z0-9._-]+`.

- [ ] **Step 4: Run tests**

Run: `cargo test --quiet && cargo test --test cli --quiet`
Expected: all unit + CLI tests pass including new MCP tests.

- [ ] **Step 5: Commit**

```bash
git add src/lib.rs src/main.rs src/mcp tests/cli.rs
git commit -m "feat: add MCP stdio server skeleton and tool schemas"
```

---

### Task 3: Wire core browser tools with compact/delta observations

**Files:**
- Modify: `src/mcp/tools.rs`, `src/mcp/session.rs`
- Modify: `src/observation.rs` (add `render_for_mcp`, `format_tabs`)
- Modify: `src/llm.rs` (extract shared semantic validation)
- Test: unit tests in `src/mcp/tools.rs`, `src/mcp/session.rs`, `src/observation.rs`

**Interfaces:**
- Consumes: `Action`, `validate_actions` semantics, `Driver::observe/act`, `Observation`, `Outcome`, `BrowserDriver::capture_screenshot`, `ToolExecutor`, `ToolOutcome`.
- Produces:
  - `src/observation.rs`:
    - `pub fn render_for_mcp(&self, previous_snapshot: Option<usize>) -> String` (same compact output as `render_for_prompt`; labels say `snapshot N` instead of `step N`, e.g. `DOM: unchanged since snapshot 1; refs are still valid.` and `DOM CHANGE since snapshot 1: ...`).
    - `pub fn format_tabs(tabs: &[TabInfo]) -> String` (lines `  * [t1] Title — compact_url`, reuses existing TABS format).
  - `src/llm.rs`: `pub fn validate_action_semantics(action: &Action) -> Vec<String>` containing the ref-independent rules currently inside `validate_actions`; `validate_actions` keeps ref/tab-known checks and also appends these semantics.
  - `src/mcp/tools.rs`:
    - `pub enum DecodedCall { Action(Action), Snapshot { full: bool }, TabsList, Screenshot { full_page: bool }, Cookies(...), Storage(...), StorageState(...), Auth(...) }` (auth/state variants added in Task 4; Task 3 creates enum with core variants and returns `Err("tool ... is not implemented yet")` for the 4 auth tool names).
    - `pub fn decode_tool_call(name: &str, args: &Value) -> Result<DecodedCall, String>`
    - Validation helpers reject non-object args, unknown fields, wrong types, missing required fields; ref args must be non-empty; `browser_scroll.delta_y` numeric finite.
    - `browser_wait_for`: exactly one of `selector`/`text`/`text_gone`/`url`/`script`; `state` only with `selector`; same state set (`visible|hidden|attached|detached`), timeout `1..=60000`.
    - `browser_read.selector`: reject starting with `@` (message mentions CSS selector / omit selector for page text).
    - `browser_tabs`: `action` one of `list|new|switch|close`; `switch` requires `tab_id`; `new` accepts optional `url`; `close` accepts optional `tab_id`; reject `url` on non-new / `tab_id` where not applicable.
  - `src/mcp/session.rs`: `ensure_driver(&mut self) -> Result<&mut BrowserDriver>` acquires `SessionLock` on first use, calls `BrowserDriver::connect_with(&socket_dir, &cfg.browser, None)`, resets lock to `None` if connect fails; `call_tool` decodes first (invalid args → `ToolOutcome::error` without starting browser), then executes; any `Err` from driver drops `self.driver = None` and returns `is_error` saying next call reconnects/resets; failed `Outcome` returns `ToolOutcome::error(outcome.detail)`.
  - Observation output rules: interaction success text is `format!("{}\n\n{}", outcome.detail, observation)`; `force_full = outcome.url_changed || outcome.tab_changed`; `browser_snapshot{full}` renders `observe(full)`; `browser_read`/`browser_eval` return `outcome.detail` only; `browser_tabs action=list` returns `format_tabs(&observation.tabs)`; `browser_take_screenshot` returns text metadata + image block (`mimeType: "image/jpeg"`, base64) using temp path under `std::env::temp_dir().join("browser-agent-mcp")`, sequence/pid filename, file removed after read.

- [ ] **Step 1: Write failing tests**

`src/llm.rs` existing tests must still pass; add no duplicate-broken behavior. In `src/observation.rs`:
- `mcp_render_unchanged_references_previous_snapshot`: `obs_with(TreeDelta::Unchanged, ...) .render_for_mcp(Some(1))` contains `unchanged since snapshot 1` and not `step 1`.
- `render_for_mcp_diff_uses_snapshot_label_and_compact_lines`: `TreeDelta::Diff` output contains `DOM CHANGE since snapshot 2` and compacted line.
- `format_tabs_marks_active_tab_and_compacts_url`: active `* [t1] ...`, inactive space, long query shortened.

In `src/mcp/tools.rs`:
- `decode_maps_core_tools_to_expected_actions`: click `{"ref":"e12"}` → `Action::Click { element: "e12" }`; type `{"ref":"@e2","text":"x","submit":true}` → `TypeText enter true`; scroll delta_y; wait_for text; read with CSS; tabs actions mapping (`list` → `TabsList`, `switch` requires tab_id, `close` optional tab_id).
- `decode_rejects_unknown_fields_and_missing_required_args`: click `{}` error mentions `ref`; navigate with extra `typo` error mentions `typo`; press empty error.
- `decode_wait_for_requires_exactly_one_condition_and_state_with_selector`: 0/2 conditions fail; state without selector fails; timeout 0/60001 fail; state unknown fails.
- `decode_read_rejects_ref_selector_and_navigate_rejects_bad_scheme`: `@e1` error mentions CSS; `ftp://x` error mentions http;
- `decode_accepts_type_without_submit_and_rejects_look_finish_wait`: type submit false; `browser_look`/`browser_finish` unknown tool error.

In `src/mcp/session.rs`:
- `invalid_tool_args_do_not_start_browser_or_panic`: session pointing at nonexistent browser binary; `call_tool("browser_click", json!({}))` returns is_error and message mentions ref (not agent-browser).
- `browser_connect_failure_returns_tool_error`: valid `browser_snapshot {}` with missing binary; is_error text mentions agent-browser/install; server session not panicked.

- [ ] **Step 2: Run tests to see failure**

Run: `cargo test mcp observation --quiet`
Expected: compile errors/missing functions or failing assertions.

- [ ] **Step 3: Implement observation helpers, shared validation, decode, and session tool execution**

Refactor `Observation::render_for_prompt` to share rendering with `render_for_mcp` (same compact lines, labels differ). In `validate_actions`, remove duplicated semantic checks into `validate_action_semantics` keeping exact error strings; call it from `validate_actions` and `decode_tool_call`.

Implement `decode_tool_call` with dedicated validation for all 14 core tools. For action tools, construct `Action` then run `validate_action_semantics(&action)` and return errors joined by `; `. Implement `McpSession::ensure_driver`, observation helper:
```rust
async fn observe_text(&mut self, force_full: bool) -> Result<String>
```
which calls `observe(force_full || self.snapshot_count == 0)`, renders with `render_for_mcp((!force_full && self.snapshot_count > 0).then_some(self.snapshot_count))`, increments `snapshot_count`, and returns text. Wait: `browser_snapshot {full:true}` should call `observe(true)` and render `render_for_mcp(None)` (full); default delta uses previous count when >0. `observe_text` must accept explicit full flag rather than forcing full when `force_full` false but snapshot_count==0 (daemon returns full anyway; pass `full` straight to `observe`, render prev only when !full and count>0; increment count). Use `self.driver = None` on `Err` from `act`, `observe`, `capture_screenshot`, or raw_calls.

Screenshot: create file path under temp screenshot dir; call `capture_screenshot`; on error drop driver semantics? screenshot error from daemon transport or daemon failure; keep simpler: browser driver method returns anyhow, on Err drop driver only if transport? Follow same rule: any Err drops driver (safe, reconnect/reset next call); return error text.

- [ ] **Step 4: Run tests**

Run: `cargo test --quiet`
Expected: all unit config/protocol/observation/tools/session tests and CLI tests pass.

- [ ] **Step 5: Commit**

```bash
git add src/observation.rs src/llm.rs src/mcp/tools.rs src/mcp/session.rs
git commit -m "feat: wire core MCP browser tools with compact delta observations"
```

---

### Task 4: Auth, cookies, storage, storage-state, and auth-vault tools

**Files:**
- Modify: `src/mcp/tools.rs`, `src/mcp/session.rs`
- Modify: `docs/wire.md` (append measured cookie/storage/state/auth envelopes)
- Test: unit tests in `src/mcp/tools.rs`, `src/mcp/session.rs`

**Interfaces:**
- Consumes: `McpSession::ensure_driver`, existing `BrowserDriver::raw_call`, daemon wire actions measured in Step 1, `McpConfig.storage_state`, `McpConfig.state_dir`, `ToolOutcome`.
- Produces:
  - `DecodedCall` variants with exact data:
    - `Cookies(CookieOp)` where `pub enum CookieOp { Get, Set { cookie: Value }, Clear }`
    - `Storage(StorageOp)` where `pub enum StorageOp { Get { kind: String, key: Option<String> }, Set { kind: String, key: String, value: String }, Clear { kind: String } }`
    - `StorageState(StateOp)` where `pub enum StateOp { Save { name: String }, Load { name: String }, List, Show { name: String } }`
    - `Auth(AuthOp)` where `pub enum AuthOp { List, Show { name: String }, Login { name: String, url: Option<String>, no_navigate: bool }, Delete { name: String } }`
  - `pub fn validate_state_name(name: &str) -> Result<(), String>` and `pub fn state_file_path(state_dir: &Path, name: &str) -> Result<PathBuf, String>` (strict `[A-Za-z0-9._-]+`, no `..`, append `.json` if missing; reject empty/long >128).
  - `pub fn state_summary(json: &Value) -> Result<String, String>`: requires object; reports cookie count, origin count, cookie names+domains and origin strings only, never values.
  - `McpSession::ensure_driver` after `connect_with` (which resets tabs to `about:blank`) applies `storage_state`: `driver.raw_call("state_load", json!({"path": path_str}))`; non-success or transport error fails ensure_driver (lock released on failure) so first tool call returns `isError`.
  - Wire envelopes measured before coding (append to `docs/wire.md`):
    - `cookies_set {"cookies":[{"name","value","url"|"domain", optional "path","httpOnly","secure","sameSite","expires"}]}` → `data.set:true`
    - `cookies_get {}` → `data.cookies: [...]`
    - `cookies_clear {}` → `data.cleared:true`
    - `storage_set {"type":"local"|"session","key","value"}` → `data.set:true`
    - `storage_get {"type":"local"|"session"}` → `data.data:{...}`; with `"key"` → `data.value`
    - `storage_clear {"type":"local"|"session"}` → `data.cleared:true`
    - `state_save {"path"}` → `data.saved:true`; `state_load {"path"}` → `data.loaded:true`, `data.skippedOrigins`
    - `auth_list {}` → `data.profiles`; `auth_show {"name"}` → profile metadata no password; `auth_delete {"name"}` → success; probe `auth_login` envelope (`name`, optional `url`, `noNavigate`) via proxy if using socket; otherwise run one-shot CLI `agent-browser --session <session> auth login <name> [--url <url>] [--no-navigate] --json` and propagate exit/stdout/stderr error.
  - Tool semantics:
    - `browser_cookies`: get returns JSON pretty list of cookies; set returns `cookies set ok`; clear returns `cookies cleared`. `set` requires non-empty name and `value` string (empty allowed), optional url/domain/path/http_only/secure/same_site/expires; map snake_case to daemon camelCase; same_site accepts `Strict|Lax|None`; reject unknown fields (get/clear allow only `action`).
    - `browser_storage`: `kind` optional default `local`; get with key returns value text, without key returns pretty JSON map; set returns `storage set ok`; clear returns `storage cleared`.
    - `browser_storage_state`: `save` creates `--state-dir` if needed, calls daemon `state_save` with path, chmods `0600` on Unix, returns `state saved: <name>`; `load` calls daemon `state_load`, returns `state loaded: <name>` (+ skipped origins count if any); `list` lists `*.json` names sorted or `no saved states`; `show` reads JSON, returns `state_summary` (never dump values).
    - `browser_auth`: list/show/login/delete; list returns profiles lines; show returns metadata without secrets; delete/ login propagate daemon/CLI errors as `isError`; never include password args.
  - Logging: only tool name/action/kind/name/count; never cookie values, storage values, or state JSON.

- [ ] **Step 1: Measure remaining wire envelopes with proxy and append to `docs/wire.md`**

Use temp socket dir/session plus `spike/proxy.py` (copy `config/engine/pid/stream/target/version` files to the proxy session name before starting proxy; navigate to a local HTTP fixture for storage commands). Capture and append exact request/response shapes for `storage_get/set/clear`, `cookies_get/set/clear`, `state_save/load`, `auth_list/show/delete` and try `auth_login` with a missing profile to see field names. Remove temp session/dir after probe.

- [ ] **Step 2: Write failing tests**

In `src/mcp/tools.rs`:
- `decode_cookies_validates_action_fields_and_maps_properties`: set maps `http_only`→`httpOnly`, `same_site`→`sameSite`, builds `{name,value,url}`; get with extra field fails; missing name/value fails; invalid same_site fails.
- `decode_storage_defaults_to_local_and_requires_key_value_for_set`: get `{}` → kind local key None; set missing value fails; action invalid fails; unknown field fails.
- `decode_storage_state_validates_names_and_actions`: `save` with `../x` and `a/b` and `..` fails; names with letters digits `._-` accepted; save/load/show require name, list rejects name/extra; path resolves `<dir>/<name>.json`.
- `decode_auth_actions_and_no_password_field`: allowed fields action/name/url/no_navigate; password field rejected; show/delete require name; login allows url/no_navigate; list rejects extra fields.
- `state_summary_reports_metadata_without_cookie_values`: fixture JSON with cookie value `"secret-token"`; output contains cookie name/domain and origin, not `"secret-token"`.

In `src/mcp/session.rs` (no Chrome needed):
- `browser_cookies_does_not_echo_invalid_secret_values_in_errors`: set missing name error does not contain provided cookie value (use "topsecret").
- `invalid_storage_state_name_returns_error_before_starting_browser`: call `browser_storage_state` with `../x`, session with missing binary; error mentions name invalid, not browser binary (validation happens before ensure_driver).

- [ ] **Step 3: Implement decode + session handlers**

Add variant types and decode arms; update `tool_definitions` descriptions for auth tools if needed. Implement handlers using `raw_call` with measured envelopes; validate action-specific fields before `ensure_driver`. For state file operations: `save` verify state_dir create_dir_all; call daemon; then `#[cfg(unix)] std::fs::set_permissions(path, PermissionsExt::from_mode(0o600))`; `show` read file and parse; `load` check file exists and readable first (error mentions name/path without content) then daemon call. For `--storage-state` apply in `ensure_driver` after connect; invalid/missing file returns error from `ensure_driver` and `call_tool` returns `isError`. Use `raw_call` for all daemon actions; drop driver on `Err` transport; return `isError` on reply failure with `reply.error_text()`. Implement `browser_auth`: use wire `auth_list`/`auth_show`/`auth_delete`; for `login` probe envelope first—if wire works use it; otherwise one-shot `std::process::Command`/`tokio::process::Command` running configured `browser_bin` with `--session`, `auth`, `login`, name, optional `--url`/`--no-navigate`, `--json` and env `AGENT_BROWSER_SOCKET_DIR`; include stderr in error, never args password.

- [ ] **Step 4: Run tests**

Run: `cargo test --quiet`
Expected: all unit + CLI tests pass.

- [ ] **Step 5: Commit**

```bash
git add docs/wire.md src/mcp/tools.rs src/mcp/session.rs
git commit -m "feat: add MCP auth, cookie, storage, and state tools"
```

---

### Task 5: Gated end-to-end tests and documentation

**Files:**
- Create: `tests/mcp_e2e.rs`
- Modify: `README.md`
- Test: `tests/mcp_e2e.rs` (ignored unless `BROWSER_AGENT_E2E=1`), `tests/cli.rs`

**Interfaces:**
- Consumes: binary `browser-agent mcp`, existing daemon `bin/agent-browser`, fixture files, `AGENT_BROWSER_SOCKET_DIR`, `BG_BINARY`, `BG_CHROME`, `BROWSER_AGENT_E2E=1`.
- Produces: MCP e2e helper `McpChild` (spawn `browser-agent mcp --session <unique> [--storage-state <path>] --log-file <file>`), JSON-line `call(id, method, params) -> Value`, `notify(method, params)`, `tool(name, args) -> (String, bool, Vec<Value>)` (text, is_error, content blocks); tiny `FixtureServer` on `127.0.0.1:0` serving `tests/fixtures/*` over HTTP so cookies/localStorage work.

- [ ] **Step 1: Write gated e2e tests**

In `tests/mcp_e2e.rs` (all tests `#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]`, each unique temp socket dir/session via tempfile):
- `mcp_core_browser_tools_work_on_fixtures`: initialize, tools/list has 18 tools; navigate HTTP form fixture → observation has URL and refs; extract ref of line containing "First name"/"Last name"/"Country"/"Submit" (find `@eN` token); fill Ada, fill Lovelace, select Japan, click Submit; `browser_read {}` contains `Hello Ada Lovelace from Japan`; `browser_snapshot {}` contains `unchanged since snapshot` (or compact diff); `browser_snapshot {"full":true}` contains `DOM (`; navigate async fixture, click `Load products` ref, `browser_wait_for {"text":"Catalog loaded","timeout_ms":5000}` returns ok and observation contains `Northwind Atlas`; `browser_take_screenshot {}` has image block with `mimeType == "image/jpeg"`, non-empty `data`, and `browser_eval {"script":"document.title"}` contains fixture title.
- `mcp_rejects_bad_args_without_killing_session`: `browser_click {}` returns isError mentions ref; next `browser_snapshot {}` works; stdout remained parseable JSON.
- `mcp_cookies_storage_state_and_persistence`: navigate HTTP fixture; `browser_cookies set {"name":"sid","value":"abc123","url":<fixture base>}` then get contains `sid`/`abc123` (value visible to caller), clear then get list empty; navigate fixture; `browser_storage set {"action":"set","key":"theme","value":"dark"}` then get key returns `dark`; `browser_storage_state {"action":"save","name":"e2e-auth"}` consumes `--state-dir` temp; file mode `0o600`; `show` contains counts/name and not value marker; `clear`/reload state load restores cookie/localStorage; test `load` after clear restores. Then close stdin (exit 0), start a new MCP process with same `--session` (no `--storage-state`), navigate same URL, verify cookie/localStorage persisted via `browser_cookies get` or `browser_eval`.
- `mcp_storage_state_flag_preloads_cookies_and_storage`: write Playwright-style state JSON `{"cookies":[{name:"pre", value:"loaded", domain:"127.0.0.1", path:"/", ...}], "origins":[{"origin":"http://127.0.0.1:<port>","localStorage":[{"name":"pref","value":"on"}]}]}`; start MCP with `--storage-state <file>`; navigate fixture; `browser_eval` checks `document.cookie` contains `pre=loaded` and `localStorage.getItem('pref') == 'on'`; invalid/missing `--storage-state` path makes first tool call isError mentioning storage state and subsequent valid tool call still isError until restart? Ensure error message. 
- `mcp_auth_vault_tools_list_show_delete`: create dummy auth profile via direct CLI `bin/agent-browser --session <mcp session> auth save e2e-profile --url <fixture base> --username Ada --password-stdin` (feed dummy stdin); through MCP `browser_auth list` contains `e2e-profile`; `show` metadata does not contain password; `delete` succeeds and list no longer has it.
- `mcp_handles_daemon_death_and_recovery`: after connect and navigate, externally run `bin/agent-browser --session <same> close` to kill daemon; next `browser_snapshot` returns isError (or auto reconnect failure; assert isError text mentions browser/daemon, server alive); next `browser_snapshot` after recovery works and returns full tree on `file://` fixture (baseline reset) — wait deterministic? Daemon close removes session; next call ensure_driver sees connection error? Our `call` inside daemon might reconnect fail -> Err -> drop driver -> returns isError; following call ensure_driver bootstrap + reset + works. Assert two-step behavior as designed.
- `mcp_wait_for_timeout_returns_tool_error`: `browser_wait_for {"text":"never appears","timeout_ms":200}` returns isError and server still answers `browser_snapshot` afterward.

Also in `tests/mcp_e2e.rs` ensure stdout lines parse; close/kill cleanup; remove temp state files.

- [ ] **Step 2: Run gated e2e tests**

Run: `BROWSER_AGENT_E2E=1 cargo test --test mcp_e2e -- --ignored --test-threads=1`
Expected: all pass. If daemon death test needs retry timing, wait/poll up to 3 calls for recovery; do not weaken assertions about isError + recovery + full snapshot baseline.

Also re-run existing e2e to ensure CLI unaffected:
`BROWSER_AGENT_E2E=1 cargo test --test e2e -- --ignored --test-threads=1`
Expected: 5 passed.

- [ ] **Step 3: Update README with MCP section**

Add section covering:
- `browser-agent mcp` stdio server, no LLM key needed, keeps CLI `--prompt` unchanged.
- Client config example:
```json
{"mcpServers":{"browser-agent":{"command":"/path/to/browser-agent","args":["mcp","--session","browser-agent-mcp"]}}}
```
and `claude mcp add browser-agent -- /path/to/browser-agent mcp --session browser-agent-mcp`.
- Flags table: `--session`, `--headed`, `--agent-browser`, `--chrome`, `--log-file`, `--storage-state`, `--state-dir`; session default `browser-agent-mcp`; using `--session browser-agent` shares CLI login; profile persists across restarts and daemon keeps running after MCP exit.
- Tools summary (14 browser + 4 auth/cookie/state) and note interaction tools return compact/delta observations; screenshot returns image content.
- Auth examples: `--storage-state auth.json`, `browser_cookies`, `browser_storage`, `browser_storage_state`, `browser_auth` (profiles created with CLI `agent-browser auth save ... --password-stdin`; MCP never accepts passwords).
- Environment/security notes: state dir default, `0600`, no secrets in logs, session lock conflict if same session used concurrently.

- [ ] **Step 4: Run CLI/unit tests and check docs**

Run: `cargo test --quiet && cargo test --test cli --quiet`
Expected: all pass. Verify `README.md` commands/flags match actual `--help`.

- [ ] **Step 5: Commit**

```bash
git add tests/mcp_e2e.rs tests/cli.rs README.md
git commit -m "test: cover MCP server end-to-end and document setup"
```

---

### Task 6: Benchmark MCP vs Playwright MCP, document results, push

**Files:**
- Modify: `bench/mcp_agent.py` (or add `bench/mcp_compare.py`; keep existing usage working)
- Modify: `docs/bench-vs-playwright-mcp.md` (append MCP section)
- Modify: `bench/README.md` (document new flags)
- Test: run benchmark commands; `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test`

**Interfaces:**
- Consumes: built `target/release/browser-agent`, `bin/agent-browser`, `@playwright/mcp` via npx, `tests/fixtures/*`, `/tmp/opencode/bench/clone_t2d_auth.sh` (if present), same `DEEPSEEK_*` env/.env.
- Produces: `bench/mcp_agent.py` supporting `--target playwright|browser-agent` (default playwright for backward compatibility), `--session`, `--storage-state`; prints target label, steps, prompt/completion tokens, wall time, tool time, answer; separate system prompt/tool allowlist per target using our exact tool names/schemas; for browser-agent target spawn `target/release/browser-agent mcp --session <session> [--storage-state ...]` over stdio with `AGENT_BROWSER_SOCKET_DIR` and `BG_BINARY` from env; for talk2data return correct answers (same task text as previous rounds: Analysis CD3E + legend; Studies GSE153075).

- [ ] **Step 1: Extend the Python harness**

Modify `bench/mcp_agent.py` with argparse keeping positional `task url`, optional `--target` (default `playwright`), `--session`, `--storage-state`. Add `SYSTEM_OURS` prompt with exact browser-agent MCP tools/args (`browser_navigate`, `browser_snapshot`, `browser_click {ref}`, `browser_fill {ref,text}`, `browser_type {ref,text,submit?}`, `browser_select {ref,value}`, `browser_press {key}`, `browser_scroll {delta_y}`, `browser_read {selector?}`, `browser_eval {script}`, `browser_tabs {action,...}`, `browser_wait_for {text|text_gone|selector|url|script,timeout_ms?}`, `browser_take_screenshot`, `browser_navigate_back`); allowed list per target; `Mcp` accepts command list, attaches `--headless --isolated` + `MCP_ARGS` for Playwright and MCP flags for browser-agent; `--storage-state` maps to Playwright `--storage-state=<file>` and ours `--storage-state <file>`; for browser-agent ensure unique session and close it after run via `bin/agent-browser --session ... close` (cleanup, not part of timed benchmark). Output includes `target: ...`, steps, prompt/completion tokens, wall, tool time, answer, and pass/fail (e.g. answer contains expected marker optional env `BENCH_EXPECT`).
Unit-check harness with `--help` and a quick local fixture run for both targets before real-site runs.

- [ ] **Step 2: Build release and run local fixture comparisons**

Run `cargo build --release`; start fixture HTTP server if needed (`python3 -m http.server 8899 --bind 127.0.0.1 --directory tests/fixtures` from repo root in background, check curl first). For each fixture task (`form`, `async`, `reports`) run:
- `python3 bench/mcp_agent.py "<task>" "<fixture url>" --target playwright`
- `python3 bench/mcp_agent.py "<task>" "<fixture url>" --target browser-agent --session mcp_bench_<name>`
Record target, steps, prompt/completion tokens, wall, tool time, answer correctness. Repeat a second time if any difference is within noise or a run fails; fix product bugs found before continuing.

- [ ] **Step 3: Run talk2data comparisons if auth clone works**

Before each run: close all `/tmp/opencode/bench/sock/*.sock` sessions; remove old `/tmp/opencode/bench/t2d-auth.json`; run `/tmp/opencode/bench/clone_t2d_auth.sh /tmp/opencode/bench/t2d-auth.json`; never run Playwright and browser-agent concurrently.
Run Analysis task (exact earlier task text: login ready, dismiss popup/tour/tooltip, open Analysis, add CD3E via Add genes, Escape, wait dot plot, answer gene + Average expression legend) with `--storage-state /tmp/opencode/bench/t2d-auth.json` for both `--target playwright` and `--target browser-agent --session mcp_t2d_ours`; then clone fresh and run Studies task (GSE153075 title) for both. Capture metrics and correctness (Analysis expected mentions CD3E and Average expression ~0–1.54; Studies expected title `Co-emergence of cardiac and gut tissues promotes cardiomyocyte maturation within human iPSC-derived organoids`). If clone script unavailable/auth fails, report clearly and benchmark only fixtures.
Cleanup: close all sessions, delete `/tmp/opencode/bench/t2d-auth.json`, ensure no playwright/chromium leftovers, note user may need re-sign-in if cookie clone touched auth? (clone doesn't modify real Chrome, but still clean).

- [ ] **Step 4: Document benchmark results**

Append section to `docs/bench-vs-playwright-mcp.md` with methodology (same external LLM loop/model, same tasks, message-batch comparison, per-run metrics), tables for fixtures + real-site, caveats about LLM latency variance, and conclusions about MCP latency/tokens vs Playwright MCP. Update `bench/README.md` with new `--target`/`--session`/`--storage-state` usage.

- [ ] **Step 5: Full verification and cleanup**

Run:
- `cargo fmt --check` (or run `cargo fmt` first if needed)
- `cargo clippy --all-targets -- -D warnings` (match existing clippy clean status; if existing warnings unrelated, note and fix only new)
- `cargo test --quiet`
- `cargo test --test cli --quiet`
- `BROWSER_AGENT_E2E=1 cargo test --test e2e --test mcp_e2e -- --ignored --test-threads=1`
- `git status --short` and `git diff --stat`; grep staged files for secrets.
Expected: all checks pass; no untracked temp/cookie/state files; worktree contains only intended code/docs/bench changes.

- [ ] **Step 6: Commit and push**

```bash
git add docs/superpowers/specs/2026-12-16-mcp-server-design.md docs/superpowers/plans/2026-12-16-mcp-server.md docs/bench-vs-playwright-mcp.md bench/README.md bench/mcp_agent.py src tests
git commit -m "feat: add MCP server with auth support and compare against Playwright MCP"
git push origin main
```

Verify `git status -sb` shows `## main...origin/main` with no ahead/behind/untracked files.

---

## Self-Review

- **Spec coverage:** CLI preserved (Task 1/2/5), 14 browser tools + 4 auth/cookie/state tools (Tasks 3/4), lazy connect + ping concurrency + daemon-death recovery (Tasks 2/3), persistent session + `--storage-state` + `--state-dir` + cookies/storage/state/auth (Task 4), state name safety + secret logging rules (Task 4), e2e/persistence/error tests (Task 5), benchmark vs Playwright MCP + docs + commit/push (Task 6). No missing spec sections.
- **Type consistency:** `BrowserConfig`/`McpConfig`/`McpCli` signatures used consistently across Tasks 1–4; `ToolExecutor::call_tool(name: &str, args: Value) -> ToolOutcome` consistent; `DecodedCall` variants introduced Task 3 and extended Task 4; `render_for_mcp(Option<usize>)`, `format_tabs(&[TabInfo])`, `raw_call(&str, Value)`, `capture_screenshot(&Path, bool)` defined once and reused.
- **Review Focus tests:** malformed/notification (Task 2), bad args/path traversal/secret errors (Tasks 3/4), lazy/no-daemon + daemon death recovery (Tasks 2/5), ping during slow tool (Task 2), storage-state missing/invalid + persistence + cleanup (Tasks 4/5).
