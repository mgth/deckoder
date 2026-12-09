# Deckoder

Pilote un Stream Deck sans le logiciel d'Elgato, à partir de profils en TOML
organisés en calques. Successeur en Rust d'Automation (C#).

Architecture visée : un démon (`deckoderd`) qui possède le deck, un éditeur egui
qui lui parle, et des comportements écrits en Luau. Cette première étape livre
le socle, sans éditeur ni scripts : modèle, compositeur de calques, rendu,
accès au device et démon avec rechargement à chaud.

## Démarrer

```bash
cargo build --release
cp -r examples/profile ~/.config/deckoder
./target/release/deckoderd            # pilote le deck, recharge le profil à chaud
./target/release/deckoderd check      # liste les problèmes du profil
./target/release/deckoderd snapshot -o deck.png --press 4,2   # rendu sans device
```

`-p <dossier>` choisit un autre profil. `RUST_LOG=debug` donne plus de détails.
L'accès USB demande une règle udev pour le vendeur `0fd9` (OpenDeck en installe une).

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
| `deckoderd` | le démon |

## Pas encore là

- Mettre au premier plan une fenêtre déjà ouverte (`single`, `toggle`) : il
  faut le backend KDE. Pour l'instant, Deckoder n'ouvre simplement pas de
  seconde instance.
- Frappes clavier, audio, règles de focus d'application (`LinkLayer`).
- Scripts Luau (horloge, chrono…), éditeur egui, LUT et ClearType.
