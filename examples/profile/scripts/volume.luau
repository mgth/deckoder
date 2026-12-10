-- Volume de la sortie par défaut : appui court pour couper / rétablir,
-- appui long (plus d'une demi-seconde) pour régler au niveau voulu.
-- params : micro = true pour agir sur le micro, niveau = 30 (en %).

local function device(key)
    return if key.params.micro then "input" else "output"
end

return {
    every = 0.5,

    press = function(key)
        key.state.down = deck.now()
    end,

    release = function(key)
        if deck.now() - (key.state.down or 0) > 0.5 then
            deck.set_volume((key.params.niveau or 30) .. "%", device(key))
        else
            deck.set_volume("toggle_mute", device(key))
        end
    end,

    -- Appui interrompu (deck débranché, session verrouillée, touche modifiée
    -- pendant l'appui) : rien ne change.
    cancel = function(key)
        key.state.down = nil
    end,

    tick = function(key)
        local level, muted = deck.volume(device(key))
        local label = if key.params.micro then "Micro" else "Son"
        if level == nil then
            key.text = label .. "\n?"
        elseif muted then
            key.text = label .. "\ncoupé"
            key.background = "#5a1d1d"
        else
            key.text = label .. "\n" .. math.floor(level * 100 + 0.5) .. " %"
            key.background = nil
        end
    end,
}
