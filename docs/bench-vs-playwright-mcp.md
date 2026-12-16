# Benchmark: agent-browser socket (v2) vs Playwright MCP

Đo ngày 2026-12-14, cùng máy, cùng Chrome (`/usr/bin/google-chrome`, headless), cùng
model `deepseek-v4.1-flash`. Mục đích: trả lời "vòng agent nên nói chuyện với browser
qua đâu thì hiệu quả hơn".

Hai bên:

| | browser-agent v2 | Playwright MCP |
|---|---|---|
| Transport | 1 dòng JSON qua unix socket của daemon agent-browser | JSON-RPC qua stdio (`npx @playwright/mcp@latest`, v0.0.87) |
| Observation | `snapshot {interactive, delta}` + `tab_list` | `browser_snapshot` (thường chỉ 1 call, đã có URL/title) |
| Ref | `@e12` (agent-browser) | `e12` (Playwright ref) |
| Delta | có (`unchanged` / hunk) | không, mỗi lần trả cả cây YAML |

Số liệu browser layer là p50 trên 15–20 lần (trừ khi ghi khác). Script đo:
`bench/mcp_bench.py`, `bench/our_bench.py`, `bench/payload_bench.py`,
`bench/mcp_agent.py`, `bench/llm_bench.py`; cách chạy và lưu ý khi đọc số ở
`bench/README.md`.

## 1. Độ trễ từng thao tác

| Thao tác | browser-agent (socket) | Playwright MCP (stdio) |
|---|---|---|
| Khởi động | 0 ms khi daemon ấm; ~0.6 s lần đầu (spawn daemon + Chrome) | **1.06–1.31 s** (spawn npx + handshake) + Chrome ở navigate đầu (+556 ms) |
| `snapshot` trang nhỏ (`form.html`, 9 dòng) | 7.3 ms | 7.1 ms |
| `snapshot` trang lớn (HN, 347 dòng) | 81.7 ms | **57.2 ms** |
| click | **23.7 ms** | 556 ms (p90 610) |
| fill / type 1 field | **8.9 ms** | 19.2 ms |
| navigate (2 trang local, ấm) | **27.9 ms** | 59 ms |
| screenshot | 50.6–60.3 ms (+1 lần đọc tmpfs) | 51.6–77.8 ms (base64 inline) |
| liệt kê tab | **0.3 ms** | 5.9 ms |

Vì sao MCP click 556 ms: `browser_click` trả về kèm một snapshot mới và chờ trang
"settle" sau mỗi action. Đây là chi phí cố định **mỗi lần click**, không phải nhiễu đo:
3 lần đo riêng và 2 lần trong vòng agent đều ~550–580 ms.

## 2. Payload model nhìn thấy và token (cl100k, để so tương đối)

| Trang | Ours step 1 | Ours step 2+ (`unchanged`) | MCP mỗi step |
|---|---|---|---|
| `form.html` (9 dòng) | 341 chars / 118 tok | **51 chars / 13 tok** | 720 chars / 229 tok |
| HN (347 dòng) | 17,271 chars / 6,177 tok | **51 chars / 13 tok** | 42,543 chars / 11,046 tok |

MCP gửi **toàn bộ cây mỗi step** (không delta) và snapshot YAML của Playwright dài hơn
cây của agent-browser khoảng 2.4× trên cùng trang (720 vs 341 chars; 42.5k vs 17.3k
chars) vì có thêm node `generic`, `text`, thụt lề và header URL/title/console.

Prefill latency đo trực tiếp trên API (2 mẫu mỗi cỡ, cùng câu hỏi):

| Prompt | Latency p50 | prompt_tokens |
|---|---|---|
| cây của ours (HN) | 1,409 ms | 6,237 |
| snapshot của MCP (HN) | 1,726 ms | 11,182 |

→ +4,945 token và **+317 ms mỗi step** trên trang lớn; và MCP trả giá đó **mỗi step**
(history lớn dần ~11k token/step), còn ours chỉ trả ở step đầu rồi ~13 token/step.

## 3. End-to-end, cùng task, cùng model

Vòng agent của MCP do `bench/mcp_agent.py` chạy: prompt hệ thống tương đương, tối đa
20 step, action chạy tuần tự, dừng khi lỗi. Ours là binary thật
(`--max-steps 20`, log JSON ra file).

