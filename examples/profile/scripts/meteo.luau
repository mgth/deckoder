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

    tick = function(key)
        local s = key.state
        if not s.demande or deck.now() - s.demande >= RAFRAICHIR then
            s.demande = deck.now()
            local p = key.params
            net.http(string.format(URL, p.latitude, p.longitude), function(key, r)
                if r.status ~= 200 then
                    key.state.erreur = r.error or ("HTTP " .. r.status)
                    return
                end
                local c = net.json_decode(r.body).current
                key.state.erreur = nil
                key.state.temp = c.temperature_2m
                key.state.icone = icone(c.weather_code, c.is_day == 1)
            end)
        end
        if s.temp then
            key.icon = s.icone
            key.text = string.format("%.0f °C", s.temp)
                .. if key.params.lieu then "\n" .. key.params.lieu else ""
        else
            key.icon = "weather-none-available"
            key.text = if s.erreur then "Météo ?" else "Météo…"
        end
    end,
}
