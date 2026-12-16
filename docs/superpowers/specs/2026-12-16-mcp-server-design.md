# browser-agent MCP server (stdio)

Ngày: 2026-12-16
Trạng thái: chờ duyệt

## 1. Ý định và lý do

Các agent khác (Claude Code/Desktop, Cursor, hoặc bất kỳ MCP client nào) cần
điều khiển browser qua MCP giống Playwright MCP, nhưng dùng lớp browser của
`browser-agent`: daemon `agent-browser` qua Unix socket, accessibility tree
compact, delta snapshot, condition wait (`wait_for`), multi-tab và tự phục hồi
stale ref.

MCP server **không gọi LLM**. Agent bên ngoài là "brain": nó gọi các browser
tool, tự đọc observation và tự quyết định bước tiếp theo. Nhờ vậy server không
cần `DEEPSEEK_API_KEY`, không tốn thêm một vòng LLM, và giữ được lợi thế tốc
độ/token của lớp browser hiện tại so với Playwright MCP.

Người dùng đã chọn:

- Tool surface: **browser tools như Playwright** (không phải một tool
  `run_task` chạy vòng LLM nội bộ).
- Cách build: **Rust subcommand `browser-agent mcp` + JSON-RPC stdio tự viết
  mỏng**, tái dùng code Rust hiện có, không thêm runtime Python/Node và không
  thêm dependency MCP nặng.
- **CLI hiện tại vẫn giữ nguyên**: agent có 2 cách dùng `browser-agent`:
  1. `browser-agent --prompt ...` (CLI): ủy quyền cả task cho vòng LLM nội bộ
     như hiện nay.
  2. `browser-agent mcp` (MCP): agent bên ngoài điều khiển browser tools trực
     tiếp, không qua LLM nội bộ.
  Hai cách dùng chung lớp daemon/observation/wait; MCP không thay thế CLI.
- **Hỗ trợ auth/cookie/session**: MCP giữ session đăng nhập qua Chrome profile
  như CLI, thêm flag `--storage-state` và các tool cookies/storage/state/auth
  để agent bên ngoài đọc/ghi cookie, storage, import/export storage state, và
  dùng auth vault profile có sẵn mà không lộ mật khẩu vào tool args.
- Sau khi MCP xong, **benchmark trực tiếp MCP của `browser-agent` với
  Playwright MCP** trên cùng task/model để kiểm chứng lợi thế tốc độ/token.
- Sau khi test + benchmark đạt, **commit và push lên repo GitHub hiện tại**
  (`nghiatnh/browser-agent`, branch `main`); không commit cookie/state thật hay
  script clone auth.

## 2. Mục tiêu / ngoài mục tiêu / phản mục tiêu

### Mục tiêu

- `browser-agent mcp [flags]` nói MCP qua stdio (JSON-RPC 2.0, newline-delimited),
  dùng được với MCP client chuẩn mà không cần cài thêm gì ngoài binary.
- Expose đủ tool để agent bên ngoài tự hoàn thành task web: navigate, snapshot
  (compact + delta), click, fill, type, select, press, scroll, back, wait_for,
  read, eval, tabs, screenshot.
- Action tool trả kèm observation compact/delta để agent bên ngoài hành xử như
  Playwright MCP (một vòng tool call cho mỗi bước) nhưng ít token hơn.
- `browser_take_screenshot` trả MCP image content (base64 JPEG) để agent bên
  ngoài tự nhìn bằng vision của nó; không gọi model eyes của `browser-agent`.
- **Auth/cookie/session**:
  - Session profile của agent-browser (cookie, localStorage) được giữ qua các
    lần MCP server restart và daemon restart; reset khi connect chỉ đóng tab
    thừa + đưa về `about:blank`, không xóa cookie/storage.
  - Flag `--storage-state <path>` (tương thích Playwright MCP) nạp cookies +
    localStorage/sessionStorage từ file JSON dạng Playwright storage state khi
    connect lần đầu.
  - Tool `browser_cookies`, `browser_storage`, `browser_storage_state`,
    `browser_auth` để agent quản lý auth trong lúc chạy (chi tiết §5.3).
