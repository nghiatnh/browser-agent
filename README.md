# browser-agent

CLI Rust điều khiển Chrome tốc độ cao bằng prompt: **một dòng lệnh vào, một câu trả lời ra stdout**.

```bash
browser-agent --prompt "Vào https://news.ycombinator.com và lấy tiêu đề bài viết top 1" > out.txt
cat out.txt   # chỉ có câu trả lời
```

## Kiến trúc

```
              ┌───────────────────── background, push-based ─────────────────────┐
CDP screencast │ frame → watch (ảnh lỗi 0ms) → ack ngay → throttle 400ms →       │
(JPEG q60)     │ pixel-diff 32x32 grayscale (>3%) → semaphore(3) → Vision API    │
              │ → BTreeMap<seq, text>                                            │
              └──────────────────────────────────────────────────────────────────┘
                                │ drain theo đúng thứ tự seq_id
                                ▼
   Observe (som.js: DOM Set-of-Mark) → Think (DeepSeek, JSON action batching)
                                → Act (CDP input thật) → Finish (in stdout, exit 0)
```

- **Brain** (`DEEPSEEK_*`): model text thuần, nhận *Pruned DOM* + *Vision Timeline* + *History*, trả một mảng action.
- **Eyes** (`VISION_*`): cùng endpoint OpenAI-compatible, nhận frame JPEG đã downscale ≤640px, trả 1–2 câu tiếng Anh mô tả UI (popup, toast, lỗi, loading).
- **Closed toolset**: agent chỉ có action browser + ghi log + chụp ảnh lỗi. Không bash, không đọc/ghi file tùy ý.

## Yêu cầu

- Rust 1.85+ (build release), Chrome/Chromium bất kỳ.
- Endpoint OpenAI-compatible cho brain và eyes (DeepSeek, OpenRouter, vLLM, Ollama…).

## Cài đặt

```bash
cp .env.example .env    # điền key
cargo build --release
./target/release/browser-agent --prompt "..." > out.txt
```

## Cấu hình (env / `.env`)

| Biến | Ý nghĩa | Mặc định |
|---|---|---|
| `DEEPSEEK_API_KEY` | key của brain (bắt buộc) | — |
| `DEEPSEEK_BASE_URL` | base URL OpenAI-compatible | `https://api.deepseek.com/v1` |
| `DEEPSEEK_MODEL` | model brain | `deepseek-chat` |
| `VISION_API_KEY` | key của eyes | fallback brain |
| `VISION_BASE_URL` | base URL eyes | fallback brain |
| `VISION_MODEL` | model eyes (phải nhận `image_url`) | fallback brain |
| `CDP_URL` | dùng Chrome đang chạy, ví dụ `http://127.0.0.1:9222` | tự launch |
| `CHROME_PATH` | đường dẫn binary Chrome | auto-detect |
| `BROWSER_AGENT_PROFILE` | profile persistent | `~/.cache/browser-agent/profile` |

Thứ tự tìm Chrome: `CHROME_PATH` → `CHROME` → `/usr/bin/google-chrome*`, `chromium*` → `~/.cache/ms-playwright/chromium-*/chrome-linux/chrome`.

## Cờ CLI

| Cờ | Mặc định | Ý nghĩa |
|---|---|---|
| `--prompt, -p` | bắt buộc | yêu cầu cho agent |
| `--headless <bool>` | `true` | chạy ẩn |
| `--max-steps <n>` | `20` | số vòng Observe→Think→Act |
| `--screenshot-dir <path>` | `./error_shots` | nơi lưu JPEG khi lỗi |
| `--log-file <path>` | stderr | ghi log ra file |
| `--enable-vision <bool>` | `true` | bật/tắt screencast + vision |
| `--timeout-secs <n>` | `180` | ngân sách thời gian toàn run |

## Hợp đồng stdout/stderr

- **stdout**: đúng một thứ — `final_answer`, in ra chỉ khi agent gọi `finish` và đã validate.
- **stderr** (hoặc `--log-file`): mọi log CDP, vision, prompt/response, token usage, lỗi.
- Thất bại (hết `--max-steps`, JSON sai 2 lần, CDP chết, quá `--timeout-secs`): **stdout rỗng, exit code 2**.
- Muốn xem chi tiết: `RUST_LOG=browser_agent=debug ./target/release/browser-agent -p "..." 2>run.log`.

## Action set

`navigate`, `click`, `click_coords`, `type`, `select_option`, `hover`, `press_key`, `scroll`, `wait`, `read_text`, `back`, `new_tab`, `switch_tab`, `close_tab`, `write_log`, `save_error_screenshot`, `finish`.

