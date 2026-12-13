#!/bin/sh
set -eu
umask 022
cd "$(dirname "$0")"
case "${1:---user}" in
    --user) prefix=$HOME/.local; unit=miocube-user.service; scope=--user ;;
    --system)
        [ "$(id -u)" = 0 ] || { echo "Use root for --system" >&2; exit 1; }
        prefix=/usr/local; unit=miocube.service; scope=--system ;;
    *) echo "usage: install.sh [--user|--system]" >&2; exit 2 ;;
esac
if [ -e /usr/bin/miocube ] || [ -e /usr/bin/MioCube-Onboarding ] ||
    [ "$(dpkg-query -W -f='${db:Status-Status}' miocube 2>/dev/null || :)" = installed ]; then
    echo "MioCube already installed by the system; refusing to shadow it" >&2
    exit 1
fi
state=$prefix/lib/miocube-tar
mkdir -p "$prefix/lib"
mkdir "$state" || { echo "Existing tar installation; uninstall it first" >&2; exit 1; }
trap 'rm -f "$state/plan"; rmdir "$state" 2>/dev/null || :' EXIT
# Paths come exclusively from the staged, fixed-prefix package payload.
(cd payload && find bin share lib/systemd -type f -print | LC_ALL=C sort) >"$state/plan"
while IFS= read -r path; do
    case "$path" in */systemd/*) [ "${path##*/}" = "$unit" ] || continue ;; esac
    if [ -e "$prefix/$path" ] || [ -L "$prefix/$path" ]; then
        echo "Refusing to overwrite $prefix/$path" >&2; exit 1
    fi
done <"$state/plan"
: >"$state/manifest"
while IFS= read -r path; do
    case "$path" in
        */systemd/*) [ "${path##*/}" = "$unit" ] || continue; mode=644 ;;
        bin/*) mode=755 ;;
        share/*) mode=644 ;;
        *) exit 1 ;;
    esac
    dest=$prefix/$path
    mkdir -p "$(dirname "$dest")"
    (set -C; cat "payload/$path" >"$dest")
    chmod "$mode" "$dest"
    printf '%s %s %s\n' "$(stat -c '%d:%i' "$dest")" "$(cksum <"$dest")" "$path" >>"$state/manifest"
done <"$state/plan"
install -m 755 uninstall.sh "$state/uninstall.sh"
printf '%s %s %s\n' "$(stat -c '%d:%i' "$state/uninstall.sh")" "$(cksum <"$state/uninstall.sh")" lib/miocube-tar/uninstall.sh >>"$state/manifest"
if command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then systemctl "$scope" daemon-reload || :; fi
if [ -f "$prefix/share/applications/miocube.desktop" ]; then
    if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$prefix/share/applications" || :; fi
    if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || :; fi
fi
echo "Installed $prefix/bin/miocube. Service not enabled. See share/doc/miocube/README.md."
echo "Uninstall: $state/uninstall.sh $scope"
