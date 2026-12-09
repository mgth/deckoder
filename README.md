# Deckoder

Pilote un Stream Deck sans le logiciel d'Elgato, à partir de profils en TOML
organisés en calques. Successeur en Rust d'Automation (C#).

Un démon (`deckoderd`) possède le deck. Un éditeur egui (`deckoder`) modifie
les profils et peut piloter le démon. Les touches peuvent être animées par des
scripts Luau, modifiés en direct dans l'éditeur.

## Démarrer

```bash
cargo build --release
cp -r examples/profile ~/.config/deckoder
./target/release/deckoderd            # pilote le deck, recharge le profil à chaud
./target/release/deckoderd check      # liste les problèmes du profil
./target/release/deckoderd snapshot -o deck.png --press 4,2   # rendu sans device
./target/release/deckoder             # l'éditeur
```

`-p <dossier>` choisit un autre profil. `RUST_LOG=debug` donne plus de détails.
L'accès USB demande une règle udev pour le vendeur `0fd9` (OpenDeck en installe une).

Pour lancer l'éditeur depuis le menu de KDE, avec son icône :

```bash
cargo install --locked --path crates/deckoder-editor   # ~/.cargo/bin/deckoder
install -Dm644 assets/deckoder.svg ~/.local/share/icons/hicolor/scalable/apps/deckoder.svg
install -Dm644 assets/deckoder.desktop ~/.local/share/applications/deckoder.desktop
```

## Éditeur

`deckoder [-p <dossier>]` ouvre le profil (par défaut `~/.config/deckoder`). Un
dossier qui n'existe pas donne un profil neuf, créé au premier enregistrement.

- **Calques** (à gauche) : la pile, du haut vers le bas. La case rend un calque
  visible dans l'aperçu ; un clic sur le nom le choisit pour l'édition. En
  dessous : visible au démarrage, couleur des cases remplies, groupes exclusifs.
- **Grille** : les touches des autres calques sont grisées. Clic pour
  sélectionner, double-clic ou Entrée pour créer un bouton, glisser pour
  déplacer (ou échanger), clic droit pour copier, coller, couvrir une case ou
  une ligne. Déposer un `.desktop`, un programme ou un fichier crée un bouton ;
  déposer une image en fait l'icône (copiée dans `icons/`).
- **Inspecteur** (à droite) : apparence, action et mise en avant du bouton
  choisi, ou les réglages du deck quand rien n'est sélectionné.
- **Code** : « Modifier le code » ouvre le script de la touche en bas de la
  fenêtre. L'aperçu exécute le texte pendant la frappe ; les erreurs sont
  surlignées et la touche fautive porte un triangle rouge. `print` écrit dans
  la console du panneau.
- **Test** : un clic appuie sur la touche (appui et relâchement séparés). Si `deckoderd` tourne, l'appui passe
  par lui et agit vraiment ; sinon l'éditeur simule (les calques changent, rien
  n'est lancé).

Ctrl+S enregistre, Ctrl+Z / Ctrl+Maj+Z annulent et rétablissent. Seuls les
fichiers modifiés sont réécrits, et leurs commentaires sont conservés. Le démon
recharge le profil dès l'enregistrement. Si un fichier change sur le disque
pendant l'édition, l'éditeur le relit, ou demande quoi faire s'il y a des
modifications non enregistrées.

`deckoderd run --no-device` ne touche pas au Stream Deck : le mode Test de
l'éditeur devient alors un deck virtuel. L'éditeur et le démon se parlent par
`$XDG_RUNTIME_DIR/deckoder/deckoderd.sock` (JSON, une ligne par message,
accessible au seul utilisateur).

## Scripts

Un script est un fichier `scripts/<nom>.luau` du profil ; un bouton l'utilise
avec `script = "<nom>"` et lui passe des `params`. Le script renvoie une table
de fonctions qui reçoivent la touche, `key` :

