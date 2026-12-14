# browser-agent v2 (vỏ DeepSeek trên agent-browser) — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Thay toàn bộ core CDP tự viết bằng client nói trực tiếp daemon socket của `agent-browser`, bọc vòng agent DeepSeek ở ngoài + action `look` đưa ảnh cho model eyes.

**Architecture:** Một binary Rust. `daemon.rs` giữ một kết nối Unix socket tới daemon `agent-browser` (JSON-line, không spawn mỗi action), `agent.rs` chạy vòng observe→think→act với observation là `snapshot` (delta mặc định, model tự xin full), `eyes.rs` chụp ảnh vào `/dev/shm` rồi gửi model eyes, `llm.rs` gọi DeepSeek. stdout chỉ in `final_answer`.

**Tech Stack:** Rust 1.93, tokio (net/unix), serde/serde_json, reqwest (rustls), clap 4, tracing, base64, fs2 (flock), async-trait, dotenvy. Binary ngoài: `agent-browser` **v0.45.0** (release, Apache-2.0) chạy với `/usr/bin/google-chrome`.

**Spec:** `docs/superpowers/specs/2026-12-14-agent-browser-wrapper-design.md`

## Global Constraints

- `agent-browser` **pin v0.45.0**; tải từ GitHub release (`agent-browser-linux-x64`, `linux-arm64`, `darwin-arm64`); **không npm, không Node**.
- Chrome: `/usr/bin/google-chrome` qua `--executable-path` (hoặc `AGENT_BROWSER_EXECUTABLE_PATH`).
- Session cố định, mặc định `BG_SESSION=browser-agent`; daemon **không** bị `close` khi kết thúc run.
- Không spawn process cho từng action; mọi action đi qua 1 connection socket đang mở.
- stdout chỉ chứa `final_answer`; mọi log ra stderr hoặc `--log-file`; fail ⇒ stdout rỗng + **exit 2**.
- `look`: ≤ 6 lần/run, ≤ 1 lần/step, ảnh ghi vào `/dev/shm/browser-agent/`, ảnh **không** nằm trong history.
- History: giữ toàn bộ, van an toàn 180 000 ký tự.
- Không có attach mode (`CDP_URL`). Muốn nhìn thấy browser: `--headed`.
- Ngôn ngữ: code/comment/commit message **tiếng Anh**; docs/README **tiếng Việt**.

## Review Focus

Năm nhóm đầu vào dễ làm hỏng chương trình mà spec không nói rõ — mỗi dòng có test ở task tương ứng:

1. **Không có daemon / socket file cũ** (daemon đã chết nhưng `.sock` còn): phải bootstrap hoặc exit 2 kèm hướng dẫn trong ≤10 s, tuyệt đối không treo. → Task 3.
2. **Hai run cùng session**: run thứ hai exit 2 ngay, không click xen kẽ. → Task 3.
3. **`snapshot` trả `unchanged` hoặc rỗng** (trang trắng, iframe, chưa load): prompt vẫn dựng được, model không nhận danh sách ref rỗng mà không có lời giải thích. → Task 5.
4. **Screenshot quá lớn / model eyes từ chối ảnh**: `look` bị tắt cho phần còn lại của run, task vẫn chạy tiếp bằng DOM. → Task 7.
5. **Tab bị đóng giữa chừng (`tab_gone`)**: batch dừng, agent thấy lỗi và tự snapshot lại, không click tiếp vào ref cũ. → Task 6.

---

### Task 1: Spike — chốt wire protocol và số đo

**Files:**
- Create: `bin/` (tải binary), `spike/fake_daemon.py`, `spike/latency.rs`, `docs/wire.md`

**Interfaces:**
- Produces: `docs/wire.md` chứa envelope **thật** của từng command (`open`, `snapshot`, `click`, `fill`, `type`, `press`, `select`, `scroll`, `back`, `tab`, `screenshot`, `read`, `eval`, `wait`, `get`, `close`) + bảng latency p50/p90 của `snapshot`, `click`, `screenshot`. Task 3–8 đọc file này thay vì đoán.

- [ ] **Step 1: Tải và kiểm tra binary**

