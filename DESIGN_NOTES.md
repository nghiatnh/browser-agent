# DESIGN_NOTES — browser-agent

Tài liệu ghi lại các quyết định thiết kế, các chỗ **cố ý khác spec**, và bằng chứng kiểm chứng.
Spec gốc: `~/Downloads/browser_agent_specification.md`.

## 1. Bảng quyết định chính

| Chủ đề | Quyết định | Lý do |
|---|---|---|
| CDP crate | `chromiumoxide` **0.9.1** (spec ghi 0.7.0) | 0.7.0 sinh protocol từ ~Chrome 127, máy này chạy Chrome **158**; 0.9.1 mới hơn, cùng hệ tokio, bỏ hẳn async-std |
| Danh sách action | `navigate, click, click_coords, type, select_option, hover, press_key, scroll, wait, read_text, back, write_log, save_error_screenshot, finish` | Spec thiếu khả năng **đọc** nội dung (chỉ dom tương tác + 1–2 câu vision) nên không thể lấy giá/tiêu đề chính xác; thêm `read_text` (read-only) và các action tương tác cơ bản. Vẫn là closed toolset: không bash, không file, không HTTP tùy ý |
| Multi-tab | **Không** (1 tab active) | Giữ mô hình quan sát đơn giản; screencast chỉ theo tab active |
| `som.js` | Quét **toàn trang** + cờ `onscreen`, tự `scrollIntoView` khi click | Spec giới hạn viewport ⇒ phần tử dưới fold không bao giờ click được, agent phải scroll mù |
| Batch | Chạy tuần tự; trước mỗi action id-based kiểm tra element còn tồn tại; action gây đổi URL thì **cắt batch** | Click vào toạ độ cũ không báo lỗi — nó click sai chỗ. Cắt batch an toàn hơn crash |
| Soft barrier vision | Adaptive **1200ms**, bỏ entry cũ hơn lần drain trước | Vision call thật ~1.4s; barrier 400ms của spec gần như luôn trả timeline rỗng |
| Ngôn ngữ | System prompt + mô tả vision: **tiếng Anh**; `final_answer` theo ngôn ngữ prompt | JSON/structured output ổn định hơn; tránh trộn ngôn ngữ trong 1 prompt |
| Ảnh gửi vision | Downscale ≤**640px**, JPEG q55 | Rẻ/nhanh hơn ~4x so với frame gốc 1280×800, vẫn đủ thấy popup/toast/loading |
| Chrome | Profile **persistent** `~/.cache/browser-agent/profile`, auto-detect binary, `hide()` (navigator.webdriver=false) | Google Flights/Google search chặn khách lạ mạnh hơn; giữ cookie giữa các lần chạy |
| Ngân sách | `--timeout-secs` (mặc định 180) + LLM timeout 90s + navigate chờ load ≤5s + 300ms quiet + launch watchdog 45s | Spec chỉ có `--max-steps`; thiếu timeout là nguồn treo phổ biến nhất |
| Thất bại | stdout rỗng, **exit code 2** | Giữ stdout tuyệt đối sạch; script dựa vào exit code |
| Lịch sử hội thoại | Giữ **toàn bộ** đến hết `--max-steps`, van an toàn 180k chars | Model gateway có context 300k; thực tế 20 bước ≈ 35k prompt tokens. Van an toàn chỉ kích hoạt ở run bệnh lý và có log WARN |
| JSON sai / id sai | Validate ngữ nghĩa + **1 retry** kèm danh sách lỗi cụ thể → abort | DeepSeek JSON-mode vẫn có thể sai schema; retry có phản hồi lỗi sửa được phần lớn case, retry mù thì không |
| `everyNthFrame` | **1** (spec ghi 3) | Xem §3.1 — với 3, trang tĩnh không phát frame nào |

## 2. Cấu trúc code

