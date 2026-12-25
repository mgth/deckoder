"""Deckoder's plugin for FreeCAD: tells deckoderd what the user is doing
(workbench, edited object, selection) and which commands FreeCAD shows, and
runs the ones the deck asks for. See docs/freecad.md and docs/apps.md.

Everything here runs in Qt's main thread: there is no other thread, the socket
is watched by Qt and never blocks (see deckoder_bridge).
"""

import functools
import hashlib
import re

import FreeCAD as App
import FreeCADGui as Gui
from PySide import QtCore, QtGui, QtWidgets

from deckoder_bridge import Bridge

APP = "freecad"
# After an event (selection, edit mode…): several in a row make one message.
SETTLE_MS = 30
# What FreeCAD does not announce: commands becoming available, toolbars shown.
REFRESH_MS = 500
# While the daemon is away, or after it refused the plugin.
RECONNECT_MS = 3000
REFUSED_MS = 60000
# Side of the icons sent as PNG, when their SVG is not known.
ICON_SIDE = 256
# The daemon refuses icons above 1 MiB.
MAX_ICON = 1 << 20


def _log(message):
    App.Console.PrintLog("Deckoder : %s\n" % message)


def _warn(message):
    App.Console.PrintWarning("Deckoder : %s\n" % message)


# ------------------------------------------------------------------ context


def context():
    """What the user is doing, as the layers' `context` conditions read it."""
    out = {}
    workbench = Gui.activeWorkbench()
    if workbench:
        out["workbench"] = workbench.name()
    if App.ActiveDocument:
        out["document"] = App.ActiveDocument.Label
    edited = _edited_object()
    if edited:
        out["edit"] = edited.Name
        out["edit_type"] = edited.TypeId
    kinds, types, count = _selection()
    if count:
        out["selection"] = kinds
        out["selection_type"] = types
        out["selection_count"] = count
    return out


def _edited_object():
    # Not always in the active document: a sketch stays open while another
    # document is looked at.
    document = Gui.editDocument()
    provider = document.getInEdit() if document else None
    # A view provider without a document object has no `Object`.
    return getattr(provider, "Object", None)


def _selection():
    """The kinds of what is selected ("Edge", "Face", "Vertex", "Constraint"…,
    "Object" for a whole object), the types of the objects, and how many."""
    kinds, types, count = set(), set(), 0
    for item in Gui.Selection.getSelectionEx():
        types.add(item.TypeName)
        names = item.SubElementNames
        kinds.update(element_kind(name) for name in names)
        count += len(names) or 1
        if not names:
            kinds.add("Object")
    return sorted(kinds), sorted(types), count


def element_kind(name):
    """`Edge` for `Edge12` or `Pad.Edge12`; `Object` for `Pad.`, a whole
    object inside another."""
    return name.rsplit(".", 1)[-1].rstrip("0123456789") or "Object"


# ------------------------------------------------------------------ commands


class Commands:
    """The commands FreeCAD shows now, by id in the order of the screen, with
    the QAction their buttons use."""

    def __init__(self):
        self.actions = {}  # of every toolbar, shown or not
        self.shown = []
        self.known = set(Gui.Command.listAll())
        window = Gui.getMainWindow()
        visible_bars = set()
        for bar in window.findChildren(QtWidgets.QToolBar):
            visible = bar.isVisible()
            if visible:
                visible_bars.add(bar.objectName())
            for action in bar.actions():
                # A toolbar's widget, such as the list of workbenches, has
                # nothing to press.
                if not isinstance(action, QtWidgets.QWidgetAction):
                    self._add(action, visible)
        # Interfaces that replace the toolbars (the Ribbon add-on…) put
        # FreeCAD's own actions on their buttons. Called on the class: theirs
        # may hide these methods behind attributes of the same name.
        for button in window.findChildren(QtWidgets.QToolButton):
            if button.isVisible():
                action = QtWidgets.QToolButton.defaultAction(button)
                if action:
                    self._add(action, True)
        self._add_workbench(visible_bars)
        self.shown = list(dict.fromkeys(self.shown))

    def is_known(self, name):
        return isinstance(name, str) and name in self.known

    def _add(self, action, visible):
        name = action.data()
        if self.is_known(name):
            self.actions.setdefault(name, action)
            if visible:
                self.shown.append(name)

    def _add_workbench(self, visible_bars):
        """The workbench's own toolbars when none is on screen: hidden for want
        of space, or replaced by a ribbon that shows only part of them."""
        workbench = Gui.activeWorkbench()
        bars = workbench.getToolbarItems() if workbench else {}
        if visible_bars.isdisjoint(bars):
            self.shown += [n for names in bars.values() for n in names if self.is_known(n)]


