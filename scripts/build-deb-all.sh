#!/usr/bin/env bash
# All architectures: amd64, arm64, armhf -> dist/
set -euo pipefail
for a in amd64 arm64 armhf; do
  "$(dirname "$0")/build-deb.sh" "$a"
done
ls -la "${OUT_DIR:-dist}"
