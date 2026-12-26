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
# Le menu de KDE ne voit pas ~/.cargo/bin : l'entrée reçoit le chemin complet.
mkdir -p ~/.local/share/applications
sed "s|^Exec=deckoder$|Exec=$HOME/.cargo/bin/deckoder|" assets/deckoder.desktop \
    > ~/.local/share/applications/deckoder.desktop
```

### Démarrage automatique

Le démon peut tourner en service utilisateur systemd, lancé avec la session
graphique et relancé s'il s'arrête sur une erreur :

```bash
cargo install --locked --path crates/deckoderd          # ~/.cargo/bin/deckoderd
install -Dm644 assets/deckoderd.service ~/.config/systemd/user/deckoderd.service
systemctl --user daemon-reload
systemctl --user enable --now deckoderd
journalctl --user -u deckoderd -f                       # son journal
```

Arrêter d'abord un démon lancé à la main : un seul peut tenir le deck. Les
programmes lancés par le deck reçoivent chacun leur scope systemd
(`app-deckoder-<programme>-….scope`), comme ceux du lanceur de KDE :
`systemctl --user restart deckoderd` ne les ferme pas.

## Éditeur

`deckoder [-p <dossier>]` ouvre le profil (par défaut `~/.config/deckoder`). Un
dossier qui n'existe pas donne un profil neuf, créé à la première modification.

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

Le profil s'enregistre tout seul une demi-seconde après chaque modification
(une saisie au clavier ne s'écrit qu'une fois), et le démon le recharge
aussitôt : le deck suit l'édition en direct. Ctrl+Z / Ctrl+Maj+Z annulent et
rétablissent sur 200 niveaux, et chaque pas est lui aussi enregistré : revenir
en arrière revient en arrière sur le disque. Le fichier d'un calque supprimé
est gardé de côté (`layers/<Nom>.toml.bak`, ou `.bak.1`… si le nom est pris),
et Ctrl+Z le remet en place avec ses commentaires ; un lien symbolique est
retiré, jamais suivi, et remis tel quel.
L'historique d'annulation vit le temps de la session de l'éditeur.

Seuls les fichiers modifiés sont réécrits, avec leurs commentaires et leurs
droits. Les scripts, eux, ne s'enregistrent qu'avec Ctrl+S (un script à
moitié tapé ne part pas au démon) ; un nouveau script, ou le script d'un
nouveau calque généré, est créé aussitôt à partir du modèle. Quitter, relire
le disque ou ouvrir un autre profil avec un script non enregistré demande quoi
faire. L'éditeur compare le disque à ce qu'il en connaît avant chaque écriture
et à chaque changement signalé, fichier par fichier (scripts, icônes et droits
compris) : un changement fait ailleurs est repris, avec les modifications en
cours s'il touche d'autres fichiers ; s'il touche un fichier que l'éditeur
doit écrire, ou si le profil ne se lit plus, l'enregistrement automatique
s'arrête et un bandeau demande quelle version garder. « Garder les miennes »
écrit aussitôt la version de l'éditeur de chacun de ces fichiers, sur le texte
qu'il avait lu (commentaires gardés), scripts non enregistrés compris, et met de côté (`.bak`) ceux dont l'éditeur n'a pas de
version ; un fichier qui n'a pas pu être écrit reste dans le bandeau.

`deckoderd run --no-device` ne touche pas au Stream Deck : le mode Test de
l'éditeur devient alors un deck virtuel. L'éditeur et le démon se parlent par
`$XDG_RUNTIME_DIR/deckoder/deckoderd.sock` (JSON, une ligne par message,
accessible au seul utilisateur).

### Langue

L'éditeur suit la langue du système : `LANGUAGE`, `LC_ALL`, `LC_MESSAGES`,
`LANG`, puis la langue et la région choisies dans KDE (`plasma-localerc`), puis
les préférences du système ; en anglais si aucune n'est traduite. La liste en
haut à droite (aussi sur l'écran d'erreur du profil) en impose une autre ; le
choix est gardé dans `~/.config/deckoder-editor/language`, hors du dossier de
profil. Les textes viennent de `crates/deckoder-i18n/locales/<langue>.json`
(anglais et français pour l'instant). Ajouter une langue : un fichier avec toutes
les clés de `en.json`, une entrée dans `LANGUAGES` et, au même rang, son
`include_str!` dans `SOURCES`. `mgth-i18n` charge les catalogues, cherche les textes
et remplace les `{paramètres}` en préservant les accolades présentes dans les
valeurs. Les tests vérifient que chaque catalogue a les clés et les `{paramètres}`
de l'anglais, et que les clés citées par `tr!` et `msg!` sont exactement celles de
`en.json`.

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

`init` est rappelé quand le script est modifié ou que les paramètres du bouton
changent : les champs posés par le script (`key.text`, `key.every`…) sont
effacés, `key.params`, `key.pos` et `key.layer` sont remis d'après le profil,
et `key.state` est conservé ; écrivez-le pour qu'il puisse repasser
(`key.state.n = key.state.n or 0`). Les réponses réseau attendues par
l'ancienne version ne viendront plus : `init` oublie ce que `key.state` en
garde (requête « en cours », réponse obtenue pour d'autres paramètres). Quand
un appui est interrompu (deck débranché, session verrouillée, éditeur
déconnecté, touche modifiée ou retirée pendant l'appui), la touche reçoit
`cancel` au lieu de `release`, pour oublier l'appui sans agir ; ce que
`cancel` demande au deck est ignoré et ses requêtes réseau ne partent pas.
Une touche modifiée pendant l'appui le reçoit de l'ancienne version, avant
`init` ; la nouvelle n'a ni l'appui ni son `release`, et l'appui suivant,
de n'importe quelle entrée, lui parvient. Une touche tenue, avec ou sans
script, appartient à l'entrée qui l'a enfoncée (deck ou éditeur) : l'appui
d'une autre entrée est ignoré jusqu'au relâchement (un lanceur ne part pas
deux fois), et un second appui de la même entrée sans relâchement entre les
deux annule le premier (`cancel`), même si un autre calque recouvre
maintenant la touche.

Une touche qui n'est pas affichée (calque caché, ou touche recouverte par un
autre calque) suit `every_hidden` au lieu de `every` : un autre intervalle, ou
`false` pour ne plus rien faire jusqu'à ce qu'elle réapparaisse ; elle fait
alors un `tick` aussitôt. Sans `every_hidden`, rien ne change. Comme `every`,
il se règle pour tout le script ou touche par touche (`key.every_hidden`).
`key.hidden` dit si la touche est cachée, par exemple pour espacer ses
requêtes au rythme de `every_hidden`.

`key.icon` accepte aussi du SVG écrit par le script (`"<svg …>…</svg>"`) : avec
`key.icon_scale = 1` et sans texte, il dessine toute la touche. Le script `pve`
s'en sert pour son voyant et ses barres.

| Côté touche | |
|---|---|
| `key.text`, `key.icon`, `key.background`, `key.text_color`, `key.icon_scale`, `key.text_size`, `key.bold`, `key.text_position` | apparence, par-dessus celle du bouton |
| `key.every` | intervalle propre à la touche ; `nil` arrête les tick |
| `key.state` | données de la touche, conservées quand le script est modifié |
| `key.params`, `key.pos`, `key.layer` | paramètres du bouton, position, calque |
| `key.hidden` | vrai si la touche n'est pas affichée |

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
| `deck.sleep_inhibitors()` | programmes qui empêchent la mise en veille, le premier d'abord (`app`, `reason`) : vide si elle est autorisée, `nil` si l'état est inconnu |
| `deck.now()` | secondes écoulées, à virgule |

`app.context()`, `app.commands()`, `app.command(id)` et `app.invoke(id, args?)`
lisent l'état de l'application connectée qui a le focus et lancent ses
commandes : voir [Applications connectées](#applications-connectées).

La bibliothèque standard de Luau est disponible (`string`, `math`, `table`,
`os.date`, `os.time`…), sans accès aux fichiers. Chaque script a ses propres
variables globales. Un appel qui dure plus de 250 ms est interrompu, et la
mémoire de l'ensemble est plafonnée à 64 Mio : un script fautif marque sa
touche en erreur sans bloquer le deck. Le démon recharge un script modifié sans
perdre `key.state`.

Les scripts sont relancés (`tick`) quand la fenêtre active change.

Exemples dans `examples/profile/scripts` : `horloge`, `chrono` et `compteur`
(touche tenue une seconde : remise à zéro), `volume` (appui : couper, appui long : niveau fixe),
`meteo` (réseau, ci-dessous), `pve` (état d'un serveur Proxmox VE, ou d'une
de ses VM ou conteneurs par numéro ou nom : voyant vert ou rouge, et, avec un
jeton d'API en lecture seule, CPU et mémoire en barres ; sans nœud ni VM, santé
du cluster : nœuds en ligne et VM de `vms` démarrées ; avec une adresse
directe (`direct`, l'interface du service de la VM), un voyant rouge est
vérifié auprès de la VM elle-même, et un appui ouvre cette adresse ; un appui
peut aussi afficher un calque (`calque`) ; en pause quand la touche
est cachée), `veille` (voyant vert si la mise en veille est autorisée, rouge
avec le nom du premier programme qui la bloque).

`deck.sleep_inhibitors()` réunit les blocages de la gestion de l'énergie de
KDE (lecture vidéo ou audio, présentation…) qui empêchent la mise en veille, et
les verrous `block` de systemd-logind sur `sleep` ou `idle`
(`systemd-inhibit --what=sleep`) ; les verrous `delay`, qui ne font que
retarder la veille, ne comptent pas. Le démon interroge le bus toutes les deux
secondes tant qu'une touche lit cet état.

### Réseau

`net` interroge le réseau sans bloquer le deck : l'appel rend la main tout de
suite, et la fonction de rappel reçoit plus tard la touche et la réponse. La
touche est redessinée (`tick`) juste après.

```lua
net.http("https://api.open-meteo.com/v1/forecast?latitude=45.74&longitude=3.44&current=temperature_2m",
    function(key, r)
        if r.status == 200 then
            key.state.temp = net.json_decode(r.body).current.temperature_2m
        end
    end)

