#!/usr/bin/env python3
"""Run the real browser-agent binary on one task and print JSON metrics.

usage: run_ours.py <session> "<task>" [--state FILE] [--binary PATH] [--max-steps N] [--timeout S]
"""
import argparse
import json
import os
import re
import subprocess
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
SOCK_DIR = os.environ.get("BENCH_SOCKET_DIR", "/tmp/opencode/bench/sock")


def parse_log(path):
    text = open(path, errors="replace").read() if os.path.exists(path) else ""
    lat = [int(x) for x in re.findall(r"latency_ms=(\d+)", text)]
    prompt = [int(x) for x in re.findall(r"prompt_tokens=(\d+)", text)]
    completion = [int(x) for x in re.findall(r"completion_tokens=(\d+)", text)]
    return {
        "brain_calls": len(lat),
        "llm_ms": sum(lat),
        "prompt_tokens": sum(prompt),
        "completion_tokens": sum(completion),
        "looks": text.count("look answered"),
        "wait_ms_actions": len(re.findall(r"action step=\d+ detail=wait ok", text)),
        "wait_for_actions": len(re.findall(r"detail=wait_for\(", text)),
        "actions": re.findall(r"action step=\d+ detail=(.*?)(?:\n|$)", text)[:0],
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("session")
    ap.add_argument("task")
    ap.add_argument("--state")
    ap.add_argument("--binary", default=os.path.join(ROOT, "target/release/browser-agent"))
    ap.add_argument("--max-steps", type=int, default=25)
    ap.add_argument("--timeout", type=int, default=300)
    ap.add_argument("--log", default=None)
    args = ap.parse_args()
    os.makedirs(SOCK_DIR, exist_ok=True)
    env = dict(os.environ, AGENT_BROWSER_SOCKET_DIR=SOCK_DIR)
    bin_ab = os.path.join(ROOT, "bin/agent-browser")
    subprocess.run([bin_ab, "--session", args.session, "close"], env=env,
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=40)
    if args.state:
        subprocess.run([bin_ab, "--session", args.session, "state", "load", args.state],
                       env=env, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    log = args.log or f"/tmp/opencode/bench/run-{args.session}.log"
    if os.path.exists(log):
        os.remove(log)
    started = time.perf_counter()
    proc = subprocess.run(
        [args.binary, "--session", args.session, "--max-steps", str(args.max_steps),
         "--timeout-secs", str(args.timeout), "--log-file", log, "-p", args.task],
        cwd=ROOT, env=env, capture_output=True, text=True, timeout=args.timeout + 30,
    )
    wall = time.perf_counter() - started
    metrics = parse_log(log)
    metrics.update({
        "wall_s": round(wall, 2),
        "exit": proc.returncode,
        "answer": proc.stdout.strip(),
        "stderr": proc.stderr.strip()[-400:],
        "log": log,
    })
    print(json.dumps(metrics, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
