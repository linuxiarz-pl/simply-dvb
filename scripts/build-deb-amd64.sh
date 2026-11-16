#!/usr/bin/env bash
# .deb package for x86_64 (PC, server, NAS).
exec "$(dirname "$0")/build-deb.sh" amd64 "$@"
