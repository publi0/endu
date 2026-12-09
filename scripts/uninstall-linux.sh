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
helper_dir="$data_home/endu"

purge_data=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --purge-data)
      purge_data=1
      ;;
    -h|--help)
      sed -n '2,6p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 1
      ;;
  esac
  shift
done

if [ -x "$bin_dir/endu" ]; then
  "$bin_dir/endu" quit >/dev/null 2>&1 || true
fi
if command -v pkill >/dev/null 2>&1; then
  pkill -u "$(id -u)" -x endu 2>/dev/null || true
fi
if [ -n "${XDG_RUNTIME_DIR:-}" ]; then
  rm -f "$XDG_RUNTIME_DIR/endu-control.sock"
fi
rm -rf "${TMPDIR:-/tmp}/endu-$(id -u)"

shortcuts_helper=""
if [ -f "$script_dir/setup-gnome-shortcuts.sh" ]; then
  shortcuts_helper="$script_dir/setup-gnome-shortcuts.sh"
elif [ -f "$helper_dir/setup-gnome-shortcuts.sh" ]; then
  shortcuts_helper="$helper_dir/setup-gnome-shortcuts.sh"
fi
if [ -n "$shortcuts_helper" ]; then
  if ! sh "$shortcuts_helper" --remove; then
    printf 'Warning: could not remove GNOME custom shortcuts (dconf may be locked by policy).\n' >&2
  fi
fi

rm -f "$bin_dir/endu"
rm -f "$data_home/applications/endu.desktop"
rm -f "$data_home/icons/hicolor/scalable/apps/endu.svg"
rm -f "$config_home/autostart/endu.desktop"
rm -rf "$helper_dir"

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$data_home/applications" >/dev/null 2>&1 || true
fi
hicolor_dir="$data_home/icons/hicolor"
if [ -f "$hicolor_dir/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$hicolor_dir" >/dev/null 2>&1 || true
else
  touch "$hicolor_dir" 2>/dev/null || true
fi

if [ "$purge_data" -eq 1 ]; then
  rm -rf "$data_home/hex-openrouter"
  printf 'Removed Endu application data (%s/hex-openrouter).\n' "$data_home"
  printf 'Note: provider API keys stored in GNOME Keyring (libsecret) are kept until removed there.\n'
else
  printf 'User settings and History preserved in %s/hex-openrouter.\n' "$data_home"
fi

printf 'Endu uninstalled.\n'