net.http(url, { method = "POST", headers = { ["Content-Type"] = "application/json" },
                body = net.json_encode({ on = true }), timeout = 5 }, function(key, r) … end)

net.tcp("localhost", 12345, "commande\n", function(key, r) print(r.data, r.error) end)

net.connect("192.168.4.125", 8007, function(key, r) key.state.joignable = not r.error end)
```

Une réponse HTTP donne `status` (0 sans réponse), `body`, `headers` (noms en
minuscules) et `error` ; une réponse TCP donne `data` et `error`. `net.tcp`
envoie les données, ferme son côté de la connexion et lit jusqu'à ce que le
serveur ferme (5 s au plus). `net.connect` se connecte seulement, puis ferme
sans rien envoyer ni lire : `error` est `nil` si le port a pris la connexion
(5 s au plus). Limites : 2 requêtes en cours par touche, 16 en
tout, 1 Mio par réponse, 30 s par requête (10 s par défaut), 8 Kio par
adresse, 64 en-têtes et 32 Kio d'en-têtes. `json_decode` donne `nil` pour
`null`.

Une requête qui modifie quelque chose n'est envoyée que par un seul moteur :
quand `deckoderd` est connecté, l'aperçu de l'éditeur n'envoie plus que les
lectures (`GET`, `HEAD`, `net.connect`), pour que ses touches restent à jour ; les autres
requêtes (`POST`, `PUT`, `DELETE`, `PATCH`, `net.tcp`) reçoivent l'erreur
« aperçu : seul le deck envoie cette requête ». Une commande déclenchée par un
`GET` part donc deux fois : préférez `POST` pour ce qui agit.

https utilise TLS 1.3 seulement, avec l'échange de clés hybride post-quantique
X25519MLKEM768 en premier : voir [docs/crypto.md](docs/crypto.md).

### Autocomplétion

`deckoderd luau-defs -o ~/.config/deckoder/deckoder.d.luau` écrit les
définitions de l'API (`deck`, `key`, `net`, et `pos`, `layer`, `fs` pour les
calques générés) pour [luau-lsp](https://github.com/JohnnyMorganz/luau-lsp).
Dans Code-OSS, avec l'extension Luau :

```json
"luau-lsp.types.definitionFiles": ["~/.config/deckoder/deckoder.d.luau"]
```

Les types `ButtonScript` et `LayerDescription` décrivent ce que renvoient un
script de touche et un générateur de calque : `return { … } :: ButtonScript`.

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
            { name = "jeton", kind = "secret?" },                     -- nom dans le trousseau
        },
    },
    tick = function(key) key.icon = key.params.icone; key.text = key.params.titre end,
    press = function(key) deck.open(key.params.url) end,
}
```

