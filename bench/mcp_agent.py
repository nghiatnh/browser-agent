#!/usr/bin/env python3
"""End-to-end: the same task on Playwright MCP or browser-agent MCP, driven by
the same DeepSeek model.

Mirrors the agent loop of browser-agent (one observation per step, actions in
order, stop on the first failure) but the browser layer is an MCP server.

usage: mcp_agent.py "<task>" <start-url> [--target playwright|browser-agent]
                    [--session <name>] [--storage-state <path>]
"""
import argparse
import json
import os
import subprocess
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from llm_bench import load_env  # noqa: E402

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

ALLOWED_PLAYWRIGHT = [
    "browser_navigate",
    "browser_snapshot",
    "browser_click",
    "browser_type",
    "browser_select_option",
    "browser_press_key",
    "browser_evaluate",
    "browser_tabs",
    "browser_take_screenshot",
    "browser_wait_for",
    "browser_navigate_back",
]

ALLOWED_OURS = [
    "browser_navigate",
    "browser_navigate_back",
    "browser_snapshot",
    "browser_click",
    "browser_fill",
    "browser_type",
    "browser_select",
    "browser_press",
    "browser_scroll",
    "browser_wait_for",
    "browser_read",
    "browser_eval",
    "browser_tabs",
    "browser_take_screenshot",
]

SYSTEM_PLAYWRIGHT = """You are a browser agent driving Playwright MCP tools over MCP.
Reply with exactly one JSON object, no prose: {"thought": "...", "actions": [{"tool": "browser_xxx", "args": {...}}]}
or {"thought": "...", "answer": "..."} when you can answer the user.

Tools you may use:
- browser_navigate {"url": "https://..."}
- browser_snapshot {}  -> the accessibility tree with [ref=eN] markers; this is the only way to get refs
- browser_click {"element": "human readable name", "target": "e12"}
- browser_type {"element": "field name", "target": "e5", "text": "...", "submit": true?}
- browser_select_option {"element": "field name", "target": "e9", "values": ["Japan"]}
- browser_press_key {"key": "Enter"}
- browser_evaluate {"function": "() => document.title"}
- browser_tabs {"action": "list"}
- browser_take_screenshot {}
- browser_wait_for {"time": 30}   wait N seconds, or {"text": "..."} / {"textGone": "..."}

Rules:
- Actions run in order; stop and look again when one fails.
- Answer only from what the page shows; never invent numbers, names or prices.
- The answer is the whole output the user sees; write it in the user's language.
"""

SYSTEM_OURS = """You are a browser agent driving browser-agent MCP tools over MCP.
Reply with exactly one JSON object, no prose: {"thought": "...", "actions": [{"tool": "browser_xxx", "args": {...}}]}
or {"thought": "...", "answer": "..."} when you can answer the user.

Tools you may use:
- browser_navigate {"url": "https://..."}
- browser_navigate_back {}
- browser_snapshot {"full": false?}  -> compact accessibility tree with @eN refs; interaction results already include the updated observation/delta
- browser_click {"ref": "@e12"}
- browser_fill {"ref": "@e5", "text": "..."}
- browser_type {"ref": "@e5", "text": "...", "submit": true?}
- browser_select {"ref": "@e9", "value": "Japan"}
- browser_press {"key": "Enter"}
- browser_scroll {"delta_y": 600}
- browser_wait_for {"text": "..."} or {"text_gone": "..."} or {"selector": "#id", "state": "visible"?} or {"url": "*glob*"} or {"script": "expr"}  (exactly one condition)
- browser_read {"selector": "css"?}  -> visible page text; omit selector for the whole page; CSS only, not @ref
- browser_eval {"script": "document.title"}
- browser_tabs {"action": "list"|"new"|"switch"|"close", "tab_id": "t1"?, "url": "..."?}
- browser_take_screenshot {"full_page": false?}

Rules:
- Actions run in order; stop and look again when one fails.
- Use refs exactly as shown in the snapshot (e.g. @e12); refs are invalid after navigation or page changes.
- browser_wait_for needs exactly one condition; never wait with a fixed number of milliseconds.
- Answer only from what the page shows; never invent numbers, names or prices.
- The answer is the whole output the user sees; write it in the user's language.
"""


