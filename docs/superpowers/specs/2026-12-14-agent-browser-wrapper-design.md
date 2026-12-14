# browser-agent v2: vỏ DeepSeek trên agent-browser

Ngày: 2026-12-14
Trạng thái: chờ duyệt

## 1. Ý định và lý do

Bản v1 tự viết toàn bộ lớp CDP (chromiumoxide, som.js, dispatch chuột, screencast,
vision worker) — khoảng 3.5k dòng, kèm nhiều bug tự gây ra (SingletonLock, race
screencast, `everyNthFrame`, tab của user bị đóng ở chế độ attach...).

`vercel-labs/agent-browser` đã làm tốt phần đó: CLI Rust native, daemon giữ Chrome,
`snapshot` trả accessibility tree kèm ref `@e1`, click fail khi phần tử bị che,
có tab/cookies/state/screenshot/profile. Việc của mình chỉ còn là **vòng agent
DeepSeek** + **đọc ảnh chụp màn hình**.

Ba yêu cầu bắt buộc từ người dùng, theo thứ tự ưu tiên:

1. Giao tiếp agent ↔ browser **cực nhanh**, không spawn process mỗi action.
2. **Một lượt truy cập browser trả đủ thứ để gọi tool ngay** — không điều tra lòng vòng.
3. **Ảnh stream thẳng vào model**, không ghi đĩa chậm.

## 2. Mục tiêu / ngoài mục tiêu / phản mục tiêu

Mục tiêu

- `browser-agent --prompt "..."` chạy 1 task, stdout **chỉ** đáp án, exit 0/2.
- Overhead của lớp browser ≤ 5 ms/step (không tính LLM), đo được.
- Action set đủ cho web hiện đại: navigate, snapshot, click, fill/type, press,
  select, scroll, back, tab new/list/switch/close, wait, read, eval, look,
  screenshot, finish.
- `look`: chụp màn hình → model eyes mô tả/trả lời → text vào history.
- Giữ login giữa các lần chạy (session cố định + profile persistent).

Ngoài mục tiêu

- Không hỗ trợ provider cloud browser, iOS, Lightpanda, WebMCP, flow/chat của
  agent-browser.
- Không làm GUI/dashboard riêng.
- **Bỏ attach mode (`CDP_URL`)**: agent luôn tự mở Chrome với profile riêng; muốn
  nhìn thấy nó làm gì thì `--headed`. Lý do: session v1 dùng chung browser của
  người dùng đã đóng nhầm tab của họ, và login vẫn giữ được bằng profile riêng.

Phản mục tiêu (làm ra là hỏng, dù chạy được)

- Spawn CLI mỗi action.
- Mỗi step phải gọi ≥ 3 lệnh (url + snapshot + tab list) mới đủ quyết định.
- Ảnh ghi ra đĩa thật rồi đọc lại.
- Ảnh cũ nằm lại trong history làm phình prompt.
- Tự đoán wire protocol mà không kiểm chứng.

## 3. Ràng buộc và phát hiện từ source (đã đọc, không đoán)

