# Applications connectées

Une application (FreeCAD, Blender…) peut se relier à `deckoderd` par un petit
greffon qui tourne en elle. Le greffon dit au démon ce que l'utilisateur est en
train de faire (son **contexte**) et quelles **commandes** valent la peine
d'être montrées ; le démon lui envoie les commandes que les touches lancent.

Le deck s'en sert de trois façons :

- un calque à `context` s'affiche tant que l'application qui a le focus est dans
  l'état décrit (atelier Sketcher, esquisse en cours d'édition…) ;
- l'action `app` lance une commande de l'application, et la touche prend
  l'icône de la commande ;
- les scripts lisent le contexte et les commandes (`app.context()`,
  `app.commands()`) et en lancent (`app.invoke()`).

Le protocole ne permet pas d'exécuter du code arbitraire : le greffon n'expose
que des commandes nommées, qu'il exécute lui-même.

Greffons fournis : [Firefox et Thunderbird](firefox-thunderbird.md).

## Côté profil

### Calques

```toml
# layers/Esquisse.toml
context = { app = "freecad", edit = true }
fill = ["4,1-4,8"]

[buttons."4,1"]
action = { type = "app", app = "freecad", command = "Sketcher_CreateLine" }
```

Le calque s'affiche quand **toutes** les conditions de `context` sont remplies
par le contexte de l'application connectée dont la fenêtre a le focus, et se
cache quand elles cessent de l'être (sauf s'il était déjà affiché avant). Avec
`focus` en plus, il faut aussi que la fenêtre active corresponde.

| Condition | Remplie quand |
|---|---|
| `app = "freecad"` | l'application est FreeCAD (`app` est toujours présent) |
| `workbench = "SketcherWorkbench"` | la valeur est égale (les nombres se comparent en nombres) |
| `workbench = ["A", "B"]` | l'une des valeurs convient |
| `edit = true` | `edit` est présent, quelle que soit sa valeur (ni `false`, ni `0`, ni `""`, ni `[]`) |
| `edit = false` | `edit` est absent, ou vide |
| `selection = "Edge"` | `selection` est une liste qui contient `"Edge"` (ou vaut `"Edge"`) |
| `selection = []` | `selection` est absent, ou vide (rien de sélectionné) |

Le calque le plus précis (celui qui a le plus de conditions, `focus` comptant
pour une) reste au-dessus des autres calques suivis, même quand un calque plus
large s'affiche après lui. À nombre égal, une condition de contexte l'emporte
sur `focus` : `context = { edit = true }` passe devant `focus = ["freecad"]`.
À égalité complète, le dernier dans l'ordre alphabétique des noms passe
au-dessus.

Un calque que vous cachez pendant qu'il correspond reste caché tant qu'il
correspond, même si le contexte de l'application change. Il revient la
prochaine fois qu'il se met à correspondre.

Dans l'éditeur, le champ **Contexte** du calque prend une condition par ligne ;
« Reprendre le contexte de… » le remplit avec l'état actuel d'une application
connectée, à élaguer ensuite. La section **Applications** du panneau des
calques montre les applications connectées et leur contexte en direct.

### Action `app`

| Champ | |
|---|---|
| `app` | nom de l'application (`freecad`) |
| `command` | identifiant de la commande (`Std_ViewFitAll`) |
| `args` | facultatif : table d'arguments, si l'application en attend |

La commande va à l'instance de l'application qui a le focus, sinon à la
dernière connectée. Si l'application n'est pas connectée, rien ne se passe
(le journal du démon le dit). Une touche sans `icon` prend l'icône de la
commande, dès que l'application l'a envoyée une fois. Comme les autres
actions qui agissent hors du deck, elle ne fait rien tant que la session est
verrouillée.

### Scripts

| `app` | |
|---|---|
| `app.context()` | contexte de l'application connectée qui a le focus (`app` : son nom), ou `nil` |
| `app.commands()` | ses commandes : `id`, `label`, `tooltip`, `icon`, `enabled`, `checked` |
| `app.command(id)` | une de ses commandes, ou `nil` |
| `app.invoke(id, args?)` | lance une de ses commandes ; erreur si aucune application connectée n'a le focus |

