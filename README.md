# browser-agent

CLI Rust: **một prompt vào, đúng câu trả lời ra stdout**. Nó không tự lái Chrome;
nó nói chuyện trực tiếp với daemon của
[`vercel-labs/agent-browser`](https://github.com/vercel-labs/agent-browser) qua unix
socket, và dùng một model DeepSeek làm "brain" + một model vision làm "eyes".

```bash
browser-agent --prompt "Vào https://news.ycombinator.com lấy tiêu đề bài top 1" > out.txt
cat out.txt   # chỉ có câu trả lời
```

## Vì sao viết lại (v1 → v2)

v1 tự viết toàn bộ lớp CDP (chromiumoxide, som.js, screencast, vision worker) — ~3.5k
dòng kèm nhiều bug tự gây (SingletonLock, race screencast, đóng nhầm tab của người
dùng khi attach). agent-browser đã làm tốt phần đó và **đã có daemon giữ Chrome ấm**,
nên v2 bỏ hẳn lớp CDP: mỗi action là **một dòng JSON qua socket** (~1 ms), không spawn
process. Chi tiết và các phương án đã loại: [spec](docs/superpowers/specs/2026-12-14-agent-browser-wrapper-design.md).

## Cài đặt

```bash
./install.sh                 # tải agent-browser v0.45.0 (release binary, không cần Node) vào ./bin
cp .env.example .env         # điền DEEPSEEK_API_KEY
cargo build --release
./target/release/browser-agent --prompt "Vào https://example.com, trang này nói gì?" > out.txt
```

`install.sh` pin **v0.45.0** vì wire protocol không được document; nó kiểm tra sha256
của release trước khi cài. Chrome dùng bản có sẵn (`BG_CHROME`, mặc định
`/usr/bin/google-chrome`).

Lần chạy đầu: daemon + Chrome khởi động (~0.6 s), các lần sau dùng lại daemon nên
vào trang gần như ngay. Session cố định giữ **login qua các lần chạy**; muốn đăng nhập
một lần thì chạy `--headed` rồi làm tay trong cửa sổ đó.

## Cách dùng

```bash
browser-agent -p "Điền form đăng ký ở tests/fixtures/form.html rồi đọc thông báo" --headed
browser-agent -p "..." --max-steps 40 --timeout-secs 300
browser-agent -p "..." --look false --log-file run.log
```

Xem agent làm gì: `--headed` mở cửa sổ Chrome; log chi tiết:
`RUST_LOG=browser_agent=debug browser-agent -p "..." --log-file run.log`.

## Hợp đồng ra

- **stdout**: đúng một thứ — `final_answer` của action `finish`. Không log, không
  tiến trình.
- **stderr** hoặc `--log-file`: mọi log (step, token, latency, lỗi daemon).
- **exit 0** = xong. **exit 2** = fail và **stdout rỗng**: hết `--max-steps`, quá
  `--timeout-secs`, JSON sai 2 lần, không tìm thấy binary, daemon chết.
- Run fail hoặc timeout vẫn để lại ảnh + cây DOM cuối ở `target/browser-agent/`.

## Cấu hình

| Biến | Ý nghĩa | Mặc định |
|---|---|---|
| `DEEPSEEK_API_KEY` | key brain (bắt buộc) | — |
| `DEEPSEEK_BASE_URL` | base URL OpenAI-compatible | `https://api.deepseek.com/v1` |
| `DEEPSEEK_MODEL` | model brain | `deepseek-chat` |
| `VISION_API_KEY` | key eyes | fallback brain |
| `VISION_BASE_URL` | base URL eyes | fallback brain |
| `VISION_MODEL` | model eyes (phải nhận `image_url`) | fallback brain |
| `BG_SESSION` | session agent-browser (1 daemon + 1 profile) | `browser-agent` |
| `BG_CHROME` | Chrome executable | `/usr/bin/google-chrome` |
| `BG_BINARY` | đường dẫn binary agent-browser | `./bin/agent-browser` → `PATH` |
| `AGENT_BROWSER_SOCKET_DIR` | nơi chứa socket của daemon | theo agent-browser |
| `BG_SCREENSHOT_DIR` | nơi lưu ảnh debug khi fail | `target/browser-agent` |

Thứ tự: cờ CLI → biến môi trường → `.env` (gần nhất trước) → `~/.config/browser-agent/.env`.

| Cờ | Mặc định | Ý nghĩa |
|---|---|---|
| `--prompt, -p` | bắt buộc | việc cần làm |
| `--max-steps` | `20` | số vòng observe → think → act |
| `--timeout-secs` | `180` | trần thời gian toàn run |
| `--headed` | tắt | hiện cửa sổ Chrome |
| `--look <bool>` | `true` | bật/tắt phân tích ảnh chụp |
| `--log-file` | stderr | ghi log ra file |
| `--agent-browser` | tự tìm | đường dẫn binary agent-browser |
| `--session` | `browser-agent` | session daemon (đổi = profile/login khác) |
| `--chrome` | `/usr/bin/google-chrome` | Chrome executable |

## Một step chạy thế nào

```
snapshot {interactive, delta}  +  tab_list        ← 2 request, ~7 ms tổng
        ↓
prompt (chỉ phần thay đổi của cây a11y) → brain → actions[]
        ↓
từng action gửi thẳng daemon, dừng batch khi action fail hoặc trang đổi
```

- Cây accessibility tree kèm ref `@e12`. **Ref là cách duy nhất** để click/fill.
- Step đầu (và sau `navigate`/`back`/tab switch) là cây đầy đủ; các step sau dùng
  delta: `unchanged` hoặc một hunk "thay N dòng ở dòng L".
- Model tự xin lại cây đầy đủ bằng `{"action":"snapshot","full":true}`; wrapper tự
  force full sau mọi thay đổi baseline.
- Batch dừng ngay khi một action fail, khi URL đổi (wrapper kiểm tra `url` sau mỗi
  click/Enter/eval) hoặc khi đổi tab: model không bao giờ click bằng ref nó chưa thấy.

## Action set

| Action | Ghi chú |
|---|---|
| `navigate {url}` | chỉ http/https/file/about:blank |
| `snapshot {full?}` | xin lại cây; `full:true` bỏ delta |
| `click {ref}` | fail khi phần tử bị che |
| `fill {ref,text}` / `type {ref,text,enter?}` | `type` + `enter` = type rồi Enter |
| `press {key}`, `select {ref,value}` | |
| `scroll {delta_y}` | âm = lên |
| `back`, `wait {ms}`, `read {selector?}`, `eval {script}` | `read` không selector = cả trang |
| `tab_new {url?}`, `tab_list`, `tab_switch {tab_id}`, `tab_close {tab_id?}` | `tab_id` dạng `t1`; không cho đóng tab cuối |
| `look {question}` | ảnh chụp → model eyes → text (tối đa 6 lần/run) |
| `finish {final_answer}` | in ra stdout và kết thúc |

## `look`

`look` chụp màn hình vào tmpfs (`/dev/shm/browser-agent/`), đọc bytes, base64 và gửi
thẳng vào model eyes dưới dạng `data:image/jpeg;base64,...`; **ảnh không vào history**,
chỉ câu trả lời text. Dùng khi trang có ảnh/canvas/chart hoặc khi DOM không giải thích
được điều mắt người thấy.

- Tối đa 6 lần/run, 1 lần/step (kể cả lần tự chụp sau khi action fail).
- Model eyes từ chối ảnh hoặc lỗi ⇒ `look` tự tắt cho phần còn lại của run, task vẫn
  xong nhờ DOM (không exit 2).
- `--look false` chỉ tắt phân tích; ảnh debug cuối run vẫn được lưu.

## Giới hạn đã biết

- **Không có attach mode** (`CDP_URL`): agent luôn mở Chrome với profile riêng của
  session. Muốn xem thì `--headed`, không đụng vào Chrome cá nhân.
- Wire protocol **pin theo agent-browser v0.45.0** (xem [docs/wire.md](docs/wire.md)).
  Session do version khác tạo sẽ bị từ chối kèm 2 version, không đoán mò. Nâng
  version phải chạy lại spike.
- Chỉ những gì agent-browser expose: không có API riêng cho iframe/shadow DOM phức
  tạp; `read`/`eval` là đường đọc text.
- Một session chỉ chạy một run một lúc (`flock`); run thứ hai exit 2 ngay.

## Test

```bash
cargo test                      # unit + CLI, không cần Chrome, không cần key
BROWSER_AGENT_E2E=1 cargo test  # e2e trên daemon agent-browser thật + fixture HTML local
```

Fixture: `tests/fixtures/{form,long,tabs,popup}.html`. Bench socket tay: xem bảng
latency đo được trong [docs/wire.md](docs/wire.md).

## Troubleshooting

| Triệu chứng | Cách xử lý |
|---|---|
| `agent-browser binary not found` | `./install.sh`, hoặc `--agent-browser /path`, hoặc `BG_BINARY` |
| `another run is using session ...` | Run khác đang chạy; đợi, hoặc `--session` khác |
| `daemon socket unreachable` | `agent-browser doctor`, hoặc xoá `<socket_dir>/<session>.*` rồi chạy lại |
| Mất login | Session/profile đã đổi hoặc bị xoá; chạy `--headed` để đăng nhập lại |
| Agent trả lời chung chung | Site chặn/captcha hoặc cây a11y rỗng; xem log `observation`/`action` |
| `look` không trả gì | Model eyes không nhận ảnh; log sẽ nói `look is off for this run` |
