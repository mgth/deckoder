-- Type de bouton « Raccourci clavier » : un titre, une icône, une combinaison.

return {
    button = {
        label = "Raccourci clavier",
        description = "Envoie une combinaison de touches à la fenêtre active",
        params = {
            { name = "touches", kind = "keys", label = "Touches", help = "ctrl+shift+p, ctrl+k ctrl+c…" },
            { name = "titre", kind = "text?", label = "Titre" },
            { name = "icone", kind = "icon?", label = "Icône" },
        },
    },

    tick = function(key)
        key.text = key.params.titre or key.params.touches
        key.icon = key.params.icone
    end,

    press = function(key)
        deck.keys(key.params.touches)
    end,
}
