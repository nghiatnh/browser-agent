#!/usr/bin/env python3
"""Fake agent-browser daemon: log every request line, answer success.

The CLI only needs a socket at <AGENT_BROWSER_SOCKET_DIR>/<session>.sock to
send its request; answering {"success":true,"data":{}} is enough to capture the
exact wire envelope of every command without launching Chrome.

usage: fake_daemon.py <socket-path> <log-file>
"""
import json
import os
import socket
import sys


def main() -> int:
    path, log_path = sys.argv[1], sys.argv[2]
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(path)
    server.listen(16)
    log = open(log_path, "a", buffering=1)
    while True:
        conn, _ = server.accept()
        with conn, conn.makefile("rwb") as stream:
            line = stream.readline()
            if not line:
                continue
            try:
                request = json.loads(line)
            except json.JSONDecodeError:
                log.write(f"RAW {line.decode(errors='replace').strip()}\n")
                stream.write(b'{"success":false,"error":"bad json"}\n')
                continue
            action = request.get("action")
            log.write(f"ACTION {action}\n")
            log.write(json.dumps(request, sort_keys=True) + "\n")
            stream.write(b'{"success":true,"data":{}}\n')


if __name__ == "__main__":
    sys.exit(main())
