# Windows port: first run and validation

The Windows port (`src/platform/windows`) compiles, passes Clippy and links
from macOS, but has not run on Windows yet. This is the checklist for the
first sessions on a Windows 10/11 machine.

## Build on Windows

```powershell
winget install Rustlang.Rustup Microsoft.VisualStudio.2022.BuildTools Git.Git
# In the Build Tools installer: "Desktop development with C++" (MSVC and the
# Windows SDK, which provides fxc.exe for GPUI's release shaders).
rustup default stable
git clone https://github.com/publi0/endu && cd endu
cargo build                      # debug: GPUI compiles shaders at runtime
cargo run -- preview settings    # the window alone, no listener
cargo run                        # the app: tray icon, listener, HUD
cargo test                       # the unit tests, now on Windows
cargo build --release            # needs fxc.exe on PATH (Windows SDK bin)
```

Logs: `%LOCALAPPDATA%\Endu\logs\process.log` and `live.ndjson`.
Release builds have no console; run `target\release\voice-control.exe --help`
from a terminal to see command-line output.

## Package, install and update

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package-windows.ps1
# target\app\Endu-X.Y.Z-windows-x64.zip (Endu.exe and install-windows.ps1)
powershell -ExecutionPolicy Bypass -File scripts\install-windows.ps1 -Archive target\app\Endu-X.Y.Z-windows-x64.zip
```

The installer puts `Endu.exe` in `%LOCALAPPDATA%\Programs\Endu` with a Start
menu shortcut, without administrator rights. Over a running Endu it renames
the old executable to `Endu.exe.old` and installs beside it; Endu notices the
newer file version within a minute and offers Restart to Update, as on macOS
after `brew upgrade`. The release workflow does not build Windows yet: add
that job once this checklist passes.

## What to check, in order

1. **Start-up**: the window opens, the tray icon appears (left click opens
   Settings, right click the menu), no panic in `process.log`.
2. **Shortcut**: Left Alt alone, tap to lock and tap to finish; hold to
   dictate. Releasing Alt must not open an app's menu bar (the release is
   masked). Check AltGr typing still works on a layout that has it.
3. **Microphone**: Settings ▸ Microphone lists devices; a recording starts
   and the HUD shows at the top of the monitor under the pointer.
4. **Keys**: add a provider key; it lands in Credential Manager as
   `hex-openrouter:<provider>`, survives a restart and can be removed.
5. **Paste**: into Notepad, a browser text field, VS Code (editor and
   terminal), Word. The previous clipboard comes back afterwards; Win+V
   history does not keep the transcript. Paste Last (Alt+Shift+V) waits for
   Alt and Shift to be released, then pastes.
6. **Enter-to-submit**, **Escape cancel**, **Recording audio behaviour**
   (lower volume, pause media in Spotify or a browser), **Launch at Login**
   (Settings ▸ Apps ▸ Startup lists Endu).
7. **HUD**: palettes, sizes, top/bottom, fixed monitor (names as in Windows
   Settings), "No audio" notice; while transcribing, hovering the capsule
   shows the stop button and clicking it stops the job without taking focus;
   the paste notice when focus changes during transcription, gone after 5 s.
8. **Uploads**: `process.log` shows Opus uploads to providers that accept
   them (Deepgram, ElevenLabs and others), not WAV.
9. **Microphones**: with a Bluetooth headset as the default input, automatic
   selection prefers the built-in microphone; on a laptop, closing the lid
   (with an external display) passes over the built-in microphone.
10. **Tray**: the icon is sharp at 125–200 % scale and follows a scale or
    taskbar theme change.
11. **Sleep, lock and UAC**: lock the screen mid-recording and come back;
    the shortcut still works (the hook check reinstalls removed hooks).
12. **Update**: install an older package, then a newer one over the running
    app; Restart to Update starts the new version and removes `Endu.exe.old`.

## Known gaps

- No Windows job in the release workflow and no code signing: SmartScreen
  warns on the first run of a downloaded package.
- An elevated (administrator) window cannot receive Endu's paste or keys
  unless Endu also runs elevated; typing in one may count as missed input
  once (the hook check reinstalls the hooks).
- The HUD stop button has no tooltip.
- The shortcut boundary uses the key's own time only when the hook ran
  more than 32 ms late; below that the tick is too coarse to help.
