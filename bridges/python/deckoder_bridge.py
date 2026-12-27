"""Client of deckoderd's application protocol, version 1 (see docs/apps.md).

An application's plugin (FreeCAD, Blender…) uses it to tell Deckoder what the
user is doing (its context) and which commands are worth showing, and to
receive the commands that keys run.

Standard library only, so that it runs in the Python an application embeds.
It does not start threads and never blocks: the host calls `poll()` when
`fileno()` is readable (a Qt QSocketNotifier, a Blender timer…), also when it is
writable while `wants_write()` is true, and `connect()` now and then while the
daemon is away. Everything sent is kept and sent again after a reconnection.

    bridge = Bridge("freecad", on_invoke=lambda command, args: ...)
    bridge.connect()
    bridge.set_context({"workbench": "SketcherWorkbench"})
    bridge.set_commands([{"id": "Sketcher_CreateLine", "label": "Ligne", "icon": "line"}])
    bridge.send_icon("line", "svg", svg_bytes)

`python3 deckoder_bridge.py demo` connects a small demonstration application.
"""

import base64
import json
import os
import select
import socket
import sys
import time

PROTOCOL = 1


def socket_path():
    """$DECKODER_APPS_SOCKET, else $XDG_RUNTIME_DIR/deckoder/apps/apps.sock
    (/run/user/<uid> without XDG_RUNTIME_DIR)."""
    explicit = os.environ.get("DECKODER_APPS_SOCKET")
    if explicit:
        return explicit
    # As the daemon does: the session's runtime directory, never a shared one
    # such as /tmp.
    runtime = os.environ.get("XDG_RUNTIME_DIR") or "/run/user/%d" % os.getuid()
    return os.path.join(runtime, "deckoder", "apps", "apps.sock")


def _log(message):
    print("deckoder: " + message, file=sys.stderr)


