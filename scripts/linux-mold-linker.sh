#!/usr/bin/env sh
# Append -fuse-ld=mold after rustc's default -fuse-ld=lld so mold is selected when installed.
if command -v ld.mold >/dev/null 2>&1; then
    exec cc "$@" -fuse-ld=mold
fi
exec cc "$@"
