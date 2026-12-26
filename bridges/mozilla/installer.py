#!/usr/bin/env python3
"""Installs the Firefox and Thunderbird add-ons of Deckoder for this user.

    installer.py install      the native host and the two add-ons
    installer.py layers       the example layers, in ~/.config/deckoder
    installer.py uninstall    removes what the two others wrote
    installer.py xpi DIR      only packs the two add-ons in DIR

Neither application is changed: the add-ons are then loaded from
~/.local/share/deckoder/mozilla (see docs/firefox-thunderbird.md).
"""

import json
import os
import shutil
import sys
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
HOST = "deckoder"
ADDON_ID = "deckoder@deckoder"
APPS = ("firefox", "thunderbird")
# Those of the example layers, for the keys that press a shortcut.
ICONS = ("favori", "relever", "envoyer", "brouillon", "joindre", "lecture-pause")


def data_dir():
    data = os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share"
    return Path(data) / "deckoder/mozilla"


def manifest_path():
    """Where both applications look for the native hosts of the user."""
    return Path.home() / ".mozilla/native-messaging-hosts" / (HOST + ".json")


def pack(app, directory):
    """The add-on of `app` as an XPI: a zip, the same for the same sources."""
    files = {}
    for source in (HERE / "extension/common", HERE / "extension" / app):
        for path in source.rglob("*"):
            if path.is_file():
                files[path.relative_to(source).as_posix()] = path.read_bytes()
    out = directory / ("deckoder-%s.xpi" % app)
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for name in sorted(files):
            z.writestr(zipfile.ZipInfo(name), files[name], zipfile.ZIP_DEFLATED)
    return out


def installed_files():
    directory = data_dir()
    return [directory / name for name in ("deckoder_host.py", "deckoder_bridge.py")] + [
        directory / ("deckoder-%s.xpi" % app) for app in APPS
    ]


def example_files():
    """The example layers, with their scripts and icons: (source, destination)."""
    source = HERE.parents[1] / "examples/profile"
    config = os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config"
    names = [p.relative_to(source) for app in APPS for p in source.glob("layers/%s*.toml" % app.title())]
    names += [Path("scripts") / (n + ".luau") for n in ("commande", "nonlus")]
    names += [Path("icons") / (n + ".svg") for n in ICONS]
    return [(source / n, Path(config) / "deckoder" / n) for n in sorted(names)]


def layers():
    """Adds the example layers to the profile, leaving the files it has."""
    # The layers last: the daemon reloads the profile at each change.
    for source, target in reversed(example_files()):
        if target.exists():
            same = target.read_bytes() == source.read_bytes()
            print("%s : %s" % ("déjà là" if same else "gardé, différent", target))
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, target)
        print("ajouté : %s" % target)


def remove_layers():
    """Removes the example files left as they were, but for the scripts and
    icons that a layer still in the profile uses."""
    # The layers first: what they alone used goes after them.
    files = sorted(example_files(), key=lambda f: f[1].parent.name != "layers")
    for source, target in files:
        if not target.is_file():
            continue
        if target.read_bytes() != source.read_bytes():
            print("gardé, modifié : %s" % target)
        elif target.parent.name != "layers" and used(target):
            print("gardé, encore utilisé : %s" % target)
        else:
            target.unlink()
            print("retiré : %s" % target)


def used(path):
    """Whether a layer of the profile names this script or icon."""
    name = path.stem if path.parent.name == "scripts" else "icons/" + path.name
    quoted = ('"%s"' % name, "'%s'" % name)
    texts = (
        p.read_text(encoding="utf-8", errors="replace")
        for p in (path.parents[1] / "layers").iterdir()
        if p.is_file() and p.suffix in (".toml", ".luau")
    )
    return any(q in text for text in texts for q in quoted)


def owned(path):
    """Whether the native host's manifest there is the one `install` writes."""
    try:
        manifest = json.loads(path.read_text(encoding="utf-8"))
        return ADDON_ID in manifest["allowed_extensions"]
    except (OSError, ValueError, KeyError, TypeError):
        return False


def install():
    manifest = manifest_path()
    if os.path.lexists(manifest) and not owned(manifest):
        sys.exit("%s existe et ne vient pas de Deckoder : rien n'est installé." % manifest)
    directory = data_dir()
    directory.mkdir(parents=True, exist_ok=True)
    host = directory / "deckoder_host.py"
    shutil.copyfile(HERE / "deckoder_host.py", host)
    host.chmod(0o755)
    shutil.copyfile(HERE.parent / "python/deckoder_bridge.py", directory / "deckoder_bridge.py")
    for app in APPS:
        print("extension : %s" % pack(app, directory))
    manifest.parent.mkdir(parents=True, exist_ok=True)
    content = {
        "name": HOST,
        "description": "Deckoder : lien avec le Stream Deck",
        "path": str(host),
        "type": "stdio",
        "allowed_extensions": [ADDON_ID],
    }
    manifest.write_text(json.dumps(content, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print("pont : %s" % manifest)


def uninstall():
    manifest = manifest_path()
    if owned(manifest):
        manifest.unlink()
        print("retiré : %s" % manifest)
    for path in installed_files():
        if path.exists():
            path.unlink()
            print("retiré : %s" % path)
    remove_layers()
    try:
        data_dir().rmdir()
    except OSError:
        pass  # absent, or something else is in it


def main(args):
    if args == ["install"]:
        install()
    elif args == ["layers"]:
        layers()
    elif args == ["uninstall"]:
        uninstall()
    elif len(args) == 2 and args[0] == "xpi":
        directory = Path(args[1])
        directory.mkdir(parents=True, exist_ok=True)
        for app in APPS:
            print(pack(app, directory))
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
