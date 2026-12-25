#!/bin/sh
# Installe le pont SolidCraft pour cet utilisateur : le programme, son service
# et les calques d'exemple. Rien n'est écrasé dans le profil.
#
#   bridges/solidcraft/install.sh            installer, ou mettre à jour
#   bridges/solidcraft/install.sh --remove   tout retirer
set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
program="$HOME/.local/share/deckoder/bridges/solidcraft"
units="$HOME/.config/systemd/user"
unit=deckoder-solidcraft.service
layers="${XDG_CONFIG_HOME:-$HOME/.config}/deckoder/layers"

case "${1-}" in
"")
    install -Dm644 -t "$program" "$here/deckoder_solidcraft.py" \
        "$here/solidcraft_commands.py" "$root/bridges/python/deckoder_bridge.py"
    install -Dm644 -t "$units" "$root/assets/$unit"
    mkdir -p "$layers"
    for layer in "$root"/examples/profile/layers/SolidCraft*.toml; do
        name=$(basename "$layer")
        if [ ! -e "$layers/$name" ]; then
            install -m644 "$layer" "$layers/$name"
            echo "calque ajouté : $name"
        elif ! cmp -s "$layer" "$layers/$name"; then
            echo "calque gardé tel que vous l'avez modifié : $name"
        fi
    done
    systemctl --user daemon-reload
    systemctl --user enable "$unit"
    systemctl --user restart "$unit"
    echo "Pont SolidCraft installé et démarré."
    ;;
--remove)
    systemctl --user disable --now "$unit" || true
    rm -f "$units/$unit"
    systemctl --user daemon-reload
    rm -rf "$program"
    for layer in "$root"/examples/profile/layers/SolidCraft*.toml; do
        name=$(basename "$layer")
        if cmp -s "$layer" "$layers/$name"; then
            rm "$layers/$name"
        elif [ -e "$layers/$name" ]; then
            echo "calque modifié, laissé en place : $layers/$name"
        fi
    done
    echo "Pont SolidCraft retiré."
    ;;
*)
    echo "usage : install.sh [--remove]" >&2
    exit 2
    ;;
esac
