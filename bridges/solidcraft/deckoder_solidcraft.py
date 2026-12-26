#!/usr/bin/env python3
"""Bridge between SolidCraft and Deckoder (see docs/solidcraft.md).

SolidCraft's own plugins run once per call, without sockets: they cannot follow
what the user does. Its window, however, answers JSON lines on a loopback port
(its control channel, the one its MCP server uses). This separate process reads
there what the user is doing, tells deckoderd, and starts in the window the
commands that keys run, as a click on SolidCraft's toolbar does.

It waits quietly while either side is away: nothing is asked of SolidCraft
while the daemon is absent, and the application disappears from the deck when
SolidCraft closes.

Standard library only.

    deckoder_solidcraft.py             run the bridge
    deckoder_solidcraft.py commands    list SolidCraft's commands (its window must be open)
    deckoder_solidcraft.py context     show the context the deck would receive now
"""

import collections
import glob
import json
import os
import select
import signal
import socket
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
# The client library: beside this file once installed, else in the source tree.
for _dir in (HERE, os.path.join(os.path.dirname(HERE), "python")):
    if _dir not in sys.path:
        sys.path.insert(0, _dir)

from deckoder_bridge import Bridge  # noqa: E402
from solidcraft_commands import COMMANDS, ESCAPE, icon_svg  # noqa: E402

APP = "solidcraft"

# Each question redraws SolidCraft's window, about 1 % of a core per question a
# second: ask often while the user acts, seldom while nothing changes.
POLL_ACTIVE = 0.2
POLL_IDLE = 1.0
ACTIVE_FOR = 10.0
# A design slow to answer is asked less: at most this share of the time.
MAX_SHARE = 0.1
# ... but never less often than this.
MAX_PAUSE = 5.0
# How often an absent SolidCraft, or an absent daemon, is looked for.
RETRY = 2.0
# After a refusal (wrong token, too many connections): not every RETRY.
RETRY_REFUSED = 30.0
# A key pressed while SolidCraft computes does nothing after this long, rather
# than starting a tool when the user has moved on.
STALE_INVOKE = 3.0
# SolidCraft answers within 60 s, if only to say that it is still computing.
REPLY_TIMEOUT = 90.0
MAX_LINE = 64 << 20

# Only what the context needs: neither bodies nor history, which cost time.
LIGHT_INSPECT = {"measure": False, "sketch_counts": False, "timeline": False, "bodies": False}


def log(message):
    print("solidcraft: " + message, file=sys.stderr, flush=True)


# ------------------------------------------------------------ finding SolidCraft


def control_dir():
    """Where SolidCraft writes the port and token of its control channel."""
    explicit = os.environ.get("SOLIDCRAFT_CONTROL_DIR")
    if explicit:
        return explicit
    data = os.environ.get("XDG_DATA_HOME") or os.path.expanduser("~/.local/share")
    return os.path.join(data, "solidcraft", "control")


def _start_time(pid):
    """Start time of a process in clock ticks, None when it is gone."""
    try:
        with open("/proc/%d/stat" % pid, encoding="utf-8", errors="replace") as f:
            # The name, in parentheses, may hold spaces: count after it.
            return int(f.read().rsplit(")", 1)[1].split()[19])
    except (OSError, ValueError, IndexError):
        return None


def find_window(directory=None):
    """(port, token) of the SolidCraft started last, None when none listens.

    `<port>.pid` holds the process, its start time and the word `control` (the
    agent chat's own endpoint has no such word). A window killed leaves its
    files behind: the process must be the one that wrote them, or the token
    would go to whatever took the port since."""
    found = []
    for path in glob.glob(os.path.join(glob.escape(directory or control_dir()), "*.pid")):
        try:
            with open(path, encoding="utf-8") as f:
                fields = f.read().split()
            port = int(os.path.basename(path)[: -len(".pid")])
            if fields[-1] != "control" or _start_time(int(fields[0])) != int(fields[1]):
                continue
            token_path = path[: -len(".pid")] + ".token"
            with open(token_path, encoding="utf-8") as f:
                found.append((os.path.getmtime(token_path), port, f.read().strip()))
        except (OSError, ValueError, IndexError):
            continue
    if not found:
        return None
    _, port, token = max(found)
    return port, token


# ------------------------------------------------------------ talking to it


