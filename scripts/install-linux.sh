#!/usr/bin/env sh
# Installs or updates Endu for the current user on Linux without root rights:
#   - Binary:    ~/.local/bin/endu
#   - Icon:      ~/.local/share/icons/hicolor/scalable/apps/endu.svg
#   - Launcher:  ~/.local/share/applications/endu.desktop (with Toggle/Cancel actions)
#   - Helpers:   ~/.local/share/endu/{setup-gnome-shortcuts.sh,uninstall-linux.sh}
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
helper_dir="$data_home/endu"
autostart_dir="$config_home/autostart"
target="$bin_dir/endu"

archive_path=""
enable_autostart=0
gnome_shortcuts_mode="auto"
toggle_binding=""
cancel_binding=""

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
tmp_bin=""
cleanup() {
  if [ -n "$tmp_bin" ] && [ -f "$tmp_bin" ]; then
    rm -f "$tmp_bin"
  fi
  if [ -n "$tmp_dir" ] && [ -d "$tmp_dir" ]; then
    rm -rf "$tmp_dir"
  fi
}
trap cleanup EXIT INT TERM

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

mkdir -p "$bin_dir" "$app_dir" "$icon_dir" "$helper_dir"
tmp_bin="$target.new.$$"
cp "$source_dir/endu" "$tmp_bin"
chmod 0755 "$tmp_bin"

# Smoke-test the staged binary BEFORE replacing any existing installation so
# glibc / missing library / wrong architecture / noexec / fapolicyd failures
# never clobber a previously working `endu` or leave a half-installed state.
if ! version_out=$("$tmp_bin" --version 2>&1); then
  printf 'Error: %s failed to start on %s (%s).\n' "$tmp_bin" "$(uname -m)" "$version_out" >&2
  printf 'Check that %s is executable (not mounted noexec or blocked by fapolicyd) and that required system libraries (glibc >= 2.34, libasound, libxkbcommon, libvulkan) are present.\n' "$bin_dir" >&2
  exit 1
fi

mv -f "$tmp_bin" "$target"
tmp_bin=""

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

# Persist helper scripts so uninstall and shortcut changes work even after the
# downloaded tarball is deleted.
for helper in setup-gnome-shortcuts.sh uninstall-linux.sh; do
  if [ -f "$source_dir/$helper" ]; then
    cp "$source_dir/$helper" "$helper_dir/$helper"
    chmod 0755 "$helper_dir/$helper"
  elif [ -f "$script_dir/$helper" ]; then
    cp "$script_dir/$helper" "$helper_dir/$helper"
    chmod 0755 "$helper_dir/$helper"
  fi
done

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
StartupNotify=false
Categories=Utility;Audio;AudioVideo;
Keywords=dictation;voice;speech;microphone;transcription;
StartupWMClass=endu
Actions=Toggle;Cancel;Quit;

[Desktop Action Toggle]
Name=Toggle Dictation
Exec="$target" toggle

[Desktop Action Cancel]
Name=Cancel Dictation
Exec="$target" cancel

[Desktop Action Quit]
Name=Quit Endu
Exec="$target" quit
EOF
chmod 0644 "$app_dir/endu.desktop"

write_autostart=0
if [ "$enable_autostart" -eq 1 ]; then
  write_autostart=1
elif [ -f "$autostart_dir/endu.desktop" ] \
  && ! grep -Eq '^(Hidden=true|X-GNOME-Autostart-enabled=false)[[:space:]]*$' "$autostart_dir/endu.desktop"; then
  # Upgrade an existing active autostart entry in-place (e.g. to add --autostart).
  write_autostart=1
fi

if [ "$write_autostart" -eq 1 ]; then
  mkdir -p "$autostart_dir"
  cat >"$autostart_dir/endu.desktop" <<EOF
[Desktop Entry]
Type=Application
Version=1.0
Name=Endu
Comment=Dictation through your speech providers
Exec="$target" --autostart
Icon=$icon_value
Terminal=false
StartupNotify=false
Categories=Utility;Audio;
X-GNOME-Autostart-enabled=true
X-GNOME-Autostart-Delay=2
EOF
  chmod 0644 "$autostart_dir/endu.desktop"
  printf 'Autostart enabled: %s\n' "$autostart_dir/endu.desktop"
fi

if command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database "$app_dir" >/dev/null 2>&1 || true
fi
hicolor_dir="$data_home/icons/hicolor"
if [ -f "$hicolor_dir/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
  gtk-update-icon-cache -f -t "$hicolor_dir" >/dev/null 2>&1 || true
else
  touch "$hicolor_dir" 2>/dev/null || true
fi

is_gnome_wayland() {
  [ -n "${WAYLAND_DISPLAY:-}" ] || return 1
  case "${XDG_CURRENT_DESKTOP:-}" in
    *GNOME*|*gnome*) return 0 ;;
    *) return 1 ;;
  esac
}

has_readable_evdev() {
  for dev in /dev/input/event*; do
    if [ -r "$dev" ]; then
      return 0
    fi
  done
  return 1
}

if [ -f "$helper_dir/setup-gnome-shortcuts.sh" ]; then
  if [ "$gnome_shortcuts_mode" = "yes" ] || { [ "$gnome_shortcuts_mode" = "auto" ] && is_gnome_wayland && ! has_readable_evdev; }; then
    set -- "$helper_dir/setup-gnome-shortcuts.sh" --bin "$target"
    if [ -n "$toggle_binding" ]; then
      set -- "$@" --toggle "$toggle_binding"
    fi
    if [ -n "$cancel_binding" ]; then
      set -- "$@" --cancel "$cancel_binding"
    fi
    if [ "$gnome_shortcuts_mode" = "auto" ]; then
      sh "$@" || printf 'Note: could not configure GNOME shortcuts automatically (dconf may be locked by policy).\n      You can still trigger dictation via right-click -> "Toggle Dictation" on the Endu launcher, or by running "%s" toggle.\n' "$target" >&2
    else
      sh "$@"
    fi
  fi
fi

printf 'Installed %s (%s)\n' "$target" "$version_out"
printf 'Application entry: %s\n' "$app_dir/endu.desktop"
printf 'Uninstaller:       %s\n' "$helper_dir/uninstall-linux.sh"
if command -v pgrep >/dev/null 2>&1 && pgrep -u "$(id -u)" -x endu >/dev/null 2>&1; then
  printf 'Note: Endu is currently running; run "%s" quit (or right-click -> Quit Endu) and reopen it to use the updated version.\n' "$target"
fi
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) printf 'Note: add %s to your PATH to run `endu` from a terminal.\n' "$bin_dir" ;;
esac
