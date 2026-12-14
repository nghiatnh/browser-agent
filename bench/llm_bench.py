#!/usr/bin/env python3
"""Real DeepSeek latency at the two prompt sizes the two stacks produce.

Reads the API settings the same way the agent does (process env, then .env files),
never prints the key. usage: llm_bench.py <ours-tree-file> <mcp-snapshot-file>
"""
import json
import os
import statistics
import sys
import time
import urllib.request


def env_files():
    here = os.getcwd()
    paths = []
    while True:
        paths.append(os.path.join(here, ".env"))
        parent = os.path.dirname(here)
        if parent == here:
            break
        here = parent
    paths.append(os.path.expanduser("~/.config/browser-agent/.env"))
    return paths


def load_env():
    env = dict(os.environ)
    for path in env_files():
        if not os.path.isfile(path):
            continue
        with open(path) as fh:
            for line in fh:
                line = line.strip()
                if not line or line.startswith("#") or "=" not in line:
                    continue
                key, value = line.split("=", 1)
                env.setdefault(key.strip(), value.strip().strip('"').strip("'"))
    return env


def chat(env, messages, max_tokens=40):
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
    with urllib.request.urlopen(request, timeout=180) as response:
        payload = json.loads(response.read())
    latency = (time.perf_counter() - started) * 1000
    usage = payload.get("usage", {})
    return latency, usage.get("prompt_tokens"), usage.get("completion_tokens")


SYSTEM = (
    "You are a browser agent. Read the page dump and answer the question with one short sentence. "
    "Use only information in the dump."
)


def main():
    ours_tree, mcp_snapshot = sys.argv[1], sys.argv[2]
    ours = open(ours_tree).read()
    mcp = open(mcp_snapshot).read()
    env = load_env()
    if not env.get("DEEPSEEK_API_KEY"):
        sys.exit("DEEPSEEK_API_KEY not found")

    cases = {
        "ours (a11y tree, %d chars)" % len(ours): ours,
        "playwright-mcp snapshot (%d chars)" % len(mcp): mcp,
    }
    results = {}
    for label, dump in cases.items():
        samples = []
        for _ in range(2):
            latency, prompt_tokens, completion_tokens = chat(
                env,
                [
                    {"role": "system", "content": SYSTEM},
                    {
                        "role": "user",
                        "content": "PAGE DUMP:\n"
                        + dump
                        + "\n\nQuestion: what is the top story title on this page?",
                    },
                ],
            )
            samples.append((latency, prompt_tokens, completion_tokens))
        latency = statistics.median([s[0] for s in samples])
        results[label] = (latency, samples[0][1], samples[0][2])
        print(f"{label:46s} latency p50={latency:6.0f} ms  prompt_tokens={samples[0][1]}")

    print()
    small = results[list(results)[0]]
    big = results[list(results)[1]]
    print(f"extra prompt tokens per step: {big[1] - small[1]}")
    print(f"LLM latency difference: {big[0] - small[0]:+.0f} ms per step")


if __name__ == "__main__":
    main()
