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

## 6. `browser-agent mcp` vs Playwright MCP (đo 2026-12-16)

Phần 1–4 so **socket trần** với Playwright MCP. Phần này so **MCP với MCP**: cùng
external agent loop (`bench/mcp_agent.py`, model `deepseek-v4.1-flash`, temperature 0,
tối đa 30 step, action chạy tuần tự), cùng task, cùng máy/Chrome headless. Hai bên:

| | `browser-agent mcp` | Playwright MCP |
|---|---|---|
| Tiến trình | `target/release/browser-agent mcp --session <name>` (stdio) | `npx -y @playwright/mcp@latest --headless --isolated` |
| Browser layer | wrapper mỏng gọi daemon `agent-browser` qua unix socket | Playwright trực tiếp trong tiến trình MCP |
| Auth | `--storage-state <file>` + tool `browser_cookies`/`browser_storage*`/`browser_auth` | `--storage-state=<file>` |
| System prompt | 14 browser tool của ours (~540 token cho task fixture) | 11 tool của Playwright (~385 token) |

Cách đo: mỗi cấu hình chạy **1 lần**; `steps` = số LLM call, `tool calls` = tổng số
lần gọi tool, `wall` = thời gian sau `initialize` (không tính handshake), token lấy
từ `usage` của API (prompt token là tổng cộng dồn qua các step vì history lớn dần),
`tool time` = tổng thời gian chờ MCP tool. Cột `init` là spawn + handshake.

### 6.1 Fixture local (`tests/fixtures/*`, HTTP server 127.0.0.1)

| Task | Stack | Steps | Tool calls | Wall (s) | Prompt tok | Completion tok | Tool time (s) | Init (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| `form.html`: điền Ada/Lovelace/Japan + Submit + đọc thông báo | browser-agent MCP | 6 | 7 | **10.50** | 5,902 | 349 | 2.64* | **0.005** | PASS |
| form | Playwright MCP | 6 | 7 | 11.21 | **5,676** | 372 | **1.34** | 1.286 | PASS |
| `async.html`: Load products, đợi catalog, liệt kê sản phẩm | browser-agent MCP | 8 | 7 | 12.11 | 6,883 | 362 | 1.82* | **0.005** | PASS |
| async | Playwright MCP | 7 | 6 | **10.49** | **5,952** | 317 | **1.28** | 1.411 | PASS |
| `reports.html`: đợi báo cáo, đọc Revenue + Top region | browser-agent MCP | 5 | 4 | **8.91** | 3,646 | 272 | **2.47*** | **0.003** | PASS |
| reports | Playwright MCP | 5 | 4 | 12.78 | **3,464** | 252 | 5.63** | 1.009 | PASS |

\* `browser_snapshot`/tool đầu tiên của ours gồm **lazy connect**: bootstrap daemon +
mở Chrome ~1.7–2.5 s, nên tổng tool time của phiên ngắn bị cộng thời gian khởi động
này. Playwright khởi động Chrome ở phía server MCP (không nằm trong `init`).
\*\* Playwright chọn `browser_wait_for {time: 5}` (chờ cố định 5 s); ours đợi bằng
điều kiện rồi `browser_read` (115 ms + 4 ms).

### 6.2 Real site: talk2data.bioturing.com (cần login)

Cookie talk2data được clone từ Chrome thật bằng script local (không sửa profile thật),
tạo file Playwright storage-state (21 cookies, có `t2dauth`), truyền cho cả hai bằng
`--storage-state`; clone mới trước mỗi lần chạy, xóa sau khi đo và không đưa vào repo.
Hai bên không chạy song song.

| Task | Stack | Steps | Tool calls | Wall (s) | Prompt tok | Completion tok | Tool time (s) | Init (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| Analysis: đóng popup/tour/tooltip, thêm CD3E qua Add genes, Escape, đợi dot plot, đọc legend Average expression | browser-agent MCP | 19 | 18 | **48.40** | 130,734 | 1,346 | **13.77** | **0.005** | PASS (CD3E, 0–1.54) |
| Analysis | Playwright MCP | 12 | 16 | 52.53 | **84,821** | 887 | 31.60 | 0.995 | PASS (CD3E, 0–1.54) |
| Studies: đóng popup, mở tab Studies, tìm GSE153075, đọc tiêu đề đầy đủ | browser-agent MCP | 6 | 5 | **21.07** | **12,703** | **447** | 12.93 | **0.004** | PASS |
| Studies | Playwright MCP | 9 | 8 | 28.11 | 33,143 | 605 | **13.20** | 1.071 | PASS |

Tổng thời gian tool theo tên (ms, cộng các lần gọi trong phiên):

| Tool | Analysis Playwright | Analysis browser-agent | Studies Playwright | Studies browser-agent |
|---|---|---|---|---|
| `browser_click` | 14,977 | 4,172 | 3,729 | 1,932 |
| `browser_navigate` | 7,451 | 6,955 | 7,299 | 7,437 |
| `browser_wait_for` | 8,111 | 141 | — | 84 |
| `browser_snapshot` | 772 | 1,762* | 695 | 1,775* |
| `browser_type` / `browser_fill` | 39 | 162 | 1,473 | 1,697 |
| `browser_press*` | 52 | 209 | — | — |
| `browser_take_screenshot` | 202 | 109 | — | — |
| `browser_read` | — | 257 | — | — |

\* Gồm lazy connect + Chrome boot lần đầu của ours.

### 6.3 Nhận xét

- **Khởi động**: `initialize` của `browser-agent mcp` 3–5 ms (không spawn gì, lazy
  connect) so với 1.0–1.4 s của Playwright MCP (spawn npx + Node). Cái giá là tool
  đầu tiên của ours trả thêm ~1.7–2.5 s để bootstrap daemon + Chrome.
- **Tool latency**: với action, MCP của ours thừa hưởng lợi thế socket của phần 1 —
  click trên talk2data 4.2 s vs 15.0 s (Analysis), 1.9 s vs 3.7 s (Studies); tổng
  tool time Analysis 13.8 s vs 31.6 s. Navigate tương đương (cùng trang mạng thật).
- **Token**: không thắng tuyệt đối. System prompt của ours dài hơn (~+150 token/call
  cho 14 tool) nên fixture ngắn tốn hơn 4–16% prompt token; Studies ours ít step hơn
  nên tốn 12.7k vs 33.1k token; Analysis ours nhiều step hơn (19 vs 12) nên tốn
  130.7k vs 84.8k. Số step phụ thuộc model/ngữ cảnh và chỉ chạy 1 lần mỗi cấu hình —
  không kết luận token thắng/thua từ các số này.
- **Wall time**: LLM latency chi phối (Analysis: LLM+overhead ≈ 20.9 s của Playwright
  vs 34.6 s của ours do 19 vs 12 step; Studies: 14.9 s vs 8.1 s). Wall chênh lệch
  nhỏ giữa các phiên không có ý nghĩa thống kê, nhưng tool time thấp giúp ours bớt
  nhạy với số action.
- **Auth**: `--storage-state` hoạt động trên cả hai stack với cookie clone; `browser-agent
  mcp` nạp cookies qua daemon `state_load` trước khi agent làm gì, login thành công,
  không cần `DEEPSEEK_API_KEY` ở phía server MCP.
- **Độ đúng**: cả 10 lần chạy đều PASS; Analysis trả đúng CD3E + legend Average
  expression 0–1.54; Studies trả đúng tiêu đề
  `Co-emergence of cardiac and gut tissues promotes cardiomyocyte maturation within human iPSC-derived organoids`.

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
