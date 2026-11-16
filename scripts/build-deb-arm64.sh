#!/usr/bin/env bash
# .deb package for Raspberry Pi 3/4/5 with a 64-bit OS (Raspberry Pi OS 64-bit, Debian, Ubuntu).
exec "$(dirname "$0")/build-deb.sh" arm64 "$@"