Les touches à script sont redessinées (`tick`) quand le contexte ou les
commandes de l'application qui a le focus changent.

SolidCraft a déjà son pont, avec des calques d'exemple : voir
[solidcraft.md](solidcraft.md).

## Protocole (version 1)

Le greffon se connecte au socket Unix `$XDG_RUNTIME_DIR/deckoder/apps/apps.sock`
(dossier accessible au seul utilisateur, socket en `0600`). Ce dossier `apps`
ne contient que lui : le socket de l'éditeur et le verrou du démon restent
un niveau au-dessus. Chaque message est
un objet JSON sur une ligne, terminée par `\n` ; une ligne fait 4 Mio au plus.

Le démon connaît le processus du greffon par le socket lui-même
(`SO_PEERCRED`) : c'est ainsi qu'il sait quelle fenêtre appartient à quelle
connexion. Un greffon qui tourne dans un programme lancé par l'application
elle-même (« native messaging ») le dit avec `child` : la fenêtre est alors
celle de son processus parent. Si le processus n'est pas celui de la fenêtre
active, le démon se rabat sur le nom : `freecad` correspond à la classe de fenêtre `org.freecad.FreeCAD`.

### Du greffon au démon

| `type` | Champs | |
|---|---|---|
| `hello` | `app`, `protocol` (1), `version` et `child` (facultatifs) | en premier ; `app` : minuscules, chiffres, `-`, `_` (32 au plus) ; `child` : `true` si l'application a lancé le greffon |
| `context` | `context` : objet | l'état actuel, **en entier** : remplace le précédent |
| `commands` | `commands` : liste | les commandes à proposer maintenant, en entier |
| `icon` | `id`, `format` (`png` ou `svg`), `data` (base64) | une image que les commandes désignent par son `id` (1 Mio au plus) |

Une commande : `id` (obligatoire), `label`, `tooltip`, `icon` (un `id`
d'icône), `enabled` (vrai par défaut), `checked` (pour une commande qui
bascule). Les valeurs du contexte sont des booléens, des nombres, des textes
ou des listes de ceux-ci.

```json
{"type":"hello","app":"freecad","protocol":1,"version":"1.1"}
{"type":"icon","id":"Sketcher_CreateLine","format":"svg","data":"PHN2Zy…"}
{"type":"commands","commands":[{"id":"Sketcher_CreateLine","label":"Ligne","icon":"Sketcher_CreateLine"}]}
{"type":"context","context":{"workbench":"SketcherWorkbench","edit":"Sketch001","selection":["Edge"]}}
```

Une valeur `null` (le `None` de Python), dans le contexte comme dans les champs
d'une commande, vaut une clé absente : `"edit": null` équivaut à ne pas écrire
`edit`.

### Du démon au greffon

| `type` | Champs | |
|---|---|---|
| `welcome` | `protocol` | le `hello` est accepté |
| `invoke` | `command`, `args` (facultatif) | lancer une commande |
| `error` | `message` | un message refusé ; la connexion se ferme si c'est le `hello` |

### Conseils pour un greffon