- Tái dùng tối đa code đã có: `DaemonClient`, `BrowserDriver`, `Observation`,
  `TreeDelta`, `compact_tree_line`, `wait_for`, retry stale locator,
  `Outcome`/hint lỗi.
- Không phá CLI hiện tại: `browser-agent --prompt ...` vẫn giữ stdout chỉ có
  final answer, exit 0/2, và mọi test CLI hiện có.
- Sau khi implement, có benchmark MCP của `browser-agent` so với Playwright MCP
  trên cùng task, cùng model điều khiển agent bên ngoài; ghi lại số bước,
  prompt/completion tokens, wall time, tool latency và độ đúng.

### Ngoài mục tiêu

- Không làm HTTP/SSE MCP transport, không auth, không multiplex nhiều browser
  session trong một server process. Muốn session khác thì chạy process MCP
  khác với `--session` khác.
- Không expose tool chạy task bằng LLM (`browser_run_task`), không expose
  `look`, `finish`, `wait {ms}`.
- Không expose nhập mật khẩu/username qua tool args MCP (tránh secret nằm
  trong transcript/log); tạo/sửa auth vault profile vẫn bằng CLI
  `agent-browser auth save --password-stdin`. MCP chỉ list/show/login/delete
  profile có sẵn.
- Không hỗ trợ MCP resources/prompts/elicitation/sampling.
- Không thay đổi wire protocol với daemon `agent-browser` (vẫn pin v0.45.0).

### Phản mục tiêu (làm ra là hỏng)

- Log/tracing ra stdout làm bẩn JSON-RPC.
- Bắt client cung cấp `DEEPSEEK_API_KEY` hoặc tự gọi LLM khi dùng MCP.
- Spawn CLI `agent-browser` mỗi tool call thay vì nói chuyện socket.
- Trả full accessibility tree sau mỗi action khi trang không đổi, hoặc trả cây
  YAML dài hơn compact tree của `browser-agent`.
- Bắt client tự poll bằng `wait ms`.
- Làm fail cả server/không thể `tools/list` chỉ vì daemon/Chrome chưa bật.

## 3. Ràng buộc và phát hiện từ source (đã đọc, không đoán)

| Phát hiện | Nguồn |
|---|---|
| Daemon socket: 1 dòng JSON request → 1 dòng JSON response; URL/snapshot/tab_list qua `DaemonClient` | `src/daemon.rs`, `docs/wire.md` |
| `BrowserDriver` đã có snapshot compact/delta, `refine_full_with_previous`, `wait_for` (selector/text/text_gone/url/script), `retry_stale_locator`, `act(&Action)`, hint lỗi `covered by`/read selector | `src/browser.rs`, `src/agent.rs` |
| `Observation::render_for_prompt` đã render URL, TITLE, TABS (chỉ khi >1 tab), DOM full/delta/diff/unchanged, ẩn `TABS` khi 1 tab | `src/observation.rs` |
| `Config::from_cli` hiện bắt buộc `--prompt` và `DEEPSEEK_API_KEY`; `BrowserDriver::connect_in` nhận `&Config` dù chỉ dùng browser settings + `Eyes::new(cfg)` | `src/config.rs`, `src/browser.rs`, `src/main.rs` |
| CLI stdout contract và test hiện có (`tests/cli.rs`): missing prompt/key/binary exit 2 với stdout rỗng; `--help` liệt kê flags | `tests/cli.rs` |
| MCP stdio dùng newline-delimited JSON-RPC 2.0; harness hiện có `bench/mcp_agent.py` đã giao tiếp kiểu này với Playwright MCP | `bench/mcp_agent.py`, chuẩn MCP |
| Browser action set hiện có trong `Action`: navigate, snapshot, click, fill, type, press, select, scroll, back, wait/wait_for, read, eval, tab_*, look, finish | `src/llm.rs` |
| Playwright MCP tool names quen thuộc: `browser_navigate`, `browser_snapshot`, `browser_click`, `browser_type`, `browser_select_option`, `browser_press_key`, `browser_evaluate`, `browser_tabs`, `browser_take_screenshot`, `browser_wait_for`, `browser_navigate_back` | `bench/mcp_agent.py` |

