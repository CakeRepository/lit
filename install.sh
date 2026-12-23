#!/bin/sh
# Installs the newest release of lit as ~/.local/bin/lit on Linux or macOS, after checking it against
# the checksums published with it. LIT_VERSION=v1.2.3 picks another release, LIT_DIR another folder.
set -eu
home=https://github.com/CakeRepository/lit/releases
fail() { echo "lit was not installed: $1" >&2; exit 1; }
case "$(uname -s)" in
  Linux) system=linux ;;
  Darwin) system=darwin ;;
  *) fail "there is no release for $(uname -s) here. For Windows, see $home/latest" ;;
esac
case "$(uname -m)" in
  x86_64 | amd64) machine=amd64 ;;
  aarch64 | arm64) machine=arm64 ;;
  *) fail "there is no release for $(uname -m)" ;;
esac
asset="lit-$system-$machine"
from="$home/latest/download"
if [ -n "${LIT_VERSION:-}" ]; then from="$home/download/$LIT_VERSION"; fi
dir="${LIT_DIR:-$HOME/.local/bin}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
for file in "$asset" SHA256SUMS; do
  curl -fsSL --proto '=https' --retry 3 -o "$work/$file" "$from/$file" || fail "could not download $from/$file"
done
if command -v sha256sum >/dev/null; then sum="$(sha256sum < "$work/$asset")"; else sum="$(shasum -a 256 < "$work/$asset")"; fi
grep -qx "${sum%% *}  $asset" "$work/SHA256SUMS" || fail "$asset does not match its checksum. Try again"
mkdir -p "$dir"
chmod 755 "$work/$asset"
mv -f "$work/$asset" "$dir/lit"
echo "Installed $("$dir/lit" version) as $dir/lit"
case ":$PATH:" in *":$dir:"*) ;; *) echo "Put $dir on your PATH to run it as lit: export PATH=\"$dir:\$PATH\"" ;; esac
