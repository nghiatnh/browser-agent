# Wire protocol của agent-browser (đo trên v0.45.0)

Đo ngày 2026-12-14 bằng `spike/proxy.py` (proxy trong suốt, log request/response thật)
và client Python nói thẳng socket. Không suy đoán từ docs.

## Transport

- Unix socket `<socket_dir>/<session>.sock`, **mỗi request một dòng JSON, đọc một dòng JSON**.
- `socket_dir`: `AGENT_BROWSER_SOCKET_DIR` → `$XDG_RUNTIME_DIR/agent-browser` →
  `~/.agent-browser` → `<tmp>/agent-browser`.
- Windows: TCP, port đọc từ `<socket_dir>/<session>.port`.
- Response echo lại `id` của request.

```json
{"action":"snapshot","id":"r354444","interactive":true,"plugins":[],"settings":{"proxy-bypass":"127.0.0.1,localhost,::1"}}
{"success":true,"data":{...},"id":"r354444"}
{"success":false,"error":"Unknown ref: e1","id":"r391039"}
```

`plugins` và `settings` **không bắt buộc** (client tự viết chỉ cần `action` + `id` + params;
đã thử 200 request không có 2 field này, daemon trả bình thường).

## Envelope từng action

| Việc | Request (ngoài `action`, `id`) | Response `data` (ngoài `lifecycle`) |
|---|---|---|
| mở trang | `{"action":"navigate","url":"https://..."}` | `{url, ...}` |
| back / reload | `{"action":"back"}` / `{"action":"reload"}` | `{url}` |
| snapshot | `{"action":"snapshot","interactive":true,"delta":true?"}` | xem dưới |
| click | `{"action":"click","selector":"@e1"}` | `{clicked:"@e1"}` |
| fill | `{"action":"fill","selector":"@e1","value":"text"}` | `{filled:...}` |
| type | `{"action":"type","selector":"@e1","text":"abc"}` | `{typed:...}` |
| select | `{"action":"select","selector":"@e1","values":"Japan"}` | `{selected:...}` |
| press | `{"action":"press","key":"Enter"}` | `{}` |
| scroll | `{"action":"scroll","direction":"down","amount":400}` | `{scrolled:true}` |
| wait | `{"action":"wait","timeout":100}` (ms) | `{}` |
| read (toàn trang) | `{"action":"read","timeout":10000,"tls":{...}}` | `{content:"..."}` |
| eval | `{"action":"evaluate","script":"1+1"}` | `{result:...}` |
| screenshot | `{"action":"screenshot","path":"/dev/shm/x.jpg","annotate":false,"fullPage":false,"selector":null}` | `{path:"/dev/shm/x.jpg"}` |
| url / title | `{"action":"url"}` / `{"action":"title"}` | `{url}` / `{title}` |
| tab list | `{"action":"tab_list"}` | `{tabs:[{tabId:"t1",title,url,active,targetId,type,label,keep}]}` |
| tab new | `{"action":"tab_new","url":"https://..."}` | `{tabId:"t2",total:2,url}` |
| tab switch | `{"action":"tab_switch","tabId":"t2"}` | `{tabId}` |
| tab close | `{"action":"tab_close","tabId":"t2"}` | `{closed:"t2",total}` |
| dialog | `{"action":"dialog","response":"status"\|"accept"\|"dismiss"}` | `{hasDialog:bool,...}` |

Ghi chú: `tabId` là **chuỗi** (`t1`, `t2`) và **không tái sử dụng** — không phải số.
`open` của CLI map thành `navigate`, `eval` map thành `evaluate`, `wait` dùng field
`timeout` (ms), `select` dùng field `values` (số nhiều).

## `snapshot`

Không delta — `data` gồm:

```json
{"origin":"https://example.com/",
 "refs":{"e1":{"name":"Learn more","role":"link"}},
 "removedRefs":[],
 "snapshot":"- link \"Learn more\" [ref=e1]"}
```

Có delta (`delta:true`) — refs gộp vào `data.snapshot`, và có 3 dạng:

```json
{"snapshot":{"kind":"full","revision":1,"refs":{"e2":{...}},"tree":"- link \"Learn more\" [ref=e2]"}}
{"snapshot":{"kind":"unchanged","baseRevision":1,"revision":2}}
{"snapshot":{"kind":"delta","baseRevision":1,"revision":2,
             "treeChange":{"startLine":3,"deleteCount":1,"lines":["- button \"Go\" [ref=e5]"]},
             "refs":{...},"removedRefs":["e2"]}}
```

