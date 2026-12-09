-- Chronomètre : un appui démarre ou arrête, un appui long (plus d'une
-- seconde) remet à zéro.

local function duree(s)
    local m = math.floor(s / 60)
    return string.format("%d:%04.1f", m, s - m * 60)
end

local function ecoule(st)
    return st.total + (if st.depart then deck.now() - st.depart else 0)
end

return {
    init = function(key)
        key.state.total = key.state.total or 0
    end,

    press = function(key)
        key.state.appui = deck.now()
    end,

    release = function(key)
        local st = key.state
        if st.appui and deck.now() - st.appui > 1 then
            st.total, st.depart = 0, nil
        elseif st.depart then
            st.total = ecoule(st)
            st.depart = nil
        else
            st.depart = deck.now()
        end
    end,

    tick = function(key)
        local st = key.state
        key.text = "Chrono\n" .. duree(ecoule(st))
        key.text_position = "center"
        key.background = if st.depart then "#1d3a2b" else nil
        -- Rafraîchi dix fois par seconde seulement quand il tourne.
        key.every = if st.depart then 0.1 else nil
    end,
}