def run(name):
    """Runs a command as a click on its button would."""
    if QtWidgets.QApplication.activeModalWidget():
        # FreeCAD waits for an answer; its buttons do not react either.
        _log("%s ignorée : une boîte de dialogue est ouverte" % name)
        return
    command = Gui.Command.get(name)
    if not command:
        _warn("commande inconnue « %s »" % name)
        return
    if not command.isActive():
        _log("%s n'est pas disponible maintenant" % name)
        return
    action = Commands().actions.get(name)
    if not action:
        own = command.getAction()
        # Those of a group are its members'.
        action = own[0] if len(own) == 1 and own[0].data() == name else None
    # FreeCAD updates its buttons a little after the state they show.
    if action and action.isEnabled():
        action.trigger()
    else:
        Gui.runCommand(name)


def plain_label(text):
    """A menu text without its keyboard mnemonic: `&Couper` or `Cou&per`."""
    return re.sub(r"&(.)", r"\1", text)


@functools.lru_cache(maxsize=4096)
def _plain_text(html):
    return QtGui.QTextDocumentFragment.fromHtml(html).toPlainText().strip()


# ------------------------------------------------------------------ icons


def icon_id(name):
    """`name` if the daemon accepts it as an icon's id, else one made of it."""
    if re.fullmatch(r"[A-Za-z0-9_-][A-Za-z0-9_.-]{0,63}", name):
        return name
    return "x" + hashlib.sha256(name.encode("utf-8")).hexdigest()[:32]


class Icons:
    """Sends the image of each icon once, in SVG when it comes from one."""

    def __init__(self, bridge):
        self.bridge = bridge
        # By QIcon: buttons that show the same icon share its key.
        self.ids = {}

    def id_of(self, icon, command):
        """The id of `icon`, shown by `command`; None without an image."""
        if icon.isNull():
            return None
        key = icon.cacheKey()
        if key not in self.ids:
            if len(self.ids) >= 4096:
                # FreeCAD made new QIcons for the same images; the images
                # already sent are not sent again.
                self.ids.clear()
            self.ids[key] = self._send(icon, command)
        return self.ids[key]

    def _send(self, icon, command):
        name = command.getInfo().get("pixmap") if command else None
        svg = self._svg(icon, name) if name else None
        if svg:
            ident = icon_id(name)
            if not self.bridge.has_icon(ident):
                self.bridge.send_icon(ident, "svg", svg)
            return ident
        data = _png(icon)
        if not data or len(data) > MAX_ICON:
            return None
        ident = "png-" + hashlib.sha256(data).hexdigest()[:32]
        if not self.bridge.has_icon(ident):
            self.bridge.send_icon(ident, "png", data)
        return ident

    @staticmethod
    def _svg(icon, name):
        """The file FreeCAD drew `icon` from, if it is the one of `name`: some
        commands change their icon with their state."""
        path = name if name.endswith(".svg") else "icons:%s.svg" % name
        source = QtCore.QFile(path)
        if not source.open(QtCore.QIODevice.ReadOnly):
            return None
        data = bytes(source.readAll())
        source.close()
        if b"<svg" not in data or len(data) > MAX_ICON:
            return None
        if icon.pixmap(64).toImage() != Gui.getIcon(name).pixmap(64).toImage():
            return None
        return data


def _png(icon):
    data = QtCore.QByteArray()
    buffer = QtCore.QBuffer(data)
    buffer.open(QtCore.QIODevice.WriteOnly)
    # At most the size it has: Qt does not enlarge.
    saved = icon.pixmap(ICON_SIDE, ICON_SIDE).save(buffer, "PNG")
    buffer.close()
    return bytes(data) if saved else None


# ------------------------------------------------------------------ plugin