| Phát hiện | Nguồn |
|---|---|
| CLI là Rust native, phân phối qua npm **hoặc** release binary (`agent-browser-linux-x64`, 23.2 MB, v0.45.0) — **không cần Node** | README, GitHub Releases API |
| `cargo install agent-browser` lại cần Node 24 + pnpm (build dashboard) → tránh | agent-browser.dev/installation |
| `agent-browser mcp` **spawn CLI mỗi tool call** (`Command::new(exe)`, `run_cli`) → không phải đường nhanh | `cli/src/mcp.rs:5297-5310` |
| Daemon socket: **1 dòng JSON request → 1 dòng JSON response**, `{"id","action", ...flatten}` → `{"success","data","error","code","warning"}` | `cli/src/connection.rs:29-48, 1666-1714` |
| Socket dir: `AGENT_BROWSER_SOCKET_DIR` → `$XDG_RUNTIME_DIR/agent-browser` → `~/.agent-browser` → tmp; file `<session>.sock` (Windows: `<session>.port`) | `cli/src/connection.rs:107-130`, `cli/src/session_files.rs:123-131` |
| `snapshot` có `interactive`, `compact`, `depth`, `selector`, `includeUrls`, **`delta`** (trả full lần đầu, sau đó chỉ hunk thay đổi) | `cli/src/mcp.rs` (tool `agent_browser_snapshot`) |
| `screenshot` trả **đường dẫn file**; ảnh base64 là do client tự đọc (`image_content_from_response` đọc `data.path`) | `cli/src/mcp.rs:6061-6085` |
| Có `batch` (chạy nhiều lệnh, kết quả gộp trong một mảng) — **chưa xác nhận payload**, để spike | `cli/src/mcp.rs:144, 2728` |
| Chrome dùng được bản có sẵn: `--executable-path` / `AGENT_BROWSER_EXECUTABLE_PATH` | agent-browser.dev/installation |
| License Apache-2.0, chỉ gọi qua socket/CLI → không phải lo ràng buộc copyleft | repo LICENSE |

Chưa xác nhận, phải kiểm bằng spike trước khi code:

- Envelope chính xác của từng action (tên field: `selector`? `ref`? `text`?).
- `snapshot` response có kèm `url`/`title`/`tabs` trong `data` không (nếu không,
  phải thêm 1 request — trái mục tiêu 2 và phải xử lý).
- Độ trễ thật của 1 request qua socket.
- Payload của `batch` và việc nó có trả observation cuối không.

## 4. Các cách đã cân nhắc

| Cách | Được | Mất | Kết luận |
|---|---|---|---|
| A. Spawn CLI mỗi action | Đơn giản, bám API được document | 20–60 ms + parse mỗi action; ảnh phải qua file | **Loại** — vi phạm ưu tiên 1 |
| B. MCP stdio | Có schema tool, một process sống | Server MCP spawn CLI mỗi call → chậm hơn A; thêm tầng JSON-RPC | **Loại** — đã kiểm trong source |
| C. Dùng `chat`/`flow` của agent-browser | Không phải viết vòng lặp | Không dùng DeepSeek của mình, mất kiểm soát prompt/vision | **Loại** — ngược yêu cầu |
| **D. Client nói thẳng daemon socket** | 1 round-trip JSON-line, không spawn, nhận `data` đầy đủ, ảnh base64 tại chỗ | Protocol không được document → phải pin version + có đường lùi | **Chọn** |

Đường lùi của D: nếu socket không kết nối được hoặc response không khớp schema
đã pin, fallback sang gọi CLI một lần cho lệnh đó (chậm nhưng đúng), và log WARN.

## 5. Kiến trúc

```
browser-agent (Rust, 1 binary)
├── main.rs      CLI: --prompt, --max-steps, --timeout-secs, --headed, --log-file, --look
├── daemon.rs    client socket (tokio UnixStream), JSON-line, timeout, reconnect, bootstrap
├── agent.rs     vòng observe → think → act; history; batch safety
├── llm.rs       DeepSeek chat + chat_vision; validate JSON; 1 retry
├── eyes.rs      `look`: screenshot → /dev/shm → base64 → model eyes → text
└── config.rs    env + .env (giữ quy ước cũ), flags
```

### 5.1 Quyết định đã chốt (những chỗ builder check nêu)

