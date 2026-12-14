#!/usr/bin/env python3
"""Capture what the model sees on each stack for the same page, then count tokens.

usage: payload_bench.py <socket-path> [<out-dir>] [<base-url>]

Writes <out-dir>/payload-{ours,mcp}-<page>.txt and prints token counts.
"""
import json
import os
import socket
import subprocess
import sys
import tempfile
import time

import tiktoken

ENC = tiktoken.get_encoding("cl100k_base")
SOCK = sys.argv[1]
OUT = sys.argv[2] if len(sys.argv) > 2 else tempfile.mkdtemp(prefix="bench-payload-")
BASE = sys.argv[3] if len(sys.argv) > 3 else "http://127.0.0.1:8899"
HN = "https://news.ycombinator.com"


def our_call(action, **params):
    request = {"id": f"pay-{time.time_ns()}", "action": action}
    request.update(params)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(60)
        sock.connect(SOCK)
        sock.sendall((json.dumps(request) + "\n").encode())
        with sock.makefile("rb") as stream:
            return json.loads(stream.readline())


def our_payloads(url):
    our_call("navigate", url=url)
    full = our_call("snapshot", interactive=True)["data"]["snapshot"]
    # Delta mode needs its own baseline: the first delta call is full, the next
    # one on a static page is `unchanged` — exactly what a second step ships.
    our_call("snapshot", interactive=True, delta=True)
    delta = our_call("snapshot", interactive=True, delta=True)["data"]["snapshot"]
    if isinstance(delta, dict) and delta.get("kind") == "unchanged":
        rendered = "DOM: unchanged since step 1; refs are still valid.\n"
    elif isinstance(delta, dict) and delta.get("kind") == "delta":
        change = delta["treeChange"]
        rendered = (
            "DOM CHANGE since step 1: only these lines differ from that tree.\n"
            f"added:\n{change.get('lines', '')}\n"
            "All other lines are exactly as in step 1; their refs are still valid.\n"
        )
    else:
        rendered = json.dumps(delta)
    return full, rendered


class Mcp:
    def __init__(self):
        self.p = subprocess.Popen(
            ["npx", "-y", "@playwright/mcp@latest", "--headless", "--isolated"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
        )
        self.n = 0
        self.call("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "p", "version": "0"}})
        self.send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    def send(self, obj):
        self.p.stdin.write(json.dumps(obj) + "\n")
        self.p.stdin.flush()

    def call(self, method, params):
        self.n += 1
        self.send({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params})
        while True:
            msg = json.loads(self.p.stdout.readline())
            if msg.get("id") == self.n:
                return msg

    def tool(self, name, args=None):
        msg = self.call("tools/call", {"name": name, "arguments": args or {}})
        result = msg["result"]
        return "".join(p.get("text", "") for p in result.get("content", []) if p.get("type") == "text")


def main():
    os.makedirs(OUT, exist_ok=True)
    for page, url in (("form", f"{BASE}/form.html"), ("hn", HN)):
        full, unchanged = our_payloads(url)
        mcp = Mcp()
        mcp.tool("browser_navigate", {"url": url})
        first = mcp.tool("browser_snapshot")
        second = mcp.tool("browser_snapshot")
        mcp.p.kill()

        rows = [
            ("ours, first step (a11y tree)", full),
            ("ours, next step (delta render)", unchanged),
            ("playwright-mcp, first step", first),
            ("playwright-mcp, next step (same page)", second),
        ]
        print(f"=== {page} ({url}) ===")
        for label, text in rows:
            tokens = len(ENC.encode(text))
            print(f"  {label:42s} {len(text):7d} chars {tokens:6d} tokens")
        with open(f"{OUT}/payload-ours-{page}.txt", "w") as fh:
            fh.write(full)
        with open(f"{OUT}/payload-mcp-{page}.txt", "w") as fh:
            fh.write(first)


if __name__ == "__main__":
    main()
