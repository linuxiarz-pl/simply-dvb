#!/usr/bin/env bash
# Helper script: ./dev.sh <command>
set -euo pipefail
cd "$(dirname "$0")"

VERSION=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)

case "${1:-help}" in
  check)
    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    for f in web/js/*.js scripts/*.js; do node --check "$f"; done
    python3 -m py_compile scripts/*.py
    for f in langs/*.json; do node -e 'JSON.parse(require("fs").readFileSync(process.argv[1], "utf8"))' "$f"; done
    ;;
  test)
    cargo test --all-targets
    ;;
  run)
    # Panel at http://127.0.0.1:9980, streams at :9981, data in ./data
    mkdir -p data
    cargo run -- --data-dir ./data serve --listen 127.0.0.1:9980 --stream-listen 127.0.0.1:9981
    ;;
  demo)
    # Without a DVB card: generates sample multiplexes and runs the virtual adapter
    mkdir -p data/demo
    cargo run --release -- gen-demo --out data/demo
    cargo run --release -- --data-dir ./data --virtual-dir ./data/demo serve --listen 127.0.0.1:9980 --stream-listen 127.0.0.1:9981
    ;;
  release)
    cargo build --release --locked
    ls -la target/release/simply-dvb
    ;;
  deb)
    # package for the host architecture
    case "$(uname -m)" in x86_64) a=amd64 ;; aarch64) a=arm64 ;; *) a=armhf ;; esac
    scripts/build-deb.sh "$a"
    ;;
  deb-amd64|deb-arm64|deb-armhf)
    scripts/build-deb.sh "${1#deb-}"
    ;;
  deb-all)
    scripts/build-deb-all.sh
    ;;
  docker)
    docker build -t "simply-dvb:${VERSION}" -t simply-dvb:latest .
    ;;
  dist)
    "$0" check && "$0" test && "$0" deb-all && "$0" docker
    ;;
  *)
    echo "Usage: $0 {check|test|run|demo|release|deb|deb-amd64|deb-arm64|deb-armhf|deb-all|docker|dist}"
    ;;
esac
