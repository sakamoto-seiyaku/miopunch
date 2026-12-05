#!/usr/bin/env sh
# Route Windows x86_64-pc-windows-gnu PE/COFF linking through host MinGW + lld when installed.
if command -v ld.lld >/dev/null 2>&1; then
    exec x86_64-w64-mingw32-gcc "$@" -fuse-ld=lld
fi
exec x86_64-w64-mingw32-gcc "$@"
