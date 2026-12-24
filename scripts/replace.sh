#!/bin/sh
# Puts this app in the place of the Electron app on the owner's Windows, as an update: same folder, same exe, so shortcuts,
# start at login and browser pairings go on. Run it only when the owner says so.
# Nothing is deleted: the old program stays in `Saf0o.electron`, and its profile stays as it is. To go back, close Saf0o,
# move the folder `Saf0o` away and give `Saf0o.electron` its name again. What was changed in between is not in there.
# Usage: scripts/replace.sh [<folder of the user>]
set -eu
cd "$(dirname "$0")/.."
home=${1:-/mnt/c/Users/phu}
place=$home/Saf0o
running=$(/mnt/c/Windows/System32/tasklist.exe /FI "IMAGENAME eq Saf0o.exe" /NH) || { echo "Cannot see whether Saf0o runs. Nothing was changed."; exit 2; }
case $running in *[Ss]af0o.exe*) echo "Close Saf0o first. Nothing was changed."; exit 2;; esac
[ -e "$place/Saf0o.exe" ] || { echo "No Saf0o in $place. Nothing was changed."; exit 2; }
[ ! -e "$place.electron" ] || { echo "$place.electron exists already. Nothing was changed."; exit 2; }
# Without the key the app would never accept an update.
SAF0O_UPDATE_KEY=$(openssl pkey -in "$HOME/.config/saf0o-release/update-key.pem" -pubout -outform DER | tail -c 32 | base64)
[ -n "$SAF0O_UPDATE_KEY" ] || { echo "No update key. Nothing was changed."; exit 2; }
export SAF0O_UPDATE_KEY
cargo build --release --locked -p saf0o-native --target x86_64-pc-windows-gnu
rm -rf "$place.staging"
mkdir "$place.staging"
cp target/x86_64-pc-windows-gnu/release/saf0o-native.exe "$place.staging/Saf0o.exe"
cp "$place"/*.xpi "$place.staging/" 2> /dev/null || true
mv "$place" "$place.electron"
mv "$place.staging" "$place"
ls -l "$place"