```
src/
  main.rs     CLI, tracing (stderr hoặc --log-file), in final_answer ra stdout, exit code
  config.rs   Cli (clap) + env/.env -> Config, LlmEndpoint
  som.js      Set-of-Mark extractor (IIFE, trả JSON string)
  browser.rs  launch/attach, screencast + watch channel, DOM observe, thực thi action
  vision.rs   throttle 400ms, pixel-diff 32x32, semaphore 3, BTreeMap<seq,text>
  llm.rs      BrowserAction (closed toolset), JSON parse/validate, brain + vision client
  agent.rs    Observe -> Think -> Act -> Finish, prompt, lịch sử
tests/
  browser_flow.rs    3 e2e trên Chrome thật + fixture HTML (gate BROWSER_AGENT_E2E=1)
examples/
  smoke.rs           kiểm tra tay lớp CDP, không cần LLM
  vision_probe.rs    kiểm tra screencast/vision framing
```

Ghi chú: spec đặt mọi module trong `main.rs`; ở đây tách thêm `lib.rs` để integration test gọi được `BrowserSession` mà không cần binary. Đây là khác biệt cấu trúc duy nhất.

## 3. Phát hiện khi chạy thật (bằng chứng)

### 3.1 `everyNthFrame: 3` làm mất toàn bộ frame trên trang tĩnh

Chrome chỉ gửi `screencastFrame` khi compositor có thay đổi. Một trang tĩnh (fixture `file://`, `http://127.0.0.1`, example.com sau khi load xong) chỉ paint 1–2 lần ⇒ với `everyNthFrame=3` **không frame nào được gửi**:

```
[probe] saw screencast frame: false after 15.19s     # everyNthFrame=3
[probe] saw screencast frame: true  after 0.20s      # everyNthFrame=1
```

Hệ quả nếu giữ 3: không có error screenshot từ buffer (vi phạm AC3) và không có Vision Timeline. Spam API không tăng vì đã có throttle 400ms + pixel-diff 3% + semaphore 3.

### 3.2 Race giữa `startScreencast` và listener

Đăng ký listener **sau** khi gọi `Page.startScreencast` làm mất frame đầu tiên — với trang tĩnh đó là frame duy nhất. Đã sửa: tạo listener trước, đồng bộ bằng `oneshot`, rồi mới bật screencast.

### 3.3 `SingletonLock` mồ côi làm treo khởi động vô hạn

Khi một run trước bị kill, Chrome để lại `SingletonLock/SingletonSocket/SingletonCookie` trong profile. Lần chạy sau, Chrome thoát ngay và `Browser::launch` **treo vô hạn** (đã quan sát: test treo >300s). Sửa 2 lớp:

- `clear_stale_profile_lock()`: đọc symlink `SingletonLock` dạng `<host>-<pid>`, nếu `/proc/<pid>` không tồn tại thì xoá 3 lock (chỉ trên Linux).
- Watchdog `tokio::time::timeout(45s, Browser::launch)`, lỗi nêu rõ profile có thể đang bị chiếm.

### 3.4 Thứ tự shutdown

`Browser.close` chỉ được trả lời khi CDP handler còn sống. Bản đầu abort handler trước khi close ⇒ `oneshot canceled`. Đã đổi: stop screencast → close page/browser → abort task.

### 3.5 Cảnh báo deserialize của chromiumoxide với Chrome 158

Chrome 158 gửi event mới (`Network.requestWillBeSentExtraInfo` với field mới) mà protocol sinh của 0.9.1 không biết:

```
WARN chromiumoxide::handler: WS Invalid message: data did not match any variant of untagged enum Message
```

Không ảnh hưởng chức năng (chỉ là event không dùng). Mặc định đã hạ mức log `chromiumoxide=error` để stderr không rác; ai cần debug CDP thì `RUST_LOG=chromiumoxide=debug`.

### 3.6 Vision model phải nhận `image_url`

Probe gateway OpenAI-compatible `https://hy-llm.bioturing.com/v1`:

