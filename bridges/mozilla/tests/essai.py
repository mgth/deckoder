#!/usr/bin/env python3
"""End-to-end trial of the add-ons in the installed Firefox and Thunderbird.

    essai.py firefox [pages|tabs|sound|private|link …] [--dir DIR] [--keep]
    essai.py thunderbird [messages|compose|spaces|link …] [--dir DIR] [--keep]

Starts the real application, without a window, on a new profile, with a home,
a session bus and sound devices of its own (bubblewrap), so that nothing of the
user's is read, written or heard. A stand-in for deckoderd listens on
`apps.sock`; the application is driven through Marionette.

Each part stands alone, so that several can run at the same time; without a
name, all of them run. The profile goes in a new directory of DIR (a short
path, on disk), removed afterwards unless --keep.
"""

import argparse
import functools
import http.server
import json
import math
import os
import queue
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import installer  # noqa: E402

ADDON_ID = installer.ADDON_ID


# ------------------------------------------------------- stand-in for deckoderd


class Daemon:
    """Accepts one plugin after the other on apps.sock and keeps what it says."""

    def __init__(self, path):
        self.path = path
        self.start()

    def start(self):
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.unlink(missing_ok=True)
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(self.path))
        self.listener.listen()
        self.conn = None
        self.messages = queue.Queue()
        self.log = []
        self.context = None
        self.commands = {}
        threading.Thread(target=self._serve, args=(self.listener, self.messages), daemon=True).start()

    def stop(self):
        self.path.unlink(missing_ok=True)
        for s in (self.listener, self.conn):
            if s:
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                s.close()

    def _serve(self, listener, messages):
        while True:
            try:
                conn, _ = listener.accept()
            except OSError:
                return
            self.conn = conn
            for line in conn.makefile("rb"):
                messages.put(json.loads(line))
            messages.put({"type": "gone"})

    def next(self, timeout):
        m = self.messages.get(timeout=max(0.01, timeout))
        self.log.append(m)
        if m["type"] == "hello":
            self.conn.sendall(b'{"type":"welcome","protocol":1}\n')
        elif m["type"] == "context":
            self.context = m["context"]
        elif m["type"] == "commands":
            self.commands = {c["id"]: c for c in m["commands"]}
        return m

    def wait(self, what, test, timeout=20):
        """Reads messages until `test()` holds."""
        end = time.monotonic() + timeout
        while not test():
            try:
                self.next(end - time.monotonic())
            except queue.Empty:
                sys.exit(
                    "ÉCHEC : %s\n  contexte %s\n  commandes %s"
                    % (what, self.context, json.dumps(self.commands, ensure_ascii=False))
                )
        print("ok  %-58s %s" % (what, json.dumps(self.context, ensure_ascii=False)), flush=True)

    def expect(self, what, timeout=20, **values):
        self.wait(
            what,
            lambda: self.context is not None
            and all(self.context.get(k) == v for k, v in values.items()),
            timeout,
        )

    def settle(self, seconds=1.0):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            try:
                self.next(end - time.monotonic())
            except queue.Empty:
                return

    def invoke(self, command, **args):
        m = {"type": "invoke", "command": command}
        if args:
            m["args"] = args
        self.conn.sendall(json.dumps(m).encode() + b"\n")


# ------------------------------------------------------------ the application


