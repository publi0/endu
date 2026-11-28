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
7. **HUD**: palettes, sizes, top/bottom, fixed monitor, "No audio" notice;
   the paste notice when focus changes during transcription.
8. **Sleep, lock and UAC**: lock the screen mid-recording and come back;
   the shortcut still works (the hook check reinstalls removed hooks).

## Known gaps

- Opus encoding is macOS-only; Windows uploads WAV.
- The HUD's hover stop button is not offered (the overlay is click-through).
- No lid handling, update check or Windows release packaging yet.
- An elevated (administrator) window cannot receive Endu's paste or keys
  unless Endu also runs elevated.
- The hook check wakes every 10 s to notice hooks Windows removed.
- Shortcut times come from the counter when the hook runs, not from the
  event's own time; a stalled hook shifts boundaries slightly.
- Monitor names in the HUD settings are whatever the driver reports
  (often "Generic PnP Monitor").
