-- Type de bouton « Proxmox » : état d'un serveur Proxmox VE, ou d'une de ses
-- VM ou de ses conteneurs.
--
-- Un voyant dit si le nœud est en ligne ou la VM démarrée (vert), s'ils sont
-- arrêtés ou injoignables (rouge), ou s'il y a un problème (orange : jeton
-- refusé, réponse inattendue). Sans jeton, la touche dit seulement si
-- l'interface web répond. Avec un jeton d'API, elle montre le CPU et la
-- mémoire du nœud ou de la VM en barres, ou, sans nœud ni VM, combien de
-- nœuds du cluster sont en ligne. Un appui ouvre l'interface web, sur la VM
-- s'il y en a une, ou affiche le calque `calque` s'il est choisi.
--
-- Une touche de VM peut avoir une adresse directe (`direct`, l'interface du
-- service de la VM) : un voyant rouge est alors vérifié auprès de la VM
-- elle-même, et si le port de cette adresse accepte la connexion, la touche
-- passe au vert, « sans PVE ». C'est utile quand le nœud qui l'héberge ne
-- répond plus mais qu'elle tourne. Un appui ouvre alors cette adresse plutôt
-- que l'interface de Proxmox. Les voyants d'un nœud ou du cluster n'en
-- tiennent pas compte.
--
-- Sans nœud ni VM, la touche est un voyant de santé du cluster : vert si tous
-- les nœuds sont en ligne et toutes les VM de `vms` démarrées, rouge sinon.
--
-- Quand la touche n'est pas affichée, elle ne demande rien (sauf si
-- `intervalle_cache` est fixé) et se remet à jour dès qu'elle réapparaît.
--
-- Jeton en lecture seule : Datacenter → Permissions → API Tokens → Add, avec
-- « Privilege Separation », puis lui donner le rôle PVEAuditor sur « / ».
-- Il s'écrit `utilisateur@royaume!nom=secret` : `deck@pve!deckoder=1234-…`.

local VERT, ORANGE, ROUGE, GRIS = "#2fbf5b", "#f0a020", "#e5484d", "#6b6b6b"
local POLICE = "Noto Sans, DejaVu Sans, sans-serif"

-- L'état d'une VM ou d'un conteneur, désigné par son numéro ou son nom, dans
-- la liste des ressources du cluster.
local function lire_vm(qui, ressources)
    local trouvees = {}
    for _, v in ressources do
        if tostring(v.vmid) == qui or v.name == qui then
            table.insert(trouvees, v)
        end
    end
    if #trouvees == 0 then
        return { voyant = ORANGE, message = "VM inconnue" }
    end
    if #trouvees > 1 then
        return { voyant = ORANGE, message = "nom en double" }
    end
    local v = trouvees[1]
    local etat = { nom = v.name, vm = v.type .. "/" .. v.vmid }
    if v.template == 1 then
        etat.voyant, etat.message = GRIS, "modèle"
    elseif v.status == "running" then
        etat.voyant = VERT
        etat.cpu = v.cpu or 0
        etat.ram = if v.maxmem and v.maxmem > 0 then (v.mem or 0) / v.maxmem else 0
    elseif v.status == "stopped" then
        etat.voyant, etat.message = ROUGE, "arrêtée"
    else
        etat.voyant, etat.message = ORANGE, v.status or "?"
    end
    return etat
end

