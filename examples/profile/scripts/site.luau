-- Type de bouton « Site web » : posé depuis l'éditeur (sélectionner une case
-- vide), qui affiche un formulaire pour ses paramètres.

return {
    button = {
        label = "Site web",
        description = "Ouvre une adresse dans le navigateur",
        params = {
            { name = "url", kind = "text", label = "Adresse" },
            { name = "titre", kind = "text?", label = "Titre" },
            { name = "icone", kind = "icon", label = "Icône", default = "internet-web-browser" },
        },
    },

    tick = function(key)
        local p = key.params
        key.icon = p.icone
        -- Sans titre, le nom de domaine : https://kde.org/fr → kde.org
        key.text = p.titre or string.match(p.url or "", "^%a+://([^/]+)") or p.url
    end,

    press = function(key)
        deck.open(key.params.url)
    end,
}
