"""The SolidCraft commands worth a key: their French labels and their icons.

SolidCraft's interface icons may not be used in another program without its
maintainers' permission (its LICENSE-BRAND): these are drawn for Deckoder.
Light strokes on a 64×64 grid, for keys with a dark background; the colour
tells the family.
"""

import collections

# `id` is SolidCraft's; `icon` names a drawing below.
Command = collections.namedtuple("Command", "id label icon")

# Not a command of SolidCraft's: the Escape key, which leaves a tool or a dialog.
ESCAPE = "bridge.escape"

LIGHT = "#e8eef2"
DIM = "#8b98a3"
SKETCH = "#5ec8f2"
SOLID = "#f2a33c"
VIEW = "#7ddc8b"
RULE = "#d58cf0"
GOOD = "#4fd07a"
BAD = "#ff6b6b"


def _line(d, color=LIGHT, width=4, dash=None):
    """A path drawn as a stroke."""
    dashes = ' stroke-dasharray="%s"' % dash if dash else ""
    return (
        '<path d="%s" fill="none" stroke="%s" stroke-width="%g" '
        'stroke-linecap="round" stroke-linejoin="round"%s/>' % (d, color, width, dashes)
    )


def _area(d, color, opacity=1.0):
    return '<path d="%s" fill="%s" fill-opacity="%g"/>' % (d, color, opacity)


def _circle(x, y, r, color=LIGHT, width=4):
    return '<circle cx="%g" cy="%g" r="%g" fill="none" stroke="%s" stroke-width="%g"/>' % (
        x, y, r, color, width,
    )  # fmt: skip


def _dots(color, *points):
    return "".join('<circle cx="%g" cy="%g" r="4.5" fill="%s"/>' % (x, y, color) for x, y in points)


def _box(x, y, size, color=LIGHT, fill=None):
    """A cube seen from above a corner; `x`, `y`: its top vertex."""
    w, h = size, size / 2
    outline = "M%g %gl%g %gv%gl%g %gl%g %gv%gz" % (x, y, w, h, w, -w, h, -w, -h, -w)
    edges = "M%g %gl%g %gl%g %gM%g %gv%g" % (x - w, y + h, w, h, w, -h, x, y + 2 * h, w)
    return (_area(outline, fill, 0.45) if fill else "") + _line(outline + edges, color, 3.5)


_ARROW_UP = "M32 30V6M24 14L32 6L40 14"
_CORNER = "M10 54V30Q10 10 30 10H54"