```bash
mkdir -p bin && curl -fsSL -o /tmp/ab.tgz \
  https://github.com/vercel-labs/agent-browser/releases/download/v0.45.0/agent-browser-linux-x64 \
  && chmod +x /tmp/ab.tgz && mv /tmp/ab.tgz bin/agent-browser
bin/agent-browser --version    # expect: 0.45.0
```

- [ ] **Step 2: Bắt request bằng fake daemon**

`spike/fake_daemon.py`: listen Unix socket tại `<dir>/<session>.sock`, mỗi dòng nhận được in ra stdout và trả `{"success":true,"data":{}}\n`.

```bash
python3 spike/fake_daemon.py /tmp/spike default &
AGENT_BROWSER_SOCKET_DIR=/tmp/spike bin/agent-browser --session default click '@e1' \
  | tee /tmp/spike/click.txt
```

Lặp cho từng command ở danh sách trên. Ghi lại **nguyên văn** JSON request của mỗi command (gồm cả cách nó gửi `session`).

- [ ] **Step 3: Chạy daemon thật và đo latency**

```bash
bin/agent-browser --session spike --executable-path /usr/bin/google-chrome open about:blank
```

`spike/latency.rs` (chạy bằng `cargo script`/`rustc` tạm, không nằm trong repo cuối): connect `<socket_dir>/spike.sock`, gửi 200 lần `{"action":"snapshot",...}` + đọc 200 ảnh `screenshot`, in p50/p90 ms.

- [ ] **Step 4: Viết `docs/wire.md`**

Ghi: envelope từng action, shape của `data` (đặc biệt `snapshot` có trả `url`/`title`/`tabs` không; `tree` là mảng hay chuỗi; `treeChange` gồm gì), payload `batch` (nếu có), latency đo được, và **quyết định**: có cần request phụ cho url/tabs không (nếu cần ⇒ dùng `batch`, ghi rõ envelope của nó).

- [ ] **Step 5: Commit**

```bash
git add docs/wire.md spike/
git commit -m "chore: pin agent-browser v0.45.0 and document its daemon wire protocol"
```

---

### Task 2: Reset repo + skeleton + config