class Bridge:
    """A connection to deckoderd, for one application.

    `child`: this program is started by the application, whose windows are then
    those of the parent process."""

    def __init__(self, app, on_invoke, version=None, path=None, on_error=None, child=False):
        self.app = app
        self.version = version
        self.child = child
        self.path = path or socket_path()
        self.on_invoke = on_invoke
        self.on_error = on_error or (lambda message: _log(message))
        self.sock = None
        self.welcomed = False
        self._buffer = b""
        self._context = None
        self._commands = None
        self._icons = {}
        # What the socket has not taken yet: the rest of the line being
        # written, then the messages that wait. One per kind (and per icon), a
        # newer one replacing the older: a daemon that stops reading does not
        # make them pile up.
        self._line = memoryview(b"")
        self._waiting = {}

    # -------------------------------------------------------- connection

    @property
    def connected(self):
        return self.sock is not None

    def fileno(self):
        """The socket, to watch for reading; -1 when not connected."""
        return self.sock.fileno() if self.sock else -1

    def connect(self):
        """Connects if not connected; True when connected. Cheap to call often."""
        if self.sock:
            return True
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        # The application's interface may run in this thread: a daemon that is
        # stopped or busy must not freeze it.
        s.setblocking(False)
        try:
            s.connect(self.path)
        except OSError:
            s.close()
            return False
        self.sock = s
        self.welcomed = False
        self._buffer = b""
        hello = {"type": "hello", "app": self.app, "protocol": PROTOCOL}
        if self.version:
            hello["version"] = str(self.version)
        if self.child:
            hello["child"] = True
        self._send("hello", hello)
        # Icons first: the commands that use them then show them at once.
        for icon_id, message in self._icons.items():
            self._send("icon " + icon_id, message)
        if self._context is not None:
            self._send("context", {"type": "context", "context": self._context})
        if self._commands is not None:
            self._send("commands", {"type": "commands", "commands": self._commands})
        return self.connected

    def close(self):
        if self.sock:
            try:
                self.sock.close()
            except OSError:
                pass
        self.sock = None
        self.welcomed = False
        self._line = memoryview(b"")
        self._waiting.clear()

    def wants_write(self):
        """Whether something waits for the socket to be writable: `flush()`,
        or `poll()`, then sends it."""
        return bool(self.sock and (self._line or self._waiting))

    def flush(self):
        """Sends what the socket takes now, without blocking."""
        while self.wants_write():
            if not self._line:
                message = self._waiting.pop(next(iter(self._waiting)))
                line = json.dumps(message, separators=(",", ":"), ensure_ascii=False) + "\n"
                self._line = memoryview(line.encode("utf-8"))
            try:
                # Without SIGPIPE: an application that embeds Python and keeps its
                # own signals (FreeCAD, Blender…) would die when the daemon left.
                sent = self.sock.send(self._line, socket.MSG_NOSIGNAL)
            except BlockingIOError:
                return
            except OSError:
                self.close()
                return
            self._line = self._line[sent:]

    def _send(self, key, message):
        if not self.sock:
            return
        # Last: the commands may name an icon that waits too.
        self._waiting.pop(key, None)
        self._waiting[key] = message
        self.flush()

    # -------------------------------------------------------- what is sent

    def set_context(self, context):
        """What the user is doing now, in full: a dict of booleans, numbers,
        strings and lists of them. Sent only when it changed."""
        context = _frozen(context)
        if context == self._context:
            return
        self._context = context
        self._send("context", {"type": "context", "context": context})

    def set_commands(self, commands):
        """The commands worth showing now, in full: dicts with `id`, and
        optionally `label`, `tooltip`, `icon` (an icon id), `enabled`
        (True by default) and `checked`. Sent only when they changed."""
        commands = _frozen(list(commands))
        if commands == self._commands:
            return
        self._commands = commands
        self._send("commands", {"type": "commands", "commands": commands})

    def has_icon(self, icon_id):
        return icon_id in self._icons

    def send_icon(self, icon_id, fmt, data):
        """An image the commands refer to by `icon_id`: `fmt` is "png" or
        "svg", `data` the file's bytes."""
        message = {
            "type": "icon",
            "id": icon_id,
            "format": fmt,
            "data": base64.b64encode(data).decode("ascii"),
        }
        if self._icons.get(icon_id) == message:
            return
        self._icons[icon_id] = message
        self._send("icon " + icon_id, message)

    # -------------------------------------------------------- what is received

    def poll(self):
        """Reads what the daemon sent, without blocking, and handles it; also
        sends what waits (see `wants_write`)."""
        self.flush()
        # A command may end the connection (its reply finds the daemon gone):
        # each turn checks that the socket is still there.
        while self.sock:
            try:
                ready, _, _ = select.select([self.sock], [], [], 0)
            except (OSError, ValueError):
                self.close()
                return
            if not ready:
                return
            try:
                data = self.sock.recv(65536)
            except BlockingIOError:
                return
            except OSError:
                data = b""
            if not data:
                self.close()
                return
            self._buffer += data
            while self.sock and b"\n" in self._buffer:
                line, self._buffer = self._buffer.split(b"\n", 1)
                if line.strip():
                    self._handle(line)

    def _handle(self, line):
        try:
            message = json.loads(line.decode("utf-8"))
        except ValueError as e:
            _log("message illisible du démon : %s" % e)
            return
        kind = message.get("type")
        if kind == "welcome":
            self.welcomed = True
        elif kind == "invoke":
            try:
                self.on_invoke(message.get("command", ""), message.get("args") or {})
            except Exception as e:  # a faulty command must not end the bridge
                _log("commande %s : %s" % (message.get("command"), e))
        elif kind == "error":
            self.on_error(message.get("message", ""))


# ------------------------------------------------------------ demonstration