| Vấn đề | Quyết định | Vì sao |
|---|---|---|
| Vòng đời daemon | Daemon **để sống** giữa các run (đó là cách giữ login + khởi động ấm). Run không tự `close`. Có `--close-session` nếu muốn dọn. | Đóng daemon = mất Chrome ấm, mỗi run +0.6 s và không còn "giữ login" đúng nghĩa |
| Trạng thái tab đầu run | `tab list`; giữ 1 tab, đóng các tab còn lại (đều của agent từ run trước), `open about:blank` trên tab đó | Tab cũ còn mở thì snapshot đầu tiên quan sát sai trang → e2e không deterministic |
| Chạy song song | File lock `flock` trên `<socket_dir>/<session>.ba-lock`; bận → exit 2 kèm thông báo | Hai process cùng session sẽ click xen kẽ trên một Chrome — lỗi cực khó debug |
| Profile | Profile riêng do agent-browser quản lý cho session; **không** dùng lại `~/.cache/browser-agent/profile` của v1 | Tránh lock/rác của Chrome cũ; login mới 1 lần rồi giữ |
| `snapshot delta` | **Mặc định dùng delta** (`delta:true`): step đầu full, các step sau chỉ hunk/`unchanged`. Wrapper vẫn giữ cây đầy đủ ở phía mình (để log + debug). Model tự quyết định lấy lại toàn bộ bằng action `snapshot {full:true}` | Yêu cầu của người dùng: prompt nhỏ → nhanh, rẻ. Rủi ro hunk khó hiểu được bù bằng (a) action `snapshot full` cho model tự gọi, (b) prompt nói rõ cách đọc hunk, (c) tự force full sau navigation/tab switch vì baseline đã đổi |
| History compaction | Như v1: giữ toàn bộ, van an toàn 180k ký tự, cắt từ cũ | Đã kiểm chứng ở v1; tránh prompt nổ |
| `look` khi không có vision model | `VISION_MODEL` mặc định = brain. Nếu call eyes lỗi (model không nhận ảnh) → **tắt `look` cho phần còn lại của run**, báo model trong prompt, không exit | Fail-soft: task vẫn xong nhờ DOM; exit 2 chỉ vì thiếu vision là quá tay |
| `--look false` | Tắt cả `look` tự động; ảnh cuối **vẫn ghi ra `target/`** (không phân tích) | Cần ảnh để debug, nhưng không tốn call |
| Auto-`look` khi action fail | **Tính vào** hạn mức 6 lần/run | Nếu không, đường lỗi có thể phá ngân sách thời gian |
| Pin version | `install.sh` tải **v0.45.0** (không phải latest) | Wire schema pin theo version (§4) |
| Tìm binary | `--agent-browser <path>` → `BG_BINARY` → `./bin/agent-browser` → `PATH` | Thứ tự rõ ràng cho cả bootstrap lẫn thông báo exit 2 |

Bootstrap (một lần mỗi process):

1. Lấy `flock` trên `<socket_dir>/<session>.ba-lock` (bận → exit 2).
   Thử connect `<socket_dir>/<session>.sock` (thứ tự ưu tiên ở §3).
2. Không có → spawn `agent-browser --session <s> --executable-path /usr/bin/google-chrome open about:blank`
   **một lần**, chờ socket xuất hiện (poll ≤ 10 s), rồi connect.
3. Không tìm thấy binary → exit 2, stderr in hướng dẫn tải release + `install.sh`.
4. Reset tab như §5.1, rồi giữ 1 connection mở suốt run; mỗi request ghi 1 dòng,
   đọc 1 dòng, timeout theo action.

Một step (mục tiêu 2 — một lượt):

```
snapshot {interactive:true, includeUrls:true, delta:true}
   ├─ step đầu (hoặc sau navigation/tab switch): full tree + refs
   ├─ các step sau: `unchanged` hoặc hunk {startLine, deleteCount, lines}
   └─ data.url/title/tabs nếu có → dùng luôn; thiếu → 1 request phụ (đo ở spike)
actions[]  (mỗi action 1 dòng, response là kết quả + lỗi; không snapshot lại giữa batch)
```

Action → request (tên field chốt ở spike):