class App:
    def __init__(self, name, root, runtime):
        self.name = name
        self.root = root
        self.runtime = runtime
        self.helpers = []
        self.env = {"MOZ_HEADLESS": "1"}  # besides that of `spawn`
        self.profile = root / "p"
        self.profile.mkdir(exist_ok=True)
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            self.port = s.getsockname()[1]
        prefs = {
            "marionette.port": self.port,
            "browser.shell.checkDefaultBrowser": False,
            "browser.startup.page": 0,
            "browser.aboutwelcome.enabled": False,
            "datareporting.policy.dataSubmissionEnabled": False,
            "toolkit.telemetry.enabled": False,
            "app.update.enabled": False,
            "app.normandy.enabled": False,
            "messaging-system.rsexperimentloader.enabled": False,
            "nimbus.rollouts.enabled": False,
            "extensions.update.enabled": False,
            "network.captive-portal-service.enabled": False,
            "network.connectivity-service.enabled": False,
            "services.settings.server": "data:,",
            "media.autoplay.default": 0,
            # Event pages sleep after a second instead of thirty.
            "extensions.background.idle.timeout": 1000,
            "mail.shell.checkDefaultClient": False,
            "mail.provider.enabled": False,
            "mailnews.start_page.enabled": False,
            "devtools.console.stdout.chrome": True,
            "devtools.console.stdout.content": True,
            "app.donation.eoy.version.viewed": 999,
        }
        (self.profile / "user.js").write_text(
            "".join("user_pref(%s, %s);\n" % (json.dumps(k), json.dumps(v)) for k, v in prefs.items())
        )

    def spawn(self, *command):
        env = {k: v for k, v in os.environ.items() if k in ("PATH", "LANG", "USER", "LOGNAME")}
        env.update(HOME=str(self.root), XDG_RUNTIME_DIR=str(self.runtime),
                   MOZ_REMOTE_ALLOW_SYSTEM_ACCESS="1", **self.env)
        with open(self.root / "app.log", "ab") as out:
            # /dev without the sound devices, no user directory of the session.
            return subprocess.Popen(
                ["bwrap", "--die-with-parent", "--bind", "/", "/", "--dev", "/dev",
                 "--tmpfs", "/dev/shm", "--", *command],
                env=env, stdout=out, stderr=out,
            )

    def sound_server(self):
        """A sound server of its own, with no card: a tab can play, unheard."""
        for command in ("pipewire", "wireplumber", "pipewire-pulse"):
            self.helpers.append(self.spawn(command))
            time.sleep(1)

    def start(self):
        self.proc = self.spawn(
            "/usr/lib/%s/%s" % (self.name, self.name), "--marionette", "--no-remote",
            "--profile", str(self.profile),
        )
        end = time.monotonic() + 90
        while True:
            try:
                self.sock = socket.create_connection(("127.0.0.1", self.port), timeout=60)
                break
            except OSError:
                if time.monotonic() > end or self.proc.poll() is not None:
                    sys.exit("ÉCHEC : %s ne démarre pas, voir %s" % (self.name, self.root / "app.log"))
                time.sleep(0.3)
        self.buffer = b""
        self.serial = 0
        self._read()
        self.send("WebDriver:NewSession", {"capabilities": {"alwaysMatch": {}}})
        self.send("Marionette:SetContext", {"value": "chrome"})
        self.send("WebDriver:SetTimeouts", {"script": 30000})

    def _read(self):
        while b":" not in self.buffer:
            self.buffer += self._recv()
        size, _, rest = self.buffer.partition(b":")
        while len(rest) < int(size):
            rest += self._recv()
        self.buffer = rest[int(size):]
        return json.loads(rest[: int(size)])

    def _recv(self):
        data = self.sock.recv(65536)
        if not data:
            raise ConnectionError("Marionette fermé")
        return data

    def send(self, command, params):
        self.serial += 1
        data = json.dumps([0, self.serial, command, params]).encode()
        self.sock.sendall(b"%d:%s" % (len(data), data))
        _, _, error, result = self._read()
        if error:
            raise RuntimeError("%s : %s" % (command, json.dumps(error)[:1500]))
        return result

    def js(self, body, *args):
        """Runs `body`, an async function, in the application's own context."""
        script = (
            "const done = arguments[arguments.length - 1];"
            "(async (...args) => {%s})(...arguments).then(v => done({v}), e => done({e: String(e) + e.stack}));"
        ) % body
        r = self.send("WebDriver:ExecuteAsyncScript", {"script": script, "args": list(args), "sandbox": "system"})["value"]
        if "e" in r:
            raise RuntimeError(r["e"])
        return r.get("v")

    def install(self, temporary):
        xpi = self.root / ".local/share/deckoder/mozilla" / ("deckoder-%s.xpi" % self.name)
        self.send("Addon:Install", {"path": str(xpi), "temporary": temporary})

    def host_pids(self):
        """The native hosts started from this trial's home."""
        needle = str(self.root / ".local/share/deckoder/mozilla/deckoder_host.py").encode()
        found = []
        for p in Path("/proc").glob("[0-9]*"):
            try:
                args = (p / "cmdline").read_bytes().split(b"\0")
            except OSError:
                continue
            if needle in args[:3] and args[0].endswith(b"python3"):
                found.append(int(p.name))
        return found

    def quit(self):
        try:
            self.send("Marionette:Quit", {"flags": ["eAttemptQuit"]})
        except (ConnectionError, OSError):
            pass
        self.sock.close()
        self.proc.wait(60)


