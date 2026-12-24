#!/bin/sh
# Builds a signed release for Windows into target/release-files. Upload its files to a release `v<version>` of
# NgoKimPhu/saf0o. Usage: scripts/release.sh [<owner's key>]
# The key was made with: openssl genpkey -algorithm ed25519 -out <file>. Keep it outside of every repository, with a copy.
# Whoever has it can replace every installed app. Without it no installed app can be updated.
set -eu
key=$(realpath "${1:-$HOME/.config/saf0o-release/update-key.pem}")
cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' app/Cargo.toml)
out=target/release-files
SAF0O_UPDATE_KEY=$(openssl pkey -in "$key" -pubout -outform DER | tail -c 32 | base64)
export SAF0O_UPDATE_KEY
cargo build --release --locked -p saf0o-native --target x86_64-pc-windows-gnu
rm -rf "$out"; mkdir -p "$out"
cp target/x86_64-pc-windows-gnu/release/saf0o-native.exe "$out/saf0o-windows-x86_64.exe"
sum=$(sha256sum "$out/saf0o-windows-x86_64.exe" | cut -d ' ' -f 1)
size=$(wc -c < "$out/saf0o-windows-x86_64.exe")
printf '{"app":"saf0o","version":"%s","files":{"windows-x86_64":{"name":"saf0o-windows-x86_64.exe","size":%s,"sha256":"%s"}}}\n' \
  "$version" "$size" "$sum" > "$out/update.json"
openssl pkeyutl -sign -rawin -inkey "$key" -in "$out/update.json" -out "$out/update.json.sig"
ls -l "$out"