| Action | Request | Ghi chú |
|---|---|---|
| navigate | `open {url}` | |
| click | `click {selector:"@e3"}` | fail khi bị che → trả lỗi cho model |
| fill / type | `fill {selector,value}` / `type {selector,text}` | |
| press | `press {key}` | |
| select | `select {selector,value}` | |
| scroll | `scroll {deltaY}` hoặc `scrollintoview` | |
| back | `back` | |
| read_text | `read` / `get text {selector}` | |
| eval | `eval {script}` | |
| tab_* | `tab {op:new\|list\|switch\|close, ...}` | |
| wait | `wait {ms}` / `wait --load` | |
| snapshot (thêm) | `snapshot {interactive:true, includeUrls:true, full:true}` | Model gọi khi ref stale / hunk khó hiểu / nghi trang đã đổi |
| loop end | `tab list` + `snapshot --delta` ở step sau | không gọi trong batch |
| look | `screenshot {format:jpeg, quality:60, path:/dev/shm/ba-<pid>.jpg}` | xem §6 |
| finish | không gọi browser | |

Bảo vệ batch (giữ từ v1 vì đúng): sau action có thể điều hướng, dừng batch; action
id-based không tồn tại → dừng batch và báo model; ref hết hạn sau điều hướng do
agent-browser tự báo lỗi `stale ref` → model lấy snapshot mới.

Ba luật cho delta (ghi trong system prompt, không để model tự đoán):

1. Hunk áp lên cây của **step gần nhất có cây**; `unchanged` nghĩa là ref ở step đó
   vẫn dùng được. Không chắc → `{"action":"snapshot","full":true}`.
2. Sau `navigate`/`new_tab`/`switch_tab`/`reload`, observation kế tiếp **luôn full**
   (baseline đổi) — wrapper tự set `full:true`, không cần model xin.
3. `stale ref`/`tab_gone` → model phải snapshot lại (full) trước khi click tiếp;
   wrapper trả nguyên văn lỗi, không tự click lại.

## 6. `look` (model eyes riêng, trả text)

- Request `screenshot` ghi vào `/dev/shm/browser-agent/look-<step>-<n>.jpg` (tmpfs,
  không đụng đĩa thật); đọc bytes (~50–200 KB, <1 ms) → base64.
- Gọi model eyes (`VISION_MODEL`, mặc định cùng gateway) với ảnh + câu hỏi của
  model (`{"action":"look","question":"thông báo lỗi là gì?"}`), `max_tokens` 200.
- Trả về text ≤ 600 ký tự, ghi vào history dưới dạng
  `step N: look → "<câu trả lời>"`. **Ảnh không được giữ** trong message nào.
- Giới hạn: ≤ 6 lần look/run (kể cả auto-look khi fail), ≤ 1 look/step.
- `look` cũng tự chạy **một lần** khi action fail (ảnh cuối) và khi hết `--max-steps`
  (lưu ảnh + DOM cuối ra `target/`), như v1.

## 7. Ngân sách tốc độ

| Thành phần | Mục tiêu | Cách đo |
|---|---|---|
| 1 request socket | ≤ 5 ms p90 | bench 200 lần `snapshot` trên fixture |
| observe/step (không LLM) | ≤ 15 ms | bench |
| `look` (ảnh + eyes) | ≤ 1.5 s | log latency |
| Tổng task HN 2 bước | ≤ 4 s | run thật |

Nếu socket vượt 20 ms/request: kiểm tra có đang bị `delta:false` (full tree) hay
Chrome chậm; nếu vẫn vậy, cân nhắc `batch` để gộp snapshot + screenshot.

## 8. Lỗi và phục hồi

