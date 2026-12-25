-- Définitions de l'API Deckoder pour luau-lsp (autocomplétion, vérification de
-- types). `deckoderd luau-defs -o deckoder.d.luau` écrit ce fichier ; voir le
-- README pour le déclarer dans Code-OSS ou Kate.
--
-- Deux environnements : les scripts de touches (scripts/*.luau : deck, key,
-- net, app) et les générateurs de calques (layers/*.luau : pos, layer, fs).

--- Scripts de touches ------------------------------------------------------

type Color = string -- "#rrggbb" ou "#rrggbbaa"
type TextPosition = "top" | "center" | "bottom"
type AudioDevice = "output" | "input"

--- La touche dessinée par le script. Les champs d'apparence modifiés dans
--- `tick` (ou `init`, `press`…) s'appliquent au prochain dessin.
declare extern type Key with
	text: string?
	--- Nom d'icône du thème, chemin d'image, ou SVG écrit par le script
	--- (`<svg …>…</svg>`, viewBox libre) : avec `icon_scale = 1`, il couvre la touche.
	icon: string?
	background: Color?
	text_color: Color?
	text_size: number?
	icon_scale: number?
	bold: boolean?
	text_position: TextPosition?
	--- Secondes entre deux `tick` pour cette touche ; nil arrête les tick.
	every: number?
	--- Pareil quand la touche n'est pas affichée (calque caché ou touche
	--- recouverte) ; false : pas de tick ; nil : comme `every`.
	every_hidden: (number | false)?
	--- Données libres, gardées quand le script est rechargé.
	state: { [any]: any }
	--- Paramètres du bouton, valeurs par défaut du type comprises ; remis
	--- d'après le profil quand la touche est reconstruite.
	params: { [string]: any }
	--- Position de la touche, "ligne,colonne".
	pos: string
	--- Calque du bouton.
	layer: string
	--- Vrai quand la touche n'est pas affichée (calque caché ou touche
	--- recouverte) : elle suit alors `every_hidden`.
	hidden: boolean
end

declare extern type Window with
	class: string
	desktop_file: string
	title: string
	pid: number
end

declare extern type SleepInhibitor with
	--- Nom du programme : « firefox ».
	app: string
	--- Raison donnée par le programme : « Lecture vidéo en cours ».
	reason: string
end

declare deck: {
	show: (layer: string) -> (),
	hide: (layer: string) -> (),
	toggle: (layer: string) -> (),
	--- Cache les calques au-dessus de `layer` (et lui-même si `included`).
	back_to: (layer: string, included: boolean?) -> (),
	visible: (layer: string) -> boolean,
	launch: (program: string, args: { string }?) -> (),
	--- Une page web va au navigateur du deck (`browser` de deck.toml), ou à
	--- `browser` : { "firefox", "-P", "vpn" }.
	open: (target: string, browser: { string }?) -> (),
	--- Secondes écoulées depuis le démarrage du moteur.
	now: () -> number,
	--- Combinaisons séparées par des espaces : "ctrl+c", "ctrl+k ctrl+c".
	keys: (keys: string) -> (),
	--- Tape un texte ; entre accolades, des touches : "bonjour{Entrée}", "{ctrl+a}{Suppr}".
	--- `{{` et `}}` tapent une accolade.
	type: (text: string) -> (),
	--- Niveau (0 à 1, au-delà si amplifié) et coupure, ou nil sans PipeWire.
	volume: (device: AudioDevice?) -> (number?, boolean?),
	--- "+5%", "-5%", "50%", "mute", "unmute", "toggle_mute".
	set_volume: (change: string, device: AudioDevice?) -> (),
	--- La fenêtre active, ou nil.
	window: () -> Window?,
	--- Ce qui empêche la mise en veille, le premier d'abord : vide si elle est
	--- autorisée, nil tant que l'état est inconnu.
	sleep_inhibitors: () -> { SleepInhibitor }?,
}

--- Une commande d'une application connectée.
declare extern type AppCommand with
	--- Nom que l'application lui donne : "Sketcher_CreateLine".
	id: string
	label: string
	tooltip: string
	--- Fichier de son icône, dans le cache de Deckoder.
	icon: string?
	--- Faux quand l'application ne peut pas la lancer en ce moment.
	enabled: boolean
	--- Pour une commande qui bascule quelque chose : allumée ou non.
	checked: boolean?
end

--- L'application reliée à Deckoder par son greffon (FreeCAD…) dont la fenêtre
--- a le focus. Les touches sont redessinées quand son état change.
declare app: {
	--- Ce qu'elle fait en ce moment (`app` : son nom), ou nil si aucune
	--- application connectée n'a le focus.
	context: () -> { [string]: any }?,
	--- Les commandes qu'elle propose en ce moment.
	commands: () -> { AppCommand },
	command: (id: string) -> AppCommand?,
	--- Lance une de ses commandes ; erreur si aucune application connectée
	--- n'a le focus.
	invoke: (command: string, args: { [string]: any }?) -> (),
}

type HttpRequest = {
	method: ("GET" | "POST" | "PUT" | "DELETE" | "HEAD" | "PATCH")?,
	headers: { [string]: string }?,
	body: string?,
	--- Secondes, 10 par défaut, 30 au plus.
	timeout: number?,
}

type HttpResponse = {
	--- Code HTTP, ou 0 si la requête a échoué (voir `error`).
	status: number,
	body: string,
	headers: { [string]: string },
	error: string?,
}

type TcpResponse = {
	--- Ce que le serveur a renvoyé avant de fermer (ou avant le délai).
	data: string,
	error: string?,
}

--- Réseau, sans bloquer le deck : la fonction rend la main tout de suite et
--- `callback` est appelé plus tard avec la touche et la réponse.
declare net: {
	--- `options` peut être omis : net.http(url, callback).
	http: ((url: string, callback: (key: Key, response: HttpResponse) -> ()) -> ())
		& ((url: string, options: HttpRequest?, callback: (key: Key, response: HttpResponse) -> ()) -> ()),
	--- Se connecte, envoie `data`, lit la réponse jusqu'à la fermeture.
	tcp: (host: string, port: number, data: string, callback: (key: Key, response: TcpResponse) -> ()) -> (),
	--- Se connecte seulement, puis ferme : `error` est nil si le port a pris
	--- la connexion. Rien n'est envoyé ni lu (`data` est vide).
	connect: (host: string, port: number, callback: (key: Key, response: TcpResponse) -> ()) -> (),
	--- Décode du JSON en table Luau, encode une table en JSON.
	json_decode: (text: string) -> any,
	json_encode: (value: any) -> string,
}

type ParamKind =
	"text" | "number" | "bool" | "icon" | "layer" | "color" | "keys" | "program" | "secret"
	| "text?" | "number?" | "bool?" | "icon?" | "layer?" | "color?" | "keys?" | "program?"
	| "secret?"

type ParamSpec = {
	name: string,
	kind: ParamKind,
	label: string?,
	help: string?,
	default: any?,
	optional: boolean?,
}

--- Ce que renvoie un script de touche.
type ButtonScript = {
	--- Secondes entre deux `tick` (par défaut : seulement après un événement).
	every: number?,
	--- Secondes entre deux `tick` quand la touche n'est pas affichée ; false :
	--- en pause jusqu'à ce qu'elle réapparaisse ; nil : comme `every`.
	every_hidden: (number | false)?,
	--- À la création de la touche, et de nouveau quand le script est rechargé
	--- ou que ses paramètres changent : les champs posés par le script sont
	--- alors effacés, `params`, `pos` et `layer` remis d'après le profil,
	--- `key.state` est gardé. Les réponses attendues ne viendront plus : à
	--- oublier dans `key.state`. Un appui en cours reçoit d'abord `cancel` de
	--- l'ancienne version, et la nouvelle n'aura pas son `release`.
	init: ((key: Key) -> ())?,
	tick: ((key: Key, dt: number) -> ())?,
	press: ((key: Key) -> ())?,
	release: ((key: Key) -> ())?,
	--- À la place de `release` quand l'appui est interrompu (deck débranché,
	--- session verrouillée, éditeur déconnecté, touche modifiée ou retirée,
	--- second appui de la même entrée sans relâchement) :
	--- pour oublier l'appui ; ce qu'il demande au deck est ignoré, ses
	--- requêtes réseau ne partent pas.
	cancel: ((key: Key) -> ())?,
	--- Fait du script un type de bouton proposé par l'éditeur.
	button: {
		label: string,
		description: string?,
		params: { ParamSpec }?,
	}?,
}

--- Calques générés -----------------------------------------------------------

--- Clé d'une touche : pos(2, 3) == "2,3".
declare function pos(row: number, col: number): string

declare layer: {
	name: string,
	rows: number,
	cols: number,
}

--- Lecture du profil, chemins relatifs sans "..".
declare fs: {
	--- Noms triés, sans les fichiers cachés.
	list: (dir: string?) -> { string },
	exists: (path: string) -> boolean,
}

type Action = {
	type: "launch" | "open" | "layer" | "unstack_to" | "keys" | "type" | "volume" | "sequence"
		| "wait" | "app",
	[string]: any,
}

type ButtonDescription = {
	text: string?,
	icon: string?,
	background: Color?,
	text_color: Color?,
	text_size: number?,
	icon_scale: number?,
	bold: boolean?,
	text_position: TextPosition?,
	action: Action?,
	script: string?,
	params: { [string]: any }?,
	active: { [string]: any }?,
}

--- Ce que renvoie un générateur de calque.
type LayerDescription = {
	--- Zones couvertes : "2,1-3,8".
	fill: { string }?,
	background: Color?,
	focus: { string }?,
	--- Conditions sur l'état de l'application qui a le focus :
	--- { app = "freecad", workbench = "SketcherWorkbench" }.
	context: { [string]: any }?,
	buttons: { [string]: ButtonDescription }?,
}