def check(what, ok):
    if not ok:
        sys.exit("ÉCHEC : " + what)
    print("ok  " + what, flush=True)


def until(what, test, timeout=15):
    end = time.monotonic() + timeout
    while not test():
        if time.monotonic() > end:
            sys.exit("ÉCHEC : " + what)
        time.sleep(0.1)
    print("ok  " + what, flush=True)


def first_messages(d, app):
    """What a plugin owes the daemon at each connection."""
    d.wait("hello, commandes et contexte reçus", lambda: d.commands and d.context is not None)
    hello = d.log[0]
    check("hello en premier", (hello["type"], hello["app"], hello["protocol"]) == ("hello", app, 1))
    icons = set()
    for m in d.log:
        if m["type"] == "icon":
            icons.add(m["id"])
        elif m["type"] == "commands":
            check("icônes envoyées avant les commandes", all(c["icon"] in icons for c in m["commands"]))


def resilience(app, d):
    """The daemon stops and comes back, the host is killed, the time passes."""
    before = d.context
    d.stop()
    time.sleep(4)
    check("le pont vit sans le démon", len(app.host_pids()) == 1)
    d.start()
    first_messages(d, app.name)
    check("même contexte après le retour du démon", d.context == before)
    d.settle()
    time.sleep(3)
    os.kill(app.host_pids()[0], signal.SIGKILL)
    d.wait("pont tué : le démon le voit partir", lambda: d.log[-1]["type"] == "gone")
    d.log.clear()
    d.commands, d.context = {}, None
    first_messages(d, app.name)
    check("un seul pont", len(app.host_pids()) == 1)


# --------------------------------------------------------------------- Firefox

ARTICLE = "<title>secret-titre</title><article><h1>Essai</h1>%s</article>" % (
    "<p>%s</p>" % ("Une phrase assez longue pour le mode lecture, avec des virgules, des mots. " * 12) * 8
)


def _tone():
    """Two seconds of 440 Hz, 8 bits, 8 kHz."""
    samples = bytes(int(128 + 100 * math.sin(2 * math.pi * 440 * i / 8000)) for i in range(16000))
    header = b"RIFF" + struct.pack("<I", 36 + len(samples)) + b"WAVEfmt "
    header += struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8)
    return header + b"data" + struct.pack("<I", len(samples)) + samples


TONE = _tone()


class Pages(http.server.BaseHTTPRequestHandler):
    hits = []

    def do_GET(self):
        Pages.hits.append(self.path)
        kind = "text/html; charset=utf-8"
        if self.path == "/article":
            body = ARTICLE.encode()
        elif self.path == "/tone":
            body = b"<title>secret-titre</title><audio autoplay loop src=/tone.wav></audio>"
        elif self.path == "/tone.wav":
            body, kind = TONE, "audio/wav"
        else:
            body = b"<title>secret-titre</title>x"
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


URL = "return gBrowser.selectedBrowser.currentURI.spec"
TABS = "return [...Services.wm.getEnumerator('navigator:browser')].map(w => w.gBrowser.tabs.length)"


def web():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Pages)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return "http://127.0.0.1:%d" % server.server_port


def go(app, d, address):
    app.js(
        "gBrowser.selectedBrowser.loadURI(Services.io.newURI(args[0]),"
        "{triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal()})",
        address,
    )
    at(app, address)
    d.settle()


def at(app, end):
    until("page affichée : " + end[-12:], lambda: app.js(URL).endswith(end))


def firefox_start(app, d):
    app.install(temporary=True)
    first_messages(d, "firefox")
    d.expect("page ordinaire", page="web", muted=False, pinned=False, sound_tabs=0, sharing=[])