## 4. Các cách đã cân nhắc

| Cách | Được | Mất | Kết luận |
|---|---|---|---|
| **A. Rust subcommand `browser-agent mcp` + MCP JSON-RPC tự viết mỏng** | 1 binary, dùng lại toàn bộ daemon/observation/wait/retry; không runtime/dependency thêm; latency thấp nhất | Tự maintain phần giao thức MCP (`initialize`, `tools/list`, `tools/call`, ping) | **Chọn** |
| B. Rust subcommand + crate `rmcp` | SDK lo chi tiết giao thức/capability | Thêm dependency lớn, build lâu, phần lớn SDK không cần cho toolset mỏng | Loại |
| C. Python script + SDK `mcp` | Làm nhanh, SDK chính thức | Phải cài Python/package, spawn chậm, phải viết lại compact/delta/wait_for bằng Python → lệch hành vi CLI | Loại |

## 5. Thiết kế

### 5.1 CLI và vòng đời process

- Lệnh: `browser-agent mcp [--session <name>] [--headed] [--agent-browser <path>] [--chrome <path>] [--log-file <path>] [--storage-state <path>] [--state-dir <dir>]`.
  `main` nhận diện arg đầu tiên là `mcp` trước khi parse `Cli` hiện tại để
  không ảnh hưởng contract/test của CLI thường; `McpCli` được parse riêng bằng
  clap.
- `--storage-state <path>`: file JSON dạng Playwright storage state
  (`{cookies, origins}`) nạp một lần khi connect browser lần đầu (trước hoặc
  ngay sau reset về `about:blank`, miễn cookie/storage có hiệu lực trước khi
  agent navigate). Nếu file không đọc/parse/load được: tool call đầu trả
  `isError: true` nêu rõ lỗi, không âm thầm bỏ qua.
- `--state-dir <dir>`: nơi lưu file storage state cho tool
  `browser_storage_state`; mặc định `~/.local/share/browser-agent/states`
  (hoặc `$XDG_STATE_HOME/browser-agent/states`). File lưu với quyền `0600`.
- Không đọc/không yêu cầu `DEEPSEEK_API_KEY`, không khởi tạo `LlmClient`.
  Browser settings (session, binary, chrome, headed, screenshot dir) được tách
  thành struct dùng chung cho cả CLI agent và MCP; `Config` hiện tại vẫn giữ
  hành vi y như cũ.
- Session mặc định của MCP là **`browser-agent-mcp`** (qua `--session` hoặc
  `BG_SESSION` để đổi). Lý do: MCP server sống lâu và giữ `SessionLock`; để
  session mặc định riêng tránh khóa/mất session `browser-agent` đang dùng cho
  CLI. Muốn dùng chung login với CLI thì truyền `--session browser-agent`.
- **Kết nối lazy**: `initialize`, `notifications/initialized`, `ping`,
  `tools/list` trả lời ngay, không cần daemon/Chrome. Ở browser tool call đầu
  tiên: acquire `SessionLock`, connect daemon (bootstrap nếu cần), reset session
  về 1 tab `about:blank` (**không** xóa cookie/localStorage/sessionStorage),
  nạp `--storage-state` nếu có, tắt eyes/LLM. Nếu connect lỗi, trả tool result
  `isError: true` kèm lỗi; server vẫn sống để client thử lại.
