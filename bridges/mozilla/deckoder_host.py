#!/usr/bin/python3
"""Native messaging host between the Deckoder add-on and deckoderd.

Firefox and Thunderbird cannot open a Unix socket from an add-on. They start
this program instead (one process per application) and talk to it over its
standard input and output, each message being a JSON text preceded by its
length on 4 bytes. It relays to the socket of the application protocol (see
docs/apps.md) and back, and adds nothing of its own.

From the add-on: the messages of the protocol, `hello` first.
To the add-on: `ready` once the host is there, `invoke` from the daemon.

It lives as long as the add-on keeps its port open, whether the daemon runs or
not: it connects again by itself, and sends everything again then.
"""

import base64
import json
import os
import select
import struct
import sys
import time

# Next to the add-ons' host once installed, in ../python in the repository.
# Nothing is written beside them: uninstalling removes the files it knows.
sys.dont_write_bytecode = True
_here = os.path.dirname(os.path.realpath(__file__))
sys.path[:0] = [_here, os.path.join(_here, "..", "python")]

from deckoder_bridge import Bridge  # noqa: E402

APPS = ("firefox", "thunderbird")
# Seconds between two attempts to reach the daemon while it is away.
RETRY = 3.0
# What Firefox accepts from a host in one message, and more than the add-on
# ever sends (an icon at most).
MAX_TO_ADDON = 1 << 20
MAX_FROM_ADDON = 4 << 20


def log(message):
    # Shown in the application's browser console.
    print("deckoder : " + message, file=sys.stderr, flush=True)


class Host:
    def __init__(self, stdin, stdout):
        self.stdin = stdin
        self.stdout = stdout
        self.bridge = None
        self.buffer = b""

    # ------------------------------------------------------------ add-on

    def to_addon(self, message):
        data = json.dumps(message, separators=(",", ":")).encode("utf-8")
        if len(data) > MAX_TO_ADDON:
            log("message du démon trop long, ignoré")
            return
        data = struct.pack("=I", len(data)) + data
        while data:
            data = data[os.write(self.stdout, data):]

    def read_addon(self):
        """Handles what the add-on sent; False once it closed its port."""
        data = os.read(self.stdin, 65536)
        if not data:
            return False
        self.buffer += data
        while len(self.buffer) >= 4:
            (size,) = struct.unpack("=I", self.buffer[:4])
            if size > MAX_FROM_ADDON:
                log("message de l'extension trop long")
                return False
            if len(self.buffer) < 4 + size:
                break
            line, self.buffer = self.buffer[4:4 + size], self.buffer[4 + size:]
            try:
                self.from_addon(json.loads(line.decode("utf-8")))
            except (ValueError, KeyError, TypeError, AttributeError) as e:
                log("message de l'extension ignoré : %r" % e)
        return True

    def from_addon(self, message):
        kind = message["type"]
        if kind == "hello":
            if message["app"] not in APPS or self.bridge:
                raise ValueError("hello")
            self.bridge = Bridge(
                message["app"],
                self.on_invoke,
                version=message.get("version"),
                on_error=log,
                child=True,
            )
        elif not self.bridge:
            raise ValueError("hello attendu en premier")
        elif kind == "context":
            self.bridge.set_context(message["context"])
        elif kind == "commands":
            self.bridge.set_commands(message["commands"])
        elif kind == "icon":
            self.bridge.send_icon(
                message["id"], message["format"], base64.b64decode(message["data"])
            )
        else:
            raise ValueError(kind)

    # ------------------------------------------------------------ daemon

    def on_invoke(self, command, args):
        self.to_addon({"type": "invoke", "command": command, "args": args})

    def run(self):
        self.to_addon({"type": "ready"})
        next_try = 0.0
        while True:
            bridge = self.bridge
            if bridge and not bridge.connected and time.monotonic() >= next_try:
                bridge.connect()
                next_try = time.monotonic() + RETRY
            connected = bool(bridge and bridge.connected)
            readers = [self.stdin] + ([bridge] if connected else [])
            # A client that does not block keeps what the socket did not take.
            waiting = connected and getattr(bridge, "wants_write", bool)()
            timeout = max(0.0, next_try - time.monotonic()) if bridge and not connected else None
            ready, writable, _ = select.select(readers, [bridge] if waiting else [], [], timeout)
            if self.stdin in ready and not self.read_addon():
                return
            if bridge and (bridge in ready or bridge in writable):
                bridge.poll()


def main():
    host = Host(sys.stdin.fileno(), sys.stdout.fileno())
    try:
        host.run()
    except BrokenPipeError:
        pass  # the application is gone
    finally:
        if host.bridge:
            host.bridge.close()


if __name__ == "__main__":
    main()