class Window:
    """A connection to SolidCraft's control channel. One request at a time, as
    the channel wants it; the others wait here, commands before questions."""

    def __init__(self, port, token):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=2.0)
        self.token = token
        self._buffer = b""
        self._next_id = 0
        self._queue = collections.deque()
        self._waiting = None  # (id, on_reply, sent at)
        self.refused = False

    def fileno(self):
        return self.sock.fileno() if self.sock else -1

    def close(self):
        if self.sock:
            self.sock.close()
        self.sock = None

    @property
    def busy(self):
        return self._waiting is not None or bool(self._queue)

    def request(self, method, params=None, on_reply=None, urgent=False, expires=None):
        """`on_reply(reply, seconds)` receives the reply, `ok` or not. A
        request still waiting here at `expires` is dropped."""
        item = (method, params, on_reply, expires)
        if urgent:
            # After the other commands, before the questions.
            at = sum(1 for queued in self._queue if queued[3] is not None)
            self._queue.insert(at, item)
        else:
            self._queue.append(item)
        self._send_next()

    def _send_next(self):
        while self.sock and self._waiting is None and self._queue:
            method, params, on_reply, expires = self._queue.popleft()
            now = time.monotonic()
            if expires is not None and now > expires:
                log("SolidCraft calculait : %s abandonné" % json.dumps(params, ensure_ascii=False))
                continue
            self._next_id += 1
            message = {"id": self._next_id, "method": method, "token": self.token}
            if params is not None:
                message["params"] = params
            self._waiting = (self._next_id, on_reply, now)
            try:
                self.sock.sendall(json.dumps(message).encode("utf-8") + b"\n")
            except OSError:
                self.close()

    def poll(self):
        """Handles what arrived; closes itself when SolidCraft is gone."""
        if not self.sock:
            return
        try:
            data = self.sock.recv(1 << 20)
        except OSError:
            data = b""
        if not data or len(self._buffer) > MAX_LINE:
            self.close()
            return
        self._buffer += data
        while self.sock and b"\n" in self._buffer:
            line, self._buffer = self._buffer.split(b"\n", 1)
            try:
                reply = json.loads(line)
            except ValueError:
                continue
            if isinstance(reply, dict):
                self._handle(reply)

    def _handle(self, reply):
        if self._waiting is None or reply.get("id") != self._waiting[0]:
            if reply.get("ok") is False and reply.get("id") is None:
                # Refused before reading the request: wrong token, too many connections.
                log("SolidCraft refuse la connexion : %s" % reply.get("error"))
                self.refused = True
                self.close()
            return
        _, on_reply, sent = self._waiting
        self._waiting = None
        if on_reply:
            on_reply(reply, time.monotonic() - sent)
        self._send_next()

    def check_timeout(self):
        if self._waiting and time.monotonic() - self._waiting[2] > REPLY_TIMEOUT:
            log("SolidCraft ne répond plus")
            self.close()


# ------------------------------------------------------------ what the deck sees


def _kind(item):
    """`sketch_curve` → `SketchCurve`: the kinds a layer's `selection` names."""
    return "".join(part.capitalize() for part in str(item.get("type") or "").split("_"))


def context_of(ui, design):
    """The context, from the replies to `ui.inspect` and `document.inspect`."""
    state = ui.get("ui") or {}
    tab = str(state.get("tab") or "")
    dialog = ui.get("dialog") or {}
    active = design.get("active_sketch")
    context = {}
    if dialog:
        # A question such as « Recover unsaved design? » has a kind, no command;
        # the start page lists it too, and Escape leaves the page first.
        context["dialog"] = dialog.get("command") or dialog.get("kind") or "?"
    if ui.get("home"):
        # The start page covers the design: what is open or selected in it is not seen.
        context["mode"] = "home"
        return context
    if tab.startswith("DRAWING"):
        context["mode"] = "drawing"
    elif tab.startswith("RENDER"):
        context["mode"] = "render"
    elif active is not None:
        context["mode"] = "sketch"
    else:
        context["mode"] = "model"
    context["tab"] = tab.lower()
    if active is not None:
        names = [s.get("name") for s in design.get("sketches") or [] if s.get("id") == active]
        context["edit"] = (names and names[0]) or str(active)
    if ui.get("tool"):
        context["tool"] = ui["tool"]
    kinds = [_kind(item) for item in design.get("selection") or []]
    if kinds:
        context["selection"] = sorted(set(kinds))
        context["selected"] = len(kinds)
    return context


