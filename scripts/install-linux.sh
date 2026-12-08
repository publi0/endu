#!/usr/bin/env sh
# Installs or updates Endu for the current user on Linux without root rights:
#   - Binary:    ~/.local/bin/endu
#   - Icon:      ~/.local/share/icons/hicolor/scalable/apps/endu.svg
#   - Launcher:  ~/.local/share/applications/endu.desktop (with Toggle/Cancel actions)
#   - Autostart: ~/.config/autostart/endu.desktop (with --autostart)
#   - GNOME shortcuts for `endu toggle` / `endu cancel` (automatic on rootless
#     GNOME Wayland, or explicitly with --gnome-shortcuts)
#
# Usage:
#   scripts/install-linux.sh [options] [Endu-X.Y.Z-linux-x64.tar.gz]
#
# Options:
#   --autostart                 Enable Launch at Login (~/.config/autostart/endu.desktop)
#   --gnome-shortcuts           Register GNOME Custom Shortcuts (`endu toggle` / `cancel`)
#   --no-gnome-shortcuts        Skip automatic GNOME Custom Shortcut registration
#   --toggle-binding <accel>    GNOME toggle shortcut (default: <Super><Alt>space)
#   --cancel-binding <accel>    GNOME cancel shortcut (default: <Super><Alt>Escape)
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
data_home="${XDG_DATA_HOME:-$HOME/.local/share}"
config_home="${XDG_CONFIG_HOME:-$HOME/.config}"
app_dir="$data_home/applications"
icon_dir="$data_home/icons/hicolor/scalable/apps"
autostart_dir="$config_home/autostart"
target="$bin_dir/endu"

archive_path=""
enable_autostart=0
gnome_shortcuts_mode="auto"
toggle_binding="<Super><Alt>space"
cancel_binding="<Super><Alt>Escape"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --autostart)
      enable_autostart=1
      ;;
    --gnome-shortcuts)
      gnome_shortcuts_mode="yes"
      ;;
    --no-gnome-shortcuts)
      gnome_shortcuts_mode="no"
      ;;
    --toggle-binding)
      shift
      toggle_binding="${1:?missing argument for --toggle-binding}"
      gnome_shortcuts_mode="yes"
      ;;
    --cancel-binding)
      shift
      cancel_binding="${1:?missing argument for --cancel-binding}"
      gnome_shortcuts_mode="yes"
      ;;
    -h|--help)
      sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    -*)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 1
      ;;
    *)
      if [ -n "$archive_path" ]; then
        printf 'Unexpected argument: %s\n' "$1" >&2
        exit 1
      fi
      archive_path="$1"
      ;;
  esac
  shift
done

tmp_dir=""
cleanup() {
  if [ -n "$tmp_dir" ] && [ -d "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}
trap cleanup EXIT

source_dir="$script_dir"
if [ -n "$archive_path" ]; then
  tmp_dir=$(mktemp -d "${TMPDIR:-/tmp}/endu-install.XXXXXX")
  tar -xzf "$archive_path" -C "$tmp_dir"
  source_dir="$tmp_dir"
fi

if [ ! -f "$source_dir/endu" ]; then
  echo "No endu binary found in $source_dir" >&2
  exit 1
fi

mkdir -p "$bin_dir" "$app_dir" "$icon_dir"
tmp_bin="$target.new.$$"
cp "$source_dir/endu" "$tmp_bin"
chmod 0755 "$tmp_bin"
mv -f "$tmp_bin" "$target"

icon_value="audio-input-microphone"
icon_src=""
if [ -f "$source_dir/endu.svg" ]; then
  icon_src="$source_dir/endu.svg"
elif [ -f "$script_dir/../resources/brand/endu-icon.svg" ]; then
  icon_src="$script_dir/../resources/brand/endu-icon.svg"
fi
if [ -n "$icon_src" ]; then
  cp "$icon_src" "$icon_dir/endu.svg"
  chmod 0644 "$icon_dir/endu.svg"
  icon_value="endu"
fi

cat >"$app_dir/endu.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Endu
GenericName=Voice Dictation
Comment=Dictation through your speech providers
Exec="$target"
Icon=$icon_value
Terminal=false
Categories=Utility;Audio;AudioVideo;
Keywords=dictation;voice;speech;microphone;transcription;
StartupWMClass=Endu
Actions=Toggle;Cancel;

[Desktop Action Toggle]
Name=Toggle Dictation
Exec="$target" toggle

[Desktop Action Cancel]
Name=Cancel Dictation
Exec="$target" cancel
EOF
chmod 0644 "$app_dir/endu.desktop"

if [ "$enable_autostart" -eq 1 ]; then
  mkdir -p "$autostart_dir"
  cat >"$autostart_dir/endu.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Endu
Comment=Dictation through your speech providers
Exec="$target"
Icon=$icon_value
Terminal=false
Categories=Utility;Audio;
X-GNOME-Autostart-enabled=true
EOF
  chmod 0644 "$autostart_dir/endu.desktop"
  printf 'Autostart enabled: %s\n' "$autostart_dir/endu.desktop"
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$app_dir" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$data_home/icons/hicolor" >/dev/null 2>&1 || true
fi

# Locate setup-gnome-shortcuts.sh in the tarball or alongside this script.
shortcuts_helper=""
if [ -f "$source_dir/setup-gnome-shortcuts.sh" ]; then
  shortcuts_helper="$source_dir/setup-gnome-shortcuts.sh"
elif [ -f "$script_dir/setup-gnome-shortcuts.sh" ]; then
  shortcuts_helper="$script_dir/setup-gnome-shortcuts.sh"
fi

is_gnome_wayland() {
  [ -n "${WAYLAND_DISPLAY:-}" ] || return 1
  case "${XDG_CURRENT_DESKTOP:-}" in
    *GNOME*|*gnome*) return 0 ;;
    *) return 1 ;;
  esac
}

if [ -n "$shortcuts_helper" ]; then
  if [ "$gnome_shortcuts_mode" = "yes" ] || { [ "$gnome_shortcuts_mode" = "auto" ] && is_gnome_wayland; }; then
    sh "$shortcuts_helper" --bin "$target" --toggle "$toggle_binding" --cancel "$cancel_binding"
  fi
fi

printf 'Endu installed in %s\n' "$target"
printf 'Application entry: %s\n' "$app_dir/endu.desktop"
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) printf 'Note: add %s to your PATH to run `endu` from a terminal.\n' "$bin_dir" ;;
esac