**Files:**
- Delete: `src/browser.rs`, `src/som.js`, `src/vision.rs`, `src/lib.rs`, `examples/*.rs`, `tests/browser_flow.rs`, `Cargo.lock`
- Create: `Cargo.toml`, `src/main.rs`, `src/config.rs`, `install.sh`, `.gitignore`
- Test: `src/config.rs` (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces:
  - `struct Config { prompt: String, max_steps: usize, timeout: Duration, headed: bool, look_enabled: bool, log_file: Option<PathBuf>, session: String, browser_bin: PathBuf, chrome: PathBuf, brain: LlmEndpoint, eyes: LlmEndpoint, screenshot_dir: PathBuf }`
  - `struct LlmEndpoint { base_url: String, api_key: String, model: String }`
  - `fn Config::from_cli(cli: Cli, env: EnvMap) -> Result<Config>` (thuần, test được), `fn Config::resolve_bin(candidates: &[PathBuf]) -> Option<PathBuf>`
  - `const SESSION_DEFAULT: &str = "browser-agent"`

- [ ] **Step 1: Xoá code v1 và scaffold**

```bash
git rm -q src/browser.rs src/som.js src/vision.rs src/lib.rs examples/smoke.rs \
  examples/vision_probe.rs examples/login_probe.rs examples/proto_bench.rs \
  tests/browser_flow.rs Cargo.lock
```

`Cargo.toml`: `[[bin]] name = "browser-agent"`, deps ở Tech Stack. `src/main.rs` chỉ khai báo module + `fn main` gọi `run()` (unimplemented!() ở task này).

- [ ] **Step 2: Viết test config thất bại**

```rust
#[test]
fn look_defaults_to_on_and_can_be_disabled() {
    let cfg = Config::from_cli(Cli::default_stub(), env_with(&[])).unwrap();
    assert!(cfg.look_enabled);
    let cfg = Config::from_cli(Cli{ look: Some(false), ..Cli::default_stub() }, env_with(&[])).unwrap();
    assert!(!cfg.look_enabled);
}

#[test]
fn eyes_fall_back_to_brain_settings() {
    let env = env_with(&[("DEEPSEEK_MODEL","m1"),("DEEPSEEK_API_KEY","k"),("DEEPSEEK_BASE_URL","u")]);
    let cfg = Config::from_cli(Cli::default_stub(), env).unwrap();
    assert_eq!(cfg.eyes.model, "m1");
}

#[test]
fn missing_api_key_is_an_error() {
    assert!(Config::from_cli(Cli::default_stub(), env_with(&[])).is_err());
}

#[test]
fn binary_lookup_prefers_env_then_local_bin_then_path() { /* 3 asserts theo thứ tự §5.1 */ }
```

- [ ] **Step 3: Chạy test để thấy fail**

Run: `cargo test config::tests -q`
Expected: FAIL (`from_cli` chưa có / `unimplemented`).

- [ ] **Step 4: Implement `src/config.rs`**

Thứ tự đọc: flag → env → `./.env` (đi lên) → `~/.config/browser-agent/.env` (dùng `dotenvy::from_path`). `resolve_bin`: `--agent-browser` → `BG_BINARY` → `./bin/agent-browser` → `PATH` (dò `which` bằng `std::env::split_paths`).

- [ ] **Step 5: `install.sh`**

Tải đúng asset theo `uname -s/-m`, đối chiếu sha256 (lấy từ GitHub release API), ghi vào `bin/`, `chmod +x`, in version. `set -euo pipefail`.

- [ ] **Step 6: Chạy test + commit**

Run: `cargo test config::tests -q` → PASS; `bash install.sh` → `bin/agent-browser --version` = 0.45.0.

```bash
git add -A && git commit -m "feat: scaffold v2 and load config from flags, env and .env files"
```

---

### Task 3: Daemon client (socket, bootstrap, lock)

**Files:**
- Create: `src/daemon.rs`
- Test: `src/daemon.rs` (`#[cfg(test)] mod tests`, dùng fake daemon bằng `tokio::net::UnixListener` trong `tempdir`)

**Interfaces:**
- Produces:
  - `pub struct DaemonReply { pub success: bool, pub data: Option<serde_json::Value>, pub error: Option<String>, pub code: Option<String>, pub warning: Option<String> }`
  - `pub struct DaemonClient { /* stream, next_id, session */ }`
  - `impl DaemonClient { pub async fn connect(cfg: &Config) -> Result<Self>; pub async fn call(&mut self, action: &str, extra: serde_json::Value) -> Result<DaemonReply>; }`
  - `pub fn socket_dir(env: &EnvMap) -> PathBuf` (thứ tự: `AGENT_BROWSER_SOCKET_DIR` → `$XDG_RUNTIME_DIR/agent-browser` → `~/.agent-browser` → tmp)
  - `pub struct SessionLock(File); impl SessionLock { pub fn acquire(dir: &Path, session: &str) -> Result<Self> }` (fs2 exclusive, non-blocking)

- [ ] **Step 1: Test socket_dir + lock**

```rust
#[test]
fn socket_dir_prefers_explicit_override() {
    let env = env_with(&[("AGENT_BROWSER_SOCKET_DIR","/tmp/x")]);
    assert_eq!(socket_dir(&env), PathBuf::from("/tmp/x"));
}

#[test]
fn second_lock_on_the_same_session_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    let _first = SessionLock::acquire(dir.path(), "s").unwrap();
    let err = SessionLock::acquire(dir.path(), "s").unwrap_err();
    assert!(format!("{err:#}").contains("another run"));
}
```

- [ ] **Step 2: Test call/response qua fake daemon**

```rust
#[tokio::test]
async fn call_sends_one_json_line_and_parses_the_reply() {
    let (mut client, seen) = spawn_fake_daemon(|req| json!({"success":true,"data":{"ok":1}})).await;
    let reply = client.call("snapshot", json!({"interactive":true})).await.unwrap();
    assert_eq!(reply.data.unwrap()["ok"], 1);
    let sent = seen.recv().await.unwrap();               // one line, valid JSON
    assert_eq!(sent["action"], "snapshot");
    assert!(sent["id"].is_string());
}

#[tokio::test]
async fn daemon_error_is_returned_not_panicked() {
    let (mut client, _) = spawn_fake_daemon(|_| json!({"success":false,"error":"stale ref","code":"stale_ref"})).await;
    let reply = client.call("click", json!({"selector":"@e9"})).await.unwrap();
    assert!(!reply.success);
    assert_eq!(reply.code.as_deref(), Some("stale_ref"));
}
```

- [ ] **Step 3: Chạy test để thấy fail** → `cargo test daemon::tests -q` FAIL.

- [ ] **Step 4: Implement**

Envelope theo `docs/wire.md`: `id` = `format!("{}-{}", std::process::id(), n)`, `action`, các field của `extra` được flatten. Đọc **đúng một dòng** mỗi request (`BufReader::read_line` + `tokio::time::timeout`, mặc định 30 s, riêng `snapshot`/`screenshot` 60 s). `connect`: thử socket → nếu `NotFound`/`ConnectionRefused` thì spawn `browser_bin --session S --executable-path CHROME open about:blank` (một lần), poll socket ≤ 100 × 100 ms, rồi connect; hết thời gian ⇒ `anyhow!` kèm "run `agent-browser doctor`".

- [ ] **Step 5: Test reconnect-sau-khi-daemon-chết**

```rust
#[tokio::test]
async fn read_timeout_is_reported_as_an_error_not_a_hang() {
    let (mut client, _) = spawn_fake_daemon(|_| { std::thread::sleep(Duration::from_secs(5)); json!({}) }).await;
    let err = client.call_with_timeout("snapshot", json!({}), Duration::from_millis(200)).await.unwrap_err();
    assert!(format!("{err:#}").contains("timed out"));
}
```

- [ ] **Step 6: Chạy toàn bộ + commit**

Run: `cargo test -q` → PASS.

```bash
git add -A && git commit -m "feat: daemon socket client with bootstrap, timeouts and session lock"
```

---

### Task 4: LLM client (DeepSeek chat + vision)

**Files:**
- Create: `src/llm.rs`
- Test: `src/llm.rs`

**Interfaces:**
- Produces:
  - `pub struct LlmClient { /* http, endpoint */ }`
  - `impl LlmClient { pub fn new(LlmEndpoint) -> Result<Self>; pub async fn chat_json(&self, messages: &[Value], max_tokens: u32) -> Result<(String, Stats)>; pub async fn chat_vision(&self, jpeg_b64: &str, prompt: &str, max_tokens: u32) -> Result<String>; }`
  - `pub struct Stats { pub latency: Duration, pub prompt_tokens: u64, pub completion_tokens: u64 }`
  - `pub fn parse_action_list(raw: &str) -> Result<Vec<Action>>` (tách fenced JSON, bỏ prose)
  - `pub fn validate_actions(actions: &[Action], refs: &HashSet<String>, tab_ids: &HashSet<u32>) -> Vec<String>`

- [ ] **Step 1: Test parse + validate**

```rust
#[test]
fn parses_a_json_object_wrapped_in_prose() {
    let raw = "here you go:\n{\"thought\":\"t\",\"actions\":[{\"action\":\"click\",\"ref\":\"@e1\"}]}\n";
    assert_eq!(parse_action_list(raw).unwrap().len(), 1);
}

#[test]
fn rejects_a_ref_that_is_not_in_the_snapshot() {
    let actions = parse_action_list("{\"thought\":\"t\",\"actions\":[{\"action\":\"click\",\"ref\":\"@e9\"}]}").unwrap();
    let problems = validate_actions(&actions, &HashSet::from(["@e1".to_string()]), &HashSet::from([1u32]));
    assert!(problems[0].contains("@e9"));
}

#[test]
fn rejects_closing_the_last_tab() {
    let actions = parse_action_list("{\"thought\":\"t\",\"actions\":[{\"action\":\"tab_close\"}]}").unwrap();
    assert!(validate_actions(&actions, &HashSet::new(), &HashSet::from([1u32]))[0].contains("last tab"));
}
```

- [ ] **Step 2: Chạy test để thấy fail** → FAIL.

- [ ] **Step 3: Implement parse/validate**

`Action` là enum serde `#[serde(tag = "action", rename_all = "snake_case")]`: `navigate{url}`, `snapshot{full:bool}`, `click{ref}`, `fill{ref,text}`, `type{ref,text,enter:bool}`, `press{key}`, `select{ref,value}`, `scroll{delta_y:f64}`, `back`, `wait{ms:u64}`, `read{selector:Option<String>}`, `eval{script}`, `tab_new{url:Option<String>}`, `tab_list`, `tab_switch{tab_id:u32}`, `tab_close{tab_id:Option<u32>}`, `look{question:String}`, `finish{final_answer:String}`.

- [ ] **Step 4: Test HTTP client bằng mock server**

```rust
#[tokio::test]
async fn chat_json_posts_messages_and_returns_content() {
    let (base, seen) = spawn_mock_chat(json!({"choices":[{"message":{"content":"{\"thought\":\"x\",\"actions\":[]}"}}],"usage":{"prompt_tokens":10,"completion_tokens":5}})).await;
    let (content, stats) = client(&base).chat_json(&[json!({"role":"user","content":"hi"})], 100).await.unwrap();
    assert!(content.contains("thought"));
    assert_eq!(stats.completion_tokens, 5);
    assert_eq!(seen.lock().unwrap()["model"], "test-model");
}
```

`chat_vision` gửi `content: [{"type":"text",...},{"type":"image_url","image_url":{"url":"data:image/jpeg;base64,..."}}]` — assert bằng mock rằng ảnh nằm đúng dạng `data:` và **không** có field `file`.

- [ ] **Step 5: Chạy test + commit** → PASS.

```bash
git add -A && git commit -m "feat: DeepSeek client with JSON parsing, action validation and vision calls"
```

---

### Task 5: Observation — delta, cache, render

**Files:**
- Create: `src/observation.rs`
- Test: `src/observation.rs`

**Interfaces:**
- Produces:
  - `pub enum TreeDelta { Unchanged, Hunk { start_line: usize, delete_count: usize, lines: Vec<String> }, Full(Vec<String>) }`
  - `pub struct Observation { pub url: String, pub title: String, pub tabs: Vec<TabInfo>, pub delta: TreeDelta, pub tree: Vec<String>, pub note: Option<String> }` (`tree` = bản đầy đủ sau khi áp delta)
  - `pub struct TabInfo { pub id: u32, pub title: String, pub url: String, pub active: bool }`
  - `impl Observation { pub fn parse(data: &Value, previous: &[String], force_full: bool) -> Result<Self>; pub fn render_for_prompt(&self, previous_prompt_step: Option<usize>) -> String }`

- [ ] **Step 1: Test áp hunk**

```rust
#[test]
fn applies_a_hunk_to_the_previous_tree() {
    let prev = vec!["- link \"A\" [ref=e1]".to_string(), "- link \"B\" [ref=e2]".to_string()];
    let delta = TreeDelta::Hunk { start_line: 1, delete_count: 1, lines: vec!["- link \"C\" [ref=e3]".to_string()] };
    assert_eq!(apply(&prev, &delta), vec!["- link \"A\" [ref=e1]".into(), "- link \"C\" [ref=e3]".into()]);
}

#[test]
fn unchanged_keeps_the_previous_tree() {
    assert_eq!(apply(&prev_fixture(), &TreeDelta::Unchanged), prev_fixture());
}
```

- [ ] **Step 2: Test render (5 nhóm Review Focus #3)**

```rust
#[test]
fn unchanged_tree_tells_the_model_refs_are_still_valid() {
    let obs = obs_with(TreeDelta::Unchanged, vec!["- link [ref=e1]".into()]);
    let text = obs.render_for_prompt(Some(4));
    assert!(text.contains("unchanged since step 4"));
    assert!(text.contains("refs are still valid"));
    assert!(!text.contains("DOM ("));
}

#[test]
fn empty_tree_is_explained_instead_of_rendered_as_nothing() {
    let obs = obs_with(TreeDelta::Full(vec![]), vec![]);
    let text = obs.render_for_prompt(None);
    assert!(text.contains("no interactive elements"));
    assert!(text.contains("use read"));
}

#[test]
fn tabs_block_marks_the_active_tab() {
    let text = obs_with(TreeDelta::Unchanged, tabs_fixture()).render_for_prompt(Some(1));
    assert!(text.contains("* [1] "), "active tab must be starred: {text}");
}
```

- [ ] **Step 3: Chạy test để thấy fail** → FAIL.

- [ ] **Step 4: Implement `apply` + `Observation::parse`**

`parse` lấy `data.tree`/`data.treeChange`/`data.url`/`data.title`/`data.tabs` theo `docs/wire.md`. Hunk áp lên `previous` (guard `start_line <= len`, `delete_count <= len - start_line`; sai ⇒ trả `Err` để agent xin full). `force_full` bỏ qua mọi delta. Nếu `data` thiếu `url`/`tabs` ⇒ `note = Some("url/tabs not in snapshot response")` để agent ghi log (không lỗi).

- [ ] **Step 5: Test guard + commit**

```rust
#[test]
fn out_of_range_hunk_is_an_error_not_a_silent_corruption() {
    let delta = TreeDelta::Hunk { start_line: 9, delete_count: 0, lines: vec!["x".into()] };
    assert!(Observation::parse(&json!({"treeChange":{"startLine":9,"deleteCount":0,"lines":["x"]}}), &[], false).is_err());
}
```

```bash
git add -A && git commit -m "feat: apply and render snapshot deltas with an explicit full-tree escape hatch"
```

---

### Task 6: Agent loop + browser driver

**Files:**
- Create: `src/agent.rs`, `src/prompt.rs`
- Test: `src/agent.rs`, `src/prompt.rs`

**Interfaces:**
- Consumes: `DaemonClient` (Task 3), `LlmClient`/`validate_actions` (Task 4), `Observation` (Task 5).
- Produces:
  - `#[async_trait] pub trait Driver: Send { async fn observe(&mut self, force_full: bool) -> Result<Observation>; async fn act(&mut self, action: &Action) -> Result<Outcome>; async fn look(&mut self, question: &str) -> Result<String>; async fn tabs(&mut self) -> Result<Vec<TabInfo>>; }`
  - `pub struct Outcome { pub detail: String, pub url_changed: bool, pub tab_changed: bool, pub failed: bool }`
  - `pub async fn run_agent(cfg: Config, driver: Box<dyn Driver>, brain: LlmClient) -> Result<String>`
  - `pub fn system_prompt() -> &'static str`, `pub fn build_user_prompt(...) -> String`

- [ ] **Step 1: Test batch safety + tab abort (Review Focus #5)**

```rust
#[tokio::test]
async fn a_failed_action_stops_the_batch_and_reports_it() {
    let driver = FakeDriver::new().fail_on("click").with_actions_json("[{\"action\":\"click\",\"ref\":\"@e1\"},{\"action\":\"click\",\"ref\":\"@e2\"}]");
    let answer = run_agent(cfg_one_step(), Box::new(driver.clone()), brain_returning(&driver)).await;
    assert_eq!(driver.calls(), vec!["click:@e1"]);            // @e2 never ran
    assert!(answer.is_err() || answer.unwrap().contains("click")); // error surfaced to the model
}

#[tokio::test]
async fn tab_gone_aborts_the_batch_and_forces_a_full_snapshot() {
    let driver = FakeDriver::new().act_error("click", "tab_gone").actions_json("[{\"action\":\"click\",\"ref\":\"@e1\"},{\"action\":\"click\",\"ref\":\"@e2\"}]");
    let _ = run_agent(cfg_one_step(), Box::new(driver.clone()), brain_returning(&driver)).await;
    assert_eq!(driver.calls(), vec!["click:@e1"]);
    assert!(driver.last_observe_was_full());
}
```

- [ ] **Step 2: Test vòng finish + retry JSON**

```rust
#[tokio::test]
async fn finishes_with_the_answer_only() {
    let answer = run_agent(cfg_one_step(), fake_with_finish("42"), brain_sequence(&["{\"thought\":\"t\",\"actions\":[{\"action\":\"finish\",\"final_answer\":\"42\"}]}"])).await.unwrap();
    assert_eq!(answer, "42");
}

#[tokio::test]
async fn one_bad_json_reply_gets_exactly_one_retry() {
    let brain = brain_sequence(&["not json", "{\"thought\":\"t\",\"actions\":[{\"action\":\"finish\",\"final_answer\":\"ok\"}]}"]);
    assert_eq!(run_agent(cfg_one_step(), fake_empty(), brain).await.unwrap(), "ok");
    assert_eq!(brain_calls(&brain), 2);
}
```

- [ ] **Step 3: Chạy test để thấy fail** → FAIL.

- [ ] **Step 4: Implement `run_agent`**

Một step: `observe(force_full)` → build prompt → `chat_json` → validate (1 retry kèm lỗi) → chạy từng action: dừng batch khi `failed`/`url_changed`/`tab_changed` (và set `force_full` cho step sau); `snapshot{full:true}` ⇒ bỏ qua act, đặt cờ full; `look` ⇒ `driver.look` (tính hạn mức). `finish` rỗng ⇒ lỗi. Hết `max_steps` ⇒ `Err` + lưu ảnh/tree cuối.

- [ ] **Step 5: `src/prompt.rs` — system prompt + user prompt**

System prompt chứa: danh sách action (kèm `snapshot {full:true}`), 3 luật delta ở spec §5, luật batch, luật `look` (khi nào dùng: ảnh/canvas/lỗi lạ), luật "không bịa số". Test: `assert!(system_prompt().contains("snapshot"))`, `assert!(system_prompt().contains("full:true"))`, và `build_user_prompt` không chứa từ "delta" khó hiểu mà có câu hướng dẫn áp hunk.

- [ ] **Step 6: Chạy test + commit** → PASS.

```bash
git add -A && git commit -m "feat: agent loop with batch safety, tab abort and model-gated full snapshots"
```

---

### Task 7: `look` + eyes

**Files:**
- Create: `src/eyes.rs`
- Modify: `src/agent.rs` (gọi eyes trong `Driver::look` impl thật ở `src/browser.rs`)
- Create: `src/browser.rs` (impl `Driver` trên `DaemonClient`)

**Interfaces:**
- Consumes: `LlmClient::chat_vision` (Task 4), `DaemonClient::call` (Task 3).
- Produces:
  - `pub struct Eyes { client: LlmClient, dir: PathBuf, used: u8, limit: u8, disabled: bool }`
  - `impl Eyes { pub fn new(cfg: &Config) -> Option<Self>; pub fn available(&self) -> bool; pub async fn look(&mut self, jpeg: &[u8], question: &str) -> Result<String>; }`
  - `pub struct BrowserDriver { daemon: DaemonClient, eyes: Option<Eyes>, screenshot_dir: PathBuf }` impl `Driver`.

- [ ] **Step 1: Test hạn mức + tắt khi lỗi (Review Focus #4)**

```rust
#[tokio::test]
async fn look_disables_itself_after_the_model_rejects_the_image() {
    let mut eyes = Eyes::test_with(Err(anyhow!("model does not support images")));
    assert!(eyes.look(b"\xFF\xD8\xFF", "what is this?").await.is_err());
    assert!(!eyes.available(), "look must be switched off for the rest of the run");
}

#[tokio::test]
async fn look_stops_after_six_calls() {
    let mut eyes = Eyes::test_with(Ok("ok".into()));
    for _ in 0..6 { eyes.look(b"\xFF\xD8\xFF", "q").await.unwrap(); }
    assert!(eyes.look(b"\xFF\xD8\xFF", "q").await.is_err());
}

#[test]
fn screenshot_path_is_on_tmpfs() {
    assert!(Eyes::screenshot_path("9").starts_with("/dev/shm/browser-agent/"));
}
```

- [ ] **Step 2: Chạy test để thấy fail** → FAIL.

- [ ] **Step 3: Implement `Eyes` + `BrowserDriver::look`**

`BrowserDriver::look`: `daemon.call("screenshot", json!({"format":"jpeg","quality":60,"path": "/dev/shm/browser-agent/look-<step>.jpg"}))` → đọc file (`std::fs::read`, ≤ 3 MB) → `eyes.look(bytes, question)` → trả text ≤ 600 ký tự. Không lưu ảnh vào history (chỉ text).

- [ ] **Step 4: Test `tab_gone` mapping + commit** → PASS.

```rust
#[test]
fn daemon_codes_map_to_agent_flags() {
    let o = Outcome::from_reply("click", DaemonReply{ success:false, error:Some("tab gone".into()), code:Some("tab_gone".into()), data:None, warning:None });
    assert!(o.failed && o.tab_changed);
}
```

```bash
git add -A && git commit -m "feat: look action streaming screenshots from tmpfs into the eyes model"
```

---

### Task 8: CLI, output contract, README

**Files:**
- Modify: `src/main.rs`
- Create: `tests/cli.rs` (integration, `#[ignore]` trừ khi `BROWSER_AGENT_E2E=1`)
- Modify: `README.md`, `.env.example`

**Interfaces:**
- Produces: `browser-agent --prompt/--max-steps/--timeout-secs/--headed/--look/--log-file/--agent-browser` chạy end-to-end; exit 0 với đáp án trên stdout, exit 2 với stdout rỗng.

- [ ] **Step 1: Test hợp đồng stdout/exit code bằng binary giả**

```rust
#[test]
fn failure_keeps_stdout_empty_and_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_browser-agent"))
        .args(["--prompt", "x"]).env("DEEPSEEK_API_KEY", "").env("BG_BINARY", "/nonexistent")
        .output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("agent-browser"));
}
```

- [ ] **Step 2: Chạy test để thấy fail** → FAIL (exit 0/unimplemented).

- [ ] **Step 3: Implement `main.rs`**

Handlers: `--log-file` (tracing writer = file), `--timeout-secs` (tokio timeout bọc `run_agent`), lỗi ⇒ `exit(2)` in `{err:#}` ra stderr, thành công ⇒ `println!("{answer}")`. Không log gì ra stdout.

- [ ] **Step 4: README**

Viết lại phần "Cách chạy" cho v2: `install.sh`, `.env` (DEEPSEEK_*, VISION_*, BG_*), giải thích `look`/`--headed`, bảng action, mục "vì sao bỏ core CDP cũ" (link spec), và mục giới hạn (không attach, không iframe/shadow DOM của agent-browser, pin v0.45.0).

- [ ] **Step 5: Chạy + commit** → PASS.

```bash
git add -A && git commit -m "feat: CLI entrypoint with the stdout-only contract and v2 docs"
```

---

### Task 9: E2E trên agent-browser thật

**Files:**
- Create: `tests/e2e.rs`
- Reuse: `tests/fixtures/form.html`, `tests/fixtures/long.html`, `tests/fixtures/tabs.html`, `tests/fixtures/popup.html`

**Interfaces:**
- Consumes: `BrowserDriver` (Task 7) + `DaemonClient::connect` (Task 3).

- [ ] **Step 1: Test click/fill/select/scroll/read**

```rust
#[tokio::test]
#[ignore = "needs BROWSER_AGENT_E2E=1 and a real agent-browser binary"]
async fn fills_the_form_fixture_and_reads_the_result() {
    // navigate → observe → fill email/first/last, select Japan, submit → read
    // assert the page text contains "Hello Ada Lovelace from Japan"
}
```

- [ ] **Step 2: Test delta → full**

```rust
#[tokio::test]
#[ignore]
async fn delta_then_full_snapshot_gives_the_whole_tree() {
    // observe (full), observe (delta), then snapshot{full:true}
    // assert the third observation's tree length >= the first's
}
```

- [ ] **Step 3: Test popup tab + `look`**

```rust
#[tokio::test]
#[ignore]
async fn popup_tab_becomes_active_and_look_reads_a_screenshot() {
    // navigate tabs.html → click "Open popup" → assert tab_changed and 2 tabs
    // → look("what does the page show?") with the real eyes model
    // → assert non-empty text and that no image file is kept in history
}
```

- [ ] **Step 4: Chạy e2e**

Run: `BROWSER_AGENT_E2E=1 cargo test --test e2e -- --ignored --test-threads=1`
Expected: 3 passed.

- [ ] **Step 5: Chạy thật + đo**

```bash
./target/release/browser-agent -p "Vào https://news.ycombinator.com lấy tiêu đề top 1" > out.txt 2> run.log
```
Expected: exit 0, `out.txt` đúng 1 dòng đáp án, `run.log` có latency socket p50 ≤ 5 ms; tổng ≤ 4 s.

- [ ] **Step 6: Commit**

```bash
git add -A && git commit -m "test: e2e against the real agent-browser daemon (form, delta, popup tab, look)"
```
