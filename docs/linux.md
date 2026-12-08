# Linux port: build, setup and validation

The Linux port (`src/platform/linux`) builds on the same Rust core and GPUI
interface (with both X11 and Wayland backends enabled). Its pure modules
(`keymap`, `key_events`, `parsers`) are tested in the macOS suite; native Linux
runtime validation should be run on a Linux desktop (X11 or Wayland).

## Build dependencies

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

## Runtime tools

- **Global shortcuts (`evdev`)**: add your user to the `input` group so Endu
  can read `/dev/input/event*` on both X11 and Wayland:
  ```sh
  sudo usermod -aG input "$USER"
  ```
  Log out and back in for the group change to take effect.
- **Clipboard & paste**:
  - X11: `xclip` (or `xsel`), `xdotool`, `xprop`, `xrandr`
  - Wayland: `wl-clipboard` (`wl-copy`/`wl-paste`) and `wtype` (or `ydotool`)
- **Optional integrations**:
  - System keyring: `libsecret-tools` (`secret-tool`)
  - Media pause/resume: `playerctl`
  - Volume fade: `wpctl` (PipeWire/WirePlumber) or `pactl` (PulseAudio)
  - Deferred paste notices: `libnotify-bin` (`notify-send`)
  - Laptop lid notifications: `acpid` (`acpi_listen`)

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
# target/app/Endu-<version>-linux-x64.tar.gz (endu and install-linux.sh)
scripts/install-linux.sh target/app/Endu-<version>-linux-x64.tar.gz
```

`install-linux.sh` installs `endu` to `~/.local/bin/endu` and creates an
application launcher at `~/.local/share/applications/endu.desktop` without
root privileges.

## Known gaps

- Floating click-through dictation HUD and StatusNotifierItem system tray icon
  are not wired yet on Linux (they fall back cleanly without affecting
  dictation; deferred paste notices use `notify-send`).
- Foreground window detection on Wayland currently supports Hyprland
  (`hyprctl`) and Sway (`swaymsg`), falling back to XWayland/X11 (`xprop`)
  elsewhere.
- Global shortcut capture via `evdev` observes events without swallowing
  individual key presses (`Escape` / `Enter` suppression).