- **Giữ session/auth**: daemon không bị đóng khi MCP exit; Chrome profile của
  session persistent nên cookie/localStorage (kể cả HttpOnly) còn nguyên qua
  các lần mở lại MCP server hoặc daemon restart. Dùng cùng `--session` với CLI
  (`--session browser-agent`) sẽ dùng chung login; muốn tách account thì dùng
  session khác.
- `SessionLock` được giữ tới khi process MCP thoát. Đóng stdin/EOF → dừng nhận
  request, hủy tool đang chờ (nếu có), thoát 0; không đóng daemon/Chrome (giữ
  Chrome ấm + login cho lần sau, giống CLI).
- **Daemon/Chrome chết giữa phiên**: `BrowserDriver` được phép tạo lại. Nếu
  socket lỗi/daemon chết, drop driver + clear baseline; tool call kế tiếp tự
  bootstrap/connect lại daemon (dùng `SessionLock` đang giữ) và reset session về
  1 tab `about:blank` trước khi chạy. Nếu lỗi xảy ra giữa một action mutation,
  action đó **không** tự retry (kết quả trên trang không chắc chắn); trả
  `isError: true` cho action đó, lần call sau mới reconnect + reset. Nếu
  bootstrap lại thất bại, trả `isError: true` và thử lại ở call kế tiếp.
- Logging: `tracing` ra stderr hoặc `--log-file` giống CLI; **stdout chỉ có
  JSON-RPC**. Lỗi khởi động (parse flag, log file) in stderr, exit 2, stdout
  rỗng.
- Các tool call được xử lý tuần tự (một browser session chỉ một hành động tại
  một thời điểm); client gọi song song thì server xếp hàng lần lượt chạy.
  Reader vẫn đọc stdin trong lúc tool chạy để trả lời `ping` (và các request
  không đụng browser) ngay, tránh client tưởng server treo khi
  `browser_wait_for` chờ lâu; `notifications/cancelled` được ghi log và bỏ qua
  (tool đang chạy tự kết thúc theo timeout của nó).

### 5.2 Giao thức MCP

- Transport: đọc từng dòng stdin, parse một JSON-RPC 2.0 object; ghi đúng một
  dòng JSON + newline ra stdout và flush sau mỗi response. Bỏ qua dòng trống.
- Methods:
  - `initialize` → `protocolVersion` (trả version client gửi nếu thuộc danh
    sách hỗ trợ `2024-11-05`/`2025-03-26`/`2025-06-18`, còn lại trả
    `2025-06-18`), `capabilities: { tools: { listChanged: false } }`,
    `serverInfo: { name: "browser-agent", version: env!("CARGO_PKG_VERSION") }`.
  - `notifications/initialized` (notification, không response) → bỏ qua.
  - `ping` → `{}`.
  - `tools/list` → danh sách tool kèm `name`, `description`, `inputSchema`
    (JSON Schema `type: object`, `properties`, `required`).
  - `tools/call` → `{ content: [{ type: "text", text }] }`, lỗi browser/tool thì
    thêm `isError: true`; riêng screenshot có thêm `{ type: "image", data,
    mimeType: "image/jpeg" }`.
- Lỗi JSON-RPC: parse error `-32700` (id null), invalid request `-32600`,
  method not found `-32601`, invalid params `-32602`. Notification (không có
  `id`) không bao giờ nhận response.
- Lỗi thực thi tool (daemon error, invalid tool args, browser fail) trả trong
  `tools/call` result với `isError: true` thay vì JSON-RPC error, để agent bên
  ngoài đọc được và sửa bước tiếp theo.
- Args được validate thủ công theo schema: thiếu field bắt buộc, sai kiểu,
  hoặc `wait_for` không đúng một điều kiện → `isError: true` với thông báo rõ.
  Field lạ bị từ chối để bắt lỗi gõ tên của model/client.

### 5.3 Tool surface

Tên tool theo phong cách Playwright MCP nhưng schema gọn theo khả năng daemon:

| Tool | Args | Hành vi / trả về |
|---|---|---|
| `browser_navigate` | `{url}` | Navigate (chỉ http/https/file/about:blank), trả status + observation **full** (baseline đổi) |
| `browser_navigate_back` | `{}` | Back, trả status + observation full |
| `browser_snapshot` | `{full?: bool}` | Observation compact; mặc định delta so với snapshot trước, lần đầu/`full:true` trả full tree |
| `browser_click` | `{ref}` | Click ref `@eN` (chấp nhận cả `eN`); retry stale ref 1 lần; status + observation |
| `browser_fill` | `{ref, text}` | Fill/ghi đè giá trị field; status + observation |
| `browser_type` | `{ref, text, submit?: bool}` | Gõ text; `submit:true` gửi Enter sau đó; status + observation |
| `browser_select` | `{ref, value}` | Chọn option; status + observation |
| `browser_press` | `{key}` | Nhấn phím (vd `Enter`, `Escape`); status + observation |
| `browser_scroll` | `{delta_y}` | Cuộn (âm = lên); status + observation |
| `browser_wait_for` | `{selector?, state?, text?, text_gone?, url?, script?, timeout_ms?}` | Đúng một điều kiện; `state` chỉ đi với `selector`; timeout mặc định 15000, clamp 1..60000; trả status + observation khi xong |
| `browser_read` | `{selector?}` | Đọc text cả trang hoặc element CSS; reject selector dạng `@eN`; trả text (đã giới hạn 8000 ký tự), không kèm observation |
| `browser_eval` | `{script}` | Chạy JS trong page, trả kết quả (giới hạn 2000 ký tự), không kèm observation |
| `browser_tabs` | `{action: "list"\|"new"\|"switch"\|"close", tab_id?, url?}` | `list` trả danh sách tab; `new`/`switch`/`close` trả status + observation full (đổi baseline tab) |
| `browser_take_screenshot` | `{full_page?: bool}` | Chụp JPEG vào temp, trả MCP image content + text metadata; không kèm observation |
| `browser_cookies` | `{action: "get"\|"set"\|"clear", name?, value?, url?, domain?, path?, http_only?, secure?, same_site?, expires?}` | `get` trả danh sách cookie (JSON text); `set` cần `name`+`value`, các field còn lại optional; `clear` xóa hết cookie của context |
| `browser_storage` | `{action: "get"\|"set"\|"clear", kind?: "local"\|"session", key?, value?}` | `kind` mặc định `local`; `get` trả toàn bộ storage hoặc 1 `key`; `set` cần `key`+`value`; `clear` xóa storage của `kind` |
| `browser_storage_state` | `{action: "save"\|"load"\|"list"\|"show", name?}` | Lưu/nạp/list file storage state JSON dạng Playwright trong `--state-dir`; `name` chỉ cho phép `[A-Za-z0-9._-]+`, không có path separator/`..`; `save`/`load`/`show` cần `name`; `show` trả metadata (số cookie/origin, domain) không dump toàn bộ giá trị cookie |
| `browser_auth` | `{action: "list"\|"show"\|"login"\|"delete", name?, url?, no_navigate?}` | Dùng auth vault profile đã tạo bằng CLI `agent-browser auth save`; `list` trả tên/URL, `show` metadata không mật khẩu, `login` cần `name` (+ optional `url`, `no_navigate`), `delete` cần `name` |

Quy ước chung:

- Interaction tools (`navigate`, `back`, `click`, `fill`, `type`, `select`,
  `press`, `scroll`, `wait_for`, `tabs` mutation) trả `"<action> ok"` + một
  blank line + observation compact/delta, giống cách vòng LLM của CLI nhìn
  trang, để client chỉ cần một tool call cho mỗi bước như Playwright MCP.
