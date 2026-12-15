#!/bin/sh
# Build the tapback helper. Skipped silently if the Swift toolchain is missing: everything
# except reactions still works without it.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
OUT="$ROOT/bin/ibreact"

if ! command -v swiftc >/dev/null 2>&1; then
  echo "swiftc not found (xcode-select --install). Reactions will fall back to ack.method=text."
  exit 0
fi

mkdir -p "$ROOT/bin"
swiftc -O -o "$OUT" "$ROOT/native/ibreact.swift"
chmod +x "$OUT"
echo "built $OUT"
