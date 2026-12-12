# Linux port: build, setup and validation

The Linux port (`src/platform/linux`) builds on the same Rust core and GPUI
interface (with both X11 and Wayland backends enabled). Its pure modules
(`keymap`, `key_events`, `parsers`) are tested in the macOS suite; native Linux
runtime validation should be run on a Linux desktop (X11 or Wayland).

## RHEL 9.9 (and Rocky 9 / AlmaLinux 9)

RHEL 9.9 ships GNOME 40 on Wayland by default with PipeWire/WirePlumber,
systemd, GNOME Keyring (`libsecret`) and glibc 2.34.

### Corporate / no-admin (zero-root) setup on RHEL 9.9

If you do **not** have `sudo` / administrator privileges on your RHEL 9.9
workstation:

1. **Install or update without root (one copy-and-paste command)**: fetches the
   latest `Endu-<version>-linux-x64.tar.gz` from GitHub Releases (built on
   EL9 / glibc 2.34), extracts into a private temp directory, and installs:
   ```bash
   (
     set -euo pipefail
     tmp=$(mktemp -d)
     trap 'rm -rf "$tmp"' EXIT
     url=$(curl -fsSL https://api.github.com/repos/publi0/endu/releases/latest \
       | grep -Eo 'https://github\.com/publi0/endu/releases/download/[^"]+linux-x64\.tar\.gz' \
       | head -n 1)
     [ -n "$url" ] || { echo "Linux release asset not found." >&2; exit 1; }
     curl -fsSL "$url" -o "$tmp/endu.tar.gz"
     curl -fsSL "$url.sha256" -o "$tmp/endu.tar.gz.sha256"
     expected=$(awk '{print $1}' "$tmp/endu.tar.gz.sha256")
     actual=$(sha256sum "$tmp/endu.tar.gz" | awk '{print $1}')
     [ "$expected" = "$actual" ] || { echo "Linux package checksum mismatch; aborting." >&2; exit 1; }
     tar -xzf "$tmp/endu.tar.gz" -C "$tmp"
     sh "$tmp/install-linux.sh" --autostart
   )
   ```
   Using `sh "$tmp/install-linux.sh"` works even when `/tmp` is mounted `noexec`.
   This installs `~/.local/bin/endu`, the SVG app icon, the desktop launcher
   (`~/.local/share/applications/endu.desktop`, with Toggle/Cancel/Quit actions),
   Launch at Login (`~/.config/autostart/endu.desktop`), and automatically
   registers GNOME Custom Shortcuts (`<Super><Alt>space` for `endu toggle`,
   `<Super><Alt>Escape` for `endu cancel`) when running on GNOME Wayland.
   Customize shortcuts anytime with
   `~/.local/share/endu/setup-gnome-shortcuts.sh --toggle "<Super>d"`
   or remove everything cleanly with `~/.local/share/endu/uninstall-linux.sh`.
   If corporate dconf policy locks GNOME custom shortcuts, you can still trigger
   dictation via right-click → *Toggle Dictation* on the Endu launcher or by
   running `endu toggle` from a terminal.
   Note: if corporate `fapolicyd` blocks unsigned binaries in `$HOME`, an admin
   trust rule is required (or set `XDG_BIN_HOME` to an allowlisted directory).
2. **Zero external clipboard or X11 tools needed**: Endu uses an in-process
   `x11rb` backend for clipboard read/write/restore (works on both Xorg and
   GNOME 40 XWayland without `xclip` or `wl-clipboard`), foreground verification
   (no `xprop`), XInput2 hotkeys, and XTEST paste (no `xdotool`).
