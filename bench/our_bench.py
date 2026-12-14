#!/usr/bin/env python3
"""Measure the agent-browser daemon socket: latency + payload chars.

usage: our_bench.py <socket-path> <url> [<sibling-url>]

<sibling-url> is the second page used for the warm navigate loop; it defaults to
<url> itself (still one full page load per sample).
"""
import json
import os
import socket
import statistics
import sys
import tempfile
import time

SOCK = sys.argv[1]
URL = sys.argv[2]
SIBLING = sys.argv[3] if len(sys.argv) > 3 else URL
SHOTS = os.path.join(tempfile.gettempdir(), "browser-agent-bench")
_counter = [0]


def call(action, timeout=60, **params):
    _counter[0] += 1
    request = {"id": f"bench-{_counter[0]}", "action": action}
    request.update(params)
    started = time.perf_counter()
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(SOCK)
        sock.sendall((json.dumps(request) + "\n").encode())
        with sock.makefile("rb") as stream:
            reply = json.loads(stream.readline())
    return reply, (time.perf_counter() - started) * 1000


def stats(ms):
    if not ms:
        return "no samples"
    ms = sorted(ms)
    return f"p50={statistics.median(ms):.1f}ms p90={ms[int(len(ms) * 0.9)]:.1f}ms max={ms[-1]:.1f}ms"


def repeat(label, n, action, **params):
    lat, sizes = [], []
    reply = None
    for _ in range(n):
        reply, ms = call(action, **params)
        assert reply.get("success") is not False, reply
        lat.append(ms)
        sizes.append(len(json.dumps(reply.get("data", {}))))
    print(f"{action:10s} x{n:<3d} {stats(lat)}; payload p50={statistics.median(sizes):.0f} chars")
    return reply


def main():
    reply, ms = call("navigate", url=URL)
    print(f"navigate (page load): {ms:.0f} ms")
    data = reply["data"]
    print(f"  data keys: {sorted(data)}")

    full = repeat("full", 15, "snapshot", interactive=True)
    tree = full["data"]["snapshot"]
    tree = tree if isinstance(tree, str) else json.dumps(tree)
    print(f"  full tree: {len(tree.splitlines())} lines, {len(tree)} chars")

    delta = repeat("delta", 15, "snapshot", interactive=True, delta=True)
    snapshot = delta["data"]["snapshot"]
    kind = snapshot.get("kind") if isinstance(snapshot, dict) else "string"
    print(f"  delta kind={kind}, payload {len(json.dumps(snapshot))} chars")

    import re

    def current_refs():
        fresh, _ = call("snapshot", interactive=True)
        text = fresh["data"]["snapshot"]
        by_name = {}
        for line in text.splitlines():
            found = re.search(r"ref=([A-Za-z0-9_-]+)", line)
            if not found:
                continue
            name = re.search(r'"([^"]+)"', line)
            by_name[name.group(1) if name else line] = found.group(1)
        return text, by_name

    # Refs are only valid for the revision that produced them, so each action
    # takes a fresh snapshot, exactly like the agent loop does.
    text, refs = current_refs()
    print(f"  model-visible tree: {len(text.splitlines())} lines, {len(text)} chars")
    click_lat = []
    for _ in range(3):
        text, refs = current_refs()
        target = refs.get("Submit")
        if not target:
            break
        reply, ms = call("click", selector=f"@{target}")
        assert reply.get("success") is not False, reply
        click_lat.append(ms)
    if click_lat:
        print(f"click      x{len(click_lat)} {stats(click_lat)}")

    fill_lat = []
    for i in range(5):
        text, refs = current_refs()
        target = refs.get("First name")
        if not target:
            break
        reply, ms = call("fill", selector=f"@{target}", value=f"Ada{i}")
        assert reply.get("success") is not False, reply
        fill_lat.append(ms)
    print(f"fill       x{len(fill_lat)} {stats(fill_lat)}")

    nav_lat = []
    for url in (SIBLING, URL) * 2:
        reply, ms = call("navigate", url=url)
        assert reply.get("success") is not False, reply
        nav_lat.append(ms)
    print(f"navigate   x{len(nav_lat)} between two pages {stats(nav_lat)}")

    repeat("tab_list", 20, "tab_list")

    os.makedirs(SHOTS, exist_ok=True)
    shot = os.path.join(SHOTS, "bench.jpg")
    lat = []
    for _ in range(5):
        reply, ms = call(
            "screenshot",
            path=shot,
            annotate=False,
            fullPage=False,
            selector=None,
        )
        assert reply.get("success") is not False, reply
        lat.append(ms)
    size = os.path.getsize(shot)
    print(f"screenshot x5 {stats(lat)}; jpeg {size} bytes on {SHOTS} (then read = one file read)")


if __name__ == "__main__":
    main()
