#!/bin/sh
set -eu

usage() {
  cat <<'EOF'
Install fbuild and fbuild-daemon from verified GitHub release archives.

Usage:
  curl -fsSL https://fbuild.dev/install.sh | sh
  curl -fsSL https://fbuild.dev/install.sh | sh -s -- [options]

Options:
  --version <tag>     Install a specific stable release (e.g. v2.5.58 or 2.5.58)
  --dir <path>        Install directory (default: ~/.local/bin)
  --base-url <url>    Override release download base URL (for mirrors/tests)
  -h, --help          Show this help message

Environment variables:
  FBUILD_VERSION            Same as --version
  FBUILD_INSTALL_DIR        Same as --dir
  FBUILD_RELEASE_BASE_URL   Same as --base-url
EOF
}

say() {
  printf '%s\n' "$*"
}

err() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

download() {
  url="$1"
  out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --proto '=https' --tlsv1.2 -o "$out" "$url" 2>/dev/null \
      || {
        case "$url" in
          http://127.0.0.1:*|http://localhost:*|file://*)
            curl -fsSL -o "$out" "$url"
            ;;
          *)
            curl -fsSL --proto '=https' --tlsv1.2 -o "$out" "$url"
            ;;
        esac
      }
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$out" "$url"
  else
    err "curl or wget is required to download fbuild"
  fi
}

resolve_latest_tag() {
  resolved=""
  if command -v curl >/dev/null 2>&1; then
    effective=$(curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' \
      "https://github.com/FastLED/fbuild/releases/latest" 2>/dev/null || true)
    case "$effective" in
      */releases/tag/*)
        resolved="${effective##*/releases/tag/}"
        ;;
    esac
  fi
  if [ -z "$resolved" ]; then
    api_tmp="$tmp/latest.json"
    download "https://api.github.com/repos/FastLED/fbuild/releases/latest" "$api_tmp"
    resolved=$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$api_tmp" | head -n 1)
  fi
  [ -n "$resolved" ] || err "failed to resolve latest fbuild release tag"
  printf '%s' "$resolved"
}

sha256_file() {
  file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{print $NF}'
  else
    err "sha256sum, shasum, or openssl is required to verify release checksums"
  fi
}

version="${FBUILD_VERSION:-}"
dest="${FBUILD_INSTALL_DIR:-$HOME/.local/bin}"
base_url="${FBUILD_RELEASE_BASE_URL:-https://github.com/FastLED/fbuild/releases/download}"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --version)
      [ "$#" -ge 2 ] || err "--version requires a value"
      version="$2"
      shift 2
      ;;
    --version=*)
      version="${1#--version=}"
      shift
      ;;
    --dir)
      [ "$#" -ge 2 ] || err "--dir requires a value"
      dest="$2"
      shift 2
      ;;
    --dir=*)
      dest="${1#--dir=}"
      shift
      ;;
    --base-url)
      [ "$#" -ge 2 ] || err "--base-url requires a value"
      base_url="$2"
      shift 2
      ;;
    --base-url=*)
      base_url="${1#--base-url=}"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      err "unknown option: $1 (run with --help for usage)"
      ;;
  esac
done

os="${FBUILD_OS:-$(uname -s)}"
arch="${FBUILD_ARCH:-$(uname -m)}"

case "$os:$arch" in
  Linux:x86_64|Linux:amd64)
    target="x86_64-unknown-linux-musl"
    ;;
  Linux:aarch64|Linux:arm64)
    target="aarch64-unknown-linux-musl"
    ;;
  Darwin:arm64|Darwin:aarch64)
    target="aarch64-apple-darwin"
    ;;
  Darwin:x86_64|Darwin:amd64)
    target="x86_64-apple-darwin"
    ;;
  *)
    err "unsupported platform ${os}/${arch}; browse installers at https://fbuild.dev/#download"
    ;;
esac

tmp=$(mktemp -d)
stage=""
cleanup() {
  rm -rf "$tmp"
  if [ -n "$stage" ] && [ -d "$stage" ]; then
    rm -rf "$stage"
  fi
}
trap cleanup EXIT INT TERM

if [ -z "$version" ]; then
  tag=$(resolve_latest_tag)
else
  case "$version" in
    v*) tag="$version" ;;
    *) tag="v$version" ;;
  esac
fi

if ! printf '%s\n' "$tag" | awk '$0 ~ /^v[0-9]+\.[0-9]+\.[0-9]+$/ { found = 1 } END { exit(found ? 0 : 1) }'; then
  err "invalid stable release tag: $tag (expected vX.Y.Z)"
fi

archive="fbuild-${tag}-${target}.tar.gz"
sums="fbuild-${tag}-SHA256SUMS.txt"
base_url="${base_url%/}"

say "Downloading fbuild ${tag} (${target})..."
download "${base_url}/${tag}/${archive}" "$tmp/$archive"
download "${base_url}/${tag}/${sums}" "$tmp/$sums"

expected=$(awk -v name="$archive" '$2 == name { print $1; exit }' "$tmp/$sums")
[ -n "$expected" ] || err "checksum entry for ${archive} not found in ${sums}"
actual=$(sha256_file "$tmp/$archive")
if [ "$expected" != "$actual" ]; then
  err "SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}"
fi
say "Verified SHA-256 checksum."

mkdir -p "$dest"
for tool in fbuild fbuild-daemon; do
  if [ -L "$dest/$tool" ] || [ -d "$dest/$tool" ]; then
    err "refusing to overwrite existing symlink or directory at $dest/$tool"
  fi
done

stage=$(mktemp -d "$dest/.fbuild.XXXXXXXX")
tar -xzf "$tmp/$archive" -C "$stage" --strip-components 1 \
  "fbuild-${tag}-${target}/fbuild" "fbuild-${tag}-${target}/fbuild-daemon"
chmod 755 "$stage/fbuild" "$stage/fbuild-daemon"

if [ "${FBUILD_SKIP_VERIFY_EXEC:-0}" != "1" ]; then
  installed_ver=$("$stage/fbuild" --version)
else
  installed_ver="fbuild ${tag#v}"
fi

if [ -f "$dest/fbuild-daemon" ]; then
  cp -p "$dest/fbuild-daemon" "$stage/fbuild-daemon.old"
fi
mv -f "$stage/fbuild-daemon" "$dest/fbuild-daemon"
if ! mv -f "$stage/fbuild" "$dest/fbuild"; then
  if [ -f "$stage/fbuild-daemon.old" ]; then
    mv -f "$stage/fbuild-daemon.old" "$dest/fbuild-daemon"
  else
    rm -f "$dest/fbuild-daemon"
  fi
  err "failed to move fbuild into $dest"
fi

say "Installed ${installed_ver} to ${dest}"
case ":${PATH:-}:" in
  *":${dest}:"*)
    say "Run 'fbuild --help' to get started."
    ;;
  *)
    say "Add ${dest} to your PATH to run fbuild directly:"
    say "  export PATH=\"${dest}:\$PATH\""
    ;;
esac
