#!/bin/sh
set -eu
umask 022
cd "$(dirname "$0")"
if [ -e /usr/bin/miocube ] || [ -e /usr/bin/MioCube-Onboarding ] ||
    [ "$(dpkg-query -W -f='${db:Status-Status}' miocube 2>/dev/null || :)" = installed ]; then
    echo "MioCube already installed by the system; refusing to shadow it" >&2
    exit 1
fi

# Share scope, lock, path validation and pending-transaction recovery with
# the archive uninstaller. The lock remains held until this shell exits.
set -- "${1:---user}" --prepare
. ./uninstall.sh
mkdir "$state"
token=$(cat /proc/sys/kernel/random/uuid)
(cd payload && find bin share lib/systemd -type f -print) >"$state/list"
LC_ALL=C sort -o "$state/list" "$state/list"
{
    printf '%s\n' "$token"
    while IFS= read -r path; do
        case "$path" in */systemd/*) [ "${path##*/}" = "$unit" ] || continue ;; esac
        printf '%s\n' "$path"
    done <"$state/list"
    printf '%s\n' lib/miocube-tar/uninstall.sh
} >"$state/next"
mv -T "$state/next" "$state/plan"
sync -f "$state"
{
    read -r token
    while IFS= read -r path; do
        stage_dir "$path"
        if [ -e "$dest" ] || [ -L "$dest" ] || [ -e "$stage" ] || [ -L "$stage" ]; then
            echo "Refusing to overwrite $dest" >&2; exit 1
        fi
    done
} <"$state/plan"

# No final names exist during copying. A failed copy can leave only an
# item in the private directory named by the durable plan.
set --
devices=
{
    read -r token
    while IFS= read -r path; do
        stage_dir "$path"
        source=payload/$path
        case "$path" in
            bin/*) mode=755 ;;
            lib/miocube-tar/uninstall.sh) source=uninstall.sh; mode=755 ;;
            *) mode=644 ;;
        esac
        mkdir -p "${dest%/*}"
        mkdir -m 700 "$stage"
        cat "$source" >"$stage/item"
        chmod "$mode" "$stage/item"
        inode=$(stat -c '%d:%i' "$stage/item")
        # Stage and final link share a parent. Keep one stable syncfs
        # argument per device for both phases, including split mounts.
        device=${inode%%:*}
        case " $devices " in
            *" $device "*) ;;
            *) devices="$devices $device"; set -- "$@" "${dest%/*}" ;;
        esac
        digest=$(cksum <"$stage/item")
        printf '%s %s %s\n' "$inode" "$digest" "$path" >>"$state/records"
    done
} <"$state/plan"
sync -f -- "$@"
mv -T "$state/records" "$state/publishing"
sync -f "$state"
while read -r inode crc size path; do
    stage_dir "$path"
    # link(2) is atomic and refuses even a dangling symlink or directory.
    ln -T -- "$stage/item" "$dest"
    rm -- "$stage/item"
    rmdir -- "$stage"
done <"$state/publishing"
sync -f -- "$@"
mv -T "$state/publishing" "$state/manifest"
sync -f "$state"
rm "$state/list" "$state/plan"
sync -f "$state"
if command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then systemctl "$scope" daemon-reload || :; fi
if [ -f "$prefix/share/applications/miocube.desktop" ]; then
    if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$prefix/share/applications" || :; fi
    if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || :; fi
fi
echo "Installed $prefix/bin/miocube. Service not enabled. See share/doc/miocube/README.md."
echo "Uninstall: $state/uninstall.sh $scope"
