#!/bin/sh
set -eu
case "${1:---user}" in
    --user) prefix=$HOME/.local; unit=miocube-user.service; scope=--user ;;
    --system) [ "$(id -u)" = 0 ] || exit 1
        prefix=/usr/local; unit=miocube.service; scope=--system ;;
    *) echo "usage: uninstall.sh [--user|--system]" >&2; exit 2 ;;
esac
state=$prefix/lib/miocube-tar
[ -f "$state/manifest" ] || exit 0
if command -v systemctl >/dev/null && systemctl "$scope" is-active --quiet "$unit"; then
    echo "Stop $unit before uninstalling" >&2; exit 1
fi
while read -r inode crc size path; do
    case "$path" in
        *..*) exit 1 ;;
        bin/miocube|bin/MioCube-Onboarding|lib/miocube-tar/uninstall.sh|lib/systemd/system/"$unit"|share/systemd/user/"$unit"|share/applications/miocube.desktop|share/doc/miocube/*|share/icons/hicolor/*/apps/miocube*) ;;
        *) echo "Unexpected manifest path: $path" >&2; exit 1 ;;
    esac
    dest=$prefix/$path
    if [ -f "$dest" ] && [ ! -L "$dest" ] && [ "$(stat -c '%d:%i' "$dest")" = "$inode" ] &&
        [ "$(cksum <"$dest")" = "$crc $size" ]; then
        rm -- "$dest"
    elif [ -e "$dest" ] || [ -L "$dest" ]; then
        echo "Preserving replacement: $dest" >&2
    fi
done <"$state/manifest"
rm -f "$state/manifest"
rmdir "$state" 2>/dev/null || :
if command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then systemctl "$scope" daemon-reload || :; fi
if [ -d "$prefix/share/applications" ] && command -v update-desktop-database >/dev/null; then
    update-desktop-database -q "$prefix/share/applications" || :
fi
if [ -d "$prefix/share/icons/hicolor" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || :
fi