class Mcp:
    def __init__(self, target="playwright", session=None, storage_state=None):
        self.target = target
        self.session = None
        self.env = os.environ.copy()
        if target == "browser-agent":
            binary = self.env.get(
                "BROWSER_AGENT_BIN",
                os.path.join(REPO, "target", "release", "browser-agent"),
            )
            if not os.path.exists(binary):
                binary = os.path.join(REPO, "target", "debug", "browser-agent")
            self.session = session or f"mcp_bench_{os.getpid()}_{int(time.time())}"
            cmd = [binary, "mcp", "--session", self.session]
            if storage_state:
                cmd += ["--storage-state", storage_state]
            self.env.setdefault("BG_BINARY", os.path.join(REPO, "bin", "agent-browser"))
        elif target == "playwright":
            # MCP_ARGS carries extra server flags, e.g. "--storage-state=/tmp/state.json"
            cmd = ["npx", "-y", "@playwright/mcp@latest", "--headless", "--isolated"]
            cmd += [a for a in os.environ.get("MCP_ARGS", "").split() if a]
            if storage_state:
                cmd.append(f"--storage-state={storage_state}")
        else:
            raise ValueError(f"unknown target: {target}")
        self.p = subprocess.Popen(
            cmd,
            env=self.env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
        )
        self.n = 0
        self.tool_ms = {}
        t0 = time.perf_counter()
        self.call(
            "initialize",
            {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "agent", "version": "0"}},
        )
        self.init_ms = (time.perf_counter() - t0) * 1000
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n")
        self.p.stdin.flush()

    def call(self, method, params):
        self.n += 1
        self.send({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params})
        while True:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("mcp server closed")
            msg = json.loads(line)
            if msg.get("id") == self.n:
                return msg

    def tool(self, name, args):
        started = time.perf_counter()
        msg = self.call("tools/call", {"name": name, "arguments": args or {}})
        elapsed = (time.perf_counter() - started) * 1000
        self.tool_ms[name] = self.tool_ms.get(name, 0) + elapsed
        result = msg.get("result", {})
        text = "".join(p.get("text", "") for p in result.get("content", []) if p.get("type") == "text")
        if result.get("isError"):
            return f"ERROR: {text}"
        images = sum(1 for p in result.get("content", []) if p.get("type") == "image")
        return text + (f"\n[{images} image(s) inline]" if images else "")

    def cleanup(self):
        """Stop the dedicated browser-agent daemon (not part of timed metrics)."""
        if self.target != "browser-agent" or not self.session:
            return
        browser_bin = self.env.get("BG_BINARY", os.path.join(REPO, "bin", "agent-browser"))
        try:
            subprocess.run(
                [browser_bin, "--session", self.session, "close"],
                env=self.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=15,
            )
        except Exception:
            pass


def chat(env, messages, max_tokens=600):
    base = env.get("DEEPSEEK_BASE_URL", "https://api.deepseek.com/v1").rstrip("/")
    body = json.dumps(
        {
            "model": env.get("DEEPSEEK_MODEL", "deepseek-chat"),
            "messages": messages,
            "max_tokens": max_tokens,
            "temperature": 0,
        }
    ).encode()
    request = urllib.request.Request(
        base + "/chat/completions",
        data=body,
        headers={
            "content-type": "application/json",
            "authorization": "Bearer " + env["DEEPSEEK_API_KEY"],
        },
    )
    started = time.perf_counter()
    with urllib.request.urlopen(request, timeout=240) as response:
        payload = json.loads(response.read())
    usage = payload.get("usage", {})
    content = payload["choices"][0]["message"]["content"]
    return content, (time.perf_counter() - started) * 1000, usage.get("prompt_tokens", 0), usage.get(
        "completion_tokens", 0
    )


