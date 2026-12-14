#!/usr/bin/env python3
"""Transparent proxy in front of a real agent-browser daemon.

Logs the exact request line and the response line for every command, so the
wire protocol is captured from real traffic instead of guessed.

usage: proxy.py <listen-socket> <upstream-socket> <log-file>
"""
import os
import socket
import sys


def forward_line(upstream: str, request: bytes) -> bytes:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.connect(upstream)
        sock.sendall(request)
        with sock.makefile("rb") as stream:
            return stream.readline()


def main() -> int:
    listen, upstream, log_path = sys.argv[1], sys.argv[2], sys.argv[3]
    try:
        os.unlink(listen)
    except FileNotFoundError:
        pass
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(listen)
    server.listen(16)
    log = open(log_path, "a", buffering=1)
    while True:
        conn, _ = server.accept()
        with conn, conn.makefile("rwb") as stream:
            request = stream.readline()
            if not request:
                continue
            response = forward_line(upstream, request)
            log.write("REQ  " + request.decode(errors="replace").strip() + "\n")
            log.write("RESP " + response.decode(errors="replace").strip()[:4000] + "\n")
            stream.write(response)


if __name__ == "__main__":
    sys.exit(main())
