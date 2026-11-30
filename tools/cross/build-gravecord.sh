#!/usr/bin/env bash
# Cross-compiles gravecord for Windows (x86_64-pc-windows-gnu) from this Linux host.
#
#   build-gravecord.sh [repo-dir] [extra cargo arguments...]
#
# The scripts, patches and import libraries live here (tools/cross, see README.md); downloads and their builds in
# $HOME/.cache/gravecord-fockytv (GPUI_SHIM_TOOLS), fetched by fetch-tools.sh and build-libvpx.sh;
# the repository itself is left as it is.
#
#   zig            the C/C++ compiler and linker for the target (through cargo-zigbuild)
#   nasm           optional assembly for openh264 (without it openh264 builds with no assembly)
#   compat-libs    libWebView2Loader.dll.a: the GNU import library of the WebView2 loader, which webview2-com-sys
#                  links by name on targets that are not MSVC
#   libvpx         a static libvpx (VP8 decoder only) for the target, which dc-media links through VPX_LIB_DIR;
#                  build-libvpx.sh makes it the first time
#
# Two profile settings come from the command line, so they are not in the workspace's Cargo.toml:
#
#   profile.release.build-override.debug-assertions = true
#       Build scripts compile with debug assertions, so gpui_windows's build script takes its debug path and does not
#       run fxc.exe, a Windows program this host cannot run.
#   profile.release.package.gpui_windows.debug-assertions = true
#       Only that crate compiles with debug assertions, so its renderer compiles the shaders when the app starts,
#       through the system's d3dcompiler_47.dll. That path needs patches/gpui-runtime-shaders.patch on vendor/zed,
#       which compiles the shader sources embedded in the crate instead of reading a path fixed at build time.
#
# The result is target/x86_64-pc-windows-gnu/release/gravecord.exe. It is a portable copy once it stands next to an
# app/assets folder and WebView2Loader.dll (see package-portable.sh).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Downloads (zig, nasm, the libvpx source) and what is built from them; never inside the repository.
TOOLS="${GPUI_SHIM_TOOLS:-$HOME/.cache/gravecord-fockytv}"
REPO="${1:-$(cd "$HERE/../.." && pwd)}"
shift || true

if [ ! -f "$REPO/Cargo.toml" ] || [ ! -d "$REPO/vendor/zed/crates/gpui" ]; then
    echo "build-gravecord.sh: $REPO is not a gravecord checkout with vendor/zed in place" >&2
    exit 2
fi
if [ -n "$(git -C "$REPO/vendor/zed" status --porcelain -- crates/gpui_windows/src/directx_renderer.rs)" ]; then :; else
    if ! git -C "$REPO/vendor/zed" apply --check "$HERE/patches/gpui-runtime-shaders.patch" 2>/dev/null; then
        echo "build-gravecord.sh: patches/gpui-runtime-shaders.patch does not apply to vendor/zed" >&2
        exit 2
    fi
    git -C "$REPO/vendor/zed" apply "$HERE/patches/gpui-runtime-shaders.patch"
    echo "applied gpui-runtime-shaders.patch to vendor/zed"
fi

# The workspace pins a Windows-host toolchain (rust-toolchain.toml); the host's stable builds for the target instead.
export RUSTUP_TOOLCHAIN="${RUSTUP_TOOLCHAIN:-stable-x86_64-unknown-linux-gnu}"
[ -x "$TOOLS/zig/zig" ] && [ -x "$TOOLS/nasm/usr/bin/nasm" ] || "$HERE/fetch-tools.sh"
export PATH="$TOOLS/zig:$TOOLS/nasm/usr/bin:$PATH"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L$HERE/compat-libs"
if [ ! -f "$TOOLS/libvpx/lib/libvpx.a" ]; then
    "$HERE/build-libvpx.sh"
fi
export VPX_LIB_DIR="$TOOLS/libvpx/lib"
# embed-resource looks for x86_64-w64-mingw32-windres on a GNU target; llvm-rc (the system's) does the same job, with
# the .rc preprocessed by the target's C compiler first.
export RC="${RC:-llvm-rc}"

cd "$REPO"
exec cargo zigbuild --release --target x86_64-pc-windows-gnu -p gravecord \
    --config 'profile.release.build-override.debug-assertions=true' \
    --config 'profile.release.package.gpui_windows.debug-assertions=true' "$@"