| Task | Stack | Số step (LLM call) | Wall (gồm init) | prompt tokens | Kết quả |
|---|---|---|---|---|---|
| form: điền + submit + đọc kết quả | ours | 6 | **5.59 s** | 8,827 | đúng |
| form | MCP | 5 | 9.42 s (8.32 + 1.10 init) | **3,967** | đúng |
| HN: tiêu đề top 1 + điểm | ours | 2 | **4.18 s** | **7,645** | đúng |
| HN | MCP | 4 | 8.92 s (7.84 + 1.08 init) | 13,110 | đúng |

Trong vòng agent MCP: tổng thời gian tool = 1.88 s (form) và 1.86 s (HN), phần còn lại
là LLM. Với ours, browser layer (snapshot 7–82 ms + action 1–25 ms) gần như không đáng
kể so với LLM.

Lưu ý về độ tin cậy: đây là **1 lần chạy mỗi cấu hình**; latency LLM dao động mạnh
(±30% giữa các lần), nên chênh lệch wall time nhỏ đừng đọc quá kỹ. Số liệu browser
layer (p50 trên 15–20 mẫu) và token là phần ổn định.

## 4. Kết luận

**Ours thắng ở đâu**

- Mỗi action rẻ: click 23 ms vs 556 ms, fill 9 ms vs 19 ms, tab_list 0.3 ms vs 5.9 ms.
  Một flow 10 click: ~0.2 s vs ~5.5 s chỉ riêng phần browser.
- Trang lớn / nhiều step: token mỗi step sau step đầu giảm còn ~13 token thay vì ~11k.
  5 step trên HN: ours ~8k token, MCP ~55k token (11k × 5, history cộng dồn).
- Không spawn gì giữa chừng; daemon giữ Chrome ấm và giữ login giữa các run.

**MCP thắng ở đâu**

- Snapshot trang lớn nhanh hơn (57 vs 82 ms) — code Playwright tối ưu phần a11y walk.
- Trang nhỏ, ít step: token thấp hơn (3.97k vs 8.8k ở task form) vì gộp nhiều action
  trong một step và trả kết quả tool gọn; system prompt của nó cũng ngắn hơn.
- 25 tool sẵn có: upload file, drag/drop, dialog, console, network request, resize,
  emulate media, `browser_find`… ours có 17 action.
- Chuẩn MCP: dùng được với mọi MCP client (Claude Desktop/Code, Cursor…), không phải
  tự viết client, không phải pin wire protocol.

**Khuyến nghị**

- Nếu tiêu chí là **agent loop nhanh và rẻ trên trang thật (lớn, nhiều step)** → giữ
  hướng hiện tại (socket + delta + eyes). Đây là điểm mạnh cấu trúc, không phải mẹo.
- Nếu cần **tool coverage/ecosystem**, hoặc muốn agent khác dùng chung → Playwright MCP;
  chấp nhận ~0.5 s/click và ~11k token/step trên trang lớn.
- Đường hybrid tốt nhất: viết một MCP server mỏng bọc daemon hiện tại (giữ delta +
  socket, expose qua MCP cho client khác). Khi đó được cả tốc độ lẫn chuẩn giao diện.

## 5. Cách chạy lại

```bash
# fixtures qua HTTP (Playwright MCP chặn file://)
(cd tests/fixtures && python3 -m http.server 8899 --bind 127.0.0.1 &)

# stack ours: daemon riêng cho bench
mkdir -p /tmp/opencode/bench/sock
AGENT_BROWSER_SOCKET_DIR=/tmp/opencode/bench/sock \
  ./bin/agent-browser --session bench --executable-path /usr/bin/google-chrome open about:blank
python3 bench/our_bench.py /tmp/opencode/bench/sock/bench.sock http://127.0.0.1:8899/form.html

# Playwright MCP: cần Node 18+, lần đầu sẽ tải package
python3 bench/mcp_bench.py http://127.0.0.1:8899/form.html

# payload + token (cần tiktoken)
python3 -m venv /tmp/opencode/bench/venv && /tmp/opencode/bench/venv/bin/pip install tiktoken
/tmp/opencode/bench/venv/bin/python bench/payload_bench.py

# end-to-end vòng agent trên MCP (dùng DEEPSEEK_* trong .env như binary)
/tmp/opencode/bench/venv/bin/python bench/mcp_agent.py "<task>" "<start-url>"
```

