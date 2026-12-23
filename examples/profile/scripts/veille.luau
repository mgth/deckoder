-- Type de bouton « Veille » : un voyant dit si l'ordinateur peut se mettre en
-- veille (vert) ou si un programme l'en empêche (rouge). Bloquée, la touche
-- affiche le nom du premier programme qui bloque, et combien d'autres le font.
-- Gris tant que l'état est inconnu (pas de gestion de l'énergie sur le bus).
--
-- Les programmes viennent de la gestion de l'énergie de KDE (vidéo, musique,
-- présentation…) et des verrous `block` de systemd-logind
-- (`systemd-inhibit --what=sleep`).

local VERT, ROUGE, GRIS = "#2fbf5b", "#e5484d", "#6b6b6b"
local POLICE = "Noto Sans, DejaVu Sans, sans-serif"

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

-- Coupe un nom long en deux lignes, au séparateur (tiret, point, espace…) le
-- plus proche du milieu : « claude-desktop » → « claude- », « desktop ».
local function couper(nom)
    if (utf8.len(nom) or #nom) <= 10 then
        return { nom }
    end
    local coupe, ecart = nil, math.huge
    for i = 2, #nom - 1 do
        if string.find("-_. ", string.sub(nom, i, i), 1, true) then
            local e = math.abs(i - #nom / 2)
            if e < ecart then
                coupe, ecart = i, e
            end
        end
    end
    if not coupe then
        return { nom }
    end
    local fin = if string.sub(nom, coupe, coupe) == " " then coupe - 1 else coupe
    return { string.sub(nom, 1, fin), string.sub(nom, coupe + 1) }
end

-- Le nom du programme, centré sur une ou deux lignes qui tiennent dans la
-- touche : il rapetisse, puis est coupé.
local function nom_ajuste(nom)
    local lignes = couper(nom)
    local plus_long = 1
    for _, l in lignes do
        plus_long = math.max(plus_long, utf8.len(l) or #l)
    end
    local taille = math.clamp(84 * 1.6 / plus_long, 11, 18)
    local max = math.floor(84 / (0.6 * taille))
    local y = if #lignes > 1 then 54 else 64
    local svg = {}
    for _, l in lignes do
        if (utf8.len(l) or #l) > max then
            l = string.sub(l, 1, utf8.offset(l, max) - 1) .. "…"
        end
        table.insert(svg, texte(50, y, taille, "#ffffff", l, "middle"))
        y += taille + 2
    end
    return table.concat(svg)
end

local function autres(n)
    return "+ " .. n .. (if n > 1 then " autres" else " autre")
end

-- Largeur d'un caractère, en fraction de la taille du texte : majorée, pour
-- Noto Sans comme pour DejaVu Sans.
local function largeur(code)
    if code >= 0x2E80 then
        return 1.4 -- idéogrammes, émojis
    elseif code >= 0x80 then
        return if code >= 0xE0 and code <= 0xFF and code ~= 0xE6 then 0.65 else 1.05
    end
    local c = string.char(code)
    if string.find("ijlI.,:;' ", c, 1, true) then
        return 0.36
    elseif string.find("MWm@%", c, 1, true) then
        return 1
    elseif string.find(c, "[%uw+=<>~#&^]") then
        return 0.84
    end
    return 0.65
end

-- Le titre, qui rapetisse puis est coupé pour s'arrêter avant le voyant.
local function titre_ajuste(titre)
    local place = 72
    local total = 0
    for _, code in utf8.codes(titre) do
        total += largeur(code)
    end
    local taille = math.clamp(place / math.max(total, 1), 9, 18)
    if total * taille > place + 0.01 then
        local reste, fin = place / taille - largeur(0x2026), 0
        for i, code in utf8.codes(titre) do
            reste -= largeur(code)
            if reste < 0 then
                break
            end
            fin = i + #utf8.char(code) - 1
        end
        titre = string.sub(titre, 1, fin) .. "…"
    end
    return texte(8, 27, taille, "#ffffff", titre)
end

local function dessin(titre, voyant, lignes)
    local svg = {
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100">',
        titre_ajuste(titre),
        string.format(
            '<circle cx="88" cy="19" r="7" fill="%s" stroke="#000000" stroke-opacity="0.35" stroke-width="2"/>'
                .. '<circle cx="85.5" cy="16.5" r="2.4" fill="#ffffff" fill-opacity="0.45"/>',
            voyant
        ),
    }
    for _, l in lignes do
        table.insert(svg, l)
    end
    table.insert(svg, "</svg>")
    return table.concat(svg)
end

return {
    button = {
        label = "Veille",
        description = "Voyant : mise en veille autorisée ou bloquée, et par quel programme",
        params = {
            { name = "titre", kind = "text", default = "Veille", label = "Titre" },
            { name = "intervalle", kind = "number", default = 2, label = "Intervalle (s)" },
        },
    },

    every = 2,
    -- Cachée, la touche ne demande rien ; elle se remet à jour en réapparaissant.
    every_hidden = false,

    init = function(key)
        key.every = math.max(tonumber(key.params.intervalle) or 2, 0.5)
    end,

    tick = function(key)
        key.icon_scale = 1
        key.text = nil
        local titre = tostring(key.params.titre or "Veille")
        if deck.sleep_inhibitors == nil then
            -- deckoderd plus ancien que ce script.
            key.icon = dessin(titre, GRIS, {
                texte(50, 62, 13, "#d0d0d0", "démon", "middle"),
                texte(50, 80, 13, "#d0d0d0", "à mettre à jour", "middle"),
            })
            return
        end
        local bloqueurs = deck.sleep_inhibitors()
        if bloqueurs == nil then
            key.icon = dessin(titre, GRIS, { texte(50, 70, 15, "#d0d0d0", "?", "middle") })
        elseif #bloqueurs == 0 then
            key.icon = dessin(titre, VERT, { texte(50, 70, 15, "#d0d0d0", "autorisée", "middle") })
        else
            local premier = bloqueurs[1].app
            -- Les autres programmes, chacun une fois (Firefox bloque pour
            -- l'audio et pour la vidéo).
            local vus, n = { [premier] = true }, 0
            for _, b in bloqueurs do
                if not vus[b.app] then
                    vus[b.app], n = true, n + 1
                end
            end
            local lignes = { nom_ajuste(premier) }
            if n > 0 then
                table.insert(lignes, texte(50, 91, 13, "#b8b8b8", autres(n), "middle"))
            else
                table.insert(lignes, texte(50, 91, 13, "#b8b8b8", "bloque", "middle"))
            end
            key.icon = dessin(titre, ROUGE, lignes)
        end
    end,
}
