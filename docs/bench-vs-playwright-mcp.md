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

Lưu ý: mục 3 dùng harness cũ; so sánh MCP công bằng với **cùng system prompt + tool
schema lấy từ `tools/list`** nằm ở mục 6.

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

## 6. `browser-agent mcp` vs Playwright MCP (đo lại 2026-12-16, sửa harness cho công bằng)

Phần 1–4 so **socket trần** với Playwright MCP. Phần này so **MCP với MCP**: cùng
external agent loop (`bench/mcp_agent.py`, model `deepseek-v4.1-flash`, temperature 0,
tối đa 30 step), cùng task, cùng máy/Chrome headless. Hai bên:

| | `browser-agent mcp` | Playwright MCP |
|---|---|---|
| Tiến trình | `target/release/browser-agent mcp --session <name>` (stdio) | `npx -y @playwright/mcp@latest --headless --isolated` |
| Browser layer | wrapper mỏng gọi daemon `agent-browser` qua unix socket | Playwright trực tiếp trong tiến trình MCP |
| Auth | `--storage-state <file>` + tool `browser_cookies`/`browser_storage*`/`browser_auth` | `--storage-state=<file>` |
| System prompt | **dùng chung một prompt duy nhất** (cùng user prompt, cùng rule, cùng `max_tokens`) | **dùng chung một prompt duy nhất** |
| Tool schema | lấy từ `tools/list` của server: 18 tool (~2.4k token) | lấy từ `tools/list` của server: 25 tool (~5.5k token) |
| Tool calling | native `tools` + `tool_choice: auto` của Chat Completions API, model gọi tool trực tiếp | native `tools` + `tool_choice: auto` của Chat Completions API |

Bản đo trước trong file này dùng hai system prompt tự viết khác nhau (`SYSTEM_OURS`
dài hơn, có thêm rule riêng) và không gửi schema `tools/list` vào API — không so sánh
công bằng nên đã bỏ. Harness hiện tại chỉ khác nhau đúng ở **MCP server dưới test**:
cùng system prompt, cùng user prompt, cùng model parameters; tool list là do chính
server quảng bá qua `tools/list` và được gửi thẳng trong field `tools` của API.

Cách đo: mỗi cấu hình chạy **2 lần** (`lần 1 / lần 2`). `steps` = số LLM call,
`tool calls` = số tool MCP đã gọi, `wall` = thời gian sau `initialize`, `wall + init`
= tổng từ lúc spawn MCP server, `prompt tokens` = tổng prompt token API trả về qua
các bước (đã gồm tool schema vì gửi trong `tools`), `tool time` = tổng thời gian chờ
MCP tool.

### 6.1 Fixture local (`tests/fixtures/*`, HTTP server 127.0.0.1)