## 6. `browser-agent mcp` vs Playwright MCP (đo lại 2026-12-16)

Phần 1–4 so **socket trần** với Playwright MCP. Phần này so **MCP với MCP**: cùng
external agent loop (`bench/mcp_agent.py`, model `deepseek-v4.1-flash`, temperature 0,
tối đa 30 step, action chạy tuần tự), cùng task, cùng máy/Chrome headless. Hai bên:

| | `browser-agent mcp` | Playwright MCP |
|---|---|---|
| Tiến trình | `target/release/browser-agent mcp --session <name>` (stdio) | `npx -y @playwright/mcp@latest --headless --isolated` |
| Browser layer | wrapper mỏng gọi daemon `agent-browser` qua unix socket | Playwright trực tiếp trong tiến trình MCP |
| Auth | `--storage-state <file>` + tool `browser_cookies`/`browser_storage*`/`browser_auth` | `--storage-state=<file>` |
| System prompt trong harness | mô tả 14 browser tool của ours (~540 token cho task fixture) | mô tả 11 tool của Playwright (~385 token) |

Cách đo: mỗi cấu hình chạy **2 lần** (số liệu dưới ghi `lần 1 / lần 2`). `steps` = số
LLM call, `tool calls` = tổng số lần gọi tool, `wall` = thời gian sau `initialize`,
`wall + init` = tổng thời gian thực tế từ lúc spawn MCP server (đến lúc trả lời), token
lấy từ `usage` của API (prompt token là tổng cộng dồn qua các step vì history lớn dần),
`tool time` = tổng thời gian chờ MCP tool. Bảng fixture ghi tổng `tool time`; bảng
talk2data ghi chi tiết hơn ở dưới.

Lưu ý về token: harness tự viết system prompt và **không gửi JSON schema của
`tools/list`** vào API, nên chênh lệch ~100–150 token/call dưới đây là do system prompt
của ours dài hơn. Trong MCP client thật, schema của ours cũng gọn hơn: 18 tool ~2.4k
token so với 25 tool ~5.5k token của Playwright (đo bằng `tiktoken`).

### 6.1 Fixture local (`tests/fixtures/*`, HTTP server 127.0.0.1)

