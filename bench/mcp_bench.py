#!/usr/bin/env python3
"""Measure Playwright MCP over stdio: init cost, per-tool latency, payload size.

usage: mcp_bench.py <url>
"""
import base64
import json
import re
import statistics
import subprocess
import sys
import time

ERR = open("/tmp/opencode/bench/mcp.err", "wb")


class Mcp:
    def __init__(self, cmd):
        self.p = subprocess.Popen(
            cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=ERR, text=True, bufsize=1
        )
        self.n = 0
        t0 = time.perf_counter()
        self.call(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "bench", "version": "0"},
            },
        )
        self.init_ms = (time.perf_counter() - t0) * 1000
        self.notify("notifications/initialized", {})

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n")
        self.p.stdin.flush()

    def notify(self, method, params):
        self.send({"jsonrpc": "2.0", "method": method, "params": params})

    def call(self, method, params, timeout=180):
        self.n += 1
        i = self.n
        started = time.perf_counter()
        self.send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
        deadline = started + timeout
        while time.perf_counter() < deadline:
            line = self.p.stdout.readline()
            if not line:
                raise RuntimeError("mcp server closed; see mcp.err")
            msg = json.loads(line)
            if msg.get("id") == i:
                return msg, (time.perf_counter() - started) * 1000
        raise TimeoutError(f"{method} did not answer in {timeout}s")

    def tool(self, name, args=None):
        msg, ms = self.call("tools/call", {"name": name, "arguments": args or {}})
        if "error" in msg:
            raise RuntimeError(f"{name}: {msg['error']}")
        result = msg["result"]
        if result.get("isError"):
            raise RuntimeError(f"{name} failed: {text_of(result)[:300]}")
        return result, ms


def text_of(result):
    return "".join(
        part.get("text", "") for part in result.get("content", []) if part.get("type") == "text"
    )


def image_bytes(result):
    return sum(
        len(base64.b64decode(part.get("data", "")))
        for part in result.get("content", [])
        if part.get("type") == "image"
    )


def stats(ms):
    ms = sorted(ms)
    return f"p50={statistics.median(ms):.1f}ms p90={ms[int(len(ms) * 0.9)]:.1f}ms max={ms[-1]:.1f}ms"


def main():
    url = sys.argv[1]
    mcp = Mcp(["npx", "-y", "@playwright/mcp@latest", "--headless", "--isolated"])
    print(f"initialize (spawn + handshake): {mcp.init_ms:.0f} ms")

    tools, _ = mcp.call("tools/list", {})
    names = sorted(t["name"] for t in tools["result"]["tools"])
    print(f"tools: {len(names)}")

    result, ms = mcp.tool("browser_navigate", {"url": url})
    print(f"browser_navigate (first, cold browser): {ms:.1f} ms")

    lat, sizes = [], []
    for _ in range(15):
        result, ms = mcp.tool("browser_snapshot")
        lat.append(ms)
        sizes.append(len(text_of(result)))
    print(f"browser_snapshot x15: {stats(lat)}; model-visible chars p50={statistics.median(sizes):.0f} max={max(sizes)}")
    snapshot = text_of(result)

    click_lat = []
    for _ in range(3):
        result, _ = mcp.tool("browser_snapshot")
        snap = text_of(result)
        buttons = re.findall(r'button "([^"]+)"[^\n]*\[ref=([^\]]+)\]', snap)
        if not buttons:
            break
        name, ref = next((b for b in buttons if b[0] == "Submit"), buttons[0])
        _, ms = mcp.tool("browser_click", {"element": name, "target": ref})
        click_lat.append(ms)
    if click_lat:
        print(f"browser_click x{len(click_lat)}: {stats(click_lat)}")

    type_lat = []
    for i in range(5):
        result, _ = mcp.tool("browser_snapshot")
        boxes = re.findall(r'textbox "[^"]*"[^\n]*\[ref=([^\]]+)\]', text_of(result))
        if not boxes:
            break
        _, ms = mcp.tool(
            "browser_type", {"element": "first textbox", "target": boxes[0], "text": f"Ada{i}"}
        )
        type_lat.append(ms)
    if type_lat:
        print(f"browser_type x{len(type_lat)}: {stats(type_lat)}")

    # Warm navigate loop: needs two real pages on the same origin. The fixtures
    # form the pair when we are benching them; otherwise reload the same URL.
    base, last = url.rsplit("/", 1)
    pair = [f"{base}/link.html", f"{base}/form.html"] if last in ("form.html", "link.html") else [url, url]
    nav_lat = []
    for _ in range(2):
        for page in pair:
            _, ms = mcp.tool("browser_navigate", {"url": page})
            nav_lat.append(ms)
    print(f"browser_navigate (warm) x{len(nav_lat)}: {stats(nav_lat)}")

    lat = []
    for _ in range(5):
        result, ms = mcp.tool("browser_take_screenshot")
        lat.append(ms)
    print(
        f"browser_take_screenshot x5: {stats(lat)}; image {image_bytes(result)} bytes inline, "
        f"content types {[p.get('type') for p in result.get('content', [])]}"
    )

    result, ms = mcp.tool("browser_tabs", {"action": "list"})
    print(f"browser_tabs(list): {ms:.1f} ms, {len(text_of(result))} chars")

    print("--- model-visible snapshot, first 900 chars ---")
    print(snapshot[:900])
    mcp.p.kill()


if __name__ == "__main__":
    main()
