-- Nombre de messages non lus dans les boîtes de réception de Thunderbird. Un
-- appui affiche le courrier.

return {
    tick = function(key)
        local c = app.context()
        if c ~= nil and c.app == "thunderbird" then
            key.state.n = c.unread
        end
        local n = key.state.n
        local mail = app.command("mail")
        key.icon = mail and mail.icon
        key.text = if n == nil then "Courrier" elseif n < 2 then n .. " non lu" else n .. " non lus"
        key.background = if n ~= nil and n > 0 then "#1d3b5a" else nil
    end,

    press = function(key)
        app.invoke("mail")
    end,
}