def commands_of(catalog, ui, context):
    """The commands offered now. `catalog`: SolidCraft's own commands by id;
    those this version does not have are left out."""
    state = ui.get("ui") or {}
    running = {context.get("tool"), context.get("dialog")}
    toggles = {"view.grid": state.get("showGrid"), "view.perspective": state.get("perspective")}
    offered = []
    for command in COMMANDS:
        known = catalog.get(command.id)
        if command.id != ESCAPE and (known is None or known.get("planned")):
            continue
        entry = {"id": command.id, "label": command.label, "icon": command.icon}
        if known and known.get("label"):
            entry["tooltip"] = known["label"]
        if known and known.get("enabled") is False:
            entry["enabled"] = False
        if command.id in running:
            entry["checked"] = True
        elif isinstance(toggles.get(command.id), bool):
            entry["checked"] = toggles[command.id]
        offered.append(entry)
    return offered


# ------------------------------------------------------------ the bridge


class SolidCraftBridge:
    def __init__(self, deck_path=None, directory=None):
        self.deck = Bridge(APP, self.invoke, path=deck_path, on_error=lambda m: log("démon : " + m))
        self.directory = directory
        self.window = None
        self._retry_at = 0.0
        self._poll_at = 0.0
        self._active_until = 0.0
        self._seen = None
        self._durations = collections.deque(maxlen=2)
        self._ui = None
        self._catalog = None
        self._catalog_mode = None
        self._asked_mode = None
        for command in COMMANDS:
            self.deck.send_icon(command.icon, "svg", icon_svg(command.icon))

    # ---- connections

    def _connect_window(self):
        found = find_window(self.directory)
        if not found:
            return
        try:
            self.window = Window(*found)
        except OSError:
            return
        self._catalog = self._catalog_mode = self._asked_mode = self._seen = None
        self._durations.clear()
        self._poll_at = 0.0
        self.window.request("control.capabilities", on_reply=self._on_capabilities)
        self._ask()
        log("fenêtre trouvée (port %d)" % found[0])

    def _on_capabilities(self, reply, _seconds):
        # Known before the first hello, so that the daemon's log shows it.
        version = (reply.get("result") or {}).get("version") if reply.get("ok") else None
        if version:
            self.deck.version = version

    def _drop_window(self):
        log("fenêtre fermée")
        if self.window.refused:
            self._retry_at = time.monotonic() + RETRY_REFUSED
        self.window = None
        # Gone from the deck too, as an application that hosts its own plugin.
        self.deck.close()

    # ---- what the user does

    def _ask(self):
        self.window.request("ui.inspect", on_reply=self._on_ui)

    def _on_ui(self, reply, seconds):
        if not reply.get("ok"):
            self._schedule()
            return
        self._ui = reply.get("result") or {}
        self.window.request(
            "document.inspect",
            LIGHT_INSPECT,
            on_reply=lambda r, s: self._on_design(r, s + seconds),
        )

    def _on_design(self, reply, seconds):
        if reply.get("ok"):
            self._durations.append(seconds)
            design = reply.get("result") or {}
            context = context_of(self._ui, design)
            # The pointer and the camera say that the user is there, before
            # anything the deck shows has changed.
            seen = (context, self._ui.get("hover"), self._ui.get("camera"), design.get("revision"))
            if seen != self._seen:
                self._seen = seen
                self._active_until = time.monotonic() + ACTIVE_FOR
            self.deck.set_context(context)
            self._offer(context)
        self._schedule()

    def _schedule(self):
        now = time.monotonic()
        pause = POLL_ACTIVE if now < self._active_until else POLL_IDLE
        # One slow reply most often waited behind a computation, whose result
        # is to be shown at once; only a design slow twice in a row is slow.
        cost = min(self._durations, default=0.0)
        self._poll_at = now + max(pause, min(cost / MAX_SHARE, MAX_PAUSE))

    def _offer(self, context):
        # What is enabled depends on the mode; the list is long (over 1 MB):
        # asked again only when the mode changes.
        mode = (context["mode"], context.get("tab"))
        if mode != self._asked_mode:
            self._asked_mode = mode
            self.window.request("engine.commands", on_reply=self._on_catalog)
        if self._catalog is not None:
            self.deck.set_commands(commands_of(self._catalog, self._ui, context))

    def _on_catalog(self, reply, _seconds):
        rows = reply.get("result") if reply.get("ok") else None
        if isinstance(rows, list):
            self._catalog = {row["id"]: row for row in rows if isinstance(row, dict) and "id" in row}
            if self._seen:
                self.deck.set_commands(commands_of(self._catalog, self._ui, self._seen[0]))
        else:
            self._asked_mode = None

    # ---- what the deck asks

    def invoke(self, command, args):
        if not self.window:
            log("%s : SolidCraft n'est pas ouvert" % command)
            return
        if command == ESCAPE:
            method, params = "ui.key", {"key": "Escape"}
        elif self._catalog is not None and command not in self._catalog:
            log("%s : commande inconnue de SolidCraft" % command)
            return
        else:
            # As a click on the toolbar: a tool, a dialog, or done at once.
            method, params = "ui.start", {"command": command}
            if args:
                params["params"] = args

        def done(reply, _seconds):
            if not reply.get("ok"):
                log("%s : %s" % (command, reply.get("error")))
            now = time.monotonic()
            self._active_until = now + ACTIVE_FOR
            # The window shows the effect on its next frame.
            self._poll_at = min(self._poll_at, now + 0.05)

        self.window.request(
            method, params, on_reply=done, urgent=True, expires=time.monotonic() + STALE_INVOKE
        )

    # ---- the loop

    def step(self):
        """One turn: waits for something to do, at most until the next deadline."""
        now = time.monotonic()
        if now >= self._retry_at:
            if not self.window:
                self._connect_window()
            # Shown on the deck only while SolidCraft is there and answers.
            if self.window and self._seen is None and not self.window.busy:
                self._ask()
            if self.window and self._seen and not self.deck.connected:
                self.deck.connect()
            self._retry_at = now + RETRY
        if self.window and self.deck.connected and not self.window.busy and now >= self._poll_at:
            self._ask()

        deadline = self._retry_at
        if self.window and self.deck.connected and not self.window.busy:
            deadline = min(deadline, self._poll_at)
        sockets = [s for s in (self.window, self.deck) if s and s.fileno() >= 0]
        # A client library that does not block keeps what the daemon has not
        # taken yet, and poll() sends the rest.
        wants_write = getattr(self.deck, "wants_write", None)
        writers = [self.deck] if wants_write and self.deck.connected and wants_write() else []
        timeout = max(0.0, deadline - time.monotonic())
        ready, writable, _ = select.select(sockets, writers, [], timeout)
        if self.deck in ready or writable:
            self.deck.poll()
        if self.window:
            if self.window in ready:
                first = self._seen is None
                self.window.poll()
                if first and self._seen is not None:
                    self._retry_at = 0.0  # what to show is known: join the deck
            self.window.check_timeout()
            if not self.window.sock:
                self._drop_window()

    def run(self):
        while True:
            self.step()