```lua
-- scripts/compteur.luau
return {
    every = 1,                      -- secondes entre deux tick (facultatif)
    init = function(key) key.state.n = key.state.n or 0 end,
    press = function(key) key.state.n += key.params.pas or 1 end,
    release = function(key) end,
    tick = function(key, dt)        -- dessine la touche
        key.text = key.params.titre .. "\n" .. key.state.n
    end,
}
```

```toml
[buttons."1,5"]
script = "compteur"
params = { titre = "Cafés", pas = 1 }
```

`tick` est appelé après `init`, après chaque appui ou relâchement, quand les
calques visibles changent, et toutes les `every` secondes.

| Côté touche | |
|---|---|
| `key.text`, `key.icon`, `key.background`, `key.text_color`, `key.icon_scale`, `key.text_size`, `key.bold`, `key.text_position` | apparence, par-dessus celle du bouton |
| `key.every` | intervalle propre à la touche ; `nil` arrête les tick |
| `key.state` | données de la touche, conservées quand le script est modifié |
| `key.params`, `key.pos`, `key.layer` | paramètres du bouton, position, calque |

| `deck` | |
|---|---|
| `deck.show(c)`, `deck.hide(c)`, `deck.toggle(c)` | visibilité d'un calque |
| `deck.back_to(c)` | cache les calques au-dessus de `c` |
| `deck.visible(c)` | vrai si `c` est visible |
| `deck.launch(prog, {args…})`, `deck.open(url)` | lance un programme, ouvre une URL |
| `deck.keys("ctrl+c")`, `deck.type("texte")` | raccourci clavier, texte tapé |
| `deck.volume(dev?)` | niveau (1.0 = 100 %) et coupure de `"output"` (défaut) ou `"input"` |
| `deck.set_volume("+5%", dev?)` | change le volume, comme l'action `volume` |
| `deck.window()` | fenêtre active : `class`, `desktop_file`, `title`, `pid`, ou `nil` |
| `deck.now()` | secondes écoulées, à virgule |

La bibliothèque standard de Luau est disponible (`string`, `math`, `table`,
`os.date`, `os.time`…), sans accès aux fichiers. Chaque script a ses propres
variables globales. Un appel qui dure plus de 250 ms est interrompu, et la
mémoire de l'ensemble est plafonnée à 64 Mio : un script fautif marque sa
touche en erreur sans bloquer le deck. Le démon recharge un script modifié sans
perdre `key.state`.

Les scripts sont relancés (`tick`) quand la fenêtre active change.

Exemples dans `examples/profile/scripts` : `horloge`, `chrono` (appui long :
remise à zéro), `compteur`, `volume` (appui : couper, appui long : niveau fixe).

### Types de boutons

Un script qui déclare une table `button` devient un type de bouton : l'éditeur
le propose quand on sélectionne une case vide, et remplace la liste brute des
paramètres par un formulaire.

```lua
return {
    button = {
        label = "Site web",
        description = "Ouvre une adresse dans le navigateur",
        params = {
            { name = "url", kind = "text", label = "Adresse" },
            { name = "titre", kind = "text?" },                       -- ? : facultatif
            { name = "icone", kind = "icon", default = "internet-web-browser" },
        },
    },
    tick = function(key) key.icon = key.params.icone; key.text = key.params.titre end,
    press = function(key) deck.open(key.params.url) end,
}
```

Les `kind` : `text`, `number`, `bool`, `icon`, `layer`, `color`, `keys`,
`program`. `key.params` reçoit les valeurs par défaut que le bouton ne fixe pas ;
un paramètre obligatoire absent met la touche en erreur. Exemples : `site`
(Net, 2,7) et `raccourci` (Dev, 2,6).

### Calques générés