| Model | Ảnh 1x1 đỏ | Kết luận |
|---|---|---|
| `deepseek-v4.1-flash` | `"Red"` | dùng được cho cả brain + eyes |
| `glm-5.2` | 400 `Model only supports text input` | không dùng được |
| `kimi-k3.1-pro` | content rỗng | không dùng được |

Vì vậy `VISION_*` mặc định fallback về `DEEPSEEK_*`; đổi sang provider vision khác chỉ cần set 3 biến môi trường.

## 4. Kiểm chứng đã chạy

| Hạng mục | Lệnh | Kết quả |
|---|---|---|
| Unit tests | `cargo test --lib` | 20 passed (MSE/thumbnail/downscale, JSON parse, validate, prompt, key map, stale lock, snapshot parse) |
| E2E fixture | `BROWSER_AGENT_E2E=1 cargo test --test browser_flow -- --test-threads=1` | 3 passed (~10s): điền form + `<select>` + submit + `read_text`; click phần tử cách 3000px (auto scroll); error shot lấy từ screencast buffer (không gọi `captureScreenshot`) |
| AC2 (HN) | `./target/release/browser-agent --prompt "Vào https://news.ycombinator.com và cho tôi tiêu đề bài viết top 1 (kèm URL của bài đó)." > out.txt` | exit 0; `out.txt` chỉ có câu trả lời tiếng Việt (tiêu đề + URL); 3 bước, ~15s; toàn bộ log ở stderr |
| Vision pipeline | `RUST_LOG=browser_agent=debug` + task example.com | `vision frame described seq=1/2` mô tả tiếng Anh; timeline vào prompt brain (prompt_tokens 966 → 1312) |
| Failure path | `--max-steps 1`, key sai | exit **2**, stdout **0 byte**, lý do ở stderr |
| Log file | `--log-file /tmp/ba.log` | stdout = câu trả lời, stderr 0 byte, log 11 dòng |
| Release build | `cargo build --release` | OK, ~4 phút (chủ yếu là chromiumoxide_cdp) |
| Run từ cwd bất kỳ | AC2 chạy trong `/tmp/opencode` | Tìm được config nhờ fallback `~/.config/browser-agent/.env`; 4.9s, exit 0 |
| Task nhiều bước | HN: mở comments bài top 1, đếm comment | 3 bước, 7.3s, trả đúng "118 comments" |
| Task khó (Google Flights) | `--max-steps 12` "giá vé rẻ nhất SGN→HAN ngày mai" | Điền đúng SGN→HAN, mở date picker, chọn 14/12, nhưng kẹt ở nút **Search bên trong dialog** → hết 12 bước, exit 2, stdout rỗng. Xem §5.4 |
| Fail + screenshot | `--max-steps 1` | exit 2, stdout 0 byte, `error_shots/err_*.jpg` 1280×800 76KB lấy từ screencast buffer, DOM cuối được dump vào log |
| Shutdown sạch | smoke example | Chrome tự dọn `SingletonLock` sau `--timeout` chờ exit 5s (không còn lock mồ côi) |
| Clippy | `cargo clippy --all-targets` | 0 warning |

## 5. Thử trên app thật: `talk2data.bioturing.com`

### 5.1 Task đọc dữ liệu (guest mode) — PASS

```
--prompt "Vào https://talk2data.bioturing.com, tìm study GSE153075, mở chi tiết, cho biết tên, số samples, số cells, năm công bố"
```
→ exit 0, **4 bước, 11.4s**, trả đúng: tên đầy đủ, 2 samples, 5.3k cells, 2021.
Agent tự đóng popup "What's new?", cuộn danh sách, đọc đúng hàng bảng. Profile persistent giữ `localStorage` nên các lần sau không gặp lại popup.

### 5.2 Đăng nhập — PASS với mật khẩu đúng

