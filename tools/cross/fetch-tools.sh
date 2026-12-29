#!/usr/bin/env bash
# Fetches the cross-build's tools into $TOOLS (default $HOME/.cache/gravecord-fockytv), each checked against a fixed
# SHA-256: zig (C/C++ compiler and linker for x86_64-pc-windows-gnu, through cargo-zigbuild) and nasm (assembly for
# openh264 and libvpx). build-gravecord.sh and build-libvpx.sh run it when either is missing.
#
# It also fetches SDL2.dll, which package-portable.sh puts in the Windows package for the shared controller.
#
#   fetch-tools.sh
set -euo pipefail

TOOLS="${GPUI_SHIM_TOOLS:-$HOME/.cache/gravecord-fockytv}"
ZIG=0.17.1
ZIG_SHA256=3581863e3cbcfd0fce0efc682ce7e9e93da96668a977791d356a26d2a7e9b17a
# The Arch package: a static binary, unpacked without root.
NASM=3.02-1
NASM_SHA256=3a749b14839e1ea665e42b991fa15dfb6e9fc871b8bf4f8a48a40b789edcf579
SDL=2.32.10
SDL_SHA256=6cf9706eefd0a4a06dc764007934d428afaf029fabdd408a9e646048c91e18fb

mkdir -p "$TOOLS/dl"
fetch() { # url file sha256
    if [ ! -f "$2" ]; then
        curl -fsSL -o "$2.part" "$1"
        mv "$2.part" "$2"
    fi
    echo "$3  $2" | sha256sum -c --quiet - || { echo "fetch-tools.sh: $2 does not match its SHA-256" >&2; rm -f "$2"; exit 1; }
}

if [ ! -x "$TOOLS/zig/zig" ]; then
    archive="$TOOLS/dl/zig-x86_64-linux-$ZIG.tar.xz"
    fetch "https://ziglang.org/download/$ZIG/zig-x86_64-linux-$ZIG.tar.xz" "$archive" "$ZIG_SHA256"
    rm -rf "$TOOLS/zig" && mkdir -p "$TOOLS/zig"
    tar -xJf "$archive" -C "$TOOLS/zig" --strip-components=1
fi

if [ ! -x "$TOOLS/nasm/usr/bin/nasm" ]; then
    package="$TOOLS/dl/nasm-$NASM-x86_64.pkg.tar.zst"
    fetch "https://archive.archlinux.org/packages/n/nasm/nasm-$NASM-x86_64.pkg.tar.zst" "$package" "$NASM_SHA256"
    rm -rf "$TOOLS/nasm" && mkdir -p "$TOOLS/nasm"
    tar --zstd -xf "$package" -C "$TOOLS/nasm" usr/bin/nasm
fi

if [ ! -f "$TOOLS/sdl2/SDL2.dll" ]; then
    archive="$TOOLS/dl/SDL2-$SDL-win32-x64.zip"
    fetch "https://github.com/libsdl-org/SDL/releases/download/release-$SDL/SDL2-$SDL-win32-x64.zip" "$archive" "$SDL_SHA256"
    rm -rf "$TOOLS/sdl2" && mkdir -p "$TOOLS/sdl2"
    python3 -m zipfile -e "$archive" "$TOOLS/sdl2"
fi

echo "tools: $TOOLS (zig $("$TOOLS/zig/zig" version), $("$TOOLS/nasm/usr/bin/nasm" -v | cut -d' ' -f1-3))"
