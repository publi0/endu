import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path


SCRIPTS_DIR = Path(__file__).resolve().parent


class LinuxScriptsTests(unittest.TestCase):
    def _make_stub_env(self, root: Path, *, dconf_locked: bool = False):
        home = root / "home"
        bin_dir = root / "custom-bin"
        stub_path = root / "stub-path"
        runtime_dir = root / "runtime"
        state_file = root / "gsettings.json"
        for d in (home, stub_path, runtime_dir):
            d.mkdir(parents=True, exist_ok=True)

        # Fake `gsettings` backed by a JSON state file.
        gsettings = stub_path / "gsettings"
        gsettings.write_text(
            f"""#!/usr/bin/env python3
import json, os, sys
from pathlib import Path

state_path = Path({str(state_file)!r})
locked = {dconf_locked!r}
state = json.loads(state_path.read_text()) if state_path.exists() else {{}}
args = sys.argv[1:]
if not args:
    sys.exit(1)
cmd = args[0]
if cmd == "list-schemas":
    print("org.gnome.settings-daemon.plugins.media-keys")
elif cmd == "writable":
    print("false" if locked else "true")
elif cmd == "get":
    key = f"{{args[1]}} {{args[2]}}"
    if key not in state:
        if args[2] == "custom-keybindings":
            print("['/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/custom0/']")
        else:
            print("''")
    else:
        print(state[key])
elif cmd == "set":
    if locked:
        sys.exit(1)
    key = f"{{args[1]}} {{args[2]}}"
    state[key] = args[3]
    state_path.write_text(json.dumps(state))
elif cmd == "reset-recursively":
    if locked:
        sys.exit(1)
    prefix = args[1] + " "
    state = {{k: v for k, v in state.items() if not k.startswith(prefix)}}
    state_path.write_text(json.dumps(state))
""",
            encoding="utf-8",
        )
        gsettings.chmod(0o755)

        for noop in ("pgrep", "pkill", "update-desktop-database", "gtk-update-icon-cache"):
            p = stub_path / noop
            p.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
            p.chmod(0o755)

        env = os.environ.copy()
        env.update(
            {
                "HOME": str(home),
                "XDG_BIN_HOME": str(bin_dir),
                "XDG_DATA_HOME": str(home / ".local" / "share"),
                "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_RUNTIME_DIR": str(runtime_dir),
                "XDG_CURRENT_DESKTOP": "GNOME",
                "WAYLAND_DISPLAY": "wayland-0",
                "PATH": f"{stub_path}:/usr/bin:/bin",
            }
        )
        return home, bin_dir, runtime_dir, state_file, env

    def _make_staging(self, root: Path, *, binary_ok: bool = True) -> Path:
        staging = root / "staging"
        staging.mkdir(parents=True, exist_ok=True)
        for name in ("install-linux.sh", "setup-gnome-shortcuts.sh", "uninstall-linux.sh"):
            (staging / name).write_text((SCRIPTS_DIR / name).read_text(encoding="utf-8"), encoding="utf-8")
        endu = staging / "endu"
        if binary_ok:
            endu.write_text("#!/bin/sh\necho 'voice-control 4.7.1'\n", encoding="utf-8")
        else:
            endu.write_text("#!/bin/sh\necho 'GLIBC_2.39 not found' >&2\nexit 127\n", encoding="utf-8")
        endu.chmod(0o755)
        (staging / "endu.svg").write_text("<svg/>", encoding="utf-8")
        return staging

    def test_install_reconfigure_preserves_custom_bin_and_uninstall_cleans_up(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            home, bin_dir, runtime_dir, state_file, env = self._make_stub_env(root)
            staging = self._make_staging(root, binary_ok=True)
            (runtime_dir / "endu-control.sock").write_text("", encoding="utf-8")

            res = subprocess.run(
                ["sh", str(staging / "install-linux.sh"), "--autostart", "--gnome-shortcuts"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue((bin_dir / "endu").is_file())
            desktop = (home / ".local/share/applications/endu.desktop").read_text(encoding="utf-8")
            self.assertIn("StartupWMClass=endu", desktop)
            self.assertIn("StartupNotify=false", desktop)
            self.assertIn("[Desktop Action Quit]", desktop)
            autostart = (home / ".config/autostart/endu.desktop").read_text(encoding="utf-8")
            self.assertIn("--autostart", autostart)
            self.assertIn("StartupNotify=false", autostart)
            self.assertIn("X-GNOME-Autostart-Delay=2", autostart)

            # Reconfigure shortcut WITHOUT --bin and WITHOUT XDG_BIN_HOME:
            # must preserve custom bin_dir/endu instead of clobbering to ~/.local/bin/endu.
            reconfig_env = env.copy()
            reconfig_env.pop("XDG_BIN_HOME", None)
            reconfig = subprocess.run(
                [
                    "sh",
                    str(home / ".local/share/endu/setup-gnome-shortcuts.sh"),
                    "--toggle",
                    "<Super>d",
                ],
                env=reconfig_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(reconfig.returncode, 0, reconfig.stderr)
            state_text = state_file.read_text(encoding="utf-8")
            self.assertIn(str(bin_dir / "endu"), state_text)
            self.assertIn("<Super>d", state_text)
            self.assertIn("custom0/", state_text)

            # Uninstall must remove binary, desktop entry, autostart, socket, and Endu keybindings
            # while preserving the pre-existing custom0/ shortcut.
            uninstall = subprocess.run(
                ["sh", str(home / ".local/share/endu/uninstall-linux.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(uninstall.returncode, 0, uninstall.stderr)
            self.assertFalse((bin_dir / "endu").exists())
            self.assertFalse((home / ".local/share/applications/endu.desktop").exists())
            self.assertFalse((home / ".config/autostart/endu.desktop").exists())
            self.assertFalse((runtime_dir / "endu-control.sock").exists())
            final_state = state_file.read_text(encoding="utf-8")
            self.assertIn("custom0/", final_state)
            self.assertNotIn("endu-toggle/", final_state)

    def test_failed_smoke_test_preserves_existing_working_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, bin_dir, _, _, env = self._make_stub_env(root)
            bin_dir.mkdir(parents=True, exist_ok=True)
            existing = bin_dir / "endu"
            existing.write_text("#!/bin/sh\necho 'good-old-version'\n", encoding="utf-8")
            existing.chmod(0o755)

            staging = self._make_staging(root, binary_ok=False)
            res = subprocess.run(
                ["sh", str(staging / "install-linux.sh"), "--no-gnome-shortcuts"],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn("good-old-version", existing.read_text(encoding="utf-8"))
            self.assertEqual(list(bin_dir.glob("endu.new.*")), [])

    def test_locked_dconf_auto_mode_completes_install_with_note(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _, bin_dir, _, _, env = self._make_stub_env(root, dconf_locked=True)
            staging = self._make_staging(root, binary_ok=True)
            res = subprocess.run(
                ["sh", str(staging / "install-linux.sh")],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertTrue((bin_dir / "endu").is_file())
            self.assertIn("dconf may be locked", res.stderr)


if __name__ == "__main__":
    unittest.main()