-- La santé du cluster d'après la liste de ses ressources : nœuds en ligne, et
-- VM de `p.vms` (numéros ou noms séparés par des virgules) démarrées.
local function lire_cluster(p, ressources)
    local noeuds, en_ligne = 0, 0
    for _, r in ressources do
        if r.type == "node" then
            noeuds += 1
            if r.status == "online" then
                en_ligne += 1
            end
        end
    end
    local lignes = { string.format("%d/%d nœuds", en_ligne, noeuds) }
    local sain = noeuds > 0 and en_ligne == noeuds
    local voyant = nil
    if p.vms then
        local voulues, demarrees = 0, 0
        for qui in string.gmatch(tostring(p.vms), "[^,%s]+") do
            voulues += 1
            local trouvee = nil
            for _, r in ressources do
                if (r.type == "qemu" or r.type == "lxc") and (tostring(r.vmid) == qui or r.name == qui) then
                    trouvee = r
                    break
                end
            end
            if not trouvee then
                voyant = ORANGE
            elseif trouvee.status == "running" then
                demarrees += 1
            end
        end
        sain = sain and demarrees == voulues
        table.insert(lignes, string.format("%d/%d VM", demarrees, voulues))
    end
    return { voyant = voyant or (if sain then VERT else ROUGE), message = lignes }
end

-- L'état d'après la réponse : voyant, et message ou barres (0 à 1).
local function lire(p, r)
    if r.status == 0 then
        return { voyant = ROUGE, message = "injoignable" }
    end
    if not p.jeton then
        if p.vm then
            return { voyant = ORANGE, message = "jeton requis" }
        end
        if r.status >= 200 and r.status < 400 then
            return { voyant = VERT, message = "en ligne" }
        end
        return { voyant = ORANGE, message = "HTTP " .. r.status }
    end
    if r.status == 401 then
        return { voyant = ORANGE, message = "jeton refusé" }
    end
    if r.status ~= 200 then
        return { voyant = ORANGE, message = "HTTP " .. r.status }
    end
    local ok, json = pcall(net.json_decode, r.body)
    local noeuds = ok and type(json) == "table" and json.data
    if type(noeuds) ~= "table" then
        return { voyant = ORANGE, message = "réponse ?" }
    end
    if p.vm then
        return lire_vm(tostring(p.vm), noeuds)
    end
    if p.noeud then
        for _, n in noeuds do
            if n.node == p.noeud then
                if n.status ~= "online" then
                    return { voyant = ROUGE, message = "hors ligne" }
                end
                local ram = if n.maxmem and n.maxmem > 0 then (n.mem or 0) / n.maxmem else 0
                return { voyant = VERT, cpu = n.cpu or 0, ram = ram }
            end
        end
        return { voyant = ORANGE, message = "nœud inconnu" }
    end
    return lire_cluster(p, noeuds)
end

-- Une adresse IPv4 : quatre nombres de 0 à 255, sans zéro en tête (010
-- pourrait être lu en octal, et un navigateur refuse 08).
local function ipv4_valide(s)
    local octets = { string.match(s, "^(%d+)%.(%d+)%.(%d+)%.(%d+)$") }
    if #octets ~= 4 then
        return false
    end
    for _, o in octets do
        if #o > 3 or tonumber(o) > 255 or string.match(o, "^0%d") then
            return false
        end
    end
    return true
end

-- Le nombre de groupes de 1 à 4 chiffres hexadécimaux séparés par « : »,
-- 0 pour rien, `nil` si un groupe est vide ou mal formé.
local function groupes_ipv6(partie)
    if partie == "" then
        return 0
    end
    local n = 0
    for g in string.gmatch(partie .. ":", "([^:]*):") do
        if not string.match(g, "^%x%x?%x?%x?$") then
            return nil
        end
        n += 1
    end
    return n
end

