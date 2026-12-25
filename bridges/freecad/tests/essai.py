#!/usr/bin/env python3
"""Runs the plugin in the installed FreeCAD, against a daemon played by this
script: `python3 bridges/freecad/tests/essai.py`.

FreeCAD gets a temporary profile and no window (Qt's offscreen platform): the
user's settings, documents and daemon are left alone. FreeCAD loads this same
file, which then gives it the commands `Essai_…` that the script invokes to
put it in each state.
"""

import base64
import collections
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

HERE = os.path.dirname(os.path.realpath(__file__))


# ------------------------------------------------------------ inside FreeCAD


def inside():
    import FreeCAD as App
    import FreeCADGui as Gui
    from PySide import QtCore, QtWidgets

    def sketch():
        import Part

        Gui.activateWorkbench("PartDesignWorkbench")
        document = App.newDocument("Essai")
        sketch = document.addObject("Sketcher::SketchObject", "Esquisse")
        sketch.addGeometry(Part.LineSegment(App.Vector(0, 0, 0), App.Vector(10, 0, 0)))
        document.recompute()
        Gui.ActiveDocument.setEdit(sketch)

    def select():
        for name in ("Edge1", "Vertex1", "Vertex2"):
            Gui.Selection.addSelection("Essai", "Esquisse", name)

    def dialog():
        box = QtWidgets.QMessageBox(Gui.getMainWindow())
        QtCore.QTimer.singleShot(1500, box.reject)
        box.exec()

    # The longest time the interface went without handling its events.
    beat = QtCore.QElapsedTimer()
    longest = [0]

    def pulse():
        longest[0] = max(longest[0], beat.restart())

    timer = QtCore.QTimer(Gui.getMainWindow())
    timer.timeout.connect(pulse)

    def watch():
        longest[0] = 0
        beat.start()
        timer.start(10)

    def report():
        App.ActiveDocument.Label = "blocage %d" % longest[0]
        Gui.Selection.clearSelection()

    def hide():
        for bar in Gui.getMainWindow().findChildren(QtWidgets.QToolBar):
            bar.hide()

    def leave():
        for name in list(App.listDocuments()):
            App.closeDocument(name)
        QtCore.QTimer.singleShot(0, Gui.getMainWindow().close)

    class Command:
        def __init__(self, action):
            self.Activated = action

        def GetResources(self):
            return {"MenuText": self.Activated.__name__}

        def IsActive(self):
            return True

    for action in (sketch, select, dialog, watch, report, hide, leave):
        Gui.addCommand("Essai_" + action.__name__, Command(action))


# ------------------------------------------------------------ the daemon


class Daemon:
    def __init__(self, path):
        self.path = path
        self.listen()

    def listen(self):
        self.server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.server.bind(self.path)
        self.server.listen()
        self.server.settimeout(30)

    def accept(self):
        self.sock, _ = self.server.accept()
        self.sock.settimeout(0.1)
        self.buffer = b""
        self.context, self.commands = {}, {}
        self.icons, self.counts = {}, collections.Counter()
        self.wait("hello", lambda: self.counts["hello"])
        self.send({"type": "welcome", "protocol": 1})

    def stop(self):
        self.sock.close()
        self.server.close()
        os.unlink(self.path)

    def send(self, message):
        self.sock.sendall(json.dumps(message).encode() + b"\n")

    def invoke(self, command):
        self.send({"type": "invoke", "command": command})

    def read(self):
        try:
            data = self.sock.recv(1 << 20)
        except TimeoutError:
            return
        if not data:
            raise SystemExit("FreeCAD a fermé la connexion")
        self.buffer += data
        *lines, self.buffer = self.buffer.split(b"\n")
        for line in lines:
            self.handle(json.loads(line))

    def handle(self, message):
        kind = message["type"]
        self.counts[kind] += 1
        if kind == "hello":
            assert self.counts.total() == 1 and message["app"] == "freecad", message
            self.version = message["version"]
        elif kind == "context":
            self.context = message["context"]
        elif kind == "commands":
            self.commands = {c["id"]: c for c in message["commands"]}
            assert len(self.commands) == len(message["commands"]), "commande en double"
            missing = [c for c in self.commands.values() if c.get("icon") not in {None, *self.icons}]
            assert not missing, ("icône pas encore envoyée", missing[:3])
        elif kind == "icon":
            assert message["id"] not in self.icons, "icône %s envoyée deux fois" % message["id"]
            self.icons[message["id"]] = message["format"], base64.b64decode(message["data"])

    def wait(self, what, condition, seconds=20):
        end = time.monotonic() + seconds
        while not condition():
            if time.monotonic() > end:
                raise SystemExit("ÉCHEC : %s\ncontexte : %s" % (what, self.context))
            self.read()
        print("ok   " + what, flush=True)

    def drain(self, seconds):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            self.read()


