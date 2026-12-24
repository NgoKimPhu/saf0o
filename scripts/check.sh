#!/bin/sh
# Every check. The parts that do not depend on each other run at the same time.
cd "$(dirname "$0")/.." || exit 1
if ! pkg-config --exists fontconfig; then export PKG_CONFIG_PATH="$PWD/target/fontconfig"; fi
logs=$(mktemp -d)
trap 'rm -r "$logs"' EXIT
# Its own folder, because two cargo runs in one folder wait for each other.
CARGO_TARGET_DIR=target/clippy cargo clippy -q --offline --workspace --all-targets -- -D warnings > "$logs/clippy" 2>&1 & clippy=$!
# The Windows code does not compile on Linux otherwise.
CARGO_TARGET_DIR=target/clippy-windows cargo clippy -q --offline --workspace --target x86_64-pc-windows-gnu -- -D warnings > "$logs/clippy-windows" 2>&1 & windows=$!
cargo fmt --all --check > "$logs/format" 2>&1 & format=$!
failed=0
report() { if wait "$2"; then echo "ok: $1"; else failed=1; echo "FAILED: $1"; tail -60 "$logs/$1"; fi; }
if cargo build -q --offline --workspace --all-targets > "$logs/build" 2>&1; then
  cargo test --offline --workspace > "$logs/unit" 2>&1 & unit=$!
  node --test --test-concurrency=3 e2e/*.test.mjs > "$logs/e2e" 2>&1 & e2e=$!
  report unit $unit
  report e2e $e2e
  rg "^test result|^ℹ (tests|pass|fail|skipped)" "$logs/unit" "$logs/e2e" --no-filename
else
  failed=1; echo "FAILED: build"; tail -60 "$logs/build"
fi
report format $format
report clippy $clippy
report clippy-windows $windows
exit $failed