DRAWINGS = {
    # Edition and window
    "undo": _line("M22 14L10 26L22 38M10 26H38Q54 26 54 40Q54 54 38 54H28"),
    "redo": _line("M42 14L54 26L42 38M54 26H26Q10 26 10 40Q10 54 26 54H36"),
    "repeat": _line("M50 20A22 22 0 1 0 54 36M52 8V22H38"),
    "save": _line("M10 10H44L54 20V54H10Z") + _line("M20 10V24H40V10", DIM) + _line("M20 54V38H44V54", VIEW),
    "search": _circle(27, 27, 17) + _line("M40 40L55 55", VIEW, 6),
    "delete": _line("M14 18H50M24 18V10H40V18M18 18L21 54H43L46 18", BAD) + _line("M28 28V44M36 28V44", BAD, 3),
    "ok": _line("M10 34L26 50L54 14", GOOD, 8),
    "escape": _line("M14 14L50 50M50 14L14 50", BAD, 8),
    "parameters": _line("M10 18H54M10 32H54M10 46H54", DIM) + _dots(VIEW, (22, 18), (42, 32), (28, 46)),
    "deselect": _line("M10 10H54V54H10Z", DIM, 4, "7 7") + _line("M24 24L40 40M40 24L24 40", BAD),
    "visibility": _line("M6 32Q32 4 58 32Q32 60 6 32Z") + _circle(32, 32, 8, VIEW),
    "appearance": _circle(32, 32, 23)
    + _area("M32 9A23 23 0 0 1 52 43L32 32Z", SOLID)
    + _area("M52 43A23 23 0 0 1 12 43L32 32Z", SKETCH)
    + _area("M12 43A23 23 0 0 1 32 9V32Z", RULE),
    # Views
    "fit": _line("M8 20V8H20M44 8H56V20M56 44V56H44M20 56H8V44", VIEW) + _box(32, 19, 13),
    "home": _line("M8 32L32 10L56 32M16 28V54H48V28") + _line("M27 54V40H37V54", VIEW),
    "isometric": _box(32, 8, 23, LIGHT, VIEW),
    "top": _box(32, 8, 23, DIM) + _area("M32 8L55 19.5L32 31L9 19.5Z", VIEW),
    "front": _box(32, 8, 23, DIM) + _area("M9 19.5L32 31V54L9 42.5Z", VIEW),
    "right": _box(32, 8, 23, DIM) + _area("M55 19.5L32 31V54L55 42.5Z", VIEW),
    "normal": _line("M8 46L32 34L56 46L32 58Z") + _line("M32 44V8M24 16L32 8L40 16", VIEW),
    "grid": _line("M10 10H54V54H10ZM10 24.7H54M10 39.3H54M24.7 10V54M39.3 10V54", VIEW, 3),
    "perspective": _line("M8 14L56 24V40L8 50Z") + _line("M24 17V47M40 20.5V43.5M8 32H56", VIEW, 3),
    "wireframe": _box(32, 8, 23, VIEW) + _line("M32 8V31M9 42.5L32 31L55 42.5", DIM, 2.5, "4 5"),
    "measure": _line("M6 42L42 6L58 22L22 58Z") + _line("M16 32L22 38M24 24L33 33M32 16L38 22", VIEW, 3.5),
    "section": _box(32, 8, 23) + _area("M20 4L44 16V60L20 48Z", VIEW, 0.55),
    # Sketch
    "sketch": _line("M8 14H40M8 14V56H50V34", SKETCH) + _line("M24 40L27 30L49 8L56 15L34 37Z"),
    "finish": _line("M8 10H38M8 10V56H54V38", SKETCH) + _line("M22 30L33 41L56 12", GOOD, 7),
    "line": _line("M12 52L52 12", SKETCH, 5) + _dots(LIGHT, (12, 52), (52, 12)),
    "rectangle": _line("M10 16H54V48H10Z", SKETCH) + _dots(LIGHT, (10, 48), (54, 16)),
    "rectangle_center": _line("M10 16H54V48H10Z", SKETCH) + _dots(LIGHT, (32, 32), (54, 16)),
    "circle": _circle(32, 32, 22, SKETCH) + _dots(LIGHT, (32, 32), (54, 32)),
    "arc": _line("M10 46A24 24 0 0 1 54 46", SKETCH) + _dots(LIGHT, (10, 46), (32, 22), (54, 46)),
    "polygon": _line("M32 8L53 20V44L32 56L11 44V20Z", SKETCH) + _dots(LIGHT, (32, 32)),
    "slot": _line("M20 19H44A13 13 0 0 1 44 45H20A13 13 0 0 1 20 19Z", SKETCH) + _dots(LIGHT, (20, 32), (44, 32)),
    "spline": _line("M8 46C20 4 34 62 56 18", SKETCH) + _dots(LIGHT, (8, 46), (31, 33), (56, 18)),
    "point": _line("M32 10V24M32 40V54M10 32H24M40 32H54", DIM) + '<circle cx="32" cy="32" r="7" fill="%s"/>' % SKETCH,
    "text": _line("M12 20V10H52V20M32 10V54M24 54H40", SKETCH, 5),
    "dimension": _line("M10 10V54M54 10V54", DIM) + _line("M12 32H52M20 24L12 32L20 40M44 24L52 32L44 40", RULE),
    "construction": _line("M10 54L54 10", SKETCH, 4, "9 8") + _circle(32, 32, 15, DIM, 3),
    "trim": _line("M8 32H24M40 32H56", SKETCH, 5)
    + _line("M32 8V56", DIM)
    + _line("M26 26L38 38M38 26L26 38", BAD),
    "extend": _line("M8 32H30", SKETCH, 5) + _line("M32 32H48M42 25L49 32L42 39", GOOD) + _line("M56 10V54", DIM),
    "offset": _line("M8 56V32Q8 8 32 8H56", SKETCH) + _line("M24 56V38Q24 24 38 24H56", LIGHT, 4, "7 7"),
    "sketch_fillet": _line("M10 10V26M38 54H54", DIM) + _line("M10 24Q10 54 40 54", SKETCH, 5) + _line("M10 26V54H38", DIM, 3, "4 6"),
    "sketch_mirror": _line("M32 6V58", RULE, 3, "8 6") + _line("M24 14L8 50H24Z", SKETCH) + _line("M40 14L56 50H40Z"),
    "project": _line("M14 8H50L42 22H6Z") + _line("M10 26V42M44 26V42M37 36L44 43L51 36", DIM, 3) + _line("M14 46H50L42 58H6Z", SKETCH),
    # Constraints
    "horizontal_vertical": _line("M8 54H44", SKETCH, 5) + _line("M54 44V8", SKETCH, 5) + _line("M16 40H32M40 16V32", RULE, 3),
    "coincident": _line("M8 54L30 34M56 54L34 34", SKETCH) + _circle(32, 32, 8, RULE) + _line("M32 8V20", DIM),
    "tangent": _circle(32, 38, 17, SKETCH) + _line("M6 19H58", RULE, 5),
    "equal": _line("M12 24H52M12 40H52", RULE, 7),
    "parallel": _line("M10 50L32 10M32 54L54 14", RULE, 6),
    "perpendicular": _line("M32 10V52M8 52H56", RULE, 6) + _line("M32 40H44V52", DIM, 3),
    "concentric": _circle(32, 32, 23, SKETCH) + _circle(32, 32, 11, RULE) + _dots(LIGHT, (32, 32)),
    "symmetry": _line("M32 8V56", DIM, 3, "8 6") + _line("M22 20L10 32L22 44M42 20L54 32L42 44", RULE, 5),
    "midpoint": _line("M8 46H56", SKETCH, 5) + _line("M32 18L42 36H22Z", RULE) + _dots(LIGHT, (32, 46)),
    "fix": _line("M18 28V20A14 14 0 0 1 46 20V28") + _area("M12 28H52V56H12Z", RULE),
    # Solids
    "extrude": _line("M10 42L32 53L54 42") + _area("M32 24L54 35L32 46L10 35Z", SOLID) + _line("M10 35V42M54 35V42M32 46V53") + _line(_ARROW_UP),
    "revolve": _line("M20 6V58", DIM, 3, "8 6")
    + _area("M26 16H42V44H26Z", SOLID)
    + _line("M50 18Q60 32 48 48M48 36V49H60"),
    "sweep": _line("M14 50Q14 18 50 18", DIM, 3, "6 6") + _circle(14, 50, 9, SOLID) + _circle(50, 18, 9, SOLID) + _line("M5 48Q5 9 48 9M23 51Q23 27 51 27", LIGHT, 3),
    "loft": _area("M18 50L26 14H38L46 50Z", SOLID, 0.5) + _line("M8 50H56M24 14H40") + _line("M8 50L24 14M56 50L40 14", SOLID),
    "hole": _line("M8 22H56V54H8Z") + _area("M24 22H40V44L32 51L24 44Z", SOLID) + _line("M32 4V14M26 9L32 15L38 9", DIM),
    "fillet": _line(_CORNER) + _line("M10 30Q10 10 30 10", SOLID, 8),
    "chamfer": _line("M10 54V28L28 10H54") + _line("M10 28L28 10", SOLID, 8),
    "shell": _line("M8 12V56H56V12H46V46H18V12Z") + _area("M8 12V56H56V12H46V46H18V12Z", SOLID, 0.6),
    "draft": _line("M18 10L8 54H56L46 10Z") + _line("M18 10V54", DIM, 3, "6 6") + _line("M46 10L56 54", SOLID, 7),
    "press_pull": _area("M8 38H56V54H8Z", SOLID) + _line("M8 38H56V54H8Z") + _line("M22 30V8M15 15L22 8L29 15M42 8V30M35 23L42 30L49 23"),
    "cube": _box(32, 8, 23, LIGHT, SOLID),
    "cylinder": _area("M12 18V46A20 8 0 0 0 52 46V18Z", SOLID, 0.45) + _line("M12 18V46A20 8 0 0 0 52 46V18M12 18A20 8 0 0 0 52 18A20 8 0 0 0 12 18"),
    "sphere": '<circle cx="32" cy="32" r="23" fill="%s" fill-opacity="0.45"/>' % SOLID + _circle(32, 32, 23) + _line("M9 32A23 8 0 0 0 55 32", LIGHT, 3),
    "combine": '<circle cx="24" cy="32" r="16" fill="%s" fill-opacity="0.6"/>' % SOLID + _circle(24, 32, 16) + _circle(40, 32, 16),
    "mirror": _line("M32 6V58", DIM, 3, "8 6") + _area("M24 18V46H8V26Z", SOLID) + _line("M40 18V46H56V26Z"),
    "pattern_rectangular": _area("M8 8H24V24H8Z", SOLID) + _line("M8 8H24V24H8ZM40 8H56V24H40ZM8 40H24V56H8ZM40 40H56V56H40Z"),
    "pattern_circular": _circle(32, 32, 20, DIM, 3) + _dots(LIGHT, (49.3, 22), (49.3, 42), (32, 52), (14.7, 42), (14.7, 22)) + '<circle cx="32" cy="12" r="8" fill="%s"/>' % SOLID,
    "move": _line("M32 6V58M6 32H58M25 13L32 6L39 13M25 51L32 58L39 51M13 25L6 32L13 39M51 25L58 32L51 39", SOLID),
    "scale": _line("M8 34H30V56H8Z", SOLID) + _line("M8 22V8H56V56H42", LIGHT, 4, "7 7") + _line("M36 28L48 16M38 16H48V26"),
    "split": _area("M10 12H28V52H10Z", SOLID, 0.6) + _line("M10 12H28V52H10ZM36 12H54V52H36Z") + _line("M32 4V60", BAD, 3, "7 5"),
    "offset_face": _line("M8 56L20 44H56L44 56Z") + _area("M8 28L20 16H56L44 28Z", SOLID) + _line("M32 40V32M26 36L32 30L38 36", DIM),
    "thread": _line("M20 8V56M44 8V56", DIM) + _line("M16 18L48 12M16 30L48 24M16 42L48 36M16 54L48 48", SOLID, 5),
    "plane": _line("M8 48L22 32H58L44 48Z", DIM) + _area("M8 28L22 12H58L44 28Z", SOLID, 0.7) + _line("M8 28L22 12H58L44 28Z"),
    "axis": _box(28, 18, 18, DIM) + _line("M46 4V60", SOLID, 4, "12 6"),
    "joint": _circle(20, 44, 12) + _circle(44, 20, 12, SOLID) + _line("M27 37L37 27"),
    "component": _box(32, 6, 13, SOLID) + _box(18, 31, 12) + _box(46, 31, 12),
}