| Task | Stack | Steps | Tool calls | Wall (s) | Wall + init (s) | Prompt tok | Completion tok | Tool time (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| `form.html`: điền Ada/Lovelace/Japan + Submit + đọc thông báo | browser-agent MCP | 7 / 7 | 6 / 6 | 13.79 / 14.12 | 13.79 / 14.12 | **23,078 / 23,091** | 433 / 396 | 3.41 / 3.48 | PASS |
| form | Playwright MCP | 7 / 7 | 6 / 6 | **12.33 / 14.49** | 13.37 / 15.50 | 41,229 / 41,229 | 414 / 414 | **1.36 / 1.38** | PASS |
| `async.html`: Load products, đợi catalog, liệt kê sản phẩm | browser-agent MCP | **7 / 6** | **6 / 5** | 12.74 / **11.22** | 12.74 / **11.22** | **22,281 / 18,705** | 409 / 325 | 2.15 / 2.00 | PASS |
| async | Playwright MCP | 7 / 7 | 6 / 6 | **12.00** / 12.19 | 13.02 / 13.21 | 40,433 / 40,493 | 350 / 380 | **1.29 / 1.30** | PASS |
| `reports.html`: đợi báo cáo, đọc Revenue + Top region | browser-agent MCP | **4 / 4** | **3 / 3** | **8.06 / 7.53** | **8.06 / 7.53** | **12,004 / 12,004** | **213 / 213** | 1.95 / 1.63 | PASS |
| reports | Playwright MCP | 7 / 7 | 6 / 6 | 11.36 / 14.23 | 12.42 / 15.33 | 40,340 / 40,444 | 381 / 398 | **1.24 / 1.30** | PASS |
| `order.html`: flow đặt hàng dài (contact → shipping → 2 items → promo SAVE10 → confirm, 1.2 s async) | browser-agent MCP | **19 / 18** | **18 / 17** | **35.89 / 34.63** | **35.89 / 34.64** | **81,035 / 75,931** | **1,122 / 1,123** | 5.80 / 6.72 | PASS |
| order (long flow) | Playwright MCP | 24 / 26 | 23 / 26 | 43.46 / 49.09 | 44.60 / 50.08 | 184,770 / 208,172 | 1,341 / 1,609 | **6.01 / 6.47** | PASS |

- Token: ours thấp hơn rõ rệt ở cả 3 fixture (23k vs 41k; 19–22k vs 40k; 12k vs
  40k). Chênh lệch chủ yếu đến từ tool schema thật: Playwright MCP quảng bá 25 tool
  (~5.5k token/lần gọi), `browser-agent mcp` 18 tool (~2.4k token/lần gọi); cộng thêm
  delta/compact observation của ours.
- Wall: `async` và `reports` của ours nhanh hơn hoặc tương đương; `form` gần ngang
  (LLM latency chi phối). `tool time` của ours cao hơn ở fixture ngắn vì
  `browser_snapshot` đầu tiên gồm lazy-start daemon + Chrome (~1.2–2.1 s), còn
  Playwright trả khoản spawn npx/Node ở `init` (~1.0–1.1 s) và mở Chrome ở các call sau.
- Trong benchmark này model không được "gợi ý" theo stack nào; nó tự chọn tool từ
  schema thật. Ví dụ Playwright dùng `browser_fill_form` (gộp 2 field trong 1 call)
  còn ours dùng `browser_fill` cho từng field, nên số tool call của Playwright có thể
  ít hơn dù steps ngang nhau.
- Flow dài `order.html` (17–18 action) cho thấy khác biệt rõ hơn: ours 18–19 step /
  34.6–35.9 s / 76–81k token, Playwright 24–26 step / 43.5–49.1 s / 185–208k token
  (wall nhanh hơn ~20–30%, token thấp hơn ~56–61%). Tool time gần ngang (5.8–6.7 s
  vs 6.0–6.5 s); chênh lệch wall đến từ số LLM round-trip: Playwright phải gọi thêm
  snapshot/console/evaluate/wait_for để kiểm tra trạng thái sau các bước, còn ours
  nhận observation ngay trong kết quả action (settle + diff) nên mỗi bước chỉ 1 call.
  Cả hai đều PASS và trả đúng `LONG-4271`, `$147.00`.

### 6.2 Real site: talk2data.bioturing.com (cần login)

Cookie talk2data được clone từ Chrome thật bằng script local (không sửa profile thật),
tạo file Playwright storage-state (21 cookies, có `t2dauth`), truyền cho cả hai bằng
`--storage-state`; clone mới trước mỗi lần chạy, xóa sau khi đo và không đưa vào repo.
Hai bên không chạy song song.

| Task | Stack | Steps | Tool calls | Wall (s) | Wall + init (s) | Prompt tok | Completion tok | Tool time (s) | Kết quả |
|---|---|---|---|---|---|---|---|---|---|
| Analysis: đóng popup/tour/tooltip, thêm CD3E qua Add genes, Escape, đợi dot plot, đọc legend Average expression | browser-agent MCP | **25** / 30* | **24** / 30* | **68.82** / 116.99* | **68.82** / 117.0* | **257,815** / 335,743* | 2,062 / 3,490* | **21.79** / 50.46* | PASS / FAIL* (PASS: CD3E, 0–1.54) |
| Analysis | Playwright MCP | 25 / 30* | 24 / 30* | 77.81 / **90.70*** | 79.06 / 91.85* | 476,071 / 562,090* | 1,898 / 2,617* | 26.13 / **27.97*** | PASS / FAIL* (PASS: CD3E, 0–1.54) |
| Studies: đóng popup, mở tab Studies, tìm GSE153075, đọc tiêu đề đầy đủ | browser-agent MCP | **10 / 13** | **9 / 12** | **31.67 / 36.37** | 31.68 / 36.37 | **59,351 / 73,647** | **798 / 937** | 14.85 / 15.60 | PASS |
| Studies | Playwright MCP | 13 / 12 | 12 / 11 | 37.80 / **34.99** | 38.90 / **36.01** | 131,281 / 116,403 | 1,029 / 965 | **13.87 / 12.87** | PASS |

\* Lần 2 của cả hai stack trong Analysis chạm trần **30 step** mà model chưa đưa ra
câu trả lời cuối (model tự lặp thao tác/đợi trên trang thật, không phải crash server);
riêng ours còn có một lần `browser_wait_for` timeout 30 s do chọn điều kiện chờ không
bao giờ đúng. Vì vậy 2 lần/cấu hình là quá ít để nói stack nào đúng hơn trên task dài
này; bảng ghi đủ cả lần PASS và lần FAIL thay vì bỏ lần FAIL.

- **Token**: với cùng prompt, ours thấp hơn ở mọi cặp chạy: Analysis 258k/336k vs
  476k/562k (~46–40% thấp hơn); Studies 59–74k vs 116–131k (~48–37% thấp hơn). Phần
  lớn là 18 vs 25 tool schema và observation compact/delta; ngay cả khi cùng 25/30
  step, prompt token mỗi lần gọi của Playwright vẫn cao hơn ~2.5–3k token.
- **Tool latency**: click ours nhanh hơn (Analysis lần PASS 7.5 s vs 10.4 s; Studies
  ~3.0 s vs ~4.0 s), fill/type cũng nhanh hơn; `browser_snapshot` đầu tiên của ours
  gồm lazy-start Chrome (~1.5–2.0 s) nên tổng tool time Studies của ours nhỉnh hơn
  (~14.9–15.6 s vs ~12.9–13.9 s). Navigate ngang nhau (cùng trang mạng thật, dao động
  theo mạng).
- **Wall**: lần PASS Analysis ours nhanh hơn (68.8 s vs 77.8 s); Studies lần 1 ours
  nhanh hơn (31.7 s vs 37.8 s), lần 2 chậm hơn nhẹ (36.4 s vs 35.0 s). Số step do
  model quyết định (10–30) và LLM latency (~2–3 s/call ở task dài) chi phối wall
  lớn hơn tool time.
- **Độ đúng**: 12 lần fixture đều PASS. Talk2data: Studies 4/4 PASS, trả đúng tiêu đề
  `Co-emergence of cardiac and gut tissues promotes cardiomyocyte maturation within human iPSC-derived organoids`;
  Analysis mỗi stack 1/2 PASS, lần PASS trả đúng CD3E + legend 0–1.54.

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
   tooltip/dropdown còn sót) → đọc text qua bộ lọc visibility (computed style +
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
