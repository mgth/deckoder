# Deckoder

Pilote un Stream Deck sans le logiciel d'Elgato, à partir de profils en TOML
organisés en calques. Successeur en Rust d'Automation (C#).

Un démon (`deckoderd`) possède le deck. Un éditeur egui (`deckoder`) modifie
les profils et peut piloter le démon. Les comportements écrits en Luau
viendront à l'étape 3. Déjà là : modèle, compositeur de calques, rendu, accès
au device, démon avec rechargement à chaud, éditeur et liaison éditeur–démon.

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
- **Test** : un clic appuie sur la touche. Si `deckoderd` tourne, l'appui passe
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

## Profil

```text
deck.toml            luminosité, pile de départ, groupes exclusifs, style par défaut
layers/<Nom>.toml    un calque par fichier ; le nom du fichier est le nom du calque
icons/               fichiers référencés par les calques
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
| `launch` | `program`, `args`, `mode` (`multiple`, `single`, `toggle`), `working_dir` | lance un programme |
| `open` | `target` | ouvre une URL ou un fichier avec `xdg-open` |
| `layer` | `op` (`show`, `hide`, `toggle`), `layer` | change la visibilité d'un calque |
| `unstack_to` | `layer`, `included` | cache tout ce qui est au-dessus de `layer` |
| `sequence` | `actions` | enchaîne plusieurs actions |

### Calques

Pour chaque touche, le compositeur parcourt les calques visibles du haut vers le
bas et s'arrête au premier qui a un bouton ou une zone `fill` à cet endroit.
`show` amène le calque en haut de la pile et cache les autres calques de ses
groupes exclusifs (`[groups]` dans `deck.toml`).

## Crates

| Crate | Rôle |
|---|---|
| `deckoder-model` | profil, calques, boutons, actions, compositeur |
| `deckoder-render` | rendu des touches (resvg, thème d'icônes, texte, coins arrondis) |
| `deckoder-device` | Stream Deck (elgato-streamdeck), branchement à chaud |
| `deckoder-platform` | lancement de programmes, icônes des fichiers .desktop |
| `deckoder-engine` | actions, pile de calques, images à mettre à jour |
| `deckoder-ipc` | socket Unix entre le démon et l'éditeur |
| `deckoderd` | le démon |
| `deckoder-editor` | l'éditeur (`deckoder`) |

## Pas encore là

- Mettre au premier plan une fenêtre déjà ouverte (`single`, `toggle`) : il
  faut le backend KDE. Pour l'instant, Deckoder n'ouvre simplement pas de
  seconde instance.
- Frappes clavier, audio, règles de focus d'application (`LinkLayer`).
- Scripts Luau (horloge, chrono…), types de boutons définis en script, LUT et ClearType.
- Éditer les actions `sequence` dans l'éditeur (affichées, à modifier dans le fichier).
