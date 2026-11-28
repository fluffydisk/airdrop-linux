#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
cargo build --locked --bin airdrop-http --target-dir target
export AIRDROP_RUST_HTTP_BIN="$PWD/target/debug/airdrop-http"
exec node push-server.js