def firefox_end(app, d):
    text = json.dumps([m for m in d.log if m["type"] != "icon"])
    check("ni adresse ni titre transmis", "127.0.0.1" not in text and "secret" not in text)


def firefox_pages(app, d):
    base = web()
    go(app, d, base + "/a")
    go(app, d, base + "/article")
    d.expect("article reconnu", page="article")
    check("mode lecture proposé", d.commands["reader"]["enabled"])
    d.invoke("reader")
    until("mode lecture ouvert", lambda: app.js(URL).startswith("about:reader"))
    d.settle()
    d.invoke("back")
    at(app, "/article")
    d.settle()
    d.invoke("back")
    at(app, "/a")
    d.expect("page ordinaire après le retour", page="web")
    d.invoke("forward")
    at(app, "/article")
    d.settle()
    n = Pages.hits.count("/article")
    d.invoke("reload")
    until("rechargée", lambda: Pages.hits.count("/article") > n)


def firefox_tabs(app, d):
    base = web()
    go(app, d, base + "/a")
    d.invoke("mute")
    d.expect("son coupé", muted=True, sound_tabs=1)
    mute = d.commands["mute"]
    check("libellé et icône suivent", (mute["label"], mute["icon"]) == ("Remettre le son", "muted"))
    d.invoke("mute")
    d.expect("son remis", muted=False, sound_tabs=0)
    d.invoke("pin")
    d.expect("onglet épinglé", pinned=True)
    d.invoke("pin")
    d.expect("onglet détaché", pinned=False)
    d.invoke("new_tab")
    until("nouvel onglet", lambda: app.js(TABS) == [2])
    go(app, d, base + "/b")
    d.invoke("duplicate")
    until("onglet dupliqué", lambda: app.js(TABS) == [3])
    d.settle()
    d.invoke("close_tab")
    until("onglet fermé", lambda: app.js(TABS) == [2])
    d.wait("onglet à rouvrir", lambda: d.commands["reopen"]["enabled"])
    d.invoke("reopen")
    until("onglet rouvert", lambda: app.js(TABS) == [3])


def firefox_private(app, d):
    app.js(
        "const w = window.OpenBrowserWindow({private: true});"
        "await new Promise(r => w.addEventListener('load', r, {once: true})); w.focus()"
    )
    d.wait("fenêtre privée : contexte vide", lambda: d.context == {})
    check("commandes d'onglet inactives", not d.commands["close_tab"]["enabled"])
    before = app.js(TABS)
    for command in ("close_tab", "new_tab", "mute", "reopen"):
        d.invoke(command)
    d.settle(1.5)
    check("rien ne bouge sous une fenêtre privée", app.js(TABS) == before)
    app.js(
        "for (const w of Services.wm.getEnumerator('navigator:browser'))"
        " if (w.PrivateBrowsingUtils.isWindowPrivate(w)) w.close();"
        "Services.wm.getMostRecentWindow('navigator:browser').focus()"
    )
    d.expect("retour à la fenêtre ordinaire", page="web")


def firefox_link(app, d):
    resilience(app, d)


def firefox_sound(app, d):
    """A tab that plays a tone, looked at then left in the background."""
    base = web()
    app.sound_server()
    muted = "return [...gBrowser.tabs].map(t => t.linkedBrowser.audioMuted)"
    app.js(
        "gBrowser.selectedTab = gBrowser.addTab(args[0], "
        "{triggeringPrincipal: Services.scriptSecurityManager.getSystemPrincipal()})",
        base + "/tone",
    )
    d.expect("onglet qui joue", audible=True, muted=False, sound_tabs=1)
    app.js("gBrowser.selectedTab = gBrowser.tabs[0]")
    d.expect("il joue en arrière-plan", audible=False, sound_tabs=1)
    d.invoke("mute_all")
    until("tout est coupé", lambda: app.js(muted) == [False, True])
    d.wait("la touche propose de tout remettre", lambda: d.commands["mute_all"]["checked"])
    d.invoke("mute_all")
    until("tout est remis", lambda: not any(app.js(muted)))
    d.invoke("goto_sound")
    d.expect("on va à l'onglet qui joue", audible=True)
    d.invoke("close_tab")
    d.expect("onglet fermé", audible=False, sound_tabs=0)


