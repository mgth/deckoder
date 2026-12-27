# Firefox et Thunderbird

Une extension par application, dans [`bridges/mozilla`](../bridges/mozilla) :
le deck montre ce qui sert dans l'onglet ou le message en cours, et ses touches
agissent dessus. Essayé avec Firefox 162 et Thunderbird 162 (paquets d'Arch
Linux). Le protocole et les calques à contexte sont décrits dans
[`apps.md`](apps.md).

Une extension ne peut pas ouvrir un socket Unix. Elle lance donc un petit pont
en Python (`deckoder_host.py`, « native messaging »), qui relaie ses messages
au démon. Le pont vit aussi longtemps que l'application, que le démon tourne ou
non : il se reconnecte seul et renvoie tout. S'il s'arrête, l'extension le
relance.

## Installer

```bash
python3 bridges/mozilla/installer.py install
```

écrit, dans le dossier personnel seulement :

- `~/.local/share/deckoder/mozilla/` : le pont et les deux extensions (`.xpi`) ;
- `~/.mozilla/native-messaging-hosts/deckoder.json` : l'autorisation de lancer
  le pont, pour ces deux extensions. Thunderbird lit le même dossier.

`installer.py uninstall` retire ces fichiers, et les calques d'exemple s'ils ont
été ajoutés ([plus bas](#calques-dexemple)).

Relancer `install` après une mise à jour de Deckoder, puis recharger les
extensions.

### Thunderbird

Il accepte une extension non signée et la garde : **Modules complémentaires et
thèmes** → roue dentée → **Installer un module depuis un fichier** →
`~/.local/share/deckoder/mozilla/deckoder-thunderbird.xpi`.

### Firefox

- **Pour essayer** : page `about:debugging#/runtime/this-firefox` → **Charger un
  module complémentaire temporaire** →
  `~/.local/share/deckoder/mozilla/deckoder-firefox.xpi`. Firefox l'oublie quand
  il se ferme.
- **Durablement, sur Arch Linux** : son Firefox est compilé pour accepter une
  extension non signée si elle est dans le dossier du système.

  1. Dans `about:config`, mettre `extensions.startupScanScopes` à `8` : sans
     cela, Firefox ne relit ce dossier qu'après une mise à jour.
  2. Copier l'extension :

     ```bash
     sudo install -Dm644 ~/.local/share/deckoder/mozilla/deckoder-firefox.xpi "/usr/lib/mozilla/extensions/{ec8030f7-c20a-464f-9b0e-13a3a9e97384}/deckoder@deckoder.xpi"
     ```

  3. Relancer Firefox, puis activer « Deckoder pour Firefox » dans
     `about:addons`.

  Pour la retirer, supprimer ce fichier et relancer Firefox.
- **Durablement, ailleurs** : le Firefox de Mozilla exige une signature. Il faut
  un compte sur addons.mozilla.org et y envoyer l'extension en distribution
  « non listée » (`web-ext sign`) ; le fichier signé s'installe ensuite d'un
  clic. Firefox Developer Edition et ESR acceptent une extension non signée avec
  `xpinstall.signatures.required` à `false`.

Les versions Flatpak et Snap ne sont pas prises en charge : elles lancent les
ponts autrement.

## Ce qui est transmis

Tout reste sur la machine : l'extension parle au pont, qui parle au démon. Ne
sont transmis que le contexte ci-dessous et la liste des commandes. **Jamais**
l'adresse ou le titre d'une page, ni l'objet, les correspondants, le contenu ou
le nom du dossier d'un message.

Firefox ne donne pas ces informations à l'extension : elle n'a que les
permissions `nativeMessaging` (lancer le pont) et `sessions` (rouvrir un onglet
fermé), et elle est interdite dans les fenêtres privées. Quand une fenêtre
privée a le focus, le contexte est vide et les commandes d'onglet ne font rien.

Thunderbird n'a pas de permission plus fine que « lire les messages » pour
savoir combien sont choisis et s'ils sont lus. L'extension reçoit donc aussi
l'objet et les correspondants ; elle ne les garde pas et ne les envoie pas. Elle
ne peut ni envoyer ni supprimer un message.

## Contexte

| Firefox (`app = "firefox"`) | |
|---|---|
| `page` | `"web"`, ou `"article"` si le mode lecture est possible ; absent en fenêtre privée |
| `audible` | l'onglet joue du son |
| `muted` | son coupé dans l'onglet |
| `pinned` | onglet épinglé |
| `sound_tabs` | nombre d'onglets, toutes fenêtres ordinaires, qui jouent du son ou sont coupés |
| `sharing` | ce que l'onglet utilise : `"camera"`, `"microphone"`, `"screen"` |

| Thunderbird (`app = "thunderbird"`) | |
|---|---|
| `view` | `"mail"`, `"message"` (ouvert dans son onglet ou sa fenêtre), `"compose"`, `"calendar"`, `"event"`, `"tasks"`, `"task"`, `"contacts"`, `"chat"`, `"other"` |
| `unread` | messages non lus dans les boîtes de réception |
| `selected` | nombre de messages choisis (100 au plus) |
| `folder` | genre du dossier affiché : `"inbox"`, `"drafts"`, `"sent"`, `"trash"`, `"templates"`, `"archives"`, `"junk"`, `"outbox"` ; absent pour les autres |
| `read`, `junk`, `flagged` | tous les messages choisis sont lus, indésirables, suivis |

Quand aucune fenêtre de l'application n'a le focus, seul `unread` reste.

## Commandes

| Firefox | |
|---|---|
| `back`, `forward`, `reload` | retour, avancer, recharger |
| `reader` | ouvrir le mode lecture (« Retour » le quitte) |
| `mute` | couper ou remettre le son de l'onglet |
| `mute_all` | couper tous les onglets qui jouent, puis les remettre |
| `goto_sound` | aller à l'onglet qui joue, puis au suivant |
| `pin` | épingler ou détacher |
| `reopen` | rouvrir le dernier onglet (ou la dernière fenêtre) fermé |
| `new_tab`, `duplicate`, `close_tab` | nouvel onglet, dupliquer, fermer |

| Thunderbird | |
|---|---|
| `reply`, `reply_all`, `reply_list`, `forward` | ouvrir une réponse ou un transfert (un seul message choisi) |
| `archive` | archiver les messages choisis |
| `read`, `junk`, `flag` | basculer lu, indésirable, suivi |
| `tag1` à `tag5` | basculer les cinq premières étiquettes |
| `write` | nouveau message |
| `mail`, `calendar`, `tasks`, `contacts` | changer d'espace |

Une commande sans objet (rien de choisi, page sans mode lecture) arrive avec
`enabled` faux et ne fait rien.

Le reste passe par les raccourcis de l'application, avec l'action `keys`, plutôt
que par des permissions de plus :

| | |
|---|---|
| Lecture ou pause | `XF86AudioPlay` (le lecteur que KDE commande) |
| Marque-page | `ctrl+d` dans Firefox |
| Relever le courrier | `shift+F5` (tous les comptes), `F5` (le compte affiché) |
| Envoyer | `ctrl+Return` : Thunderbird demande une confirmation |

Les conteneurs de Firefox n'y sont pas : l'API demande l'accès aux cookies, et
l'extension activerait les conteneurs chez qui ne s'en sert pas.

## Calques d'exemple

Dans [`examples/profile/layers`](../examples/profile/layers), avec les scripts
`commande` (touche qui suit le libellé, l'icône et l'état d'une commande) et
`nonlus` :

| Calque | Affiché |
|---|---|
| `Firefox` | ligne 2, dans toute fenêtre ordinaire |
| `Firefox son` | trois touches de la ligne 3, tant qu'un onglet joue ou est coupé |
| `Thunderbird` | ligne 2, partout |
| `Thunderbird message` | ligne 3, quand un message est choisi |
| `Thunderbird rédaction` | trois touches de la ligne 3, pendant la rédaction |

```bash
python3 bridges/mozilla/installer.py layers
```

les ajoute à `~/.config/deckoder` avec leurs scripts et leurs icônes, sans
toucher aux fichiers qui y sont déjà. `installer.py uninstall` retire ceux qui
n'ont pas été modifiés depuis, et garde les scripts et les icônes dont un calque
du profil se sert encore.

## Limites

- Le démon associe l'extension à la fenêtre active par le processus qui a lancé
  le pont : Firefox ESR, Developer Edition ou deux profils ouverts en même temps
  ont chacun leur contexte, quel que soit le nom de leur fenêtre. Un pont
  installé avant cette version ne le permet pas : relancer `installer.py
  install`, puis l'application.
- À défaut, le démon se rabat sur le nom : la fenêtre doit avoir pour classe, ou
  pour fichier `.desktop`, `firefox` ou `thunderbird` (ou un nom qui finit par
  `.firefox`, `.thunderbird`). Une fenêtre `firefox` d'un profil sans
  l'extension prend donc le contexte du dernier profil connecté.
- La condition `focus` d'un calque compare toujours le nom de la fenêtre :
  `focus = ["firefox"]` ne vaut pas pour `firefox-esr`. Les calques d'exemple ne
  s'en servent pas.
- Les cinq étiquettes gardent leur numéro : leurs noms demanderaient une
  permission de plus.

## Dépannage

- L'application apparaît-elle dans la section **Applications** de l'éditeur ?
  Sinon, `journalctl --user -u deckoderd | grep connecté`.
- Le pont tourne-t-il ? `pgrep -af deckoder_host`. Une ligne par application.
- Les messages de l'extension sont dans la console du navigateur
  (Ctrl+Maj+J), avec le préfixe « Deckoder ».

## Essais

```bash
python3 -m unittest discover -s bridges/mozilla/tests      # pont, installation, calques
python3 bridges/mozilla/tests/essai.py firefox --dir <dossier sur disque>
python3 bridges/mozilla/tests/essai.py thunderbird --dir <dossier sur disque>
```

`essai.py` lance la vraie application, sans fenêtre, sur un profil neuf et
jetable, avec un dossier personnel, un bus et un son à elle (`bwrap`) : ni les
profils ni le courrier de l'utilisateur ne sont lus. Un faux démon reçoit le
contexte et lance les commandes.