Lần đầu (mật khẩu sai, thiếu ký tự đầu) API trả `{"message":"Login was unsuccessful","status":5}` và **UI không hiện lỗi gì** — agent mở dialog, điền đúng email/password, submit 4 kiểu (click, Enter, gõ lại, click toạ độ) mà không biết vì sao fail. Đây là **bug UX của app** (nuốt lỗi đăng nhập), không phải lỗi automation: probe chứng minh giá trị vào đúng field và request được gửi.

Với mật khẩu đúng, `POST /api/v1/user/login` trả:

```json
{"message":{"app_number":33976359,"email_id":"nghia@bioturing.com","expired_at":0,"landing_page_url":"","llm_status":false},"status":0}
```

và set cookie **HttpOnly `t2dauth`** (325 ký tự, domain `talk2data.bioturing.com`). UI chuyển sang trạng thái đăng nhập: banner "limited data" biến mất, menu có thêm **Collections**, **Sonya Beta**, badge **Downloaded** trên các study đã tải, avatar `NG`.

Vì profile Chrome là persistent, cookie session được giữ giữa các lần chạy: run sau của agent khởi động **đã đăng nhập** (không còn banner) — đã kiểm chứng bằng task:

> "xác nhận đăng nhập + tổng studies/cells + 2 study mới nhất 2025"

→ exit 0, 10 bước, 39.8s: tự mở filter **Publication Year**, đặt 2025–2026, đọc `583 studies | 74.2m cells`, liệt kê GSE267929 (50.8k cells) và GSE234919 (9.9k cells). Điểm trừ nhỏ: agent nhận nhầm avatar `NG` ở góc dưới-trái thành "1 NG" ở header và click sai toạ độ vài lần trước khi kết luận đúng.

Ảnh trạng thái đăng nhập: `/tmp/opencode/t2d_shots/login_state.jpg`.

**Bảo mật**: mật khẩu chỉ truyền qua argv cho example chẩn đoán, không nằm trong repo, không nằm trong tài liệu; log tạm đã được scrub. Không thử nhiều mật khẩu (tránh hành vi dò).


## 6. Hạn chế đã biết

1. **Một tab**. Không switch tab, không iframe/shadow-DOM (som.js chỉ quét light DOM của top document).
2. **HTML tĩnh thuần** (không có phần tử tương tác) thì DOM block rỗng; agent phải dùng `read_text` — prompt đã nhắc.
3. **Error screenshot** lấy từ buffer chỉ khi vision bật; khi `--enable-vision false` sẽ fallback 1 lần `Page.captureScreenshot` (có log rõ ràng).
4. **Site chống bot mạnh** (Google Flights, captcha) có thể vẫn chặn; profile persistent + `navigator.webdriver=false` chỉ giảm chứ không xoá.

   Đo thực tế (14/12/2026): agent vào được Google Flights, tự chọn SGN→HAN, mở date picker, chọn đúng ngày, nhưng nút **Search nằm trong dialog** (không nằm trong danh sách phần tử tương tác ở các lần observe sau, do dialog render lại) nên agent thử `click_coords` / `Escape` / `scroll` mà không bấm được. Đây là giới hạn của việc chỉ nhìn DOM + mô tả vision, không phải lỗi hạ tầng. Hướng cải thiện nếu cần: (a) cho `som.js` quét cả node trong `<dialog>`/`[role="dialog"]` với ưu tiên riêng, (b) thêm action `click_text` (tìm theo accessible name), (c) tăng `--max-steps`.
5. **`chromiumoxide` 0.9.1 vs Chrome 158**: event mới có thể chỉ log warning; nếu một ngày Chrome đổi schema của command đang dùng (Page/Input/Runtime) thì cần nâng crate.
6. **`--headless false`** cần `$DISPLAY`; máy không có màn hình phải dùng headless.
7. Vision timeline là **mô tả**, không phải nguồn số liệu; mọi con số phải qua `read_text` (prompt quy định rõ).
