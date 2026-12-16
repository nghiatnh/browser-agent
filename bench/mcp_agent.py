#!/usr/bin/env python3
"""End-to-end: the same task on Playwright MCP or browser-agent MCP, driven by
the same DeepSeek model.

Both targets get the exact same system prompt, user prompt, model parameters,
and native tool calling with the tools advertised by their own MCP
``tools/list``. The external agent loop is the same; only the MCP server under
test changes.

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

SYSTEM_PROMPT = """You are a browser agent using the MCP browser tools provided to complete the user's task.
Use the tools to inspect and interact with the page.
Rules:
- Actions run one at a time; look at the result before deciding the next step.
- Use element refs exactly as the snapshot shows them; refs can become stale after page changes.
- Answer only from what the page shows; never invent numbers, names or prices.
- When the task is done, reply with the final answer in the user's language.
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
        listing = self.call("tools/list", {}) or {}
        self.tools = listing.get("result", {}).get("tools", []) or []
        self.api_tools = [
            {
                "type": "function",
                "function": {
                    "name": tool["name"],
                    "description": tool.get("description", ""),
                    "parameters": tool.get("inputSchema") or {"type": "object", "properties": {}},
                },
            }
            for tool in self.tools
        ]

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


def chat(env, messages, tools, max_tokens=600):
    base = env.get("DEEPSEEK_BASE_URL", "https://api.deepseek.com/v1").rstrip("/")
    body = json.dumps(
        {
            "model": env.get("DEEPSEEK_MODEL", "deepseek-chat"),
            "messages": messages,
            "tools": tools,
            "tool_choice": "auto",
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
    message = payload["choices"][0]["message"]
    content = message.get("content") or ""
    tool_calls = message.get("tool_calls") or []
    return (
        content,
        tool_calls,
        (time.perf_counter() - started) * 1000,
        usage.get("prompt_tokens", 0),
        usage.get("completion_tokens", 0),
    )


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

    env = load_env()
    mcp = Mcp(target=target, session=args.session, storage_state=args.storage_state)
    print(f"target: {target}")
    print(f"mcp initialize (spawn + handshake): {mcp.init_ms:.0f} ms")
    print(f"tools: {len(mcp.api_tools)}")

    messages = [
        {"role": "system", "content": SYSTEM_PROMPT},
        {"role": "user", "content": f"TASK: {task}\n\nThe browser is on {url}. Take a snapshot first."},
    ]
    total_prompt = total_completion = 0
    llm_calls = tool_calls = 0
    started = time.perf_counter()
    answer = None
    try:
        for step in range(1, 31):
            content, calls, llm_ms, prompt_tokens, completion_tokens = chat(env, messages, mcp.api_tools)
            llm_calls += 1
            total_prompt += prompt_tokens
            total_completion += completion_tokens
            if not calls:
                answer = content
                print(f"step {step}: llm {llm_ms:.0f} ms, prompt {prompt_tokens} tok -> answer")
                break
            messages.append({"role": "assistant", "content": content, "tool_calls": calls})
            for call in calls:
                fn = call.get("function", {})
                tool = fn.get("name", "")
                raw_args = fn.get("arguments") or "{}"
                try:
                    parsed_args = json.loads(raw_args) if isinstance(raw_args, str) else raw_args
                except json.JSONDecodeError as err:
                    parsed_args = None
                    out = f"ERROR: invalid JSON arguments for {tool}: {err}"
                if parsed_args is not None:
                    if not isinstance(parsed_args, dict):
                        parsed_args = {}
                    out = mcp.tool(tool, parsed_args)
                    tool_calls += 1
                if os.environ.get("BENCH_VERBOSE"):
                    flag = "ERR" if out.startswith("ERROR") else "ok "
                    print(f"    {flag} {tool} {json.dumps(parsed_args or {})[:110]} -> {out[:110]!r}")
                messages.append(
                    {
                        "role": "tool",
                        "tool_call_id": call.get("id", ""),
                        "content": out,
                    }
                )
            print(
                f"step {step}: llm {llm_ms:.0f} ms, prompt {prompt_tokens} tok, {len(calls)} tool call(s)"
            )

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
