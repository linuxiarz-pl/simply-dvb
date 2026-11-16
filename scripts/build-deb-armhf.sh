#!/usr/bin/env bash
# .deb package for Raspberry Pi with 32-bit Raspberry Pi OS (armv7).
exec "$(dirname "$0")/build-deb.sh" armhf "$@"