`layers/<Nom>.luau` à la place de `layers/<Nom>.toml` : le script décrit le
calque, avec des boucles ou à partir des fichiers d'un dossier. Il tourne au
chargement du profil (et à chaque frappe quand on le modifie dans l'éditeur),
dans un bac à sable à part.

```lua
local buttons = {}
for c = 1, layer.cols do
    buttons[pos(2, c)] = { text = tostring(c), action = { type = "type", text = tostring(c % 10) } }
end
return { fill = { "2,1-2," .. layer.cols }, buttons = buttons }
```

`pos(ligne, colonne)` donne la clé `"ligne,colonne"`, `layer` vaut `name`,
`rows`, `cols`, et `fs.list(dossier)` / `fs.exists(chemin)` lisent le profil
(chemins relatifs, sans `..`). Les boutons ont les mêmes champs que dans un
fichier TOML, `script` et `params` compris. L'éditeur affiche un calque généré
en lecture seule ; « Convertir en calque écrit » le fige en TOML (le script est
gardé en `<Nom>.luau.bak` à l'enregistrement). Exemple : `Pavé`, un pavé
numérique ouvert par la touche 1,1 de Main.

## Profil

```text
deck.toml            luminosité, pile de départ, groupes exclusifs, style par défaut,
                     luminosité au verrouillage, disposition du clavier
layers/<Nom>.toml    un calque par fichier ; le nom du fichier est le nom du calque
layers/<Nom>.luau    un calque généré par script
scripts/<nom>.luau   scripts des touches animées
icons/               fichiers référencés par les calques
color/               LUT de calibration de l'écran du deck
```

Les positions s'écrivent `"ligne,colonne"`, numérotées à partir de 1, comme
dans Automation. Une zone s'écrit `"1,1-3,8"`.

```toml
# layers/Dev.toml
fill = ["2,1-2,8"]          # cache la ligne 2 des calques du dessous

[buttons."2,1"]
text = "LBM"                # icône déduite du programme (fichier .desktop)
action = { type = "launch", program = "code", args = ["~/dev/lbm"] }
```

### Apparence

`background`, `icon` (chemin SVG/PNG/JPEG relatif au profil, ou nom d'icône du
thème), `icon_scale`, `text` (`\n` pour plusieurs lignes), `text_position`
(`top`, `center`, `bottom`), `text_color`, `text_size`, `bold`.
`active = { when = "Dev", … }` change l'apparence tant que le calque `Dev` est visible.

### Actions

| `type` | Champs | Effet |
|---|---|---|
| `launch` | `program`, `args`, `mode` (`multiple`, `single`, `toggle`), `working_dir` | lance un programme ; `single` met sa fenêtre au premier plan s'il tourne déjà, `toggle` la réduit si elle est déjà devant |
| `open` | `target` | ouvre une URL ou un fichier avec `xdg-open` |
| `layer` | `op` (`show`, `hide`, `toggle`), `layer` | change la visibilité d'un calque |
| `unstack_to` | `layer`, `included` | cache tout ce qui est au-dessus de `layer` |
| `keys` | `keys` | raccourcis séparés par des espaces : `"ctrl+shift+t"`, `"ctrl+k ctrl+c"`, `"XF86AudioPlay"` |
| `type` | `text` | tape un texte |
| `volume` | `change` (`"+5%"`, `"-5%"`, `"50%"`, `"mute"`, `"unmute"`, `"toggle_mute"`), `device` (`output`, `input`) | volume par défaut (PipeWire) |
| `sequence` | `actions` | enchaîne plusieurs actions |

Les touches se nomment comme dans XKB (`a`, `F5`, `Return`, `Escape`, `Delete`,
`Prior`, `XF86AudioMute`…), avec les modificateurs `ctrl`, `shift`, `alt`,
`altgr`, `super`. Elles suivent la disposition du clavier : `ctrl+z` appuie sur
la touche qui tape « z », même en AZERTY. Un texte ne peut contenir que des
caractères accessibles sans touche morte (`é` oui, `ê` non en AZERTY).

### Calques

Pour chaque touche, le compositeur parcourt les calques visibles du haut vers le
bas et s'arrête au premier qui a un bouton ou une zone `fill` à cet endroit.
`show` amène le calque en haut de la pile et cache les autres calques de ses
groupes exclusifs (`[groups]` dans `deck.toml`).

`focus = ["code-oss", "kate"]` affiche le calque tant qu'une fenêtre de ces
applications a le focus, et le cache quand elle le perd (sauf s'il était déjà
affiché avant). Les noms sont des classes de fenêtre ou des entrées de bureau ;
`kate` vaut aussi pour `org.kde.kate`.

### Couleurs de l'écran

Comme Automation, le démon peut corriger les couleurs pour l'écran du deck :
une LUT 3D (`.cube`, par exemple issue d'une calibration ArgyllCMS) appliquée
au rendu suréchantillonné ×3, puis un rendu sous-pixel (« ClearType ») qui
prélève chaque couleur à l'endroit de son sous-pixel.

```toml
[render]
lut = "color/streamdeck-xl.cube"   # relatif au profil
[render.cleartype]
blur = 1.0                         # flou du motif, en pixels ×3
# kernel = "color/motif.png"       # motif ×3 ; par défaut, celui du XL
```

L'éditeur garde un aperçu en couleurs d'écran de PC ; `deckoderd snapshot
--device-colors` montre le rendu envoyé au deck. La LUT d'exemple est la
calibration d'Automation, mesurée avec le ClearType : les deux vont ensemble
(sans la LUT, le motif du XL tire le blanc vers le jaune).

## Bureau KDE

Sous Plasma 6 (Wayland), le démon :

- charge dans KWin un petit script (`deckoder-focus`) qui lui signale la
  fenêtre active par D-Bus (service `org.deckoder.Deckoderd`), et des scripts
  ponctuels pour mettre une fenêtre au premier plan ; ils sont déchargés à
  l'arrêt du démon ;
- crée un clavier virtuel (`/dev/uinput`, il faut être dans le groupe `input`)
  au premier raccourci ; la disposition vient de `~/.config/kxkbrc`, sinon de
  la configuration X11 du système, ou de `[keyboard]` dans `deck.toml` :

  ```toml
  lock_brightness = 0          # luminosité pendant le verrouillage
  [keyboard]
  layout = "fr"
  variant = ""
  ```

- règle le volume avec `wpctl` (WirePlumber) ;
- suit le verrouillage de session (`org.freedesktop.ScreenSaver`) : deck à
  `lock_brightness`, touches inactives, et aucun script ne peut lancer, ouvrir
  ou taper quoi que ce soit tant que la session est verrouillée.

Sans KWin, `single` et `toggle` se contentent de ne pas lancer de seconde
instance.

## Crates

| Crate | Rôle |
|---|---|
| `deckoder-model` | profil, calques, boutons, actions, compositeur |
| `deckoder-render` | rendu des touches (resvg, thème d'icônes, texte, coins arrondis), LUT et ClearType |
| `deckoder-device` | Stream Deck (elgato-streamdeck), branchement à chaud |
| `deckoder-platform` | programmes, fenêtres (KWin), clavier virtuel (uinput, xkbcommon), volume (wpctl), verrouillage |
| `deckoder-script` | scripts Luau (mlua) : touches animées, API `deck`, types de boutons, calques générés |
| `deckoder-engine` | actions, pile de calques, scripts, images à mettre à jour |
| `deckoder-ipc` | socket Unix entre le démon et l'éditeur |
| `deckoderd` | le démon |
| `deckoder-editor` | l'éditeur (`deckoder`) |

## Pas encore là

- Fichier de définitions `.d.luau` de l'API pour l'autocomplétion de luau-lsp.
- Accès réseau depuis les scripts (l'exemple FreeCAD d'Automation passait par TCP).
- Éditer les actions `sequence` dans l'éditeur (affichées, à modifier dans le fichier).