3. **Choose your session**:
   - **GNOME on Xorg (recommended without admin)**: select *GNOME on Xorg* from
     the gear menu on the login screen. Global tap/hold shortcuts (XInput2),
     clipboard, and automatic `Ctrl+V` / `Return` paste (XTEST) all work
     out-of-the-box with zero root and zero extra packages.
   - **GNOME 40 on Wayland (without admin)**: `install-linux.sh` registers
     `<Super><Alt>space` (`endu toggle`) and `<Super><Alt>Escape` (`endu cancel`)
     automatically (when dconf is writable). Pressing the shortcut toggles locked
     recording over an owner-only socket in `$XDG_RUNTIME_DIR`. Because Mutter 40
     blocks unprivileged synthetic keystrokes without `/dev/uinput`, Endu
     automatically leaves the transcript on the clipboard ready for `Ctrl+V`
     (and keeps it under Recovered recordings in History until pasted or
     deleted).
   - **Window lifetime**: closing the Settings window keeps Endu running in the
     background so shortcuts stay active. Click Endu in Activities to reopen
     Settings, or run `endu quit` (or right-click → *Quit Endu*) to exit.
   - **Tray icon**: Endu registers a `StatusNotifierItem`/AppIndicator icon
     (inline bitmap icons, so it renders even on GNOME 40 without an icon-cache
     rebuild) with quick actions for Settings, Paste Last, History and failed
     recordings. KDE, XFCE and Waybar show it natively; GNOME needs a tray
     extension — on RHEL 9 install `gnome-shell-extension-appindicator` and
     enable *AppIndicator Support* (`gnome-extensions enable
     appindicatorsupport@rgcjonas.gmail.com`). Without a tray host Endu simply
     opens Settings on launch instead, and it picks the icon up automatically
     if the extension is enabled later.

4. **Corporate proxy, `.pac` autoconfig, and TLS inspection (e.g. Skyhigh Security)**:
   - Both HTTPS uploads (`ureq`) and live WebSocket streaming (`tungstenite`
     via `HTTP CONNECT`) trust the system CA bundle (`/etc/pki/ca-trust` /
     `/etc/pki/tls/certs/ca-bundle.crt`) and honor `HTTPS_PROXY` / `HTTP_PROXY`
     / `ALL_PROXY` / `NO_PROXY`.
   - When launched from GNOME Activities without shell environment variables,
     Endu automatically reads `org.gnome.system.proxy` (both `manual` and `auto`
     `.pac` URLs, using `libproxy` if installed or fetching/parsing the `.pac`
     file directly).
   - If the corporate proxy blocks WebSockets (`wss://`) or requires
     Kerberos/NTLM auth, configure a batch fallback model (or run a local auth
     proxy on `127.0.0.1` / Skyhigh Client Proxy).

### 1. Build dependencies (RHEL 9.9)

Enable CodeReady Linux Builder (CRB) for `-devel` packages, then install build
dependencies (on Rocky 9 / AlmaLinux 9, use `sudo dnf config-manager --set-enabled crb`
instead of `subscription-manager`):

```sh
sudo subscription-manager repos --enable codeready-builder-for-rhel-9-x86_64-rpms
sudo dnf install gcc gcc-c++ pkgconf-pkg-config alsa-lib-devel \
  libxkbcommon-devel libxkbcommon-x11-devel libxcb-devel \
  fontconfig-devel wayland-devel vulkan-loader-devel
```

Note: build on RHEL 9 / Rocky 9 / AlmaLinux 9 (glibc 2.34) if you plan to run
the binary on RHEL 9.9; binaries built on newer distributions may require a
newer glibc.

Install Rust (if not already installed):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

### 2. Permissions for global shortcuts and Wayland paste (`/dev/input` + `/dev/uinput`)

GNOME/Mutter on RHEL 9 does not implement `zwp_virtual_keyboard_v1` (so
`wtype` does not work). Endu reads global shortcuts via `/dev/input/event*`
and injects `Ctrl+V` / `Return` directly via `/dev/uinput` with no extra
daemon required:

```sh
sudo usermod -aG input "$USER"
sudo tee /etc/udev/rules.d/80-endu-input.rules <<'EOF'
KERNEL=="uinput", SUBSYSTEM=="misc", GROUP="input", MODE="0660", OPTIONS+="static_node=uinput"
EOF
sudo modprobe uinput
echo uinput | sudo tee /etc/modules-load.d/endu-uinput.conf >/dev/null
sudo udevadm control --reload-rules
sudo udevadm trigger /dev/uinput
```

Log out and back in so the `input` group applies to your session.

> **Security note:** adding your user to the `input` group grants processes
> running as your user read access to `/dev/input/event*` and write access to
> `/dev/uinput`. Only enable this on machines where you trust your desktop
> session.

### 3. Runtime utilities on RHEL 9.9

- **Pre-installed on RHEL 9 Workstation**: `gdbus` (GNOME Mutter monitor
  discovery, XDG portal appearance, Secret Service lookup and `systemd-logind`
  lid monitoring), `gsettings` (GNOME 40 `gtk-theme` dark-mode detection and
  animations), `systemd-inhibit`, `wpctl` / `pactl`, `notify-send` (`libnotify`),
  `secret-tool` (`libsecret`), and Vulkan runtime (`vulkan-loader`,
  `mesa-vulkan-drivers` — install these explicitly on minimal/VM setups).
- **Optional fallback utilities** (not required — Endu's in-process `x11rb`
  backend handles clipboard, XInput2 hotkeys, and XTEST paste without them;
  install only if you want media pause via `playerctl`, native Wayland
  `wl-clipboard`, or legacy CLI fallbacks):
  ```sh
  sudo dnf install https://dl.fedoraproject.org/pub/epel/epel-release-latest-9.noarch.rpm
  sudo dnf install playerctl wl-clipboard xclip xdotool
  ```

## Other distributions

Ubuntu / Debian:

```sh
sudo apt install build-essential pkg-config libasound2-dev libxkbcommon-dev \
  libxkbcommon-x11-dev libxcb1-dev libxcb-render0-dev libxcb-shape0-dev \
  libxcb-xfixes0-dev libfontconfig1-dev libwayland-dev libvulkan-dev
```

Fedora:

```sh
sudo dnf install gcc pkgconf-pkg-config alsa-lib-devel libxkbcommon-devel \
  libxkbcommon-x11-devel libxcb-devel fontconfig-devel wayland-devel \
  vulkan-loader-devel
```

Arch Linux:

```sh
sudo pacman -S base-devel pkgconf alsa-lib libxkbcommon libxkbcommon-x11 \
  libxcb fontconfig wayland vulkan-icd-loader
```

## Build and test on Linux

```sh
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo run -- preview settings
cargo run
```

Logs: `${XDG_DATA_HOME:-~/.local/share}/hex-openrouter/logs/process.log` and
`live.ndjson`.

## Package and install

```sh
scripts/package-linux.sh
# target/app/Endu-<version>-linux-x64.tar.gz (endu, endu.svg, install/shortcut/uninstall scripts)
scripts/install-linux.sh target/app/Endu-<version>-linux-x64.tar.gz
```

`install-linux.sh` installs `endu` to `~/.local/bin/endu` and creates an
application launcher at `~/.local/share/applications/endu.desktop` without
root privileges.

## Known gaps

- The floating click-through dictation HUD pill renders via X11/XWayland
  (32-bit ARGB `override_redirect` window with empty XShape input region), so
  it works on GNOME 40 Wayland (via XWayland) and Xorg without stealing focus;
  pure Wayland sessions with `DISPLAY` unset degrade cleanly to no-op.
- On GNOME Wayland (RHEL 9), Mutter does not expose the PID of native Wayland
  windows; Endu keeps the transcript on the clipboard with a ready-to-paste
  notice instead of injecting into an unverified window.
- Global shortcut capture via `evdev` observes events without swallowing
  individual key presses (`Escape` / `Enter` suppression).
