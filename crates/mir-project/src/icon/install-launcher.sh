#!/bin/sh
# Register this extracted game with the current user's desktop.
set -eu
case "$0" in
    */*) directory=${0%/*}; directory=${directory:-/} ;;
    *) directory=. ;;
esac
# The suffix keeps command substitution from stripping a newline at the end of a folder name.
app_dir=$(CDPATH= cd -P -- "$directory" && printf '%s/.' "$PWD")
app_dir=${app_dir%/.}
data=${XDG_DATA_HOME:-"$HOME/.local/share"}
case "$data" in /*) ;; *) data="$HOME/.local/share" ;; esac
id=@APP_ID@
applications="$data/applications"
mkdir -p -- "$applications"
for icon in "$app_dir"/share/icons/hicolor/*/apps/"$id.png"; do
    [ -f "$icon" ] || continue
    relative=${icon#"$app_dir"/share/}
    mkdir -p -- "$(dirname -- "$data/$relative")"
    install -m 644 "$icon" "$data/$relative"
done
temp=$(mktemp -- "$applications/.$id.XXXXXX")
trap 'rm -f "$temp"' 0
# Escape the quoted Exec argument, then the desktop file's string-value layer.
# A literal percent must survive field-code expansion as well.
escaped=$(MIR_LAUNCH_EXEC="$app_dir/mir-game" awk 'BEGIN {
    path = ENVIRON["MIR_LAUNCH_EXEC"]
    for (i = 1; i <= length(path); i++) {
        c = substr(path, i, 1)
        if (c == "\\") printf "%c%c%c%c", 92, 92, 92, 92
        else if (c == "\"" || c == "$" || c == "`") printf "%c%c%s", 92, 92, c
        else if (c == "%") printf "%%%%"
        else if (c == "\n") printf "%cn", 92
        else if (c == "\r") printf "%cr", 92
        else if (c == "\t") printf "%ct", 92
        else printf "%s", c
    }
}')
while IFS= read -r line; do
    case "$line" in
        Exec=*) printf 'Exec="%s"\n' "$escaped" ;;
        *) printf '%s\n' "$line" ;;
    esac
done < "$app_dir/share/applications/$id.desktop" > "$temp"
chmod 644 "$temp"
mv -f "$temp" "$applications/$id.desktop"
