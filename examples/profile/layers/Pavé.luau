-- Calque généré : un pavé numérique sur les colonnes de droite.
-- Le script tourne au chargement du profil ; pos(ligne, colonne) donne la clé
-- "ligne,colonne", layer.cols le nombre de colonnes du deck.

local touches = {
    { "7", "8", "9", "⌫" },
    { "4", "5", "6", "0" },
    { "1", "2", "3", "⏎" },
}
local speciales = { ["⌫"] = "BackSpace", ["⏎"] = "Return" }

-- Il faut 5 colonnes (le pavé et « Fermer ») et 3 lignes.
if layer.cols < 5 or layer.rows < 3 then
    return {
        fill = { "1,1" },
        buttons = {
            [pos(1, 1)] = {
                text = "Pavé :\ndeck trop\npetit",
                action = { type = "layer", op = "hide", layer = layer.name },
            },
        },
    }
end

local first = layer.cols - 3
local buttons = {}
for r, ligne in touches do
    for c, t in ligne do
        local action = if speciales[t]
            then { type = "keys", keys = speciales[t] }
            else { type = "type", text = t }
        buttons[pos(r, first + c - 1)] = {
            text = t,
            text_size = 0.4,
            text_position = "center",
            action = action,
        }
    end
end

buttons[pos(1, first - 1)] = {
    text = "Fermer",
    action = { type = "layer", op = "hide", layer = layer.name },
}

return {
    fill = { "1," .. (first - 1) .. "-3," .. layer.cols },
    buttons = buttons,
}
