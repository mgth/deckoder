-- Type de bouton « Météo » : température et temps du moment, d'après
-- Open-Meteo (gratuit, sans clé). Rafraîchi tous les quarts d'heure.

local URL = "https://api.open-meteo.com/v1/forecast?latitude=%s&longitude=%s"
    .. "&current=temperature_2m,weather_code,is_day"

-- Codes météo de l'OMM → icônes du thème.
local function icone(code, jour)
    local nuit = if jour then "" else "-night"
    if code == 0 then return "weather-clear" .. nuit end
    if code <= 2 then return "weather-few-clouds" .. nuit end
    if code == 3 then return "weather-overcast" end
    if code <= 48 then return "weather-fog" end
    if code <= 57 then return "weather-showers-scattered" end
    if code <= 67 or (code >= 80 and code <= 82) then return "weather-showers" end
    if code <= 77 or code == 85 or code == 86 then return "weather-snow" end
    return "weather-storm"
end

local RAFRAICHIR = 15 * 60

return {
    button = {
        label = "Météo",
        description = "Température et temps du moment (Open-Meteo)",
        params = {
            { name = "latitude", kind = "number", label = "Latitude" },
            { name = "longitude", kind = "number", label = "Longitude" },
            { name = "lieu", kind = "text?", label = "Lieu", help = "Affiché sous la température" },
        },
    },

    every = 60,

    -- Relancé quand le script est rechargé ou que les paramètres changent :
    -- la réponse attendue par l'ancienne version ne viendra plus, on redemande
    -- au premier tick au lieu d'attendre le prochain quart d'heure.
    init = function(key)
        if key.state.attente then
            key.state.demande, key.state.attente = nil, nil
        end
    end,

    tick = function(key)
        local s, p = key.state, key.params
        -- Un autre lieu : l'ancienne mesure ne vaut plus, on redemande.
        local lieu = string.format("%s,%s", p.latitude, p.longitude)
        if s.lieu ~= lieu then
            s.lieu, s.temp, s.mesure, s.demande, s.erreur = lieu, nil, nil, nil, nil
        end
        if not s.demande or deck.now() - s.demande >= RAFRAICHIR then
            net.http(string.format(URL, p.latitude, p.longitude), function(key, r)
                key.state.attente = nil
                -- Réponse à une demande pour un lieu changé depuis : ignorée.
                if key.state.lieu ~= lieu then
                    return
                end
                local ok, donnees = pcall(net.json_decode, r.body or "")
                local c = r.status == 200 and ok and donnees and donnees.current
                if not c then
                    key.state.erreur = r.error or ("HTTP " .. r.status)
                    return
                end
                key.state.erreur = nil
                key.state.temp = c.temperature_2m
                key.state.icone = icone(c.weather_code, c.is_day == 1)
                key.state.mesure = deck.now()
            end)
            s.demande, s.attente = deck.now(), true
        end
        if s.temp then
            -- Mesure périmée : dernier échec, ou plus de deux rafraîchissements.
            local perimee = s.erreur ~= nil or deck.now() - s.mesure > 2 * RAFRAICHIR
            key.icon = s.icone
            key.text = string.format("%.0f °C", s.temp)
                .. (if perimee then " ?" else "")
                .. if p.lieu then "\n" .. p.lieu else ""
        else
            key.icon = "weather-none-available"
            key.text = if s.erreur then "Météo ?" else "Météo…"
        end
    end,
}
