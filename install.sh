#!/usr/bin/env bash
# Download the pinned agent-browser release binary (no npm, no Node).
set -euo pipefail

VERSION="${AGENT_BROWSER_VERSION:-v0.45.0}"
REPO="vercel-labs/agent-browser"
DEST="$(cd "$(dirname "$0")" && pwd)/bin"
mkdir -p "$DEST"

case "$(uname -s)" in
  Linux*)  os="linux" ;;
  Darwin*) os="darwin" ;;
  *) echo "unsupported OS: $(uname -s)" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  x86_64|amd64) arch="x64" ;;
  arm64|aarch64) arch="arm64" ;;
  *) echo "unsupported arch: $(uname -m)" >&2; exit 1 ;;
esac

asset="agent-browser-${os}-${arch}"
url="https://github.com/${REPO}/releases/download/${VERSION}/${asset}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "downloading ${url}"
curl -fsSL -o "$tmp/ab" "$url"

# Verify against the digest published with the release, when present.
digest="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/tags/${VERSION}" \
  | python3 -c "
import json,sys
want=sys.argv[1]
for a in json.load(sys.stdin).get('assets',[]):
    if a['name']==want:
        print((a.get('digest') or '').replace('sha256:',''))
        break
" "$asset" 2>/dev/null || true)"
if [ -n "${digest:-}" ]; then
  actual="$(sha256sum "$tmp/ab" | cut -d' ' -f1)"
  if [ "$actual" != "$digest" ]; then
    echo "sha256 mismatch: expected $digest, got $actual" >&2
    exit 1
  fi
  echo "sha256 ok"
else
  echo "warning: no published digest for ${asset}; skipping checksum" >&2
fi

install -m 755 "$tmp/ab" "$DEST/agent-browser"
"$DEST/agent-browser" --version
echo "installed to $DEST/agent-browser"
