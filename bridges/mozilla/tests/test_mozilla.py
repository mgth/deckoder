"""Tests that need neither Firefox nor Thunderbird: the native host, the
installer, and that manifests, icons and example layers hold together.

    python3 -m unittest discover -s bridges/mozilla/tests
"""

import base64
import contextlib
import io
import json
import os
import re
import socket
import struct
import subprocess
import sys
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest import mock

MOZILLA = Path(__file__).resolve().parents[1]
PROFILE = MOZILLA.parents[1] / "examples/profile"
sys.path.insert(0, str(MOZILLA))
import installer  # noqa: E402


class Host(unittest.TestCase):
    """The host between a stand-in for the add-on and one for the daemon."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = os.path.join(tmp.name, "apps.sock")
        self.host = subprocess.Popen(
            [sys.executable, str(MOZILLA / "deckoder_host.py"), "manifest", "id"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env={**os.environ, "DECKODER_APPS_SOCKET": self.path},
        )
        self.addCleanup(self.stop)
        self.assertEqual(self.from_host(), {"type": "ready"})

    def stop(self):
        if self.host.poll() is None:
            self.host.kill()
        self.host.wait()
        for stream in (self.host.stdin, self.host.stdout, self.host.stderr):
            with contextlib.suppress(BrokenPipeError):
                stream.close()

    def from_host(self):
        (size,) = struct.unpack("=I", self.host.stdout.read(4))
        return json.loads(self.host.stdout.read(size))

    def to_host(self, *messages):
        data = b""
        for message in messages:
            text = json.dumps(message).encode()
            data += struct.pack("=I", len(text)) + text
        self.host.stdin.write(data)
        self.host.stdin.flush()

    def daemon(self):
        with contextlib.suppress(FileNotFoundError):
            os.unlink(self.path)
        listener = socket.socket(socket.AF_UNIX)
        self.addCleanup(listener.close)
        listener.bind(self.path)
        listener.listen()
        listener.settimeout(10)
        return listener

    def accept(self, listener):
        conn, _ = listener.accept()
        self.addCleanup(conn.close)
        conn.settimeout(10)
        lines = conn.makefile("rb")
        self.addCleanup(lines.close)
        return conn, lambda: json.loads(lines.readline())

    HELLO = {"type": "hello", "app": "firefox", "version": "1.0"}
    ICON = {"type": "icon", "id": "a", "format": "svg", "data": base64.b64encode(b"<svg/>").decode()}
    COMMANDS = {"type": "commands", "commands": [{"id": "a", "icon": "a"}]}
    CONTEXT = {"type": "context", "context": {"page": "web"}}

    def test_relays_both_ways_and_after_a_daemon_restart(self):
        # The daemon comes after the application, then goes and comes back.
        self.to_host(self.HELLO, self.ICON, self.COMMANDS, self.CONTEXT)
        for _ in range(2):
            listener = self.daemon()
            conn, message = self.accept(listener)
            hello = message()
            self.assertEqual((hello["type"], hello["app"], hello["protocol"]), ("hello", "firefox", 1))
            # The window is the parent's: the daemon finds it whatever its class.
            self.assertIs(hello["child"], True)
            self.assertEqual([message() for _ in range(3)].count(self.ICON), 1)
            conn.sendall(b'{"type":"invoke","command":"a","args":{"n":1}}\n')
            self.assertEqual(self.from_host(), {"type": "invoke", "command": "a", "args": {"n": 1}})
            conn.shutdown(socket.SHUT_RDWR)
            listener.close()

    def test_a_faulty_message_does_not_end_it(self):
        listener = self.daemon()
        self.to_host({"type": "context", "context": {}}, 3, {"type": "hello", "app": "vim"}, self.HELLO)
        _, message = self.accept(listener)
        self.assertEqual(message()["app"], "firefox")

    def test_ends_with_the_application(self):
        listener = self.daemon()
        self.to_host(self.HELLO)
        self.accept(listener)
        self.host.stdin.close()
        self.assertEqual(self.host.wait(10), 0)


class Install(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        env = mock.patch.dict(os.environ, {"HOME": tmp.name, "XDG_DATA_HOME": "", "XDG_CONFIG_HOME": ""})
        env.start()
        self.addCleanup(env.stop)

    def run_quietly(self, *args):
        with contextlib.redirect_stdout(io.StringIO()):
            installer.main(list(args))

    def files(self):
        return sorted(p.relative_to(self.home).as_posix() for p in self.home.rglob("*") if p.is_file())

    def test_install_then_uninstall_leaves_nothing(self):
        other = self.home / ".mozilla/native-messaging-hosts/other.json"
        other.parent.mkdir(parents=True)
        other.write_text("{}")
        self.run_quietly("install")
        self.run_quietly("install")
        manifest = json.loads(installer.manifest_path().read_text())
        self.assertTrue(os.access(manifest["path"], os.X_OK))
        self.assertEqual(len(self.files()), 6)
        self.run_quietly("uninstall")
        self.assertEqual(self.files(), [".mozilla/native-messaging-hosts/other.json"])
        self.assertFalse(installer.data_dir().exists())

    def test_leaves_the_manifest_of_another_program(self):
        path = installer.manifest_path()
        path.parent.mkdir(parents=True)
        path.write_text('{"allowed_extensions": ["x@y"]}')
        with self.assertRaises(SystemExit):
            self.run_quietly("install")
        self.run_quietly("uninstall")
        self.assertEqual(self.files(), [".mozilla/native-messaging-hosts/deckoder.json"])

    def test_layers_are_added_and_removed_unless_changed(self):
        profile = self.home / ".config/deckoder"
        mine = profile / "layers/Firefox.toml"
        mine.parent.mkdir(parents=True)
        mine.write_text("# à moi")
        self.run_quietly("layers")
        self.assertEqual(mine.read_text(), "# à moi")
        for path in (profile / "layers").glob("*.toml"):
            for used in re.findall(r'"(icons/[^"]+)"', path.read_text()):
                self.assertTrue((profile / used).is_file(), used)
            for used in re.findall(r'script = "([^"]+)"', path.read_text()):
                self.assertTrue((profile / "scripts" / (used + ".luau")).is_file(), used)
        self.assertEqual(len(self.files()), 5 + 2 + 6)
        self.run_quietly("uninstall")
        self.assertEqual(self.files(), [".config/deckoder/layers/Firefox.toml"])

    def test_a_layer_left_keeps_the_script_and_icon_it_uses(self):
        self.run_quietly("layers")
        profile = self.home / ".config/deckoder"
        with open(profile / "layers/Firefox.toml", "a") as f:
            f.write("# retouché")
        self.run_quietly("uninstall")
        self.assertEqual(
            [f.removeprefix(".config/deckoder/") for f in self.files()],
            ["icons/favori.svg", "layers/Firefox.toml", "scripts/commande.luau"],
        )

    def test_addons_are_whole(self):
        for app in installer.APPS:
            with zipfile.ZipFile(installer.pack(app, self.home)) as z:
                names = z.namelist()
                manifest = json.loads(z.read("manifest.json"))
                self.assertEqual(manifest["browser_specific_settings"]["gecko"]["id"], installer.ADDON_ID)
                for script in manifest["background"]["scripts"]:
                    self.assertIn(script, names)


class Examples(unittest.TestCase):
    def test_layers_use_commands_that_exist(self):
        seen = 0
        for path in (PROFILE / "layers").glob("*.toml"):
            layer = tomllib.loads(path.read_text(encoding="utf-8"))
            app = layer.get("context", {}).get("app")
            if app not in installer.APPS:
                continue
            source = (MOZILLA / "extension" / app / (app + ".js")).read_text(encoding="utf-8")
            known = set(re.findall(r"^    (\w+): ", source, re.M)) | {"tag%d" % n for n in range(1, 6)}
            for pos, button in layer["buttons"].items():
                command = button.get("params", {}).get("commande") or button.get("action", {}).get("command")
                if command:
                    seen += 1
                    self.assertIn(command, known, "%s %s" % (path.name, pos))
        self.assertGreater(seen, 15)


if __name__ == "__main__":
    unittest.main()