- Observation dùng đúng format compact của CLI (URL compact, TITLE, TABS chỉ
  khi >1 tab, DOM lines đã nén, diff/unchanged). `browser_snapshot full:true`
  luôn có để lấy lại toàn bộ cây khi delta khó hiểu.
- Server giữ `tree` đã trả cho client làm baseline; sau action đổi URL/tab thì
  observation kế tiếp force full. Nếu daemon delta không áp được, tự fallback
  full giống `Driver::observe`.
- Lỗi action trả `isError: true` + message, có hint `covered by` (dismiss
  dialog/tooltip trước) và hint read selector như CLI; không kèm observation.
- `ref` chuẩn hóa thêm `@` nếu client gửi `e12`.
- `browser_take_screenshot`: ghi file tạm trong
  `std::env::temp_dir()/browser-agent-mcp/`, đọc bytes, base64, xóa file sau
  khi đọc; log đường dẫn ở debug. Không lưu ảnh vào lịch sử server.
- Auth/cookie/storage tools (`browser_cookies`, `browser_storage`,
  `browser_storage_state`, `browser_auth`) trả kết quả thao tác ngắn gọn,
  **không** kèm observation (agent gọi `browser_snapshot` nếu cần xem trang).
  Lỗi trả `isError: true`.
- Thực thi auth/cookie ưu tiên qua daemon socket (`cookies_get/get/set/clear`,
  `storage_get/set/clear`, `state_save/load/list/show`,
  `auth_list/show/login/delete` — tên action đã thấy trong binary v0.45.0).
  Trước khi code phải đo envelope thật bằng proxy và ghi vào `docs/wire.md`
  như các action hiện có. Action nào không gọi được qua socket thì được phép
  fallback spawn `agent-browser --session <s> <cmd> --json` một lần cho riêng
  thao tác auth/state hiếm đó (không dùng cho action thường).
- Bảo mật: không ghi giá trị cookie/storage/mật khẩu vào log (chỉ log
  action, tên, số lượng, domain); file state lưu quyền `0600`; không nhận
  password qua tool args; `browser_storage_state` không cho path traversal.

### 5.4 Tái dùng và refactor code

- `src/mcp.rs` (mới):
  - `run_mcp_cli` / vòng đọc stdio JSON-RPC.
  - `handle_request` tách khỏi transport để unit-test không cần Chrome.
  - Dispatch tool → `Action` của `src/llm.rs` hoặc method riêng cho tabs/
    screenshot; map kết quả `Outcome`/observation sang tool result.
  - Schema tool + validate args.
- Refactor nhỏ trong code hiện có:
  - Tách browser-only settings khỏi `Config`/`LlmEndpoint` để MCP dựng
    `BrowserDriver` không cần API key; CLI giữ nguyên hành vi và test.
  - Thêm đường tạo `BrowserDriver` với eyes tắt, và public method chụp
    screenshot trả bytes (dùng daemon `screenshot`).
  - Dùng lại `Driver::observe`/`act` hoặc tách helper tương ứng để MCP gọi được
    `BrowserDriver` trực tiếp; giữ `wait_for`, stale ref retry, compact tree,
    `Outcome` hints ở một nguồn duy nhất.
  - Observation renderer: tái dùng format compact hiện tại; nếu cần đổi nhãn
    "since step N" thành "since previous snapshot" thì thêm tham số/hàm render
    nhỏ, không nhân đôi logic diff.
- Docs:
  - README thêm mục "MCP server": cách build, cấu hình JSON cho client,
    `claude mcp add`, flags (`--session`, `--headed`, `--log-file`), lưu ý
    session mặc định khác CLI và cách dùng chung login, không cần API key.
  - Cập nhật `.env.example`/bảng cấu hình nếu có biến mới (không dự kiến).

### 5.5 Kiểm thử