-- Une adresse IPv6 : huit groupes, ou moins avec un seul « :: » ; les deux
-- derniers peuvent s'écrire en IPv4 (::ffff:192.168.4.125).
local function ipv6_valide(s)
    local v4 = string.match(s, ":([%d%.]+)$")
    if v4 and string.find(v4, ".", 1, true) then
        if not ipv4_valide(v4) then
            return false
        end
        s = string.sub(s, 1, #s - #v4) .. "0:0"
    end
    local debut = string.find(s, "::", 1, true)
    if not debut then
        return groupes_ipv6(s) == 8
    end
    if string.find(s, "::", debut + 1, true) then
        return false
    end
    local avant, apres = groupes_ipv6(string.sub(s, 1, debut - 1)), groupes_ipv6(string.sub(s, debut + 2))
    return avant ~= nil and apres ~= nil and avant + apres <= 7
end

-- Un nom d'hôte : des étiquettes de 1 à 63 lettres, chiffres ou tirets, sans
-- tiret au bord, séparées par des points (un point final est permis) ; 253
-- octets au plus. Des chiffres seuls seraient une IPv4.
local function nom_valide(s)
    s = string.match(s, "^(.-)%.?$")
    if s == "" or #s > 253 or string.match(s, "^[%d%.]+$") then
        return false
    end
    for e in string.gmatch(s .. ".", "([^.]*)%.") do
        if #e > 63 or not string.match(e, "^%w[%w%-]*$") or string.match(e, "%-$") then
            return false
        end
    end
    return true
end

-- L'hôte et le port d'une adresse http ou https : https://192.168.4.125:8007,
-- https://[fd00::7]:8007, ou le port par défaut du schéma (80 en http, 443 en
-- https). `nil` si elle est mal formée.
local function hote_port(adresse)
    local schema, autorite, reste = string.match(adresse, "^(%a+)://([^/?#]*)(.*)$")
    schema = schema and string.lower(schema)
    if schema ~= "http" and schema ~= "https" then
        return nil
    end
    if reste ~= "" and not string.match(reste, "^[/?#]") then
        return nil
    end
    -- Sans l'utilisateur éventuel (moi@pbs).
    autorite = string.match(autorite, "^[^@]*@(.*)$") or autorite
    local hote, suite = string.match(autorite, "^%[([^%]]*)%](.*)$")
    if hote then
        if not ipv6_valide(hote) then
            return nil
        end
    else
        hote, suite = string.match(autorite, "^([^:]*)(.*)$")
        if not (ipv4_valide(hote) or nom_valide(hote)) then
            return nil
        end
    end
    -- Rien, ou « : » suivi du port.
    local n = if suite == "" then (if schema == "http" then 80 else 443) else tonumber(string.match(suite, "^:(%d+)$"))
    if not n or n < 1 or n > 65535 then
        return nil
    end
    return hote, n
end

-- Proxmox ne voit pas la VM tourner : on demande à la VM elle-même. Il suffit
-- que le port de son adresse directe accepte la connexion ; sinon le voyant
-- de Proxmox (`etat`) reste.
local function verifier_direct(key, etat)
    local hote, port = hote_port(key.params.direct)
    if not hote then
        key.state.etat = { voyant = ORANGE, message = "adresse ?" }
        return
    end
    net.connect(hote, port, function(key, r)
        key.state.attente = false
        key.state.etat = if r.error then etat else { voyant = VERT, message = { "en ligne", "sans PVE" } }
    end)
    -- La vérification est partie : on attend sa réponse avant de redemander.
    key.state.attente = true
end

local function xml(s)
    return (string.gsub(s, '[&<>"]', { ["&"] = "&amp;", ["<"] = "&lt;", [">"] = "&gt;", ['"'] = "&quot;" }))
end

local function texte(x, y, taille, couleur, contenu, ancre)
    return string.format(
        '<text x="%g" y="%g" font-family="%s" font-size="%g" fill="%s" text-anchor="%s">%s</text>',
        x,
        y,
        POLICE,
        taille,
        couleur,
        ancre or "start",
        xml(contenu)
    )
end

-- Une barre étiquetée : libellé à gauche, pourcentage à droite, jauge dessous.
local function barre(y, libelle, v)
    v = math.clamp(v, 0, 1)
    local couleur = if v >= 0.9 then ROUGE elseif v >= 0.75 then ORANGE else "#4ea1ff"
    local plein = if v > 0
        then string.format('<rect x="8" y="%g" width="%.1f" height="9" rx="3" fill="%s"/>', y + 5, 84 * v, couleur)
        else ""
    return texte(8, y, 14, "#b8b8b8", libelle)
        .. texte(92, y, 14, "#ffffff", string.format("%d %%", math.floor(v * 100 + 0.5)), "end")
        .. string.format('<rect x="8" y="%g" width="84" height="9" rx="3" fill="#2e2e2e"/>', y + 5)
        .. plein