Les `kind` : `text`, `number`, `bool`, `icon`, `layer`, `color`, `keys`,
`program`, `secret`. `key.params` reçoit les valeurs par défaut que le bouton ne fixe pas ;
un paramètre obligatoire absent met la touche en erreur.

Un paramètre `secret` (jeton d'API, mot de passe) ne met dans le profil qu'un
nom ; la valeur est dans le trousseau du bureau (KWallet, ou tout service
Secret Service), et le script la reçoit dans `key.params`. Dans l'éditeur, le
champ de la valeur est masqué (« Voir » pour l'afficher) et « Enregistrer » la range
dans le trousseau ; plusieurs touches peuvent partager un même nom. Un secret
absent, ou un trousseau verrouillé, met la touche en erreur ; le démon réessaie
toutes les 30 secondes. Voir aussi `docs/crypto.md`. Exemples : `site`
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
gardé en `<Nom>.luau.bak`, tel qu'il est enregistré ; Ctrl+Z le remet, et le
texte non enregistré du script reste dans l'éditeur jusqu'à Ctrl+S). Exemple : `Pavé`, un pavé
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
| `open` | `target`, `browser` | ouvre une URL ou un fichier avec `xdg-open` ; une page web va au navigateur choisi (ci-dessous) |
| `layer` | `op` (`show`, `hide`, `toggle`), `layer` | change la visibilité d'un calque |
| `unstack_to` | `layer`, `included` | cache tout ce qui est au-dessus de `layer` |
| `keys` | `keys` | raccourcis séparés par des espaces : `"ctrl+shift+t"`, `"ctrl+k ctrl+c"`, `"XF86AudioPlay"` |
| `type` | `text` | tape un texte ; `{Suppr}`, `{ctrl+a}`… entre accolades appuient sur des touches |
| `volume` | `change` (`"+5%"`, `"-5%"`, `"50%"`, `"mute"`, `"unmute"`, `"toggle_mute"`), `device` (`output`, `input`) | volume par défaut (PipeWire) |
| `sequence` | `actions` | enchaîne plusieurs actions |
| `wait` | `seconds` | dans une séquence, attend avant l'action suivante (10 min au plus) ; le deck reste utilisable |
| `app` | `app`, `command`, `args` | lance une commande d'une [application connectée](#applications-connectées) ; la touche prend l'icône de la commande |

Une séquence s'écrit en table, une action par ligne :

```toml
[buttons."2,5".action]
type = "sequence"
actions = [
    { type = "launch", program = "konsole" },
    { type = "wait", seconds = 1.0 },
    { type = "type", text = "cargo build" },
    { type = "keys", keys = "Return" },
]
```

L'éditeur la modifie étape par étape : type, champs, ordre (↑ ↓) et suppression.

Les pages web (`http://`, `https://`) s'ouvrent avec `browser` : celui de
l'action, sinon celui de `deck.toml`, sinon l'application par défaut du bureau.
Utile pour un profil Firefox :

```toml
browser = ["firefox", "-P", "default"]          # deck.toml : toutes les pages web

action = { type = "open", target = "https://…", browser = ["firefox", "-P", "vpn"] }
```

Dans un script : `deck.open(url)` ou `deck.open(url, { "firefox", "-P", "vpn" })`.

Une touche web sans `icon` prend l'icône du site : celle que déclare la page
(`<link rel="icon">`, `apple-touch-icon`, le SVG puis la plus grande), sinon
`/favicon.ico`. Elle est téléchargée une fois, en arrière-plan, puis gardée dans
`~/.cache/deckoder/favicons` (un fichier par site, SVG ou PNG). En attendant, ou
si le site n'en a pas, la touche montre une icône de navigateur. Le bouton
« Rafraîchir » de l'éditeur, sous la cible, la télécharge de nouveau, pour
l'aperçu comme pour le deck.

Les touches se nomment comme dans XKB (`a`, `F5`, `Return`, `Escape`, `Delete`,
`Prior`, `XF86AudioMute`…), avec les modificateurs `ctrl`, `shift`, `alt`,
`altgr`, `super`. Elles suivent la disposition du clavier : `ctrl+z` appuie sur
la touche qui tape « z », même en AZERTY. Un texte ne peut contenir que des
caractères accessibles sans touche morte (`é` oui, `ê` non en AZERTY).
Les noms français courants marchent aussi, sans tenir compte des majuscules :
`Suppr`, `Effacer`, `Entrée`, `Échap`, `Inser`, `Début`, `Fin`, `Gauche`,
`Droite`, `Haut`, `Bas`, `Espace`.

Dans le texte d'une action `type`, des touches s'écrivent entre accolades :

```toml
action = { type = "type", text = "{ctrl+a}{Suppr}bonjour{Entrée}" }
```

Les accolades ne comptent comme touches que si elles ne contiennent que des
lettres, des chiffres, `+`, `_` et des espaces : `{ return 1; }` ou `{}` sont
tapés tels quels. `{{` et `}}` tapent toujours une accolade.

### Calques

Pour chaque touche, le compositeur parcourt les calques visibles du haut vers le
bas et s'arrête au premier qui a un bouton ou une zone `fill` à cet endroit.
`show` amène le calque en haut de la pile et cache les autres calques de ses
groupes exclusifs (`[groups]` dans `deck.toml`).

`focus = ["code-oss", "kate"]` affiche le calque tant qu'une fenêtre de ces
applications a le focus, et le cache quand elle le perd (sauf s'il était déjà
affiché avant). Les noms sont des classes de fenêtre ou des entrées de bureau ;
`kate` vaut aussi pour `org.kde.kate`.

`context = { app = "freecad", edit = true }` affiche le calque tant que
l'application connectée qui a le focus est dans cet état : voir
[Applications connectées](#applications-connectées).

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

## Applications connectées

Une application peut se relier au démon par un greffon : elle lui dit ce que
l'utilisateur fait (atelier, objet en cours d'édition, sélection…) et quelles
commandes proposer, et reçoit celles que les touches lancent. Le deck affiche
alors les calques qui correspondent à ce qu'on fait dans l'application.

```toml
# layers/Esquisse.toml : tant qu'une esquisse est en cours d'édition dans FreeCAD
context = { app = "freecad", edit_type = "Sketcher::SketchObject" }

[buttons."4,1"]
action = { type = "app", app = "freecad", command = "Sketcher_CreateLine" }
```

Le greffon de FreeCAD s'installe comme un module de FreeCAD : voir
[docs/freecad.md](docs/freecad.md).

Les greffons parlent au démon par `$XDG_RUNTIME_DIR/deckoder/apps/apps.sock`, en
JSON ligne par ligne ; [`bridges/python/deckoder_bridge.py`](bridges/python/deckoder_bridge.py)
fait ce travail en Python, sans dépendance. Celui de SolidCraft est prêt :
voir [docs/solidcraft.md](docs/solidcraft.md). Le protocole, les conditions de
contexte et l'API des scripts sont décrits dans [docs/apps.md](docs/apps.md).
Dans l'éditeur, la section **Applications** du panneau des calques montre les
applications connectées et leur contexte en direct, et le champ **Contexte**
d'un calque peut reprendre l'état actuel de l'une d'elles.

Pour Firefox et Thunderbird, le greffon est fourni : voir
[docs/firefox-thunderbird.md](docs/firefox-thunderbird.md).

## Crates

| Crate | Rôle |
|---|---|
| `deckoder-model` | profil, calques, boutons, actions, compositeur |
| `deckoder-render` | rendu des touches (resvg, thème d'icônes, texte, coins arrondis), LUT et ClearType |
| `deckoder-device` | Stream Deck (elgato-streamdeck), branchement à chaud |
| `deckoder-platform` | programmes, fenêtres (KWin), clavier virtuel (uinput, xkbcommon), volume (wpctl), verrouillage |
| `deckoder-script` | scripts Luau (mlua) : touches animées, API `deck` et `net`, types de boutons, calques générés |
| `deckoder-engine` | actions, pile de calques, scripts, images à mettre à jour |
| `deckoder-ipc` | sockets Unix du démon : avec l'éditeur, et avec les greffons des applications |
| `deckoder-i18n` | textes de l'interface : un catalogue JSON par langue, `tr!`, langue du système |
| `deckoderd` | le démon |
| `deckoder-editor` | l'éditeur (`deckoder`) |

## Pas encore là

- Un greffon pour une deuxième application, après celui de FreeCAD.
- Un calque qui se remplit tout seul avec les commandes du contexte courant.
- Traduire le reste de l'éditeur : seule la fenêtre principale (`app.rs`)
  passe par `tr!` ; l'inspecteur, le panneau de code, les messages du modèle
  et du démon sont encore en français. Puis les autres langues de
  LittleBigMouse et Meteroscope (de, es, it, pl, pt-BR, ja, ko, zh-CN).
- Vérifier les définitions `.d.luau` avec luau-lsp lui-même (elles sont
  confrontées à l'API réelle par les tests, pas encore à l'analyseur).

## Licence

Deckoder et ses crates sont distribués sous la [licence publique générale GNU](LICENSE),
version 3 ou, à votre choix, toute version ultérieure publiée par la Free Software
Foundation (`GPL-3.0-or-later`).
