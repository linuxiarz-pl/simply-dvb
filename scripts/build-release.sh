#!/usr/bin/env bash
# Run the test suite and publish a native release binary in dist/.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"

for cmd in cargo rustc; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "Error: $cmd not found. Install the Rust toolchain first." >&2
    exit 1
  fi
done

if [[ "$(uname -s)" != Linux ]]; then
  echo "Error: SimplyDVB release builds require Linux." >&2
  exit 1
fi

# Explicitly use the host target, even if Cargo has a different default target.
HOST=$(rustc -vV | sed -n 's/^host: //p')
if [[ -z "$HOST" ]]; then
  echo "Error: could not determine the Rust host target." >&2
  exit 1
fi
TARGET_DIR=${CARGO_TARGET_DIR:-target}
OUT_DIR=${OUT_DIR:-dist}
BIN="$TARGET_DIR/$HOST/release/simply-dvb"

printf '\n==> Tests (%s, release profile)\n' "$HOST"
cargo test --locked --release --target "$HOST" --target-dir "$TARGET_DIR" --all-targets
cargo test --locked --release --target "$HOST" --target-dir "$TARGET_DIR" --doc

printf '\n==> Release build\n'
cargo build --locked --release --target "$HOST" --target-dir "$TARGET_DIR" --bin simply-dvb

if [[ ! -x "$BIN" ]]; then
  echo "Error: missing executable: $BIN" >&2
  exit 1
fi
printf '\n==> Binary version check\n'
"$BIN" --version

# Publish atomically only after all checks pass. Keep any previous release on failure.
mkdir -p -- "$OUT_DIR"
TMP_BIN=$(mktemp "$OUT_DIR/.simply-dvb.XXXXXX")
trap 'rm -f -- "$TMP_BIN"' EXIT
install -m 0755 -- "$BIN" "$TMP_BIN"
mv -fT -- "$TMP_BIN" "$OUT_DIR/simply-dvb"
trap - EXIT
printf '\n==> Release ready: %s/simply-dvb\n' "$OUT_DIR"
ls -lh -- "$OUT_DIR/simply-dvb"