def scenario(d, save_icons=None):
    d.accept()
    d.wait("commandes reçues (FreeCAD %s)" % d.version, lambda: d.commands)

    d.invoke("Essai_sketch")
    d.wait(
        "contexte de l'esquisse",
        lambda: d.context.get("workbench") == "SketcherWorkbench"
        and d.context.get("edit") == "Esquisse"
        and d.context.get("edit_type") == "Sketcher::SketchObject"
        and "selection" not in d.context,
    )
    d.wait("ses commandes, groupes compris", lambda: "Sketcher_CreateLine" in d.commands)
    line = d.commands["Sketcher_CreateLine"]
    assert line["icon"] == "Sketcher_CreateLine" and line["label"], line
    assert d.icons["Sketcher_CreateLine"][0] == "svg"
    without = [c["id"] for c in d.commands.values() if not c.get("icon")]
    print("     %d commandes, sans icône : %s" % (len(d.commands), without))
    formats = collections.Counter(f for f, _ in d.icons.values())
    print("     %d icônes : %s" % (len(d.icons), dict(formats)))
    if save_icons:
        for name, (fmt, data) in d.icons.items():
            with open(os.path.join(save_icons, "%s.%s" % (name, fmt)), "wb") as f:
                f.write(data)

    d.invoke("Essai_select")
    d.wait(
        "sélection",
        lambda: d.context.get("selection") == ["Edge", "Vertex"]
        and d.context.get("selection_count") == 3,
    )

    d.invoke("Sketcher_CreateLine")
    d.wait(
        "commande d'un groupe lancée, le groupe prend son icône",
        lambda: d.commands["Sketcher_CompLine"]["icon"] == "Sketcher_CreateLine",
    )

    d.invoke("Essai_inconnue")
    d.invoke("Essai_dialog")
    d.drain(0.5)
    d.invoke("Sketcher_LeaveSketch")
    d.drain(0.7)
    assert "edit" in d.context, "commande lancée derrière une boîte de dialogue"
    print("ok   commande ignorée derrière une boîte de dialogue")
    d.drain(1)

    d.drain(1)
    before = d.counts.total()
    d.drain(2)
    assert d.counts.total() == before, "messages sans changement"
    print("ok   rien d'envoyé sans changement")

    d.stop()
    time.sleep(1)
    d.listen()
    d.accept()
    d.wait(
        "démon relancé : tout est renvoyé",
        lambda: d.context.get("edit") == "Esquisse" and "Sketcher_CreateLine" in d.icons,
    )

    # A daemon that accepts and never reads: FreeCAD must not wait for it.
    d.invoke("Essai_watch")
    d.drain(0.5)
    d.stop()
    d.listen()
    stuck, _ = d.server.accept()
    time.sleep(4)
    stuck.close()
    d.accept()
    d.invoke("Essai_report")
    d.wait("démon bloqué, puis revenu", lambda: "blocage" in d.context.get("document", ""))
    blocked = int(d.context["document"].split()[1])
    assert blocked < 500, "interface bloquée %d ms" % blocked
    print("     plus long blocage de l'interface : %d ms" % blocked)

    # FreeCAD hides the clipboard's toolbar by default.
    assert "Std_Copy" not in d.commands
    d.invoke("Essai_hide")
    d.wait(
        "barres toutes masquées : celles de l'atelier sont proposées",
        lambda: "Std_Copy" in d.commands and "Sketcher_CreateLine" in d.commands,
    )

    d.invoke("Sketcher_LeaveSketch")
    d.wait("esquisse quittée", lambda: d.commands and "edit" not in d.context)
    d.invoke("Essai_leave")


def main():
    freecad = shutil.which("freecad") or shutil.which("FreeCAD")
    if not freecad:
        raise SystemExit("FreeCAD n'est pas installé")
    save_icons = sys.argv[1] if len(sys.argv) > 1 else None
    with tempfile.TemporaryDirectory() as home:
        daemon = Daemon(os.path.join(home, "apps.sock"))
        env = dict(
            os.environ,
            HOME=home,
            XDG_CONFIG_HOME=os.path.join(home, "config"),
            XDG_DATA_HOME=os.path.join(home, "data"),
            XDG_CACHE_HOME=os.path.join(home, "cache"),
            FREECAD_USER_HOME=home,
            QT_QPA_PLATFORM="offscreen",
            DECKODER_APPS_SOCKET=daemon.path,
        )
        log = os.path.join(home, "sortie.log")
        with open(log, "wb") as out:
            process = subprocess.Popen(
                [freecad, "-M", os.path.dirname(HERE), os.path.realpath(__file__)],
                env=env,
                stdout=out,
                stderr=subprocess.STDOUT,
            )
        try:
            scenario(daemon, save_icons)
            code = process.wait(20)
            assert code == 0, "FreeCAD s'est terminé avec le code %d" % code
            print("ok   FreeCAD se ferme normalement")
        except BaseException:
            with open(log, errors="replace") as f:
                lines = [line for line in f if "GL context" not in line]
            print("".join(lines[-40:]), file=sys.stderr)
            raise
        finally:
            process.kill()
            process.wait()


if __name__ == "__main__":
    main()
else:
    inside()