- Unit tests (không cần Chrome/network):
  - `initialize` trả protocolVersion/capabilities/serverInfo; notification
    không sinh response; `ping`; `tools/list` có đúng bộ tool + schema.
  - JSON lỗi → `-32700`; method lạ → `-32601`; notification không id im lặng.
  - Validate args: thiếu field, field lạ, `wait_for` 0 hoặc 2 điều kiện,
    `state` không có `selector`, `read` selector `@eN`, `url` scheme không hợp
    lệ.
  - Tool call lỗi khi chưa có browser trả `isError: true` (dùng mock/fake
    driver hoặc input không hợp lệ) và không panic.
- CLI test mới (không cần Chrome):
  - Chạy binary `browser-agent mcp`, gửi `initialize` + `tools/list` qua stdin,
    đóng stdin, kiểm tra stdout gồm đúng JSON-RPC lines, exit 0, không cần
    `DEEPSEEK_API_KEY`.
  - `--help`/flags của `browser-agent mcp --help` chạy được.
- E2E gated (`BROWSER_AGENT_E2E=1`, real agent-browser + fixture):
  - Spawn `browser-agent mcp --session <unique>`, handshake, `browser_navigate`
    tới `form.html` → observation có ref;
  - `browser_fill`/`browser_select`/`browser_click` + `browser_read` xác nhận
    form submit đúng;
  - snapshot lần 2 trên trang tĩnh là delta/unchanged;
  - `wait_for` trên fixture `async.html` trả khi catalog load;
  - `browser_take_screenshot` trả content có `type:"image"`;
  - `browser_cookies` set/get/clear và `browser_storage` set/get/clear hoạt
    động trên fixture local (cookie/storage gắn với origin fixture);
  - `browser_storage_state save` rồi `load` khôi phục cookie/storage;
    `--storage-state <file>` nạp sẵn cookie trước khi navigate; tên có
    `../`/`/` bị từ chối;
  - đóng stdin, server exit 0, stdout toàn bộ parse được thành JSON-RPC.
- E2E persistence (gated, dùng session riêng): set cookie/storage, thoát MCP
  server, khởi động lại server cùng `--session`, kiểm tra cookie/storage vẫn
  còn (Chrome profile persistent; daemon có thể vẫn sống hoặc được bootstrap
  lại).
### 5.6 Benchmark MCP vs Playwright MCP (sau khi MCP chạy được)

- Mở rộng harness `bench/mcp_agent.py` (hoặc thêm `bench/mcp_ours_agent.py`)
  để cùng vòng agent ngoài (model `deepseek-v4.1-flash`, một JSON
  `thought/actions` hoặc `answer` mỗi bước, action tuần tự, dừng khi lỗi) có
  thể trỏ vào:
  - Playwright MCP: `npx @playwright/mcp@latest --headless --isolated`;
  - browser-agent MCP: `./target/release/browser-agent mcp --session <bench>`.
- Prompt hệ thống tương đương nhau, chỉ khác tên/args tool của từng stack; cùng
  task cho cả hai bên:
  - fixture local: `form.html` (điền/submit/đọc kết quả), `async.html`
    (`wait_for` catalog load rồi liệt kê sản phẩm), `reports.html` (đọc số
    liệu);
  - real site nếu auth còn dùng được: talk2data Analysis (thêm CD3E + đọc
    legend) và Studies (tìm GSE153075); mỗi lần dùng bản clone cookie từ Chrome
    thật qua script bench local đã dùng trước đây
    (`/tmp/opencode/bench/clone_t2d_auth.sh`, không đưa vào repo vì là auth),
    truyền cho cả hai stack bằng `--storage-state <file>` (đồng thời kiểm chứng
    luôn flag auth mới), không chạy song song 2 phía. Nếu không clone được auth
    thì báo rõ và chỉ benchmark trên fixture local; cookie clone luôn được xóa
    sau khi đo.
- Đo và ghi lại: số bước/LLM calls, prompt tokens, completion tokens, wall
  time (tách tool time và LLM time), kích thước payload tool (chars/tokens),
  số lần lỗi/retry, độ đúng của câu trả lời.