end

-- Le titre tient à gauche du voyant (71 unités) : un nom long rapetisse,
-- puis est coupé.
local function titre_ajuste(titre)
    local n = utf8.len(titre) or #titre
    local taille = math.clamp(112 / math.max(n, 1), 11, 20)
    local max = math.floor(71 / (0.6 * taille))
    if n > max then
        titre = string.sub(titre, 1, utf8.offset(titre, max) - 1) .. "…"
    end
    return texte(8, 27, taille, "#ffffff", titre)
end

-- La touche entière en SVG : titre et voyant en haut, barres ou message dessous.
local function dessin(titre, etat)
    local svg = {
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">',
        titre_ajuste(titre),
        string.format(
            '<circle cx="88" cy="19" r="7" fill="%s" stroke="#000000" stroke-opacity="0.35" stroke-width="2"/>'
                .. '<circle cx="85.5" cy="16.5" r="2.4" fill="#ffffff" fill-opacity="0.45"/>',
            etat.voyant or GRIS
        ),
    }
    if etat.cpu then
        table.insert(svg, barre(52, "CPU", etat.cpu))
        table.insert(svg, barre(82, "RAM", etat.ram))
    else
        local lignes = etat.message or "…"
        if type(lignes) == "string" then
            lignes = { lignes }
        end
        -- Une ou deux lignes, centrées dans le bas de la touche.
        local y = if #lignes > 1 then 60 else 70
        for _, l in lignes do
            table.insert(svg, texte(50, y, 15, "#d0d0d0", l, "middle"))
            y += 22
        end
    end
    table.insert(svg, "</svg>")
    return table.concat(svg)
end

