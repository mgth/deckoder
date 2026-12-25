# SolidCraft sur le deck

Le pont [`bridges/solidcraft`](../bridges/solidcraft) relie
[SolidCraft](https://github.com/tangency-labs/solidcraft) à `deckoderd` : le deck
suit ce qu'on y fait (modélisation, esquisse, sélection, outil en main) et ses
touches lancent les commandes dans la fenêtre ouverte, comme un clic sur la
barre d'outils. Essayé avec SolidCraft 0.72.1 (paquet `solidcraft-bin`).

## Installer

1. Dans SolidCraft : *Preferences > Assistant > Agents through MCP*, cocher
   **Let AI agents connect**. C'est ce qui ouvre le canal local que le pont
   emploie ; aucun agent ni compte n'est nécessaire.
2. Depuis les sources de Deckoder :

   ```bash
   bridges/solidcraft/install.sh
   ```

   Le script installe le programme dans `~/.local/share/deckoder/bridges/`, le
   service `deckoder-solidcraft` et les calques d'exemple `SolidCraft*.toml`
   dans le profil, sans écraser ceux qui existent.

Pour tout retirer : `bridges/solidcraft/install.sh --remove` (un calque que vous
avez modifié reste). Pour essayer sans rien installer :
`python3 bridges/solidcraft/deckoder_solidcraft.py`, à arrêter par Ctrl+C.

## Calques d'exemple

Ils occupent les lignes 1 à 3 d'un Stream Deck XL ; la ligne 4 reste au menu.

| Calque | Quand | Touches |
|---|---|---|
| `SolidCraft` | SolidCraft a le focus | ligne 1 : édition, vues |
| `SolidCraft Modèle` | hors esquisse | lignes 2 et 3 : solides |
| `SolidCraft Esquisse` | une esquisse est ouverte | dessin, contraintes, Terminer |
| `SolidCraft Arêtes`, `Faces`, `Corps` | la sélection en contient | ligne 2 : ce qui s'y applique |
| `SolidCraft Dialogue` | une boîte de dialogue est ouverte | Valider, Échap |
| `SolidCraft Outil` | un outil est en main | Échap |

## Contexte

`python3 bridges/solidcraft/deckoder_solidcraft.py context` montre celui du moment.

| Clé | Valeur |
|---|---|
| `mode` | `model`, `sketch`, `drawing` (mise en plan), `render`, `home` (page d'accueil) |
| `tab` | l'onglet du ruban, en minuscules : `model`, `sheet metal`… |
| `edit` | le nom de l'esquisse ouverte |
| `tool` | l'outil en main : `sketch.line` |
| `dialog` | la commande dont la boîte de dialogue est ouverte : `solid.fillet` |
| `selection` | les sortes d'objets sélectionnés : `Face`, `Edge`, `Vertex`, `Body`, `Feature`, `SketchCurve`, `SketchPoint`, `Profile`, `Plane`… |
| `selected` | leur nombre |

## Commandes

Le pont propose 80 commandes, avec un libellé français et une icône. Une touche
peut aussi lancer toute autre commande de SolidCraft par son identifiant, sans
icône ; `python3 bridges/solidcraft/deckoder_solidcraft.py commands` en donne la
liste (`*` : celles qui ont une icône).

```toml
[buttons."2,1"]
text = "Tôle"
action = { type = "app", app = "solidcraft", command = "sheet.flange" }
```

`bridge.escape` n'est pas une commande de SolidCraft : c'est la touche Échap,
envoyée à sa fenêtre. `args` n'est utile qu'aux rares commandes dont la boîte de
dialogue accepte des valeurs de départ (`solid.extrude` : `{ sketch = "Sketch1" }`).

## Fonctionnement

- **Canal.** SolidCraft écoute sur `127.0.0.1` et écrit son port et un jeton,
  lisibles par l'utilisateur seul, dans `~/.local/share/solidcraft/control/`
  (`SOLIDCRAFT_CONTROL_DIR` pour un autre dossier). Le pont vérifie que le
  processus qui les a écrits tourne encore avant d'envoyer le jeton. Il lit
  l'état par `ui.inspect` et `document.inspect`, et lance les commandes par
  `ui.start`.
- **Pas un greffon de SolidCraft.** Ses greffons WebAssembly tournent le temps
  d'un appel, sans réseau ni socket : ils ne peuvent pas suivre l'utilisateur.
- **Fenêtre active.** Le pont est un processus à part : le démon reconnaît la
  fenêtre par son nom (`io.tangencylabs.solidcraft`), pas par le processus.
- **Coût.** SolidCraft ne prévient pas quand la sélection ou l'outil change : le
  pont le lui demande 5 fois par seconde quand on y travaille, une fois par
  seconde après 10 s sans changement (environ 1 % d'un cœur), et jamais quand
  `deckoderd` est absent.
- **Absences.** SolidCraft et `deckoderd` peuvent s'arrêter et revenir dans
  n'importe quel ordre : le pont les retrouve en 2 s environ. Une touche pressée
  pendant un long calcul est abandonnée après 3 s.
- **Icônes.** Elles sont dessinées pour Deckoder : la licence de celles de
  SolidCraft (`LICENSE-BRAND`) interdit de les reprendre dans un autre programme
  sans accord écrit.

## Limites

- Avec plusieurs SolidCraft lancés par `--new-instance`, le pont suit le premier
  trouvé jusqu'à sa fermeture. Les onglets d'une même fenêtre ne posent pas de
  problème.
- Les versions Flatpak et Snap ne sont pas prises en charge : leur dossier et
  leur numéro de processus ne sont pas ceux que voit le pont.
- La mise en plan et le rendu n'ont pas de calque d'exemple, seulement leur
  `mode`.

## Si rien ne s'affiche

`journalctl --user -u deckoder-solidcraft -n 20` doit montrer « fenêtre trouvée ».
Sinon, vérifiez la case **Let AI agents connect**. S'il la montre, regardez la
section **Applications** de l'éditeur : `solidcraft` et son contexte y figurent.
