#!/usr/bin/env sh
# Installs or updates Endu for the current user on Linux without root rights.
#
#   scripts/install-linux.sh [Endu-X.Y.Z-linux-x64.tar.gz]
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
app_dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
target="$bin_dir/endu"

tmp_dir=""
cleanup() {
  if [ -n "$tmp_dir" ] && [ -d "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}
trap cleanup EXIT

source_dir="$script_dir"
if [ "${1:-}" != "" ]; then
  tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/endu-install.XXXXXX")
  tar -xzf "$1" -C "$tmp_dir"
  source_dir="$tmp_dir"
fi

if [ ! -f "$source_dir/endu" ]; then
  echo "No endu binary found in $source_dir" >&2
  exit 1
fi

mkdir -p "$bin_dir" "$app_dir"
tmp_bin="$target.new.$$"
cp "$source_dir/endu" "$tmp_bin"
chmod 0755 "$tmp_bin"
mv -f "$tmp_bin" "$target"

cat >"$app_dir/endu.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Endu
Comment=Dictation through your speech providers
Exec="$target"
Terminal=false
Categories=Utility;Audio;
EOF

printf 'Endu installed in %s\n' "$target"
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) printf 'Note: add %s to your PATH to run `endu` from a terminal.\n' "$bin_dir" ;;
esac