# ----------------------------------------------------------------- Thunderbird


MESSAGE = """From: secret-auteur <a@example.invalid>
To: moi@example.invalid
Subject: secret-objet %d
Message-ID: <essai-%d@example.invalid>
Date: Fri, 25 Dec 2026 10:0%d:00 +0100
MIME-Version: 1.0
Content-Type: text/plain; charset=utf-8

secret-contenu
"""

# An account that receives and sends nothing (its server does not exist, and is
# never asked), with an inbox. POP: an account without a server cannot be the
# default one, which forwarding needs.
ACCOUNT = """
const { MailServices } = ChromeUtils.importESModule("resource:///modules/MailServices.sys.mjs");
const server = MailServices.accounts.createIncomingServer("moi", "essai.invalid", "pop3");
server.loginAtStartUp = false;
server.doBiff = false;
server.valid = true;
const account = MailServices.accounts.createAccount();
account.incomingServer = server;
const identity = MailServices.accounts.createIdentity();
identity.email = "moi@example.invalid";
account.addIdentity(identity);
MailServices.accounts.defaultAccount = account;
const root = server.rootFolder;
if (!root.containsChildNamed("Inbox")) root.createSubfolder("Inbox", null);
const inbox = root.getChildNamed("Inbox");
inbox.setFlag(Ci.nsMsgFolderFlags.Inbox);
inbox.QueryInterface(Ci.nsIMsgLocalMailFolder);
for (const text of args[0]) inbox.addMessage(text);
return inbox.URI;
"""
WINDOW = "const w = Services.wm.getMostRecentWindow('mail:3pane'); const tabmail = w.document.getElementById('tabmail');"
HEADER = (
    "const { MailServices } = ChromeUtils.importESModule('resource:///modules/MailServices.sys.mjs');"
    "const h = [...MailServices.folderLookup.getFolderForURL(args[0]).messages];"
    "return h.map(m => [m.isRead, m.isFlagged, m.getStringProperty('junkscore') === '100', m.getStringProperty('keywords')])"
)
COMPOSE = "return [...Services.wm.getEnumerator('msgcompose')].map(w => w.gMsgCompose?.type ?? null)"


def thunderbird_start(app, d):
    # Thunderbird takes an add-on that is not signed, and keeps it.
    app.install(temporary=False)
    first_messages(d, "thunderbird")


def inbox_shown(app, d):
    inbox = app.js(ACCOUNT, [MESSAGE % (i, i, i) for i in range(3)])
    d.expect("trois messages non lus", unread=3)

    app.js(WINDOW + "tabmail.currentAbout3Pane.displayFolder(args[0])", inbox)
    d.expect("boîte de réception affichée", view="mail", folder="inbox", selected=0)
    check("répondre inactif sans message", not d.commands["reply"]["enabled"])
    app.js(WINDOW + "tabmail.currentAbout3Pane.threadTree.selectedIndex = 0")
    d.expect("message choisi", selected=1)
    return inbox


def thunderbird_messages(app, d):
    inbox = inbox_shown(app, d)
    state = functools.partial(app.js, HEADER, inbox)
    d.settle(2)
    marks = d.context
    d.invoke("read")
    d.expect("lu ou non lu change", read=not marks["read"])
    d.invoke("read")
    d.expect("et revient", read=marks["read"])
    d.invoke("flag")
    d.expect("suivi", flagged=True)
    until("suivi dans la boîte", lambda: any(m[1] for m in state()))
    d.invoke("flag")
    d.expect("n'est plus suivi", flagged=False)
    d.invoke("junk")
    d.expect("indésirable", junk=True)
    until("indésirable dans la boîte", lambda: any(m[2] for m in state()))
    d.invoke("junk")
    d.expect("acceptable", junk=False)
    d.invoke("tag1")
    d.wait("étiquette 1", lambda: d.commands["tag1"]["checked"])
    until("étiquette dans la boîte", lambda: any("$label1" in m[3] for m in state()))
    d.invoke("tag1")
    d.wait("étiquette retirée", lambda: not d.commands["tag1"]["checked"])

    app.js(WINDOW + "tabmail.currentAbout3Pane.threadTree.selectAll()")
    d.expect("trois messages choisis", selected=3)
    check("répondre inactif à plusieurs", not d.commands["reply"]["enabled"])
    d.settle()
    if not d.context["read"]:
        d.invoke("read")
    d.expect("tous lus", read=True, unread=0)
    app.js(WINDOW + "tabmail.currentAbout3Pane.threadTree.selectedIndex = 1")
    d.expect("un message choisi", selected=1)
    d.invoke("archive")
    until("message archivé", lambda: len(state()) == 2)