class Plugin(QtCore.QObject):
    def __init__(self):
        super().__init__()
        version = ".".join(App.Version()[:3])
        self.bridge = Bridge(APP, self._invoked, version=version, on_error=self._refused)
        self.icons = Icons(self.bridge)
        self.notifiers = []
        self.refusals = set()
        self.problems = set()
        # Commands received, run once the socket's event is over: one that
        # opens a dialog only returns when it closes.
        self.invoked = []

        self.settle = self._timer(self.refresh, single=True)
        self.tick = self._timer(self._tick)
        self.runner = self._timer(self._run_invoked, single=True)

        Gui.Selection.addObserver(self)
        Gui.addDocumentObserver(self)
        Gui.getMainWindow().workbenchActivated.connect(self._changed)
        QtWidgets.QApplication.instance().aboutToQuit.connect(self.stop)
        # Once FreeCAD's window is up.
        self.tick.start(REFRESH_MS)

    def _timer(self, slot, single=False):
        timer = QtCore.QTimer(self)
        timer.setSingleShot(single)
        timer.timeout.connect(slot)
        return timer

    def stop(self):
        for timer in (self.settle, self.tick, self.runner):
            timer.stop()
        Gui.Selection.removeObserver(self)
        Gui.removeDocumentObserver(self)
        self.bridge.close()
        self._watch()

    # -------------------------------------------------------- connection

    def _tick(self):
        """Connects, or looks for what FreeCAD does not announce."""
        if self.bridge.connected:
            self.refresh()
            return
        if self.bridge.connect():
            _log("connexion à %s" % self.bridge.path)
            self.refresh()
        self._watch()

    def _watch(self):
        """Watches the socket the bridge has now, if any."""
        fd = self.bridge.fileno()
        if fd < 0:
            for notifier in self.notifiers:
                notifier.setEnabled(False)
                notifier.deleteLater()
            if self.notifiers:
                _log("déconnecté")
            self.notifiers = []
            self.tick.setInterval(REFUSED_MS if self.refusals else RECONNECT_MS)
            return
        if not self.notifiers:
            for kind in (QtCore.QSocketNotifier.Read, QtCore.QSocketNotifier.Write):
                notifier = QtCore.QSocketNotifier(fd, kind, self)
                notifier.activated.connect(self._socket_ready)
                self.notifiers.append(notifier)
            self.tick.setInterval(REFRESH_MS)
        self.notifiers[1].setEnabled(self.bridge.wants_write())

    def _socket_ready(self, *_):
        self.bridge.poll()
        if self.bridge.welcomed:
            self.refusals.clear()
        self._watch()

    def _refused(self, message):
        # Again at each connection: said once.
        if message not in self.refusals:
            _warn("refusé par deckoderd : %s" % message)
        if not self.bridge.welcomed:
            self.refusals.add(message)

    def _invoked(self, command, args):
        self.invoked.append(command)
        self.runner.start(0)

    def _run_invoked(self):
        while self.invoked:
            name = self.invoked.pop(0)
            try:
                run(name)
            except Exception as e:  # a faulty command must not stop the others
                _warn("%s : %s" % (name, e))
        self._changed()

    # -------------------------------------------------------- what changed

    def _changed(self, *_):
        if not self.settle.isActive():
            self.settle.start(SETTLE_MS)

    # Called by FreeCAD, for each element: the work is done once, later.
    addSelection = removeSelection = setSelection = clearSelection = _changed
    slotInEdit = slotResetEdit = slotActivateDocument = slotDeletedDocument = _changed

    def refresh(self):
        """Sends the context and the commands, if they changed."""
        if not self.bridge.connected:
            return
        # The commands first: a layer shown by the new context finds them.
        for send in (self._send_commands, self._send_context):
            try:
                send()
            except Exception as e:
                # An object deleted while FreeCAD was changing, an add-on's odd
                # command: said once, and the rest is sent.
                problem = "%s : %s" % (type(e).__name__, e)
                if problem not in self.problems:
                    self.problems.add(problem)
                    _log("état illisible : %s" % problem)
        self._watch()

    def _send_context(self):
        self.bridge.set_context(context())

    def _send_commands(self):
        commands = Commands()
        out = {}
        for name in commands.shown:
            command = Gui.Command.get(name)
            members = command.getAction()
            action = commands.actions.get(name)
            if not action and len(members) == 1:
                action = members[0]
            # Some members are no commands: a macro, a drawing style.
            group = [m for m in members if m.data() != name and commands.is_known(m.data())]
            # The members first: a group shows the icon of one of them, which
            # then goes by the name it has there.
            described = [self._describe(m.data(), m) for m in group]
            out.setdefault(name, self._describe(name, action))
            for member in described:
                out.setdefault(member["id"], member)
        self.bridge.set_commands(out.values())

    def _describe(self, name, action):
        command = Gui.Command.get(name)
        if not action:
            info = command.getInfo()
            return {
                "id": name,
                "label": plain_label(info["menuText"]),
                "tooltip": info["statusTip"],
                "enabled": command.isActive(),
            }
        return {
            "id": name,
            "label": plain_label(action.text()),
            "tooltip": action.statusTip() or _plain_text(action.toolTip()),
            "icon": self.icons.id_of(action.icon(), command),
            "enabled": action.isEnabled(),
            "checked": action.isChecked() if action.isCheckable() else None,
        }


_plugin = None


def start():
    """Starts the plugin, once per FreeCAD."""
    global _plugin
    if _plugin is None:
        _plugin = Plugin()
