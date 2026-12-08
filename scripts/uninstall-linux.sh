#!/usr/bin/env sh
# Uninstalls Endu for the current user on Linux without root rights.
# Preserves user settings, History, and Statistics unless --purge-data is passed.
#
# Usage:
#   scripts/uninstall-linux.sh [--purge-data]
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"

purge_data=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --purge-data)
      purge_data=1
      ;;
    -h|--help)
      sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 1
      ;;
  esac
  shift
done

rm -f "$bin_dir/endu"
rm -f "$data_home/applications/endu.desktop"
rm -f "$data_home/icons/hicolor/scalable/apps/endu.svg"
rm -f "$config_home/autostart/endu.desktop"

if [ -f "$script_dir/setup-gnome-shortcuts.sh" ]; then
  sh "$script_dir/setup-gnome-shortcuts.sh" --remove || true
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$data_home/applications" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$data_home/icons/hicolor" >/dev/null 2>&1 || true
fi

if [ "$purge_data" -eq 1 ]; then
  rm -rf "$data_home/hex-openrouter"
  printf 'Removed Endu application data (%s/hex-openrouter).\n' "$data_home"
else
  printf 'User settings and History preserved in %s/hex-openrouter.\n' "$data_home"
fi

printf 'Endu uninstalled.\n'
