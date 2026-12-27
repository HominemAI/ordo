#!/usr/bin/env bash
# The pinned geckodriver and the pinned stock Firefox, into .bin/. Each
# download is checked against the SHA-256 written here. The installed Firefox
# of a developer's machine is never used: started by a test, it can run a
# pending update of itself.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bin="$here/.bin"

geckodriver_version=0.37.1
firefox_version=162.0.2

fetch() { # url sha256 file
  curl -fsSL --retry 3 -o "$3" "$1"
  if command -v sha256sum >/dev/null; then
    echo "$2  $3" | sha256sum -c - >/dev/null
  else
    echo "$2  $3" | shasum -a 256 -c - >/dev/null
  fi
}

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) platform=linux64 sum=e815130ea95983e162ae91843b48d3a3ce991735635fce83a647afde21e09f7e ;;
  Darwin-arm64) platform=macos-aarch64 sum=d02b3f7003f999caf90974a2ef5da0286c05d01cee19112c86846d759fdba4f5 ;;
  *) echo "fetch: no pinned geckodriver for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

mkdir -p "$bin"
fetch "https://github.com/mozilla/geckodriver/releases/download/v$geckodriver_version/geckodriver-v$geckodriver_version-$platform.tar.gz" \
  "$sum" "$bin/geckodriver.tar.gz"
tar -xzf "$bin/geckodriver.tar.gz" -C "$bin"

releases="https://archive.mozilla.org/pub/firefox/releases/$firefox_version"
if [ "$platform" = linux64 ]; then
  fetch "$releases/linux-x86_64/en-US/firefox-$firefox_version.tar.xz" \
    3d49013a713e8b3d17782bfc691fc1990f8a29b95c6548b6916b9c7a15106a31 "$bin/firefox.tar.xz"
  tar -xJf "$bin/firefox.tar.xz" -C "$bin"
  firefox="$bin/firefox/firefox"
else
  fetch "$releases/mac/en-US/Firefox%20$firefox_version.dmg" \
    ee89a010cdb8febbc9883fa48b690f5c301971a0ea40050920242a50bacb62e6 "$bin/firefox.dmg"
  mount=$(mktemp -d)
  hdiutil attach -quiet -nobrowse -readonly -mountpoint "$mount" "$bin/firefox.dmg"
  rm -rf "$bin/Firefox.app"
  cp -R "$mount/Firefox.app" "$bin/"
  hdiutil detach -quiet "$mount"
  firefox="$bin/Firefox.app/Contents/MacOS/firefox"
fi
"$firefox" --version
"$bin/geckodriver" --version | head -1