- Kết quả ghi vào `docs/bench-vs-playwright-mcp.md` (thêm mục MCP) hoặc
  `docs/bench-mcp-vs-playwright.md`; lưu ý latency LLM dao động nên đọc kèm
  token/tool latency và chạy lặp nếu chênh lệch nhỏ.
- Nếu benchmark lộ vấn đề tool schema/ergonomics (ví dụ client gọi
  `browser_snapshot` thừa, args khó đoán), được phép chỉnh schema/description
  của MCP trước khi chốt.

### 5.7 Quyết định chốt sau builder check

| Vấn đề | Quyết định |
|---|---|
| Daemon chết giữa phiên | Driver tạo lại được; call kế tiếp tự bootstrap + reset session về blank, clear baseline; mutation đang dở không retry, trả `isError` trước |
| Auth clone khi benchmark real-site | Dùng script clone cookie local đã có từ các benchmark trước, không phải feature sản phẩm; không clone được thì chỉ benchmark fixture local |
| Ping/cancel khi tool chạy lâu | Reader độc lập trả `ping` ngay trong lúc worker chạy tool; tool call serialize qua worker; `notifications/cancelled` log rồi bỏ qua |
| Auth/cookie/session | Giữ session qua Chrome profile + daemon sống sau khi MCP exit; thêm `--storage-state`, `--state-dir`, tool cookies/storage/storage_state/auth; không nhận password qua tool args |
| Bàn giao | Sau khi test pass + benchmark xong: commit toàn bộ code/docs/bench lên `main` và push lên `origin` (`nghiatnh/browser-agent`); không commit file cookie/state thật |

## 5.8 Bàn giao

- Cập nhật README + `docs/bench-vs-playwright-mcp.md` (hoặc doc benchmark MCP
  riêng), ghi rõ cách cấu hình MCP client kèm auth (`--storage-state`,
  `--session`, `--state-dir`).
- Chạy `cargo fmt --check`, `cargo clippy --all-targets`, `cargo test`, e2e
  gated, benchmark MCP vs Playwright MCP; ghi số liệu và lưu ý độ nhiễu LLM.
- Commit ngắn gọn theo conventional style hiện có và push lên GitHub repo
  `nghiatnh/browser-agent` branch `main`.
- Dọn session/benchmark tạm, xóa cookie clone; không để sót secret trong git.

## 6. Những gì để builder tự quyết

- Hình dạng refactor cụ thể giữa `Config`, `BrowserDriver`, `Driver` trait
  (miễn CLI tests hiện có giữ nguyên hành vi và MCP không cần API key).
- Cấu trúc module/test helper chi tiết, wording thông báo lỗi tool.
- Chi tiết parse JSON-RPC (ví dụ xử lý batch request của JSON-RPC 2.0 — có thể
  trả `-32600`/không hỗ trợ nếu client không gửi; ghi rõ nếu implement).
- Có hỗ trợ `browser_tabs action=close` không có `tab_id` (đóng active) hay bắt
  buộc `tab_id`; miễn không đóng tab cuối (daemon đã từ chối).
- Tên file/cấu trúc screenshot tạm và cách log.

## 7. Rủi ro / lưu ý

- Wire protocol và toolset pin theo `agent-browser v0.45.0` như CLI; nâng
  version phải chạy lại e2e.
- MCP stdio hiện đại có thể dùng thêm các method ngoài `tools/*` (resources/
  prompts); vì server chỉ khai báo capability `tools`, client chuẩn sẽ không
  gọi. Method lạ trả `-32601`.
- Một số client gọi tool song song; server serialize tuần tự để tránh hai hành
  động chen nhau trên một Chrome session.
- Client có thể gửi ảnh rất lớn; screenshot JPEG của daemon vốn đã vừa phải,
  không cần downscale thêm trong server (client tự xử lý).