| Tình huống | Xử lý |
|---|---|
| Socket mất giữa run | reconnect 1 lần; action **read-only** được gửi lại, action mutate thì báo model "kết quả không chắc" |
| `success:false` + `error` | đưa nguyên văn cho model, không retry mù |
| `stale ref` / `tab_gone` | model phải snapshot lại (prompt nhắc); không tự click lại |
| Daemon chết hẳn | exit 2 + stderr `agent-browser doctor` |
| Version daemon ≠ CLI | exit 2, in 2 version + `agent-browser upgrade` |
| LLM JSON sai | 1 retry kèm lỗi cụ thể, sai lần 2 → exit 2 (giữ như v1) |
| Hết `--max-steps` | ảnh + tree cuối vào `target/`, exit 2, stdout rỗng |

## 9. Cấu hình

Giữ quy ước v1: env → `./.env` (đi lên) → `~/.config/browser-agent/.env`, mode 600.

| Biến | Ý nghĩa | Mặc định |
|---|---|---|
| `DEEPSEEK_BASE_URL`, `DEEPSEEK_API_KEY`, `DEEPSEEK_MODEL` | brain | bắt buộc |
| `VISION_*` | eyes cho `look` | fallback brain |
| `BG_SESSION` | session agent-browser | `browser-agent` |
| `BG_CHROME` | executable path | `/usr/bin/google-chrome` |
| `AGENT_BROWSER_SOCKET_DIR` | override socket dir | (theo §3) |
| `BG_BINARY` | đường dẫn binary agent-browser | `./bin/agent-browser` → `PATH` |

Flag: `--prompt/-p`, `--max-steps` (mặc định 20), `--timeout-secs` (180),
`--headed`, `--log-file`, `--look false`, `--json` (in log JSON ra stderr).

## 10. Hợp đồng ra

- stdout: đúng `final_answer` (một lần, khi `finish` và đã validate).
- stderr/`--log-file`: mọi log, prompt size, token, latency, request/response rút gọn.
- exit 0 = xong; exit 2 = fail (stdout rỗng).

## 11. Kiểm thử

- Unit: parse/validate action JSON, envelope builder, history compaction, retry logic,
  `delta` application (áp hunk lên cây cache để log/so sánh) và render hunk cho prompt
  (`unchanged` vs hunk).
- Replay: ghi lại response socket thật vào `tests/fixtures/*.jsonl`, test parser +
  vòng lặp không cần browser.
- E2E (`BROWSER_AGENT_E2E=1`): binary agent-browser thật + fixture HTML local
  (`form.html`, `long.html`, `tabs.html` giữ từ v1): click, fill, select, scroll
  offscreen, popup tab, `look` 1 ảnh (model giả trả text cố định).
- Bench: `--bench` in bảng latency socket (như §7), chạy tay.

## 12. Chuyển đổi (xoá gì, giữ gì)

Xoá khỏi working tree: `src/browser.rs`, `src/vision.rs`, `src/som.js`,
`examples/smoke.rs`, `examples/vision_probe.rs`, `examples/login_probe.rs`,
`examples/proto_bench.rs`, `tests/browser_flow.rs` (viết lại), `Cargo.lock` (tạo lại).

Giữ: `.git` (3 commit cũ vẫn checkout được), `.env` (không đụng), `tests/fixtures/*.html`,
`README.md`/`DESIGN_NOTES.md` (ghi lại lịch sử, thêm mục lý do chuyển).

Thêm: `install.sh` — tải **v0.45.0** cho `linux-x64`, `linux-arm64`,
`darwin-arm64` (verify sha256 của release, đặt vào `bin/`, `chmod +x`), và
`.gitignore` cho `bin/`.

## 13. Việc để lại cho builder

- Spike xác nhận §3 "chưa xác nhận" **trước khi** viết agent (dùng
  `AGENT_BROWSER_SOCKET_DIR` trỏ vào thư mục tạm + một proxy log 1 dòng request
  để bắt wire shape).
- Chốt tên field của từng action theo spike, ghi vào `docs/wire.md`.
- Quyết định: `snapshot` có trả url/title/tabs không → nếu không, dùng `batch`.
- Đo latency, điền bảng §7 bằng số thật.
