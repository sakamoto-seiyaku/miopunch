#!/usr/bin/env sh
# The ld.lld name selects the GNU driver in the active toolchain's rust-lld.
prepare_rust_lld() {
    SYSROOT=$(rustc --print sysroot) && [ -n "$SYSROOT" ] || return 1
    for RUST_LLD in "$SYSROOT"/lib/rustlib/*/bin/rust-lld; do
        [ -x "$RUST_LLD" ] || continue
        ROOT=$(CDPATH='' cd -P "$(dirname "$0")/.." && pwd) || return 1
        LLD_DIR=$ROOT/.artifacts/tools/windows-lld
        LLD_PATH=$LLD_DIR/ld.lld
        [ "$(readlink "$LLD_PATH")" = "$RUST_LLD" ] && return 0
        [ -d "$LLD_PATH" ] && return 1

        # Publish in one rename so parallel links never see a missing linker.
        TMP_LINK=$LLD_PATH.$$
        mkdir -p "$LLD_DIR" && ln -s "$RUST_LLD" "$TMP_LINK" || return 1
        mv -f "$TMP_LINK" "$LLD_PATH" && return 0
        rm -f "$TMP_LINK"
        return 1
    done
    return 1
}

# Debian MinGW GCC can ignore -fuse-ld=lld when built with --with-ld.
if command -v clang >/dev/null 2>&1 &&
    command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1 &&
    LIBGCC=$(x86_64-w64-mingw32-gcc -print-libgcc-file-name 2>/dev/null) &&
    [ -f "$LIBGCC" ]; then
    GCC_DIR=$(dirname "$LIBGCC")
    if prepare_rust_lld 2>/dev/null; then
        exec clang --target=x86_64-w64-windows-gnu --ld-path="$LLD_PATH" \
            -Wno-unused-command-line-argument -B "$GCC_DIR" -L "$GCC_DIR" "$@"
    elif command -v ld.lld >/dev/null 2>&1; then
        exec clang --target=x86_64-w64-windows-gnu -fuse-ld=lld \
            -Wno-unused-command-line-argument -B "$GCC_DIR" -L "$GCC_DIR" "$@"
    fi
fi
exec x86_64-w64-mingw32-gcc "$@"
