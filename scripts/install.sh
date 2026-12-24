#!/usr/bin/env sh
# Install dbs and its connectors from a GitHub release (Linux/macOS).
# Usage: install.sh [version]   (default: latest)   DBS_BIN_DIR overrides ~/.local/bin
set -eu

repo="baileyrd/rusty_dbs"
bin_dir="${DBS_BIN_DIR:-$HOME/.local/bin}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)                target=x86_64-unknown-linux-gnu ;;
  Linux-aarch64|Linux-arm64)   target=aarch64-unknown-linux-gnu ;;
  Darwin-arm64)                target=aarch64-apple-darwin ;;
  *) echo "unsupported platform: $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

version="${1:-}"
if [ -z "$version" ]; then
  version="$(curl -fsSL "https://api.github.com/repos/$repo/releases/latest" |
    sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n1)"
  [ -n "$version" ] || { echo "could not resolve latest release" >&2; exit 1; }
fi

name="dbs-$version-$target"
base="https://github.com/$repo/releases/download/$version"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

curl -fsSL -o "$tmp/$name.tar.gz" "$base/$name.tar.gz"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"

want="$(grep " $name.tar.gz\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)"
[ -n "$want" ] || { echo "no checksum for $name.tar.gz" >&2; exit 1; }
if command -v sha256sum >/dev/null; then got="$(sha256sum "$tmp/$name.tar.gz" | cut -d' ' -f1)"
else got="$(shasum -a 256 "$tmp/$name.tar.gz" | cut -d' ' -f1)"; fi
[ "$got" = "$want" ] || { echo "checksum mismatch for $name.tar.gz" >&2; exit 1; }

tar xzf "$tmp/$name.tar.gz" -C "$tmp"
mkdir -p "$bin_dir"
for b in dbs dbs-connector-raindrop dbs-connector-reddit dbs-connector-youtube; do
  install -m 755 "$tmp/$name/$b" "$bin_dir/$b"
done
echo "installed $version to $bin_dir (make sure it is on PATH)"
