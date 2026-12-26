#!/usr/bin/env python3
"""Tests of the SolidCraft bridge, against a fake SolidCraft and a fake daemon.

    python3 bridges/solidcraft/test_deckoder_solidcraft.py
"""

import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import unittest
import xml.etree.ElementTree as ElementTree
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import deckoder_solidcraft as bridge  # noqa: E402
from solidcraft_commands import COMMANDS, DRAWINGS, ESCAPE, icon_svg  # noqa: E402

LAYERS = HERE.parent.parent / "examples" / "profile" / "layers"


def wait_for(condition, what, timeout=5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = condition()
        if value:
            return value
        time.sleep(0.01)
    raise AssertionError("jamais arrivé : " + what)


class LineServer:
    """Accepts connections and hands each JSON line to `on_line(conn, message)`."""

    def __init__(self, listener):
        self.listener = listener
        self.conns = []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            self.conns.append(conn)
            threading.Thread(target=self._read, args=(conn,), daemon=True).start()

    def _read(self, conn):
        try:
            for line in conn.makefile("rb"):
                self.on_line(conn, json.loads(line))
        except (OSError, ValueError):
            pass
        self.on_close(conn)

    def on_close(self, conn):
        pass

    def send(self, conn, message):
        try:
            conn.sendall(json.dumps(message).encode() + b"\n")
        except OSError:
            pass

    def stop(self):
        # shutdown() wakes the threads blocked in accept() and recv().
        for s in [self.listener, *self.conns]:
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            s.close()


class FakeSolidCraft(LineServer):
    TOKEN = "ab" * 32

    def __init__(self, directory, announced=TOKEN):
        """`announced`: the token its file gives, right or not."""
        listener = socket.create_server(("127.0.0.1", 0))
        self.port = listener.getsockname()[1]
        self.directory = Path(directory)
        self.ui = {"home": False, "tool": None, "dialog": None, "ui": {"tab": "MODEL", "showGrid": True}}
        self.design = {"active_sketch": None, "sketches": [], "selection": [], "revision": 1}
        self.calls = []
        self.hold = threading.Event()
        self.hold.set()
        super().__init__(listener)
        write_control_files(self.directory, self.port, announced)

    def on_line(self, conn, message):
        if message.get("token") != self.TOKEN:
            self.send(conn, {"ok": False, "error": "unauthorized"})
            conn.shutdown(socket.SHUT_RDWR)
            return
        self.hold.wait(10)
        method, params = message["method"], message.get("params")
        reply = {"id": message["id"], "ok": True, "result": None}
        if method == "ui.inspect":
            reply["result"] = self.ui
        elif method == "document.inspect":
            reply["result"] = self.design
        elif method == "control.capabilities":
            reply["result"] = {"version": "9.9.9"}
        elif method == "engine.commands":
            reply["result"] = [{"id": c.id, "label": c.id, "enabled": True} for c in COMMANDS if c.id != ESCAPE]
        else:
            self.calls.append((method, params))
        self.send(conn, reply)

    def stop(self):
        for suffix in ("pid", "token"):
            (self.directory / ("%d.%s" % (self.port, suffix))).unlink(missing_ok=True)
        super().stop()


class FakeDaemon(LineServer):
    def __init__(self, path):
        Path(path).unlink(missing_ok=True)
        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(path)
        listener.listen()
        self.messages = []
        self.open = 0
        super().__init__(listener)

    def on_line(self, conn, message):
        self.messages.append(message)
        if message["type"] == "hello":
            self.open += 1
            self.send(conn, {"type": "welcome", "protocol": 1})

    def on_close(self, conn):
        self.open -= 1

    def last(self, kind):
        found = [m for m in list(self.messages) if m["type"] == kind]
        return found[-1] if found else None

    def context(self):
        return (self.last("context") or {}).get("context")

    def invoke(self, command, **args):
        self.send(self.conns[-1], {"type": "invoke", "command": command, "args": args})


def write_control_files(directory, port, token, pid=None, start=None, tail=" control"):
    pid = pid or os.getpid()
    start = bridge._start_time(pid) if start is None else start
    (directory / ("%d.token" % port)).write_text(token + "\n")
    (directory / ("%d.pid" % port)).write_text("%d %d%s\n" % (pid, start, tail))


class Contexts(unittest.TestCase):
    def context(self, ui=None, **design):
        return bridge.context_of({"ui": {"tab": "MODEL"}, **(ui or {})}, design)

    def test_modes(self):
        self.assertEqual(self.context(), {"mode": "model", "tab": "model"})
        # The user may look at another ribbon tab while a sketch is open.
        sketch = self.context(active_sketch=2, sketches=[{"id": 1, "name": "A"}, {"id": 2, "name": "B"}])
        self.assertEqual(sketch, {"mode": "sketch", "tab": "model", "edit": "B"})
        self.assertEqual(self.context({"ui": {"tab": "DRAWING LAYOUT"}})["mode"], "drawing")
        self.assertEqual(self.context({"ui": {"tab": "RENDER"}})["mode"], "render")
        self.assertEqual(self.context({"home": True}), {"mode": "home"})

    def test_tool_dialog_and_selection(self):
        context = self.context(
            {"tool": "sketch.line", "dialog": {"command": "solid.fillet"}},
            selection=[{"type": "edge"}, {"type": "sketch_curve"}, {"type": "edge"}],
        )
        self.assertEqual(context["tool"], "sketch.line")
        self.assertEqual(context["dialog"], "solid.fillet")
        self.assertEqual(context["selection"], ["Edge", "SketchCurve"])
        self.assertEqual(context["selected"], 3)
        # The start page is up when SolidCraft asks about a design it did not save.
        question = self.context({"home": True, "dialog": {"kind": "recover_unsaved"}}, active_sketch=2)
        self.assertEqual(question, {"mode": "home", "dialog": "recover_unsaved"})

    def test_commands_follow_this_version_of_solidcraft(self):
        catalog = {
            "solid.fillet": {"id": "solid.fillet", "label": "Fillet", "enabled": True},
            "solid.box": {"id": "solid.box", "label": "Box", "enabled": False},
            "solid.shell": {"id": "solid.shell", "label": "Shell", "planned": True},
            "view.grid": {"id": "view.grid", "label": "Grid"},
        }
        ui = {"ui": {"showGrid": False}}
        offered = {c["id"]: c for c in bridge.commands_of(catalog, ui, {"dialog": "solid.fillet"})}
        self.assertEqual(set(offered), {"solid.fillet", "solid.box", "view.grid", ESCAPE})
        self.assertIs(offered["solid.fillet"]["checked"], True)
        self.assertIs(offered["solid.box"]["enabled"], False)
        self.assertIs(offered["view.grid"]["checked"], False)


class Catalogue(unittest.TestCase):
    def test_every_command_has_a_label_and_a_drawing(self):
        self.assertEqual(len({c.id for c in COMMANDS}), len(COMMANDS))
        self.assertEqual({c.icon for c in COMMANDS}, set(DRAWINGS))
        for command in COMMANDS:
            self.assertTrue(command.label)
            ElementTree.fromstring(icon_svg(command.icon))

    def test_example_layers_use_offered_commands(self):
        ids = {c.id for c in COMMANDS}
        layers = sorted(LAYERS.glob("SolidCraft*.toml"))
        self.assertTrue(layers)
        for path in layers:
            layer = tomllib.loads(path.read_text(encoding="utf-8"))
            self.assertEqual(layer["context"]["app"], bridge.APP, path.name)
            for pos, button in layer["buttons"].items():
                self.assertIn(button["action"]["command"], ids, "%s %s" % (path.name, pos))
                self.assertTrue(button["text"])


class Installing(unittest.TestCase):
    def test_installs_and_removes_without_touching_the_users_layers(self):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            fake = home / "bin" / "systemctl"
            fake.parent.mkdir()
            fake.write_text('#!/bin/sh\necho "$@" >> "$HOME/systemctl.log"\n')
            fake.chmod(0o755)
            env = {"HOME": tmp, "PATH": "%s:%s" % (fake.parent, os.environ["PATH"])}

            def install(*args):
                subprocess.run([HERE / "install.sh", *args], env=env, check=True, stdout=subprocess.DEVNULL)

            layers = home / ".config/deckoder/layers"
            layers.mkdir(parents=True)
            (layers / "Main.toml").write_text("mine")
            install()
            program = home / ".local/share/deckoder/bridges/solidcraft"
            # The installed copy finds its library beside it.
            usage = subprocess.run(
                [sys.executable, "-B", program / "deckoder_solidcraft.py", "?"], stderr=subprocess.PIPE
            )
            self.assertEqual(usage.returncode, 2, usage.stderr)
            self.assertTrue((home / ".config/systemd/user/deckoder-solidcraft.service").exists())
            self.assertIn("restart deckoder-solidcraft.service", (home / "systemctl.log").read_text())
            self.assertGreater(len(list(layers.iterdir())), 1)

            edited = layers / "SolidCraft.toml"
            edited.write_text("edited")
            install()
            self.assertEqual(edited.read_text(), "edited")

            # A layer nobody edited follows the examples; `Modèle` here was
            # installed by an earlier version.
            for path in (layers, program / "layers"):
                (path / "SolidCraft Modèle.toml").write_text("earlier")
            install()
            example = (LAYERS / "SolidCraft Modèle.toml").read_text(encoding="utf-8")
            self.assertEqual((layers / "SolidCraft Modèle.toml").read_text(encoding="utf-8"), example)
            for path in (layers, program / "layers"):
                (path / "SolidCraft Modèle.toml").write_text("earlier")
            install("--remove")
            self.assertEqual({p.name for p in layers.iterdir()}, {"Main.toml", "SolidCraft.toml"})
            self.assertFalse(program.exists())
            self.assertFalse((home / ".config/systemd/user/deckoder-solidcraft.service").exists())


class Finding(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def test_only_a_live_window_is_found_the_last_first(self):
        self.assertIsNone(bridge.find_window(str(self.dir)))
        write_control_files(self.dir, 1001, "chat", tail="")
        write_control_files(self.dir, 1002, "reused", start=1)
        (self.dir / "current.pid").write_text("junk")
        self.assertIsNone(bridge.find_window(str(self.dir)))
        write_control_files(self.dir, 1003, "old")
        write_control_files(self.dir, 1004, "new")
        os.utime(self.dir / "1003.token", (1, 1))
        self.assertEqual(bridge.find_window(str(self.dir)), (1004, "new"))


class EndToEnd(unittest.TestCase):
    def setUp(self):
        fast = {"RETRY": 0.05, "RETRY_REFUSED": 1.0, "POLL_ACTIVE": 0.01, "POLL_IDLE": 0.01, "MAX_SHARE": 1.0}
        for name, value in fast.items():
            self.addCleanup(setattr, bridge, name, getattr(bridge, name))
            setattr(bridge, name, value)
        self.addCleanup(setattr, bridge, "log", bridge.log)
        self.logged = []
        bridge.log = self.logged.append
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = os.path.join(tmp.name, "apps.sock")
        self.control = os.path.join(tmp.name, "control")
        os.mkdir(self.control)
        self.bridge = bridge.SolidCraftBridge(self.path, self.control)
        self.stopping = False
        thread = threading.Thread(target=self._run)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(setattr, self, "stopping", True)

    def _run(self):
        while not self.stopping:
            self.bridge.step()
        self.bridge.deck.close()
        if self.bridge.window:
            self.bridge.window.close()

    def daemon(self):
        daemon = FakeDaemon(self.path)
        self.addCleanup(daemon.stop)
        return daemon

    def solidcraft(self):
        app = FakeSolidCraft(self.control)
        self.addCleanup(app.stop)
        return app

    def test_context_goes_to_the_deck_and_commands_come_back(self):
        app, daemon = self.solidcraft(), self.daemon()
        wait_for(lambda: daemon.context() == {"mode": "model", "tab": "model"}, "contexte")
        self.assertEqual(daemon.last("hello")["app"], "solidcraft")
        self.assertEqual(daemon.last("hello")["version"], "9.9.9")
        commands = wait_for(lambda: daemon.last("commands"), "commandes")["commands"]
        self.assertEqual(len(commands), len(COMMANDS))
        icons = {m["id"] for m in daemon.messages if m["type"] == "icon"}
        self.assertEqual({c["icon"] for c in commands}, icons)

        app.design = {**app.design, "selection": [{"type": "edge"}]}
        wait_for(lambda: daemon.context().get("selection") == ["Edge"], "sélection")
        daemon.invoke("solid.fillet")
        daemon.invoke(ESCAPE)
        daemon.invoke("solid.extrude", sketch="Sketch1")
        wait_for(lambda: len(app.calls) == 3, "commandes exécutées")
        self.assertEqual(
            app.calls,
            [
                ("ui.start", {"command": "solid.fillet"}),
                ("ui.key", {"key": "Escape"}),
                ("ui.start", {"command": "solid.extrude", "params": {"sketch": "Sketch1"}}),
            ],
        )
        daemon.invoke("rm.rf")
        wait_for(lambda: any("rm.rf" in line for line in self.logged), "refus")
        self.assertEqual(len(app.calls), 3)

    def test_survives_the_daemon_and_solidcraft_restarting(self):
        daemon = self.daemon()
        time.sleep(0.2)
        self.assertEqual(daemon.messages, [], "rien sans SolidCraft")
        app = self.solidcraft()
        wait_for(daemon.context, "contexte")

        daemon.stop()
        app.ui = {**app.ui, "tool": "sketch.line"}
        time.sleep(0.2)
        daemon = self.daemon()
        wait_for(lambda: (daemon.context() or {}).get("tool") == "sketch.line", "reconnexion au démon")
        self.assertTrue(daemon.last("commands"))

        app.stop()
        wait_for(lambda: daemon.open == 0, "départ de l'application")
        app = self.solidcraft()
        wait_for(lambda: daemon.open == 1, "retour de l'application")
        wait_for(lambda: "tool" not in daemon.context(), "contexte de la nouvelle fenêtre")
        daemon.invoke("view.fit")
        wait_for(lambda: app.calls, "commande après redémarrage")

    def test_a_refused_token_is_not_tried_again_at_once(self):
        daemon = self.daemon()
        app = self.solidcraft()
        wait_for(daemon.context, "contexte")
        app.stop()
        app = FakeSolidCraft(self.control, announced="wrong")
        self.addCleanup(app.stop)
        wait_for(lambda: any("refuse" in line for line in self.logged), "refus")
        time.sleep(0.3)
        self.assertEqual(len(app.conns), 1)

    def test_the_deck_follows_at_once_after_a_computation(self):
        bridge.MAX_SHARE = 0.01  # a wait of 0.3 s would then pause for MAX_PAUSE
        app, daemon = self.solidcraft(), self.daemon()
        wait_for(daemon.context, "contexte")
        time.sleep(0.1)
        app.hold.clear()
        time.sleep(0.3)
        app.hold.set()
        time.sleep(0.05)
        app.design = {**app.design, "active_sketch": 1}
        wait_for(lambda: daemon.context()["mode"] == "sketch", "esquisse", timeout=2)

    def test_a_key_pressed_during_a_long_computation_is_dropped(self):
        self.addCleanup(setattr, bridge, "STALE_INVOKE", bridge.STALE_INVOKE)
        bridge.STALE_INVOKE = 0.1
        app, daemon = self.solidcraft(), self.daemon()
        wait_for(lambda: daemon.last("commands"), "commandes")
        app.hold.clear()
        # Something is now waiting for its reply.
        wait_for(lambda: self.bridge.window.busy, "question en attente")
        time.sleep(0.05)
        daemon.invoke("solid.box")
        time.sleep(0.4)
        app.hold.set()
        wait_for(lambda: any("abandonné" in line for line in self.logged), "abandon")
        self.assertEqual(app.calls, [])
        daemon.invoke("view.fit")
        wait_for(lambda: app.calls, "commande suivante")


if __name__ == "__main__":
    unittest.main()
