#!/usr/bin/env sh
# Builds the release binary and packages target/app/Endu-<version>-linux-<arch>.tar.gz.
# Run on Linux from the repository root.
set -eu

if [ "$(uname -s)" != "Linux" ]; then
  echo "scripts/package-linux.sh must be run on Linux (detected $(uname -s))" >&2
  exit 1
fi

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

version=$(sed -n 's/^version = "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)"/\1/p' Cargo.toml | head -n 1)
if [ -z "$version" ]; then
  echo "Cargo.toml has no X.Y.Z package version" >&2
  exit 1
fi

arch=$(uname -m)
case "$arch" in
  x86_64) arch_tag="x64" ;;
  aarch64|arm64) arch_tag="arm64" ;;
  *) arch_tag="$arch" ;;
esac

cargo build --release --locked --bin voice-control

staging="$root/target/app/linux"
rm -rf "$staging"
mkdir -p "$staging"
cp "$root/target/release/voice-control" "$staging/endu"
chmod 0755 "$staging/endu"
cp "$root/resources/brand/endu-icon.svg" "$staging/endu.svg"
chmod 0644 "$staging/endu.svg"
cp "$root/scripts/install-linux.sh" "$staging/install-linux.sh"
cp "$root/scripts/setup-gnome-shortcuts.sh" "$staging/setup-gnome-shortcuts.sh"
cp "$root/scripts/uninstall-linux.sh" "$staging/uninstall-linux.sh"
chmod 0755 "$staging/install-linux.sh" "$staging/setup-gnome-shortcuts.sh" "$staging/uninstall-linux.sh"

archive="$root/target/app/Endu-${version}-linux-${arch_tag}.tar.gz"
rm -f "$archive"
tar -C "$staging" -czf "$archive" endu endu.svg install-linux.sh setup-gnome-shortcuts.sh uninstall-linux.sh

if command -v sha256sum >/dev/null 2>&1; then
  hash=$(sha256sum "$archive" | awk '{print $1}')
else
  hash=$(shasum -a 256 "$archive" | awk '{print $1}')
fi

printf '%s  %s\n' "$hash" "$(basename "$archive")" > "$archive.sha256"
printf '%s\n' "$archive"
printf '%s\n' "$archive.sha256"
printf 'sha256 %s\n' "$hash"
if command -v objdump >/dev/null 2>&1; then
  max_glibc=$(objdump -T "$staging/endu" 2>/dev/null | sed -n 's/.*GLIBC_\([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p' | sort -V | tail -n 1)
  if [ -n "$max_glibc" ]; then
    printf 'max_glibc %s (RHEL 9 baseline is 2.34)\n' "$max_glibc"
  fi
fi
