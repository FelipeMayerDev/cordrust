#!/usr/bin/env bash
# Builds libvpx's VP8 decoder as a static library for x86_64-pc-windows-gnu, into $TOOLS/libvpx (lib/libvpx.a and
# include/vpx). gravecord decodes VP8 FockyTV lives with it; on Linux it links the system libvpx instead.
#
#   build-libvpx.sh
#
# The source is the v1.17.0 release tarball, checked against its SHA-256 (the same one sk-vpx-sys vendors). zig is
# the C compiler, nasm the assembler (libvpx's x86 SIMD for the VP8 decoder is in nasm syntax).
#
# libvpx's configure finds the pthread.h zig ships for MinGW and would build on winpthreads, a library the Rust link
# does not pull in; with HAVE_PTHREAD_H 0 libvpx uses its own Win32 threads (vpx_util/vpx_pthread.h). That path uses
# EBUSY without including errno.h, so it is defined on the command line (16, its value in MinGW's errno.h).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# Downloads (zig, nasm, the libvpx source) and what is built from them; never inside the repository.
TOOLS="${GPUI_SHIM_TOOLS:-$HOME/.cache/gravecord-fockytv}"
VERSION=1.17.0
SHA256=1020f184046187baa2985dbde38e0691f49c44088bca7a1842b0236c6081dc0a
TARBALL="$TOOLS/dl/libvpx-$VERSION.tar.gz"
SRC="$TOOLS/libvpx-src"
BUILD="$TOOLS/libvpx-win-build"
PREFIX="$TOOLS/libvpx"

[ -x "$TOOLS/zig/zig" ] && [ -x "$TOOLS/nasm/usr/bin/nasm" ] || "$HERE/fetch-tools.sh"
export PATH="$TOOLS/zig:$TOOLS/nasm/usr/bin:$PATH"

mkdir -p "$TOOLS/dl"
if [ ! -f "$TARBALL" ]; then
    curl -fsSL -o "$TARBALL.part" "https://github.com/webmproject/libvpx/archive/refs/tags/v$VERSION.tar.gz"
    mv "$TARBALL.part" "$TARBALL"
fi
echo "$SHA256  $TARBALL" | sha256sum -c --quiet -

rm -rf "$SRC" "$BUILD" "$PREFIX"
mkdir -p "$SRC" "$BUILD"
tar -xzf "$TARBALL" -C "$SRC" --strip-components=1

cd "$BUILD"
CC="zig cc -target x86_64-windows-gnu" CXX="zig c++ -target x86_64-windows-gnu" AR="zig ar" \
    LD="zig cc -target x86_64-windows-gnu" NM=llvm-nm STRIP=true \
    "$SRC/configure" --target=x86_64-win64-gcc --prefix="$PREFIX" --as=nasm --extra-cflags=-DEBUSY=16 \
    --enable-static --disable-shared --disable-vp9 --disable-vp8-encoder --disable-postproc --disable-webm-io \
    --disable-libyuv --disable-examples --disable-tools --disable-docs --disable-unit-tests \
    --disable-install-bins --disable-install-docs
sed -i 's/^#define HAVE_PTHREAD_H 1/#define HAVE_PTHREAD_H 0/; s/^#define HAVE_PTHREAD_SETNAME_NP 1/#define HAVE_PTHREAD_SETNAME_NP 0/' \
    vpx_config.h
make -j"$(nproc)"
make install
echo "libvpx $VERSION (VP8 decoder) for x86_64-pc-windows-gnu in $PREFIX"
