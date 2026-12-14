#!/bin/sh
set -eu
case "${1:---user}" in
    --user) prefix=$HOME/.local; unit=miocube-user.service; scope=--user ;;
    --system)
        [ "$(id -u)" = 0 ] || { echo "Use root for --system" >&2; exit 1; }
        prefix=/usr/local; unit=miocube.service; scope=--system ;;
    *) echo "usage: uninstall.sh [--user|--system]" >&2; exit 2 ;;
esac
state=$prefix/lib/miocube-tar
replay_entry=lib/miocube-tar/uninstall.sh

systemd_running() {
    # A chroot or container can see the host's /run without booting systemd.
    [ -d /run/systemd/system ] || return 1
    case "$(cat /proc/1/comm)" in systemd|init) return 0 ;; *) return 1 ;; esac
}

verify_inactive_system_unit() {
    # show can return a nonzero exit for a not-found unit with default values.
    active=$(systemctl show --property=ActiveState --value "$unit") ||
        [ "$active" = inactive ] || return 1
    pid=$(systemctl show --property=MainPID --value "$unit") ||
        [ "$pid" = 0 ] || return 1
    case "$active:$pid" in inactive:0|failed:0) return 0 ;; *) return 1 ;; esac
}

verify_tar_unit() {
    fragment=$prefix/lib/systemd/system/$unit
    exe=$prefix/bin/miocube
    effective=$(systemctl show --property=FragmentPath --value "$unit") || return 1
    [ "$effective" = "$fragment" ] && [ -f "$fragment" ] && [ ! -L "$fragment" ] &&
        [ -x "$exe" ] && [ ! -L "$exe" ] || return 1
    start=$(systemctl show --property=ExecStart --value "$unit") || return 1
    expected="{ path=$exe ; argv[]=$exe daemon --data-dir /var/lib/miocube --socket /run/miocube/localapi.sock ; "
    case "${start#"$expected"}" in
        "$start"|*'{'*) return 1 ;;
        *' }') ;;
        *) return 1 ;;
    esac
}

validate_path() {
    case "$1" in
        *..*) exit 1 ;;
        bin/miocube|bin/MioCube-Onboarding|"$replay_entry"|lib/systemd/system/"$unit"|share/systemd/user/"$unit"|share/applications/miocube.desktop|share/doc/miocube/*|share/icons/hicolor/*/apps/miocube*) ;;
        *) echo "Unexpected manifest path: $1" >&2; exit 1 ;;
    esac
}

# One private staging directory per destination, even across mount points.
stage_dir() {
    validate_path "$1"
    dest=$prefix/$1
    stage=${dest%/*}/.miocube-$token-${dest##*/}
}

remove_owned() {
    while read -r inode crc size path; do
        validate_path "$path"
        if [ "$path" = "$replay_entry" ]; then
            [ "$2" = entry ] || continue
        else
            [ "$2" = payload ] || continue
        fi
        dest=$prefix/$path
        if [ -f "$dest" ] && [ ! -L "$dest" ]; then
            actual=$(stat -c '%d:%i' "$dest")
            digest=$(cksum <"$dest")
            if [ "$actual" = "$inode" ] && [ "$digest" = "$crc $size" ]; then
                rm -- "$dest"
                continue
            fi
        fi
        if [ -e "$dest" ] || [ -L "$dest" ]; then
            echo "Preserving replacement: $dest" >&2
        fi
    done <"$1"
}

# Replay must also fence parents of already absent files: a prior attempt
# may have stopped between unlink and syncfs. A complete journal covers
# every staged path; before publication only the plan exists.
sync_removals() {
    records=$1
    set --
    devices=
    {
        if [ "$records" = "$state/plan" ]; then read -r token; fi
        while IFS= read -r entry; do
            if [ "$records" != "$state/plan" ]; then
                entry=${entry#* * * }
            fi
            validate_path "$entry"
            dir=$prefix/${entry%/*}
            [ -d "$dir" ] || continue
            device=$(stat -Lc '%d' -- "$dir")
            case " $devices " in
                *" $device "*) ;;
                *) devices="$devices $device"; set -- "$@" "$dir" ;;
            esac
        done
    } <"$records"
    if [ "$#" -gt 0 ]; then sync -f -- "$@"; fi
}

recover() {
    [ -d "$state" ] || return 0
    if [ -f "$state/manifest" ] && [ "${1:-}" = --prepare ]; then
        echo "Existing tar installation; uninstall it first" >&2
        exit 1
    fi
    if [ "$scope" = --system ] && systemd_running; then
        # Inspect the loaded unit rather than reload first: an old process
        # can survive replacement of its fragment on disk.
        if ! verify_inactive_system_unit; then
            if verify_tar_unit && [ "${pid:-0}" -gt 0 ] &&
                [ "$(readlink "/proc/$pid/exe")" = "$exe" ] && [ "$exe" -ef "/proc/$pid/exe" ]; then
                echo "Stop and disable the tar host $unit before uninstalling" >&2
            else
                echo "MioCube: cannot confirm that $unit is inactive. Verify its effective configuration and running executable before uninstalling." >&2
            fi
            exit 1
        fi
    elif [ "$scope" = --user ] && command -v systemctl >/dev/null && systemctl "$scope" is-active --quiet "$unit"; then
        echo "Stop $unit before uninstalling" >&2; exit 1
    fi
    # Only a complete, synced journal can have published names. Keep it
    # through every removal, so interruption during rollback is replayable.
    pending=$state/plan
    for journal in manifest publishing; do
        if [ -f "$state/$journal" ]; then
            pending=$state/$journal
            remove_owned "$pending" payload
        fi
    done
    if [ -f "$state/plan" ]; then
        {
            read -r token
            case "$token" in ''|*[!0-9a-f-]*) exit 1 ;; esac
            while IFS= read -r path; do
                stage_dir "$path"
                if [ -d "$stage" ] && [ ! -L "$stage" ]; then
                    rm -f -- "$stage/item"
                    rmdir -- "$stage"
                fi
            done
        } <"$state/plan"
    fi
    if [ -f "$pending" ]; then sync_removals "$pending"; fi
    # Keep both the advertised command and its ownership journal until
    # every payload filesystem has acknowledged removal.
    for journal in manifest publishing; do
        if [ -f "$state/$journal" ]; then
            remove_owned "$state/$journal" entry
        fi
    done
    rm -f "$state/list" "$state/next" "$state/plan" "$state/records" "$state/publishing" "$state/manifest"
    sync -f "$state"
    rmdir "$state" 2>/dev/null || echo "Preserving nonempty directory: $state" >&2
}

# Lock the stable parent, not the state directory that rollback retires.
if [ "${2:-}" = --prepare ]; then mkdir -p "$prefix/lib"; fi
[ -d "$prefix/lib" ] || exit 0
exec 9<"$prefix/lib"
flock -n 9 || { echo "Another tar transaction is running" >&2; exit 1; }
[ ! -L "$state" ] || exit 1
recover "${2:-}"
if [ "${2:-}" = --prepare ]; then return 0; fi
if [ "$scope" = --system ] && systemd_running; then
    systemctl daemon-reload
elif [ "$scope" = --user ] && command -v systemctl >/dev/null && [ -d /run/systemd/system ]; then
    systemctl "$scope" daemon-reload || :
fi
if [ -d "$prefix/share/applications" ] && command -v update-desktop-database >/dev/null; then
    update-desktop-database -q "$prefix/share/applications" || :
fi
if [ -d "$prefix/share/icons/hicolor" ] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" || :
fi