Cả hai dạng đều đã gặp thật: `tree` luôn là một chuỗi nhiều dòng, còn `lines` có thể
là **một chuỗi nhiều dòng** hoặc **mảng chuỗi** (hunk ngắn, vd. sau `fill` — đo lại
2026-12-15 trên v0.45.0). Parser phải nhận cả hai. `treeChange` áp theo dòng, gốc 0.
`kind:"delta"` chỉ xuất hiện khi cây thực sự đổi.

## Không có batch phía server

`{"action":"batch",...}` → `{"success":false,"error":"Not yet implemented: batch"}`.
Lệnh `agent-browser batch` của CLI là client-side (N request). ⇒ Mỗi step cần **2
request**: `snapshot` (chính) + `tab_list` (cho block TABS). Không có cách gộp.

## Latency đo được (200 lần, Chrome headless, trang example.com)

| Request | p50 | p90 | max |
|---|---|---|---|
| `snapshot` (không delta) | 6.74 ms | 9.99 ms | 25.2 ms |
| `snapshot` (delta) | 6.04 ms | 8.02 ms | 13.6 ms |
| `tab_list` | 0.44 ms | 0.68 ms | 0.8 ms |
| `url` | 1.01 ms | 1.35 ms | 2.2 ms |
| `screenshot` (JPEG, /dev/shm) | 58.6 ms | 76.2 ms | 79.6 ms |

⇒ Overhead của lớp ta là **~7 ms/step** (snapshot + tab_list); phần 60 ms của
screenshot là Chrome chụp, không phải IPC. Ngân sách ở spec §7 sửa lại: snapshot
p90 ≤ 15 ms (a11y tree walk nằm trong trang nên không thể < 5 ms), còn lại ≤ 1 ms.

## Lỗi

- Ref không tồn tại/hết hạn: `success:false`, `error:"Unknown ref: e1"` hoặc
  `"Ref @e1 is from a document that is no longer loaded..."`, **không có `code`**.
- Tab không tồn tại: `error:"Tab t9 not found"`.
- `code` chỉ xuất hiện ở một số lỗi (vd `tab_gone`) — client coi `code` là optional,
  và map lỗi theo nội dung `error` khi thiếu `code`.

## Cookies, storage, state và auth (đo qua proxy, v0.45.0, 2026-12-16)

Các action dưới đây dùng chung vỏ `plugins`/`settings` như mọi request; bảng chỉ ghi
field riêng. `lifecycle` trong response đã bỏ qua.

| Việc | Request (ngoài `action`, `id`) | Response `data` |
|---|---|---|
| cookies_set | `{"cookies":[{"name":"sid","value":"abc","url":"http://127.0.0.1:8910/"}]}` | `{set:true}` |
| cookies_get | `{}` | `{cookies:[{domain,expires,httpOnly,name,path,secure,session,size,value}]}` |
| cookies_clear | `{}` | `{cleared:true}` |
| storage_set | `{"type":"local"\|"session","key":"k","value":"v"}` | `{set:true}` |
| storage_get (tất cả) | `{"type":"local"\|"session"}` | `{data:{"k":"v"}}` |
| storage_get (một key) | `{"type":"local"\|"session","key":"k"}` | `{key:"k",value:"v"}` |
| storage_clear | `{"type":"local"\|"session"}` | `{cleared:true}` |
| state_save | `{"path":"/abs/states/x.json"}` | `{path:"/abs/states/x.json",saved:true}` |
| state_load | `{"path":"/abs/states/x.json"}` | `{loaded:true,path:"/abs/states/x.json",skippedOrigins:[]}` |
| auth_list | `{}` | `{profiles:[{name,url,username}]}` |
| auth_show | `{"name":"probe-prof"}` | `{profile:{name,url,username,usernameSelector,passwordSelector,submitSelector}}` (không có password) |
| auth_delete | `{"name":"probe-prof"}` | `{deleted:"probe-prof"}` |
| auth_login | `{"name":"probe-prof","url":"http://...","noNavigate":true}` (`url` và `noNavigate` optional) | `success:true`; profile thiếu → `success:false,error:"Auth profile 'nope' not found"` |

Ghi chú:

- `storage_set`/`storage_get`/`storage_clear` cần trang thật cùng origin (chạy trên
  `about:blank` sẽ lỗi `Storage error: Uncaught`).
- `cookies_get` trả mảng cookie cho toàn bộ context; trên trang chưa có cookie trả `[]`.
- `auth_save` (chỉ CLI dùng, không expose qua MCP) nhận `name,url,username,password`
  và trả `{saved:"name"}` — MCP không bao giờ gửi/nhận `password` qua tool args.
- `auth_login` thành công/false đều dựa trên `success`; lỗi profile thiếu là
  `Auth profile '<name>' not found`.