DEMO_ICON = b"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">
<circle cx="8" cy="8" r="7" fill="#3daee9"/></svg>"""


def _frozen(value):
    """A deep copy, in the form it is sent: a list the plugin changes in place
    afterwards is not the one kept to compare with the next call."""
    return json.loads(json.dumps(value))


def _changes_in_place_are_sent():
    """Selftest: a list changed in place between two calls is sent again."""
    ours, theirs = socket.socketpair()
    bridge = Bridge("x", lambda command, args: None)
    bridge.sock = ours
    selection = []
    bridge.set_context({"selection": selection})
    selection.append("Edge")
    bridge.set_context({"selection": selection})
    bridge.close()
    theirs.settimeout(2)
    received = b""
    while True:
        data = theirs.recv(65536)
        if not data:
            break
        received += data
    theirs.close()
    return received.count(b'"type":"context"') == 2


def _poll_survives_a_close():
    """Selftest: a command whose reply finds the daemon gone closes the
    bridge; poll() then returns instead of watching a socket that is no more."""
    ours, theirs = socket.socketpair()
    bridge = Bridge("x", lambda command, args: bridge.close())
    bridge.sock = ours
    theirs.sendall(b'{"type":"invoke","command":"a"}\n{"type":"invoke","command":"b"}\n')
    bridge.poll()
    theirs.close()
    return not bridge.connected


def _send_survives_a_gone_daemon():
    """Selftest: sending to a daemon that left closes the bridge, even where
    SIGPIPE would kill the process (Python embedded without its signals)."""
    import signal

    previous = signal.signal(signal.SIGPIPE, signal.SIG_DFL)
    try:
        ours, theirs = socket.socketpair()
        theirs.close()
        bridge = Bridge("x", lambda command, args: None)
        bridge.sock = ours
        bridge.set_context({"a": 1})
        return not bridge.connected
    finally:
        signal.signal(signal.SIGPIPE, previous)


def _a_stalled_daemon_does_not_block():
    """Selftest: a daemon that stops reading holds up nothing; once it reads
    again, it gets the icon whole and only the latest context."""
    ours, theirs = socket.socketpair()
    ours.setblocking(False)
    bridge = Bridge("x", lambda command, args: None)
    bridge.sock = ours
    start = time.monotonic()
    bridge.send_icon("big", "png", b"\x00" * (2 << 20))
    for i in range(100):
        bridge.set_context({"i": i})
    if not bridge.wants_write() or time.monotonic() - start > 1:
        return False
    theirs.settimeout(2)
    received = b""
    while bridge.wants_write() or not received.endswith(b"\n"):
        received += theirs.recv(65536)
        bridge.flush()
    theirs.close()
    messages = [json.loads(line) for line in received.splitlines()]
    return (
        [m["type"] for m in messages] == ["icon", "context"]
        and len(base64.b64decode(messages[0]["data"])) == 2 << 20
        and messages[1]["context"] == {"i": 99}
    )


def demo(selftest=False):
    """A small application: its `mode` changes every 3 seconds, `demo.toggle`
    switches a state shown as `checked`. With `selftest`, it stops after the
    first command it receives, having reported it in its context (tests)."""
    state = {"on": False, "invoked": None}

    def commands():
        return [
            {"id": "demo.hello", "label": "Bonjour", "icon": "dot"},
            {"id": "demo.toggle", "label": "Bascule", "checked": state["on"]},
        ]

    def on_invoke(command, args):
        print("commande %s %s" % (command, json.dumps(args)), flush=True)
        state["invoked"] = command
        if command == "demo.toggle":
            state["on"] = not state["on"]
            bridge.set_commands(commands())

    checks = (
        _poll_survives_a_close,
        _send_survives_a_gone_daemon,
        _changes_in_place_are_sent,
        _a_stalled_daemon_does_not_block,
    )
    if selftest and not all(check() for check in checks):
        return 1
    bridge = Bridge("demo", on_invoke, version="1")
    bridge.send_icon("dot", "svg", DEMO_ICON)
    bridge.set_commands(commands())
    start = time.monotonic()
    while True:
        if not bridge.connect():
            if selftest and time.monotonic() - start > 10:
                return 1
            time.sleep(0.2 if selftest else 2.0)
            continue
        mode = "a" if int(time.monotonic() / 3) % 2 == 0 else "b"
        context = {"mode": "selftest" if selftest else mode}
        if state["invoked"]:
            context["invoked"] = state["invoked"]
        bridge.set_context(context)
        if selftest and state["invoked"]:
            return 0
        if selftest and time.monotonic() - start > 10:
            return 1
        if bridge.connected:
            select.select([bridge], [bridge] if bridge.wants_write() else [], [], 0.2)
            bridge.poll()


if __name__ == "__main__":
    if sys.argv[1:] == ["demo"]:
        try:
            sys.exit(demo())
        except KeyboardInterrupt:
            pass
    elif sys.argv[1:] == ["selftest"]:
        sys.exit(demo(selftest=True))
    else:
        print("usage : deckoder_bridge.py demo", file=sys.stderr)
        sys.exit(2)