- Envoyer les icônes avant les commandes qui s'en servent ; chaque icône une
  seule fois (le démon les garde dans `~/.cache/deckoder/apps/<app>/`). Une
  icône renvoyée sous le même `id` remplace la précédente ; une connexion en a
  4096 au plus.
  Un SVG doit être autonome : comme pour l'icône d'un site, ses images ne
  viennent que d'URL `data:` qu'il contient, jamais d'un fichier, et seules les
  16 premières sont dessinées. Il est refusé s'il est compressé (SVGZ), s'il
  prend plus d'une seconde à dessiner, ou s'il contient :
  - plus de 2048 éléments, chaque `<use>`, masque, découpe, filtre et motif
    comptant pour ce qu'il désigne, plus de 256 imbriqués, ou un élément qui se
    contient lui-même ;
  - des marqueurs (`marker-end`…), une forme peinte par un motif (`pattern`), un
    filtre de plus de 8 étapes, ou un masque, une découpe ou un filtre qui vaut
    `inherit` ;
  - de quoi demander plus de 256 Mio (filtres, masques et découpes enchaînés,
    imbriqués ou très inclinés, textes longs, milliers de pointillés), ou un
    trait de plus de 30 000 pixels une fois dessiné, `stroke-width` compris, et
    ses pointes si `stroke-linejoin` vaut `miter-clip`, ou une forme de plus de
    cent millions ;
  - un élément dont les attributs et les styles, hors `d`, `points`, `href` et
    `data-…`, dépassent 16 Kio, ou 512 octets pour une police (`font-family`) ;
  - plus de 4096 règles de style, un sélecteur de plus de trois éléments
    (`a b c d`), ou des milliers de sélecteurs pour les mêmes déclarations ;
  - un nombre qui peut atteindre 10⁹ dans un tracé, une taille ou un rayon, ou
    100 000 dans `font-size` ou `stroke-width`, cent fois moins avec une unité
    (`mm`, `in`…), un pourcentage comptant pour sa part du `viewBox` ; s'il a des traits, et des courbes dont une coordonnée
    atteint le million, un `stroke-width` de 100 ou plus (1 avec une unité), ou
    de longs tracés ;
  - un rayon, un `stroke-width`, ou la taille d'un `<svg>` intérieur, d'un
    `<symbol>` ou d'un `<use>`, en `em`, en `ex` ou de plus de 100 % ;
  - des entités XML qui l'allongent de plus d'un Mio ou se citent entre elles.
- N'envoyer le contexte et les commandes que lorsqu'ils changent, et les
  regrouper (par exemple une fois par passage de la boucle d'événements) : une
  sélection qui change dix fois de suite ne mérite qu'un message.
- Exécuter les commandes reçues dans le fil principal de l'application, jamais
  dans celui qui lit le socket : FreeCAD et Blender ne supportent pas d'être
  manipulés depuis un autre fil.
- Se reconnecter de temps en temps quand le démon n'est pas là, et tout
  renvoyer après une reconnexion.
- Une application en Flatpak n'atteint le socket qu'avec
  `--filesystem=xdg-run/deckoder/apps`. N'ouvrez pas tout
  `xdg-run/deckoder` : l'application pourrait alors parler au démon comme
  l'éditeur, et appuyer sur n'importe quelle touche du profil.

## Client Python

[`bridges/python/deckoder_bridge.py`](../bridges/python/deckoder_bridge.py)
implémente le protocole avec la seule bibliothèque standard, pour le Python
qu'embarquent FreeCAD ou Blender. Il ne crée pas de fil et ne bloque jamais :
l'application appelle `poll()` quand le socket est lisible, et aussi quand il
accepte l'écriture tant que `wants_write()` est vrai ; elle appelle `connect()`
de temps en temps tant que le démon est absent. Il garde ce qu'il a envoyé et
le renvoie après une reconnexion. Le [greffon FreeCAD](freecad.md) s'en sert.

```python
from deckoder_bridge import Bridge

bridge = Bridge("freecad", on_invoke=lambda command, args: run(command), version="1.1")
bridge.connect()
bridge.send_icon("line", "svg", svg_bytes)
bridge.set_commands([{"id": "Sketcher_CreateLine", "label": "Ligne", "icon": "line"}])
bridge.set_context({"workbench": "SketcherWorkbench"})
# quand bridge.fileno() est lisible (QSocketNotifier…), ou accepte l'écriture
# alors que bridge.wants_write() est vrai :
bridge.poll()
```

`python3 bridges/python/deckoder_bridge.py demo` connecte une application de
démonstration, `demo`, dont le contexte change toutes les 3 secondes et qui
propose deux commandes, `demo.hello` et `demo.toggle`. Sa fenêtre n'est pas la
sienne (c'est celle du terminal) : ses calques à `context` ne s'afficheront
pas, mais un calque affiché à la main peut lancer ses commandes :

```toml
[buttons."1,1"]
action = { type = "app", app = "demo", command = "demo.hello" }
```