# ------------------------------------------------------------ command line


def _ask_once(*questions):
    """Replies to a few questions, for the one-shot commands; None without a window."""
    found = find_window()
    if not found:
        return None
    window = Window(*found)
    replies = []
    for method, params in questions:
        window.request(method, params, on_reply=lambda r, _s: replies.append(r.get("result")))
    while window.sock and len(replies) < len(questions):
        if not select.select([window], [], [], 10.0)[0]:
            break
        window.poll()
    window.close()
    return replies if len(replies) == len(questions) else None


NO_WINDOW = (
    "SolidCraft introuvable : ouvrez-le, et activez « Let AI agents connect » dans "
    "Preferences > Assistant > Agents through MCP."
)


def main(argv):
    if argv == ["commands"]:
        replies = _ask_once(("engine.commands", None))
        if not replies or not replies[0]:
            print(NO_WINDOW, file=sys.stderr)
            return 1
        ours = {command.id for command in COMMANDS}
        for row in replies[0]:
            if row.get("tab") or row["id"] in ours:
                mark = "*" if row["id"] in ours else " "
                print("%s %-44s %s" % (mark, row["id"], row.get("label") or ""))
        return 0
    if argv == ["context"]:
        replies = _ask_once(("ui.inspect", None), ("document.inspect", LIGHT_INSPECT))
        if not replies or None in replies:
            print(NO_WINDOW, file=sys.stderr)
            return 1
        print(json.dumps(context_of(*replies), ensure_ascii=False))
        return 0
    if argv:
        print("usage : deckoder_solidcraft.py [commands | context]", file=sys.stderr)
        return 2
    bridge = SolidCraftBridge()
    # systemd stops it as Ctrl+C does.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    log("prêt ; attend SolidCraft (%s) et deckoderd (%s)" % (control_dir(), bridge.deck.path))
    try:
        bridge.run()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
