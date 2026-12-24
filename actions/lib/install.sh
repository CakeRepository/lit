# Source from a composite action after guard.sh has created its private temp directory.
lit_install() {
  local platform architecture asset version expected kept sums
  version=v0.1.35
  case "$(uname -s)" in
    Linux) platform=linux ;;
    Darwin) platform=darwin ;;
    MINGW*|MSYS*|CYGWIN*) platform=windows ;;
    *) echo "::error::lit has no release for $(uname -s)" >&2; return 1 ;;
  esac
  case "$(uname -m)" in
    x86_64|amd64) architecture=amd64 ;;
    aarch64|arm64) architecture=arm64 ;;
    *) echo "::error::lit has no release for $(uname -m)" >&2; return 1 ;;
  esac
  asset="lit-$platform-$architecture"
  if [[ $platform == windows ]]; then asset="$asset.exe"; fi
  sums="$GITHUB_ACTION_PATH/../lib/$version.sha256"
  if [[ -n ${LIT_RELEASE:-} ]]; then
    # The workflow names the release itself, with the checksum of that release's list of checksums.
    if [[ ! $LIT_RELEASE =~ ^v[0-9]+[.][0-9]+[.][0-9]+$ || ! ${LIT_CHECKSUMS:-} =~ ^[0-9a-f]{64}$ ]]; then
      echo "::error::version must look like v1.2.3, and checksums must be the SHA-256 of that release's SHA256SUMS file" >&2
      return 1
    fi
    version="$LIT_RELEASE"
    sums="$lit_guard_dir/SHA256SUMS"
    lit_download "$version/SHA256SUMS" "$sums" || return 1
    lit_install_matches "$sums" "$LIT_CHECKSUMS" || { echo "::error::checksum mismatch for the SHA256SUMS of $version" >&2; return 1; }
  fi
  expected="$(awk -v name="$asset" '$2 == name { print $1 }' "$sums")" || return 1
  [[ $expected =~ ^[0-9a-f]{64}$ ]] || { echo "::error::missing checksum for $asset" >&2; return 1; }
  LIT_BIN="$lit_guard_dir/$asset"
  # A batcher that keeps its repository between passes (cache-dir) keeps the release beside it too, and
  # checks it against the pinned checksum each time it copies it out, as it checks a download.
  kept=""
  if [[ -n ${LIT_CACHE:-} && -d $LIT_CACHE ]]; then kept="$LIT_CACHE/lit-release/$version/$asset"; fi
  if [[ -n $kept && -f $kept ]] && cp "$kept" "$LIT_BIN" && lit_install_matches "$LIT_BIN" "$expected"; then
    chmod 700 "$LIT_BIN"
    return 0
  fi
  lit_download "$version/$asset" "$LIT_BIN" || return 1
  lit_install_matches "$LIT_BIN" "$expected" || { echo "::error::checksum mismatch for $asset" >&2; return 1; }
  chmod 700 "$LIT_BIN"
  if [[ -n $kept ]]; then
    find "$LIT_CACHE/lit-release" -mindepth 1 -maxdepth 1 ! -name "$version" -exec rm -rf {} + 2>/dev/null || true
    mkdir -p "${kept%/*}" && cp "$LIT_BIN" "$kept.tmp" && mv -f "$kept.tmp" "$kept" || true
  fi
}

lit_download() {
  curl -q --fail --location --silent --show-error --retry 3 --proto '=https' --proto-redir '=https' \
    --output "$2" "https://github.com/CakeRepository/lit/releases/download/$1"
}

lit_install_matches() {
  local actual
  if command -v sha256sum >/dev/null; then
    actual="$(sha256sum < "$1")" || return 1
  else
    actual="$(shasum -a 256 < "$1")" || return 1
  fi
  [[ ${actual%% *} == "$2" ]]
}