Batch được thực thi tuần tự; sau mỗi action làm đổi trang, agent kiểm tra URL + `element_id` còn tồn tại, lệch thì cắt batch và báo lại cho vòng sau (tránh click mù vào toạ độ cũ).

### Nhiều tab (kể cả popup OAuth)

- Prompt có block `TABS`: mỗi tab là `[id] title - url`, tab đang active đánh dấu `*`; `element_id` luôn thuộc tab đang active.
- Popup `window.open` / link `target=_blank` được **tự nhận và tự chuyển sang active** ngay sau click/Enter (đối chiếu danh sách target với sổ tab), nên flow "Đăng nhập bằng Google" làm tiếp được trong tab mới; xong thì `switch_tab` về tab cũ.
- `tab_id` không bao giờ tái sử dụng; đóng tab active thì tab bên trái thành active; **không cho đóng tab cuối cùng**.
- Tab action làm id phần tử cũ mất hiệu lực → batch tự dừng sau tab action.
- Screencast/vision/ảnh lỗi **đi theo tab active** (stop tab cũ, clear buffer, start tab mới) nên ảnh lỗi không bao giờ là frame của tab khác.
- Chế độ `CDP_URL` (bám Chrome đang chạy): tab của người dùng **không** bị nhận, không bị switch, không bị đóng; chỉ tab do agent mở mới được đóng khi thoát.

## Cơ chế tiết kiệm

- Screencast JPEG q60, `everyNthFrame=1` (với `3`, trang tĩnh không phát frame nào — xem DESIGN_NOTES §3.1).
- Throttle 400ms/frame, pixel-diff 32x32 grayscale (>3% MAD) trước khi gọi API.
- Tối đa 3 request vision đồng thời; hết slot thì drop frame (không xếp hàng vô hạn).
- Ảnh gửi vision được downscale ≤640px, q55.
- DOM prune: tối đa 180 phần tử tương tác, text ≤80 ký tự/phần tử; trước khi cắt, phần tử được **ưu tiên**: trong dialog/modal đang mở → trong viewport → theo loại (input/button/select trước link). Nhờ vậy nút "Search" trong date picker của Google Flights không bị 60 ô lịch đẩy ra khỏi danh sách.

## Test

```bash
cargo test                     # unit tests (không cần Chrome, không cần API key)
BROWSER_AGENT_E2E=1 cargo test # thêm e2e trên Chrome headless với fixture HTML local
```

Fixture e2e phủ: `som.js`, click chuột thật, `type` (kể cả fallback native setter cho controlled input), `<select>`, click phần tử nằm ngoài viewport (auto scroll-into-view), `read_text`, popup `window.open` tự thành tab active + `switch_tab`/`close_tab` + chặn đóng tab cuối, screencast chạy lại theo tab mới.

Chẩn đoán tay (không cần LLM):

```bash
cargo run --release --example smoke -- tests/fixtures/form.html   # kiểm tra lớp CDP
cargo run --release --example vision_probe -- https://example.com # kiểm tra screencast/vision
cargo run --release --example login_probe -- <url> <email> <password>  # chẩn đoán form login + network tap
cargo run --release --example proto_bench                            # đo chi phí từng primitive CDP (so với Playwright: DESIGN_NOTES §7)
```

## Ghi chú thiết kế

Xem [DESIGN_NOTES.md](DESIGN_NOTES.md) để biết các chỗ cố ý khác spec và lý do kỹ thuật.

## Troubleshooting

| Triệu chứng | Nguyên nhân / cách xử lý |
|---|---|
| `Chrome did not start within 45s; the profile ... may be locked` | Một Chrome khác đang dùng cùng profile. Đóng nó, hoặc dùng `BROWSER_AGENT_PROFILE` khác. Lock mồ côi (PID đã chết) được tự dọn trên Linux |
| Không thấy log vision | Vision mặc định log ở mức `debug`: `RUST_LOG=browser_agent=debug` |
| `WS Invalid message: data did not match any variant` | Chrome mới hơn protocol sinh của `chromiumoxide`; vô hại, đã hạ xuống `error` |
| `browser-agent: missing environment variable DEEPSEEK_API_KEY` | Chưa có `.env` hoặc chưa export key |
| Agent trả lời chung chung, không có số liệu | Site chặn/captcha hoặc DOM rỗng; xem `VISION TIMELINE` và `HISTORY` trong log để biết nó kẹt ở đâu |
| Muốn xem mọi prompt gửi model | `RUST_LOG=browser_agent=debug ... 2> run.log` rồi grep `brain exchange` / `vision frame described` |
