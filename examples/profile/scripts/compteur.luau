-- Compteur : chaque appui ajoute `pas`, un appui long remet à zéro.
-- params : titre = "Cafés", pas = 1

return {
    init = function(key)
        key.state.n = key.state.n or 0
    end,

    press = function(key)
        key.state.appui = deck.now()
    end,

    release = function(key)
        local st = key.state
        if deck.now() - (st.appui or 0) > 1 then
            st.n = 0
        else
            st.n += key.params.pas or 1
        end
    end,

    tick = function(key)
        key.text = (key.params.titre or "Compteur") .. "\n" .. key.state.n
        key.text_position = "center"
    end,
}
