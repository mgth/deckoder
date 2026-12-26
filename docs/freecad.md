# Greffon FreeCAD

Le greffon [`bridges/freecad`](../bridges/freecad) relie FreeCAD à `deckoderd` :
le deck montre les calques qui correspondent à ce que vous y faites, et ses
touches lancent les commandes de FreeCAD, avec leurs icônes. Il est essayé avec
FreeCAD 26.3 (Qt 6). Le protocole est décrit dans [apps.md](apps.md).

## Essayer sans installer

Depuis le dépôt, le temps d'une session de FreeCAD :

```bash
freecad -M "$PWD/bridges/freecad"
```

## Installer

Le greffon se place dans le dossier `Mod` de FreeCAD. Ce dossier dépend de la
version : la console Python de FreeCAD le donne par
`App.getUserAppDataDir() + "Mod"`. Pour FreeCAD 26.3 :

```bash
cp -rL bridges/freecad ~/.local/share/FreeCAD/v26-3/Mod/Deckoder
```

`-L` est nécessaire : le client Python du protocole est un lien vers
`bridges/python`. Relancez ensuite FreeCAD. Pour mettre à jour, supprimez le
dossier `Deckoder` puis recopiez-le ; pour désinstaller, supprimez-le.

Le démon peut démarrer avant ou après FreeCAD : le greffon le cherche toutes
les 3 secondes, et lui renvoie tout quand il revient. Dans l'éditeur, la section
**Applications** du panneau des calques montre FreeCAD et son contexte en
direct.

## Calques d'exemple

Trois calques du profil d'exemple s'affichent selon le contexte :

| Calque | Quand | Lignes |
|---|---|---|
| [`FreeCAD`](../examples/profile/layers/FreeCAD.toml) | FreeCAD a le focus | 1 : annuler, enregistrer, vues |
| [`Esquisse`](../examples/profile/layers/Esquisse.toml) | une esquisse est ouverte | 2 et 3 : géométrie et contraintes |
| [`Pièce`](../examples/profile/layers/Pièce.toml) | atelier Part Design | 2 et 3 : fonctions de Part Design |

Pour les ajouter à votre profil, que le démon recharge à chaud :

```bash
cp -n examples/profile/layers/{FreeCAD,Esquisse,Pièce}.toml ~/.config/deckoder/layers/
```

## Contexte envoyé

| Clé | Valeur | Absente quand |
|---|---|---|
| `workbench` | nom interne de l'atelier : `"SketcherWorkbench"`, `"PartDesignWorkbench"`… | |
| `document` | libellé du document actif | aucun document ouvert |
| `edit` | nom interne de l'objet en cours d'édition : `"Sketch001"` | rien n'est en cours d'édition |
| `edit_type` | son type : `"Sketcher::SketchObject"`, `"PartDesign::Pad"`… | idem |
| `selection` | ce qui est sélectionné : `"Edge"`, `"Face"`, `"Vertex"`, `"Constraint"`…, `"Object"` pour un objet entier | rien n'est sélectionné |
| `selection_type` | types des objets sélectionnés | idem |
| `selection_count` | nombre d'éléments sélectionnés | idem |

`edit = true` est aussi rempli quand on modifie une protrusion ou un congé :
pour une esquisse, utilisez `edit_type = "Sketcher::SketchObject"`.

## Commandes envoyées

- Celles des barres d'outils visibles, et celles des boutons visibles d'une
  interface qui les remplace, comme le greffon **Ribbon**.
- Celles de toutes les barres de l'atelier quand aucune n'est à l'écran : barres
  cachées pour gagner de la place, ou remplacées par un ruban qui n'en montre
  qu'une partie.
- Un groupe (le bouton « Arc » et son menu) est envoyé avec ses membres. Le
  lancer fait comme cliquer sur son bouton : la dernière commande choisie.

Une touche peut aussi lancer une commande qui n'est pas dans cette liste, si
FreeCAD la connaît ; elle n'a alors pas d'icône. L'identifiant d'une commande est
en italique au bas de son infobulle dans FreeCAD.

Une commande indisponible ne fait rien, comme son bouton grisé. Rien n'est lancé
non plus tant qu'une boîte de dialogue bloque FreeCAD.

## En cas de problème

Le greffon écrit dans la vue Rapport de FreeCAD (Affichage → Panneaux) : les
refus du démon en avertissement, les connexions et les commandes ignorées en
journal. Du côté du démon :

```bash
journalctl --user -u deckoderd | grep -i freecad
```

## Vérifier le greffon

```bash
python3 bridges/freecad/tests/essai.py
```

Ce script joue le démon devant le FreeCAD installé, lancé sans fenêtre et avec un
profil temporaire : vos réglages, vos documents et votre démon ne sont pas
touchés. Il vérifie le contexte, les commandes, les icônes, l'arrêt et le blocage
du démon. La CI ne le lance pas, faute de FreeCAD.
