#!/bin/sh
# Builds the app for Windows and puts it into the owner's Saf0o folder. Close Saf0o first.
# The first time it finds the Electron app there and keeps it in `Saf0o.electron`. To go back to that one, close Saf0o, move
# the folder `Saf0o` away and give `Saf0o.electron` its name again. Its profile was never changed.
# Usage: scripts/install.sh [<folder of the user>]
set -eu
cd "$(dirname "$0")/.."
place=${1:-/mnt/c/Users/phu}/Saf0o
closed() {
  running=$(/mnt/c/Windows/System32/tasklist.exe /FI "IMAGENAME eq Saf0o.exe" /NH) || { echo "Cannot see whether Saf0o runs. Nothing was changed."; exit 2; }
  case $running in *[Ss]af0o.exe*) echo "Close Saf0o first. Nothing was changed."; exit 2;; esac
}
# Without the key the app would never accept an update.
SAF0O_UPDATE_KEY=$(openssl pkey -in "$HOME/.config/saf0o-release/update-key.pem" -pubout -outform DER | tail -c 32 | base64)
[ -n "$SAF0O_UPDATE_KEY" ] || { echo "No update key. Nothing was changed."; exit 2; }
export SAF0O_UPDATE_KEY
cargo build --release --locked -p saf0o --target x86_64-pc-windows-gnu
closed
if [ -e "$place/resources" ]; then
  [ ! -e "$place.electron" ] || { echo "$place.electron exists already. Nothing was changed."; exit 2; }
  # The folder and the browser extension stay, because a browser can have them open.
  mkdir "$place.electron"
  for file in "$place"/*; do
    case $file in *.xpi) cp "$file" "$place.electron/"; continue;; esac
    mv "$file" "$place.electron/" && continue
    for back in "$place.electron"/*; do case $back in *.xpi) rm "$back";; *) mv "$back" "$place/";; esac; done
    rmdir "$place.electron"
    echo "$file is in use. Everything was put back."; exit 2
  done
fi
mkdir -p "$place"
cp target/x86_64-pc-windows-gnu/release/saf0o.exe "$place/new.exe"
mv "$place/new.exe" "$place/Saf0o.exe"
ls -l "$place"