COMMANDS = tuple(
    Command(*row)
    for row in (
        # Edition, window
        ("edit.undo", "Annuler", "undo"),
        ("edit.redo", "Rétablir", "redo"),
        ("edit.repeat", "Répéter", "repeat"),
        ("file.save", "Enregistrer", "save"),
        ("ui.palette", "Rechercher", "search"),
        ("ui.dialog_ok", "Valider", "ok"),
        (ESCAPE, "Échap", "escape"),
        ("parameters.change", "Paramètres", "parameters"),
        ("timeline.delete", "Supprimer", "delete"),
        ("select.clear", "Désélect.", "deselect"),
        ("ui.toggle_visibility", "Masquer", "visibility"),
        ("appearance.assign", "Apparence", "appearance"),
        # Views, inspection
        ("view.fit", "Ajuster", "fit"),
        ("view.home", "Accueil", "home"),
        ("view.isometric", "Iso", "isometric"),
        ("view.top", "Dessus", "top"),
        ("view.front", "Face", "front"),
        ("view.right", "Droite", "right"),
        ("view.normal_to", "Normale", "normal"),
        ("view.grid", "Grille", "grid"),
        ("view.perspective", "Perspective", "perspective"),
        ("view.wireframe", "Filaire", "wireframe"),
        ("inspect.measure", "Mesurer", "measure"),
        ("inspect.section", "Coupe", "section"),
        # Sketch
        ("sketch.create", "Esquisse", "sketch"),
        ("sketch.finish", "Terminer", "finish"),
        ("sketch.line", "Ligne", "line"),
        ("sketch.rectangle.two_point", "Rectangle", "rectangle"),
        ("sketch.rectangle.center", "Rect. centré", "rectangle_center"),
        ("sketch.circle.center", "Cercle", "circle"),
        ("sketch.arc.three_point", "Arc", "arc"),
        ("sketch.polygon.inscribed", "Polygone", "polygon"),
        ("sketch.slot.center_to_center", "Rainure", "slot"),
        ("sketch.spline.fit_point", "Spline", "spline"),
        ("sketch.point", "Point", "point"),
        ("sketch.text", "Texte", "text"),
        ("sketch.dimension", "Cote", "dimension"),
        ("sketch.construction", "Constr.", "construction"),
        ("sketch.trim", "Couper", "trim"),
        ("sketch.extend", "Prolonger", "extend"),
        ("sketch.offset", "Décaler", "offset"),
        ("sketch.fillet", "Congé 2D", "sketch_fillet"),
        ("sketch.mirror", "Miroir 2D", "sketch_mirror"),
        ("sketch.project", "Projeter", "project"),
        # Constraints
        ("sketch.constraint.horizontal_vertical", "Horiz./Vert.", "horizontal_vertical"),
        ("sketch.constraint.coincident", "Coïncident", "coincident"),
        ("sketch.constraint.tangent", "Tangent", "tangent"),
        ("sketch.constraint.equal", "Égal", "equal"),
        ("sketch.constraint.parallel", "Parallèle", "parallel"),
        ("sketch.constraint.perpendicular", "Perpend.", "perpendicular"),
        ("sketch.constraint.concentric", "Concentr.", "concentric"),
        ("sketch.constraint.symmetry", "Symétrie", "symmetry"),
        ("sketch.constraint.midpoint", "Milieu", "midpoint"),
        ("sketch.constraint.fix", "Fixer", "fix"),
        # Solids
        ("solid.extrude", "Extrusion", "extrude"),
        ("solid.revolve", "Révolution", "revolve"),
        ("solid.sweep", "Balayage", "sweep"),
        ("solid.loft", "Lissage", "loft"),
        ("solid.hole", "Perçage", "hole"),
        ("solid.fillet", "Congé", "fillet"),
        ("solid.chamfer", "Chanfrein", "chamfer"),
        ("solid.shell", "Coque", "shell"),
        ("solid.draft", "Dépouille", "draft"),
        ("solid.press_pull", "Pousser/tirer", "press_pull"),
        ("solid.box", "Boîte", "cube"),
        ("solid.cylinder", "Cylindre", "cylinder"),
        ("solid.sphere", "Sphère", "sphere"),
        ("solid.combine", "Combiner", "combine"),
        ("solid.mirror", "Miroir", "mirror"),
        ("solid.pattern.rectangular", "Réseau rect.", "pattern_rectangular"),
        ("solid.pattern.circular", "Réseau circ.", "pattern_circular"),
        ("solid.move", "Déplacer", "move"),
        ("solid.scale", "Échelle", "scale"),
        ("solid.split_body", "Scinder", "split"),
        ("solid.offset_face", "Décaler face", "offset_face"),
        ("solid.thread", "Filetage", "thread"),
        ("construct.plane.offset", "Plan décalé", "plane"),
        ("construct.axis.edge", "Axe", "axis"),
        ("joint.create", "Liaison", "joint"),
        ("component.create", "Composant", "component"),
    )
)


def icon_svg(name):
    """The drawing `name` as a standalone SVG, in bytes."""
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64">%s</svg>' % DRAWINGS[name]
    ).encode("ascii")
