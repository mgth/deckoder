-- Horloge : l'heure en grand, le jour en dessous.
-- params : secondes = true pour afficher les secondes.

local jours = { "dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam." }

return {
    every = 1,

    tick = function(key)
        local t = os.date("*t")
        local heure = if key.params.secondes
            then string.format("%02d:%02d:%02d", t.hour, t.min, t.sec)
            else string.format("%02d:%02d", t.hour, t.min)
        key.text = heure .. "\n" .. jours[t.wday] .. " " .. t.day
        key.text_position = "center"
        key.text_size = 0.22
        key.bold = true
    end,
}
