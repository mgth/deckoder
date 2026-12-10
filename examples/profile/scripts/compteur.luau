-- Compteur : chaque appui ajoute `pas`. Garder la touche appuyée plus d'une
-- seconde le remet à zéro sans attendre qu'on la relâche ; la touche passe
-- alors à l'orange jusqu'au relâchement.
-- params : titre = "Cafés", pas = 1

local APPUI_LONG = 1

return {
    init = function(key)
        key.state.n = key.state.n or 0
    end,

    press = function(key)
        key.state.appui = deck.now()
        key.state.remis = false
    end,

    release = function(key)
        local st = key.state
        -- Après une remise à zéro, le relâchement ne compte pas.
        if not st.remis then
            st.n += key.params.pas or 1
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
            st.n, st.remis = 0, true
        end
        key.text = (key.params.titre or "Compteur") .. "\n" .. st.n
        key.text_position = "center"
        key.background = if st.remis then "#8a5a12" else nil
        -- Tant que la touche est tenue, pour voir la remise à zéro arriver.
        key.every = if st.appui and not st.remis then 0.1 else nil
    end,
}