def parse(reply):
    text = reply.strip()
    start = text.find("{")
    while start != -1:
        try:
            return json.loads(text[start:])
        except json.JSONDecodeError:
            start = text.find("{", start + 1)
    raise ValueError(f"no JSON in reply: {reply[:200]}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("task")
    parser.add_argument("url")
    parser.add_argument("--target", choices=["playwright", "browser-agent"], default="playwright")
    parser.add_argument("--session", default=None, help="browser-agent session name (default: unique)")
    parser.add_argument("--storage-state", default=None, help="Playwright storage-state JSON file")
    args = parser.parse_args()
    task, url = args.task, args.url
    target = args.target
    allowed = ALLOWED_OURS if target == "browser-agent" else ALLOWED_PLAYWRIGHT
    system = SYSTEM_OURS if target == "browser-agent" else SYSTEM_PLAYWRIGHT

    env = load_env()
    mcp = Mcp(target=target, session=args.session, storage_state=args.storage_state)
    print(f"target: {target}")
    print(f"mcp initialize (spawn + handshake): {mcp.init_ms:.0f} ms")

    messages = [
        {"role": "system", "content": system},
        {"role": "user", "content": f"TASK: {task}\n\nThe browser is on {url}. Take a snapshot first."},
    ]
    total_prompt = total_completion = 0
    llm_calls = tool_calls = 0
    started = time.perf_counter()
    answer = None
    try:
        for step in range(1, 31):
            reply, llm_ms, prompt_tokens, completion_tokens = chat(env, messages)
            llm_calls += 1
            total_prompt += prompt_tokens
            total_completion += completion_tokens
            messages.append({"role": "assistant", "content": reply})
            try:
                parsed = parse(reply)
            except ValueError as err:
                messages.append({"role": "user", "content": f"That was not usable: {err}. Reply with one JSON object."})
                continue
            if parsed.get("answer"):
                answer = parsed["answer"]
                print(f"step {step}: llm {llm_ms:.0f} ms, prompt {prompt_tokens} tok -> answer")
                break
            actions = parsed.get("actions", [])
            if not isinstance(actions, list):
                actions = []
            bad = [a for a in actions if not isinstance(a, dict) or not isinstance(a.get("tool"), str)]
            if bad:
                # The model sometimes answers with a bare string. Ask once more
                # instead of crashing the harness, like the real agent's repair round.
                print(f"step {step}: llm {llm_ms:.0f} ms, prompt {prompt_tokens} tok -> bad action shape")
                messages.append(
                    {
                        "role": "user",
                        "content": (
                            "RESULTS:\n- invalid action format: each item of `actions` must be an "
                            'object like {"tool": "browser_click", "args": {...}} or '
                            '{"tool": "browser_snapshot", "args": {}}. '
                            "Reply with the corrected JSON object."
                        ),
                    }
                )
                continue
            results = []
            for action in actions:
                tool = action.get("tool")
                if tool not in allowed:
                    results.append(f"{tool}: refused (not in the allowed list)")
                    continue
                args = action.get("args", {})
                out = mcp.tool(tool, args if isinstance(args, dict) else {})
                tool_calls += 1
                if os.environ.get("BENCH_VERBOSE"):
                    flag = "ERR" if out.startswith("ERROR") else "ok "
                    print(f"    {flag} {tool} {json.dumps(args)[:110]} -> {out[:110]!r}")
                results.append(f"{tool} -> {out}")
            print(
                f"step {step}: llm {llm_ms:.0f} ms, prompt {prompt_tokens} tok, {len(actions)} tool call(s)"
            )
            messages.append({"role": "user", "content": "RESULTS:\n" + "\n\n".join(results)})

        wall = (time.perf_counter() - started) * 1000
        print(f"steps: {llm_calls}, tool calls: {tool_calls}")
        print(f"\ntotal wall (after init): {wall / 1000:.2f} s")
        print(f"prompt tokens: {total_prompt}, completion tokens: {total_completion}")
        print(f"tool time: {json.dumps({k: round(v) for k, v in mcp.tool_ms.items()})}")
        print(f"answer: {answer}")
        expected = os.environ.get("BENCH_EXPECT")
        if expected:
            ok = answer is not None and expected in answer
            print(f"expect ({expected}): {'PASS' if ok else 'FAIL'}")
            if not ok:
                sys.exit(1)
    finally:
        mcp.p.kill()
        try:
            mcp.p.wait(timeout=2)
        except Exception:
            pass
        mcp.cleanup()


if __name__ == "__main__":
    main()
