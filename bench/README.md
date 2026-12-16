# Benchmarks

`docs/bench-vs-playwright-mcp.md` is the write-up; these are the scripts that
produced its numbers. Everything here is measurement-only: nothing imports the
crate, so you can run the Playwright side without building ours.

| Script | What it measures |
|---|---|
| `our_bench.py <socket> <url> [<sibling-url>]` | Per-action latency and reply size on the agent-browser daemon socket (cold navigate, full/delta snapshot, click, fill, navigate, `tab_list`, screenshot). |
| `mcp_bench.py <url>` | The same actions through `@playwright/mcp` over stdio, plus MCP `initialize` (npx spawn + handshake) cost and inline image size. |
| `payload_bench.py <socket> [<out-dir>] [<base-url>]` | What the model actually sees on each stack, counted in `cl100k_base` tokens; dumps both texts for `llm_bench.py`. |
| `llm_bench.py <ours-dump> <mcp-dump>` | Real DeepSeek prefill latency at the two prompt sizes, using the same `DEEPSEEK_*` settings as the binary. |
| `mcp_agent.py "<task>" <start-url> [options]` | End-to-end agent loop on Playwright MCP (`--target playwright`, default) or `browser-agent mcp` (`--target browser-agent`) with the same model, the exact same system/user prompt, and native tool calling using the tools returned by each MCP server's `tools/list` (steps, wall time, tokens, tool time, answer). Supports `--session <name>` and `--storage-state <file>`; optional `BENCH_EXPECT=<substring>` checks the answer and `BENCH_VERBOSE=1` prints each tool call. |

Requirements: Python 3.9+; Node 18+ and network access on first run for the MCP
side; `tiktoken` only for `payload_bench.py`.

## Running

```bash
# fixtures over HTTP: Playwright MCP blocks file:// URLs
(cd tests/fixtures && python3 -m http.server 8899 --bind 127.0.0.1 &)

# our stack: a dedicated daemon so the bench run never touches a real session
mkdir -p /tmp/bench-sock
AGENT_BROWSER_SOCKET_DIR=/tmp/bench-sock \
  ./bin/agent-browser --session bench --executable-path /usr/bin/google-chrome open about:blank

python3 bench/our_bench.py /tmp/bench-sock/bench.sock \
  http://127.0.0.1:8899/form.html http://127.0.0.1:8899/link.html
python3 bench/mcp_bench.py http://127.0.0.1:8899/form.html

# same two pages again for the payload comparison
python3 -m venv /tmp/bench-venv && /tmp/bench-venv/bin/pip install tiktoken
/tmp/bench-venv/bin/python bench/payload_bench.py /tmp/bench-sock/bench.sock /tmp/bench-payload

# end-to-end loop on Playwright MCP (reads DEEPSEEK_* from the repo .env, like the binary)
/tmp/bench-venv/bin/python bench/mcp_agent.py "<task>" "<start-url>"

# the same loop on browser-agent's own MCP stdio server
cargo build --release
export AGENT_BROWSER_SOCKET_DIR=/tmp/bench-sock
BENCH_EXPECT="Northwind Atlas" /tmp/bench-venv/bin/python bench/mcp_agent.py \
  "<task>" "http://127.0.0.1:8899/async.html" \
  --target browser-agent --session mcp_bench_async

# logged-in site: pass a Playwright storage-state JSON to either target
# (never commit the file); browser-agent maps it to `mcp --storage-state <file>`,
# Playwright to `--storage-state=<file>`
python3 bench/mcp_agent.py "<task>" "https://talk2data.bioturing.com/" \
  --target browser-agent --session mcp_t2d_ours --storage-state /tmp/t2d-auth.json
```

`BENCH_VERBOSE=1` makes `mcp_agent.py` print every tool call and its result.
For `--target browser-agent`, the harness uses `BROWSER_AGENT_BIN` (default
`target/release/browser-agent`, falling back to `target/debug`), `BG_BINARY`
(default `bin/agent-browser`), creates a unique session unless `--session` is
given, and closes that daemon in a `finally` block (cleanup is not timed).
Playwright keeps `--headless --isolated` plus extra `MCP_ARGS`. Run the two
targets sequentially for logged-in sites so concurrent sessions do not race.

## Reading the numbers

- Take p50 over 15–20 samples; the machine is not idle and single runs of the
  LLM step swing ±30%.
- `snapshot` with `delta=true` needs its own baseline: the first delta call is
  full, the next one on a static page is `unchanged`. Comparing a delta against
  a fresh full snapshot overstates the saving.
- Refs are only valid for the revision that produced them on both stacks, so
  every action sample takes a fresh snapshot before the action under test.
- Playwright MCP `browser_click` returns a fresh snapshot and waits for the page
  to settle; that ~0.5 s is a property of the tool, not measurement noise.
