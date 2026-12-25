-- Chronomètre : un appui démarre ou arrête. Garder la touche appuyée plus
-- d'une seconde le remet à zéro sans attendre qu'on la relâche ; la touche
-- passe alors à l'orange jusqu'au relâchement.

local APPUI_LONG = 1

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
        key.state.remis = false
    end,

    release = function(key)
        local st = key.state
        -- Après une remise à zéro, le relâchement ne fait rien de plus.
        if not st.remis then
            if st.depart then
                st.total = ecoule(st)
                st.depart = nil
            else
                st.depart = deck.now()
            end
        end
        st.appui, st.remis = nil, false
    end,

    -- Appui interrompu (deck débranché, session verrouillée, touche modifiée
    -- pendant l'appui) : oublié, sans
    -- compter ni remettre à zéro.
    cancel = function(key)
        key.state.appui, key.state.remis = nil, false
    end,

    tick = function(key)
        local st = key.state
        if st.appui and not st.remis and deck.now() - st.appui >= APPUI_LONG then
            st.total, st.depart, st.remis = 0, nil, true
        end
        key.text = "Chrono\n" .. duree(ecoule(st))
        key.text_position = "center"
        key.background = if st.remis then "#8a5a12" elseif st.depart then "#1d3a2b" else nil
        -- Rafraîchi dix fois par seconde quand il tourne ou que la touche est
        -- tenue, pour voir la remise à zéro arriver.
        key.every = if st.depart or (st.appui and not st.remis) then 0.1 else nil
    end,
}