return {
    button = {
        label = "Proxmox",
        description = "État d'un serveur Proxmox VE ; l'appui ouvre son interface",
        params = {
            {
                name = "hote",
                kind = "text",
                label = "Adresse",
                help = "Interface web du nœud : https://pve1:8006",
            },
            { name = "noeud", kind = "text?", label = "Nœud", help = "Nom du nœud (pve1) ; vide : tout le cluster" },
            {
                name = "vm",
                kind = "text?",
                label = "VM",
                help = "Numéro (103) ou nom (TrueNAS) d'une VM ou d'un conteneur ; demande un jeton",
            },
            {
                name = "direct",
                kind = "text?",
                label = "Adresse directe",
                help = "Avec une VM : interface de son service (https://192.168.4.125:8007), vérifiée quand Proxmox ne la voit pas tourner, ouverte à l'appui",
            },
            {
                name = "jeton",
                kind = "secret?",
                label = "Jeton d'API",
                help = "Secret du trousseau qui contient deck@pve!deckoder=…, rôle PVEAuditor ; vide : seulement joignable ou non",
            },
            {
                name = "vms",
                kind = "text?",
                label = "VM à surveiller",
                help = "Sans nœud ni VM : numéros ou noms, séparés par des virgules, qui doivent tourner",
            },
            { name = "titre", kind = "text?", label = "Titre", help = "Par défaut, le nœud ou l'adresse" },
            {
                name = "calque",
                kind = "layer?",
                label = "Calque à l'appui",
                help = "Un appui affiche ou cache ce calque au lieu d'ouvrir l'interface web",
            },
            { name = "intervalle", kind = "number", default = 30, label = "Intervalle (s)" },
            {
                name = "intervalle_cache",
                kind = "number?",
                label = "Intervalle caché (s)",
                help = "Quand la touche n'est pas affichée ; vide : aucune requête",
            },
        },
    },

    every = 1,
    -- Cachée : en pause, ou au rythme de `intervalle_cache` (voir init).
    every_hidden = false,

    -- Relancé quand le script est rechargé ou que les paramètres changent : la
    -- cadence cachée suit `intervalle_cache` dès le départ, avant la première
    -- décision.
    init = function(key)
        local p, s = key.params, key.state
        local cache = p.intervalle_cache or 0
        key.every_hidden = if cache > 0 then cache else false
        -- La réponse attendue par l'ancienne version ne viendra plus : on
        -- redemande au premier tick. Une réponse obtenue pour un autre serveur,
        -- une autre VM ou un autre jeton ne vaut plus (un appui ouvrirait
        -- l'ancienne VM). Le jeton compte par son identifiant, la partie avant
        -- « = » (deck@pve!deckoder), à qui Proxmox donne ses droits : il n'a
        -- rien de secret, et le secret lui-même n'est jamais gardé ici.
        s.attente, s.demande = nil, nil
        local jeton = if p.jeton then string.match(p.jeton, "^([^=]*)=") or "?" else "-"
        local vue = table.concat({
            p.hote,
            tostring(p.noeud),
            tostring(p.vm),
            tostring(p.vms),
            jeton,
        }, "\n")
        local pour = vue .. "\n" .. tostring(p.direct)
        if s.pour ~= pour then
            s.etat, s.pour = nil, pour
        end
        -- Le nom de la VM ne dépend pas de l'adresse directe.
        if s.vue ~= vue then
            s.nom, s.vue = nil, vue
        end
    end,

    tick = function(key)
        local p, s = key.params, key.state
        local hote = string.gsub(p.hote, "/+$", "")
        -- Cachée, la touche demande au rythme de ses tick cachés.
        local pas = if key.hidden then p.intervalle_cache or p.intervalle else p.intervalle
        if not s.attente and (not s.demande or deck.now() - s.demande >= pas) then
            local url, options = hote .. "/", nil
            if p.jeton then
                url = hote
                    .. (if p.vm
                        then "/api2/json/cluster/resources?type=vm"
                        elseif p.noeud then "/api2/json/nodes"
                        else "/api2/json/cluster/resources")
                options = { headers = { Authorization = "PVEAPIToken=" .. p.jeton } }
            end
            net.http(url, options, function(key, r)
                -- Libérée d'abord : une erreur plus bas ne bloque pas les
                -- demandes suivantes.
                key.state.attente = false
                local etat = lire(key.params, r)
                -- Le nom de la VM reste au titre quand Proxmox ne répond plus.
                key.state.nom = etat.nom or key.state.nom
                if etat.voyant == ROUGE and key.params.vm and key.params.direct then
                    if key.hidden and (key.params.intervalle_cache or 0) <= 0 then
                        -- Cachée entre-temps, en pause : rien ne part. Elle
                        -- redemande dès qu'elle réapparaît.
                        key.state.demande = nil
                    else
                        verifier_direct(key, etat)
                    end
                else
                    key.state.etat = etat
                end
            end)
            s.demande, s.attente = deck.now(), true
        end
        local etat = s.etat or {}
        local titre = p.titre
            or (if p.vm then etat.nom or s.nom or tostring(p.vm) else p.noeud)
            or string.match(hote, "^%a+://([^/:]+)")
            or hote
        key.icon = dessin(titre, etat)
        key.icon_scale = 1
        key.text = nil
    end,

    press = function(key)
        if key.params.calque then
            deck.toggle(key.params.calque)
            return
        end
        if key.params.vm and key.params.direct then
            deck.open(key.params.direct)
            return
        end
        local hote = string.gsub(key.params.hote, "/+$", "")
        local vm = key.state.etat and key.state.etat.vm
        -- L'interface s'ouvre sur la VM : « qemu/103 » dans l'adresse.
        deck.open(if vm then hote .. "/#v1:0:=" .. string.gsub(vm, "/", "%%2F") .. ":4:::::::" else hote)
    end,
}
