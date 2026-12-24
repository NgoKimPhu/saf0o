#!/bin/sh
# Renders every screen with a throwaway profile that watches a public address. Needs Xvfb. Usage: pictures.sh <folder>
set -e
cd "$(dirname "$0")/.."
# Without the fontconfig development package, point the build at the installed library.
if ! pkg-config --exists fontconfig; then
  shim="$PWD/target/fontconfig"
  mkdir -p "$shim"
  ln -sf /usr/lib/x86_64-linux-gnu/libfontconfig.so.1 "$shim/libfontconfig.so"
  printf 'Name: fontconfig\nDescription: shim\nVersion: 2.13\nLibs: -L%s -lfontconfig\n' "$shim" > "$shim/fontconfig.pc"
  export PKG_CONFIG_PATH="$shim"
fi
cargo build -q --offline -p saf0o-native
cargo build -q --offline -p saf0o-core --example headless
work=$(mktemp -d)
trap 'rm -r "$work"' EXIT
(echo "account 0xd8da6bf26964af9d7eed9e03e53415d37aa96045"; echo save) | ./target/debug/examples/headless "$work/profile" > /dev/null
mkdir -p "$1"
SAF0O_PICTURES="$1" timeout 60 xvfb-run -a -s "-screen 0 1280x1000x24" ./target/debug/saf0o-native "$work/profile" "$work/none"
cat "$work/profile/log.txt"
