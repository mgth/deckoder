-- Une commande de l'application qui a le focus (FreeCAD, Firefox…), avec le
-- libellé et l'icône qu'elle a en ce moment : « Couper le son » devient
-- « Remettre le son ». Fond bleu quand elle est active, texte gris quand elle
-- n'a rien à faire.
-- params : commande = "mute", texte = "Son" pour garder toujours ce libellé.

return {
    tick = function(key)
        local c = app.command(key.params.commande)
        key.icon = c and c.icon
        key.text = key.params.texte or (c and c.label) or key.params.commande
        local possible = c ~= nil and c.enabled
        key.text_color = if possible then nil else "#6b7078"
        key.icon_scale = if possible then nil else 0.35
        key.background = if possible and c.checked then "#1d3b5a" else nil
    end,

    press = function(key)
        app.invoke(key.params.commande)
    end,
}
