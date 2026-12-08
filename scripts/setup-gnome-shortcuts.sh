#!/usr/bin/env sh
# Registers (or removes) user-level GNOME Custom Shortcuts for Endu without root:
#   - Endu: Toggle Dictation -> `endu toggle`  (default: <Super><Alt>space)
#   - Endu: Cancel Dictation -> `endu cancel`  (default: <Super><Alt>Escape)
#
# Preserves all existing GNOME custom keybindings and is safe to re-run.
#
# Usage:
#   scripts/setup-gnome-shortcuts.sh [--bin /path/to/endu] \
#       [--toggle "<Super><Alt>space"] [--cancel "<Super><Alt>Escape"]
#   scripts/setup-gnome-shortcuts.sh --remove
set -eu

bin_path="${XDG_BIN_HOME:-$HOME/.local/bin}/endu"
toggle_binding="<Super><Alt>space"
cancel_binding="<Super><Alt>Escape"
remove_mode=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin)
      shift
      bin_path="${1:?missing argument for --bin}"
      ;;
    --toggle)
      shift
      toggle_binding="${1:?missing argument for --toggle}"
      ;;
    --cancel)
      shift
      cancel_binding="${1:?missing argument for --cancel}"
      ;;
    --remove)
      remove_mode=1
      ;;
    -h|--help)
      sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      printf 'Unknown option: %s\n' "$1" >&2
      exit 1
      ;;
  esac
  shift
done

if ! command -v gsettings >/dev/null 2>&1; then
  printf 'gsettings not found; skipping GNOME custom shortcuts.\n' >&2
  exit 0
fi

media_schema="org.gnome.settings-daemon.plugins.media-keys"
key_schema="${media_schema}.custom-keybinding"
base_path="/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings"
toggle_path="${base_path}/endu-toggle/"
cancel_path="${base_path}/endu-cancel/"

if ! gsettings list-schemas 2>/dev/null | grep -qx "$media_schema"; then
  printf 'GNOME media-keys schema not available; skipping GNOME custom shortcuts.\n' >&2
  exit 0
fi

current=$(gsettings get "$media_schema" custom-keybindings 2>/dev/null || printf '@as []')

# Update the GVariant string list cleanly with Python 3 (pre-installed on RHEL 9)
# or a POSIX awk fallback so existing user shortcuts are never lost.
update_list() {
  mode="$1"
  if command -v python3 >/dev/null 2>&1; then
    python3 - "$mode" "$current" "$toggle_path" "$cancel_path" <<'PY'
import ast, sys

mode, raw, toggle_p, cancel_p = sys.argv[1:5]
raw = raw.strip()
if raw.startswith("@as "):
    raw = raw[4:].strip()
try:
    items = list(ast.literal_eval(raw))
except Exception:
    items = []
items = [str(item) for item in items if isinstance(item, str)]
if mode == "remove":
    items = [item for item in items if item not in (toggle_p, cancel_p)]
else:
    for entry in (toggle_p, cancel_p):
        if entry not in items:
            items.append(entry)
if not items:
    print("@as []")
else:
    quoted = ", ".join("'" + item.replace("'", "\\'") + "'" for item in items)
    print(f"[{quoted}]")
PY
  else
    if [ "$mode" = "remove" ]; then
      printf '%s\n' "$current" | sed "s|, *'${toggle_path}'||g; s|'${toggle_path}', *||g; s|'${toggle_path}'||g; s|, *'${cancel_path}'||g; s|'${cancel_path}', *||g; s|'${cancel_path}'||g; s|^\[\]$|@as []|"
    else
      stripped=$(printf '%s\n' "$current" | sed 's/^@as //; s/^\[//; s/\]$//')
      case "$stripped" in
        *"$toggle_path"*) ;;
        "") stripped="'$toggle_path'" ;;
        *) stripped="$stripped, '$toggle_path'" ;;
      esac
      case "$stripped" in
        *"$cancel_path"*) ;;
        "") stripped="'$cancel_path'" ;;
        *) stripped="$stripped, '$cancel_path'" ;;
      esac
      printf '[%s]\n' "$stripped"
    fi
  fi
}

if [ "$remove_mode" -eq 1 ]; then
  new_list=$(update_list remove)
  gsettings set "$media_schema" custom-keybindings "$new_list"
  gsettings reset-recursively "${key_schema}:${toggle_path}" 2>/dev/null || true
  gsettings reset-recursively "${key_schema}:${cancel_path}" 2>/dev/null || true
  printf 'Removed Endu GNOME custom shortcuts.\n'
  exit 0
fi

gsettings set "${key_schema}:${toggle_path}" name "Endu: Toggle Dictation"
gsettings set "${key_schema}:${toggle_path}" command "\"$bin_path\" toggle"
gsettings set "${key_schema}:${toggle_path}" binding "$toggle_binding"

gsettings set "${key_schema}:${cancel_path}" name "Endu: Cancel Dictation"
gsettings set "${key_schema}:${cancel_path}" command "\"$bin_path\" cancel"
gsettings set "${key_schema}:${cancel_path}" binding "$cancel_binding"

new_list=$(update_list add)
gsettings set "$media_schema" custom-keybindings "$new_list"

printf 'GNOME shortcuts configured:\n'
printf '  Toggle dictation: %s -> "%s" toggle\n' "$toggle_binding" "$bin_path"
printf '  Cancel dictation: %s -> "%s" cancel\n' "$cancel_binding" "$bin_path"