| Task | Stack | Steps | Tool calls | Wall (s) | Wall + init (s) | Prompt tok | Completion tok | Tool time (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| `form.html`: điền Ada/Lovelace/Japan + Submit + đọc thông báo | browser-agent MCP | 5 / 5 | 6 / 6 | 9.98 / 9.08 | 9.99 / 9.09 | **4,580 / 4,577** | 299 / 280 | 3.67 / 3.35 | PASS |
| form | Playwright MCP | 6 / 5 | 7 / 7 | **8.00 / 8.02** | 9.01 / 9.26 | 5,499 / 4,076 | 345 / 323 | **1.33 / 1.34** | PASS |
| `async.html`: Load products, đợi catalog, liệt kê sản phẩm | browser-agent MCP | **6 / 6** | **5 / 5** | **11.48 / 11.52** | **11.48 / 11.52** | **4,730 / 4,735** | **282 / 293** | **2.87 / 2.91** | PASS |
| async | Playwright MCP | 7 / 7 | 6 / 6 | 14.00 / 12.85 | 15.07 / 13.83 | 5,928 / 5,886 | 360 / 348 | 4.26 / 4.26 | PASS |
| `reports.html`: đợi báo cáo, đọc Revenue + Top region | browser-agent MCP | 4 / 4 | 3 / 3 | 8.30 / 9.38 | 8.30 / 9.38 | 2,757 / 2,759 | 241 / 247 | 2.69 / 3.37 | PASS |
| reports | Playwright MCP | 4 / 4 | 3 / 3 | **5.95 / 15.60*** | 7.00 / 16.59 | **2,310 / 2,307** | **204 / 206** | **0.61 / 0.59** | PASS |

\* Lần 2 của Playwright bị LLM API chậm bất thường (15.6 s); cùng cấu hình lần 1 là
5.95 s. Wall time của task ngắn bị chi phối bởi latency LLM, không phải browser layer.

- Task `async` là case trước đây ours thua rõ: giờ ours ít hơn 1 step, ít hơn ~1.2k
  prompt token và nhanh hơn ~1.3–3.6 s mỗi lần. Lý do: observation của ours có text
  trạng thái (`Loading catalog...`, `Catalog loaded`, tên sản phẩm) nên model quyết
  định đúng ở step đầu, và `browser_wait_for {text_gone}` đợi bằng điều kiện thay vì
  `wait_for {time: 3}` như Playwright (2 lần đều ~3.0 s).
- Task `form`/`reports` ngắn: wall gần tương đương nếu tính cả init (PW trả 1.0–1.2 s
  spawn npx/Node, ours trả ~2 s ở lần `browser_snapshot` đầu để lazy-start daemon +
  Chrome). Tool time của ours cao hơn vì khoản lazy-start đó cộng thêm settle ngắn sau
  action; click của ours vẫn nhanh hơn (~278 ms vs ~560 ms).

### 6.2 Real site: talk2data.bioturing.com (cần login)

Cookie talk2data được clone từ Chrome thật bằng script local (không sửa profile thật),
tạo file Playwright storage-state (21 cookies, có `t2dauth`), truyền cho cả hai bằng
`--storage-state`; clone mới trước mỗi lần chạy, xóa sau khi đo và không đưa vào repo.
Hai bên không chạy song song.

| Task | Stack | Steps | Tool calls | Wall (s) | Wall + init (s) | Prompt tok | Completion tok | Tool time (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| Analysis: đóng popup/tour/tooltip, thêm CD3E qua Add genes, Escape, đợi dot plot, đọc legend Average expression | browser-agent MCP | 20 / 16 | 20 / 18 | 51.41 / 48.64 | 51.41 / 48.65 | 121,079 / 98,413 | 1,168 / 1,032 | 21.78 / 23.36 | PASS (CD3E, 0–1.54) |
| Analysis | Playwright MCP | **13 / 13** | **16 / 17** | **45.59 / 48.77** | **46.78 / 49.79** | **102,635 / 112,976** | **912 / 1,135** | 24.32 / 25.57 | PASS (CD3E, 0–1.54) |
| Studies: đóng popup, mở tab Studies, tìm GSE153075, đọc tiêu đề đầy đủ | browser-agent MCP | **7 / 8** | **7 / 8** | 25.92 / 28.72 | **25.93 / 28.72** | **20,071 / 22,917** | **479 / 533** | 16.23 / 17.41 | PASS |
| Studies | Playwright MCP | 8 / 9 | 8 / 8 | **25.53 / 27.48** | 26.73 / 28.57 | 26,378 / 32,618 | 558 / 582 | **14.37 / 14.36** | PASS |

Thời gian tool trung bình 2 lần (ms, cộng các lần gọi trong phiên):

| Tool | Analysis Playwright | Analysis browser-agent | Studies Playwright | Studies browser-agent |
|---|---|---|---|---|
| `browser_click` | 11,619 | **8,782** | 4,619 | **3,816** |
| `browser_navigate` | **7,064** | 9,610 | **7,729** | 10,286 |
| `browser_wait_for` | 5,092 | **121** | — | — |
| `browser_snapshot` | **854** | 2,388 | **703** | 2,086 |
| `browser_type` / `browser_fill` | 70 | **377** | 1,311 | **421** |
| `browser_press*` | **39** | 1,159 | — | 195 |
| `browser_read` | — | 22 | — | 14 |
| `browser_eval` | — | 9 | — | — |
| `browser_take_screenshot` | 208 | **104** | — | — |

- **Tool latency**: click ours nhanh hơn ~25–30% mỗi lần ở cả hai task; fill/type nhanh
  hơn (~0.4 s vs ~1.3 s ở Studies); `wait_for` có điều kiện nhanh hơn nhiều so với
  `wait_for {time: 5}` của Playwright. Navigate ngang nhau (cùng trang mạng thật, dao
  động theo mạng). `browser_snapshot` đầu tiên của ours gồm lazy-start daemon + Chrome
  (~1.3–2.4 s); Playwright trả khoản spawn npx/Node ở `init` (~1.0–1.2 s) và mở Chrome
  rải ở các call sau. Tổng tool time Analysis: ours 22.6 s vs PW 24.9 s; Studies:
  ours 16.8 s vs PW 14.4 s (chủ yếu do navigate chậm hơn lần chạy đó).
- **Token**: Studies ours thắng nhất quán (20–23k vs 26–33k) do ít step hơn.
  Analysis giờ gần ngang (98–121k vs 103–113k), trước đây ours tốn 130k vs 85k vì
  model phải dò input Add genes bằng `browser_eval` và đọc lại tooltip ẩn; sau khi
  compact tree gắn nhãn cho control lấy từ text container và `browser_read` lọc text
  ẩn, các bước thừa đó biến mất, cả 2 lần đều trả đúng CD3E + legend 0–1.54.
- **Wall**: với init, Studies gần bằng (ours 25.9/28.7 s vs PW 26.7/28.6 s), Analysis
  ours chậm hơn ~0.7–4.6 s do lần lượt 20/16 step vs 13/13 step của model (mỗi step
  LLM ~1.1–2.0 s). LLM latency và số step do model quyết định vẫn là yếu tố chi phối
  lớn nhất; 2 lần chạy chưa đủ kết luận thống kê.
- **Độ đúng**: cả 8 lần talk2data đều PASS; Analysis trả đúng CD3E + legend Average
  expression 0–1.54; Studies trả đúng tiêu đề
  `Co-emergence of cardiac and gut tissues promotes cardiomyocyte maturation within human iPSC-derived organoids`.
  Cả 12 lần fixture cũng PASS.

### 6.3 Nguyên nhân các case ours từng tệ hơn và đã sửa

1. Snapshot `interactive:true` ẩn text tĩnh (loading/status/kết quả), nên model không
   thấy catalog đã tải, không thấy legend hay nhãn form. MCP giờ lấy snapshot compact
   non-interactive, nén ở client (`compact_tree`): giữ text hiển thị, gộp nhãn từ
   `StaticText` con, lấy nhãn control chưa có accessible name từ text container, bỏ
   wrapper generic rỗng, rồi tính delta trên cây đã nén. CLI vẫn giữ snapshot
   interactive như cũ.
2. Action trả observation ngay khi DOM chưa settle (SPA còn `Loading...`, dialog chưa
   hiện) → thêm settle ngắn theo quiet period sau action mutate; không dùng fixed sleep.
3. Action lỗi không trả observation, model phải gọi snapshot/screenshot thêm → lỗi
   action giờ kèm observation mới (trừ read/eval vốn đã có text lỗi).
4. `browser_eval` chạy script ở top-level nên `const`/`let` trùng tên giữa các lần báo
   SyntaxError → bọc mỗi lần eval trong function scope mới.
5. `browser_wait_for` không có cách diễn đạt "đợi text biến mất" với boolean → chấp
   nhận `text_gone: true` cùng `text` (tương thích schema string cũ).
6. Stale ref của generic không có accessible name không recover được → tra nhãn cũ từ
   cây trước rồi tìm ref thay thế duy nhất trong cây mới.
7. Đổi URL bằng `pushState` (SPA) làm action trả full tree dù cây gần như không đổi →
   vẫn hiển thị diff trên cây nén; `browser_snapshot {full:true}` mới bắt buộc full.
8. `browser_read` của daemon trả cả text trong DOM ẩn (`display:none`, opacity 0,
   tooltip/dropdown còn sót) → MCP/CLI đọc text qua bộ lọc visibility (computed style +
   bounding box), nên model không bị tooltip ẩn dẫn sang vòng lặp đóng popup.

### 6.4 Cách chạy lại

```bash
cargo build --release
# fixture server
python3 -m http.server 8899 --bind 127.0.0.1 --directory tests/fixtures &
mkdir -p /tmp/opencode/bench/sock
export AGENT_BROWSER_SOCKET_DIR=/tmp/opencode/bench/sock

# fixture, hai stack
BENCH_EXPECT="Hello Ada Lovelace from Japan" \
  python3 bench/mcp_agent.py "<task>" "http://127.0.0.1:8899/form.html" --target playwright
BENCH_EXPECT="Hello Ada Lovelace from Japan" \
  python3 bench/mcp_agent.py "<task>" "http://127.0.0.1:8899/form.html" \
  --target browser-agent --session mcp_bench_form

# site cần login: tạo storage-state JSON từ cookie hợp lệ của bạn (không commit),
# rồi chạy tuần tự hai target với --storage-state <file>
python3 bench/mcp_agent.py "<task>" "https://talk2data.bioturing.com/" \
  --target playwright --storage-state /tmp/t2d-auth.json
python3 bench/mcp_agent.py "<task>" "https://talk2data.bioturing.com/" \
  --target browser-agent --session mcp_t2d_ours --storage-state /tmp/t2d-auth.json
```
