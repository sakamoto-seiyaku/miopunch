#!/bin/sh
set -eu
umask 022
cd "$(dirname "$0")"
debian_conflict() {
    echo "MioCube: uninstall the Debian package with apt remove miocube before installing the tar package." >&2
    exit 1
}
for path in /usr/bin/miocube /usr/bin/MioCube-Onboarding \
    /usr/lib/systemd/system/miocube.service /lib/systemd/system/miocube.service; do
    if [ -e "$path" ] || [ -L "$path" ]; then debian_conflict; fi
done
case "$(dpkg-query -W -f='${db:Status-Status}' miocube 2>/dev/null || :)" in
    ''|not-installed|config-files) ;;
    *) debian_conflict ;;
esac
tar_unit_conflict() {
    echo "MioCube: $unit is occupied by a different or running system host. Stop and uninstall the old package, or move the conflicting unit or override aside before retrying." >&2
    exit 1
}

# Share scope, lock, path validation and pending-transaction recovery with
# the archive uninstaller. The lock remains held until this shell exits.
set -- "${1:---user}" --prepare
. ./uninstall.sh
if [ "$scope" = --system ]; then
    override=/etc/systemd/system/$unit
    if [ -e "$override" ] || [ -L "$override" ]; then tar_unit_conflict; fi
    if systemd_running; then
        systemctl daemon-reload
        # There must be no effective fragment or running instance before publication.
        load=$(systemctl show --property=LoadState --value "$unit") ||
            [ "$load" = not-found ] || tar_unit_conflict
        [ "$load" = not-found ] && verify_inactive_system_unit || tar_unit_conflict
    fi
fi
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
    printf '%s\n' "$replay_entry"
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
            "$replay_entry") source=uninstall.sh; mode=755 ;;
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
if [ "$scope" = --system ] && systemd_running; then
    systemctl daemon-reload
    if ! verify_tar_unit || ! verify_inactive_system_unit; then
        echo "MioCube: tar files were installed, but systemd did not select the inactive tar host. Undo with $prefix/$replay_entry $scope before retrying." >&2
        exit 1
    fi
elif [ "$scope" = --user ] && command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then
    systemctl "$scope" daemon-reload || :
fi
if [ -f "$prefix/share/applications/miocube.desktop" ]; then
    if command -v update-desktop-database >/dev/null; then update-desktop-database -q "$prefix/share/applications" || :; fi
    if command -v gtk-update-icon-cache >/dev/null; then gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || :; fi
fi
echo "Installed $prefix/bin/miocube. Service not enabled. See share/doc/miocube/README.md."
echo "Uninstall: $prefix/$replay_entry $scope"
