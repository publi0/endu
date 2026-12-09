#!/usr/bin/env sh
# Registers (or removes) user-level GNOME Custom Shortcuts for Endu without root:
#   - Endu: Toggle Dictation -> `endu toggle`  (default: <Super><Alt>space)
#   - Endu: Cancel Dictation -> `endu cancel`  (default: <Super><Alt>Escape)
#
# Preserves all existing GNOME custom keybindings and customized bindings on upgrade.
#
# Usage:
#   scripts/setup-gnome-shortcuts.sh [--bin /path/to/endu] \
#       [--toggle "<Super><Alt>space"] [--cancel "<Super><Alt>Escape"]
#   scripts/setup-gnome-shortcuts.sh --remove
set -eu

bin_path="${XDG_BIN_HOME:-$HOME/.local/bin}/endu"
bin_explicit=0
toggle_binding="<Super><Alt>space"
cancel_binding="<Super><Alt>Escape"
toggle_explicit=0
cancel_explicit=0
remove_mode=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --bin)
      shift
      bin_path="${1:?missing argument for --bin}"
      bin_explicit=1
      ;;
    --toggle)
      shift
      toggle_binding="${1:?missing argument for --toggle}"
      toggle_explicit=1
      ;;
    --cancel)
      shift
      cancel_binding="${1:?missing argument for --cancel}"
      cancel_explicit=1
      ;;
    --remove)
      remove_mode=1
      ;;
    -h|--help)
      sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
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

if [ "$(gsettings writable "$media_schema" custom-keybindings 2>/dev/null || printf 'false')" != "true" ]; then
  printf 'GNOME custom-keybindings is locked by system policy (dconf); add "%s" toggle manually in Settings -> Keyboard -> Custom Shortcuts if allowed.\n' "$bin_path" >&2
  exit 1
fi

if ! current=$(gsettings get "$media_schema" custom-keybindings 2>/dev/null); then
  printf 'Could not read existing GNOME custom-keybindings; refusing to overwrite.\n' >&2
  exit 1
fi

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
    parsed = ast.literal_eval(raw)
except Exception as exc:
    sys.stderr.write(f"Could not parse custom-keybindings GVariant ({exc}); refusing to overwrite.\n")
    sys.exit(1)
if not isinstance(parsed, (list, tuple)) or not all(isinstance(item, str) for item in parsed):
    sys.stderr.write("Unexpected custom-keybindings format; refusing to overwrite.\n")
    sys.exit(1)
items = list(parsed)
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

existing_toggle=$(gsettings get "${key_schema}:${toggle_path}" binding 2>/dev/null | sed "s/^'//; s/'$//" || true)
existing_cancel=$(gsettings get "${key_schema}:${cancel_path}" binding 2>/dev/null | sed "s/^'//; s/'$//" || true)

# Preserve a previously configured custom binary path (e.g. custom XDG_BIN_HOME)
# when re-running the helper only to change --toggle / --cancel.
if [ "$bin_explicit" -eq 0 ] && [ ! -x "$bin_path" ]; then
  existing_cmd=$(gsettings get "${key_schema}:${toggle_path}" command 2>/dev/null | sed "s/^'//; s/'$//" || true)
  existing_bin=$(printf '%s' "$existing_cmd" | sed -n 's/^"\(.*\)" toggle$/\1/p')
  if [ -n "$existing_bin" ] && [ -x "$existing_bin" ]; then
    bin_path="$existing_bin"
  fi
fi

escaped_bin=$(printf '%s' "$bin_path" | sed "s/\\\\/\\\\\\\\/g; s/'/\\\\'/g")

gsettings set "${key_schema}:${toggle_path}" name "Endu: Toggle Dictation"
gsettings set "${key_schema}:${toggle_path}" command "'\"${escaped_bin}\" toggle'"
if [ "$toggle_explicit" -eq 1 ] || [ -z "$existing_toggle" ]; then
  gsettings set "${key_schema}:${toggle_path}" binding "$toggle_binding"
else
  toggle_binding="$existing_toggle"
fi

gsettings set "${key_schema}:${cancel_path}" name "Endu: Cancel Dictation"
gsettings set "${key_schema}:${cancel_path}" command "'\"${escaped_bin}\" cancel'"
if [ "$cancel_explicit" -eq 1 ] || [ -z "$existing_cancel" ]; then
  gsettings set "${key_schema}:${cancel_path}" binding "$cancel_binding"
else
  cancel_binding="$existing_cancel"
fi

new_list=$(update_list add)
gsettings set "$media_schema" custom-keybindings "$new_list"

printf 'GNOME shortcuts configured:\n'
printf '  Toggle dictation: %s -> "%s" toggle\n' "$toggle_binding" "$bin_path"
printf '  Cancel dictation: %s -> "%s" cancel\n' "$cancel_binding" "$bin_path"