def thunderbird_compose(app, d):
    inbox_shown(app, d)
    # nsIMsgCompType: New, Reply, ReplyAll, ForwardInline.
    for command, kind in (("reply", 1), ("reply_all", 2), ("forward", 4), ("write", 0)):
        d.settle()
        d.invoke(command)
        until("%s : fenêtre de rédaction" % command, lambda: app.js(COMPOSE) == [kind])
        d.expect("rédaction", view="compose", selected=0)
        app.js(
            "for (const w of Services.wm.getEnumerator('msgcompose')) { w.gContentChanged = false;"
            "w.gMsgCompose.bodyModified = false; w.close(); }"
            "Services.wm.getMostRecentWindow('mail:3pane').focus()"
        )
        until("fenêtre fermée", lambda: app.js(COMPOSE) == [])
        d.expect("retour au courrier", view="mail", selected=1)


def thunderbird_spaces(app, d):
    for command, view in (("calendar", "calendar"), ("tasks", "tasks"), ("contacts", "contacts"), ("mail", "mail")):
        d.settle()
        d.invoke(command)
        d.expect(command, view=view)


def thunderbird_end(app, d):
    text = json.dumps([m for m in d.log if m["type"] != "icon"])
    check("ni objet, ni correspondant, ni contenu transmis", "secret" not in text and "example" not in text)


def thunderbird_link(app, d):
    resilience(app, d)
    d.log.clear()
    d.commands, d.context = {}, None
    app.quit()
    until("Thunderbird fermé, le pont s'arrête", lambda: not app.host_pids())
    app.start()
    d.wait("Thunderbird relancé : l'ancien lien est parti", lambda: any(m["type"] == "gone" for m in d.log))
    d.log.clear()
    first_messages(d, "thunderbird")


PARTS = {
    "firefox": (firefox_pages, firefox_tabs, firefox_sound, firefox_private, firefox_link),
    "thunderbird": (thunderbird_messages, thunderbird_compose, thunderbird_spaces, thunderbird_link),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("app", choices=installer.APPS)
    parser.add_argument("parts", nargs="*")
    parser.add_argument("--dir", default=os.environ.get("TMPDIR"))
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    parts = {f.__name__.split("_")[1]: f for f in PARTS[args.app]}
    if set(args.parts) - set(parts):
        parser.error("parties de %s : %s" % (args.app, ", ".join(parts)))
    root = Path(tempfile.mkdtemp(prefix="e", dir=args.dir))
    runtime = root / "r"
    runtime.mkdir(mode=0o700)
    os.environ.update(HOME=str(root), XDG_DATA_HOME="")
    (root / ".mozilla").mkdir()
    installer.install()
    d = Daemon(runtime / "deckoder/apps/apps.sock")
    app = App(args.app, root, runtime)
    app.start()
    try:
        globals()[args.app + "_start"](app, d)
        for name in args.parts or parts:
            print("--- " + name, flush=True)
            parts[name](app, d)
        globals()[args.app + "_end"](app, d)
        app.quit()
        until("l'application fermée, le pont s'arrête", lambda: not app.host_pids())
        print("ESSAI RÉUSSI : " + " ".join([args.app] + args.parts))
    finally:
        for proc in app.helpers:
            proc.kill()
            proc.wait()
        if app.proc.poll() is None:
            app.proc.kill()
            app.proc.wait()
        d.stop()
        if args.keep:
            print("gardé : %s" % root)
        else:
            shutil.rmtree(root, ignore_errors=True)


if __name__ == "__main__":
    main()
