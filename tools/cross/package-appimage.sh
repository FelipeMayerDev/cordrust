#!/usr/bin/env bash
# Packs the Linux build of gravecord (with the FockyTV plugin) into an AppImage.
#
#   package-appimage.sh [repo-dir]
#
# The app resolves its assets relative to its own file (app/assets beside the
# binary), so the AppDir keeps that layout. The desktop integration (tray,
# toasts, portal dialogs) uses the session's DBus, which the AppImage's
# environment already provides. This AppImage targets the machine it was built
# on (Arch/Omarchy) and close cousins.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="${1:-$(cd "$HERE/../.." && pwd)}"
BIN="$REPO/target/release/gravecord"
OUT="$REPO/gravecord-linux"

if [ ! -x "$BIN" ]; then
    echo "package-appimage.sh: no Linux build at $BIN (run a release build first)" >&2
    exit 1
fi

rm -rf "$OUT"
mkdir -p "$OUT/app" "$OUT/usr/share/icons/hicolor/256x256/apps"

cp "$BIN" "$OUT/gravecord"
# Carry the VP8 decoder library and the Speech Dispatcher client alongside the app.
mkdir -p "$OUT/usr/lib"
dependencies="$(ldd "$BIN")"
for library in libvpx libspeechd; do
    path="$(awk -v prefix="$library.so." 'index($1, prefix) == 1 && $3 ~ /^\// {print $3; exit}' <<< "$dependencies")"
    if [ -z "$path" ]; then
        echo "package-appimage.sh: could not resolve $library for $BIN" >&2
        exit 1
    fi
    cp -L "$path" "$OUT/usr/lib/"
done
cp -r "$REPO/app/assets" "$OUT/app/assets"
cp "$REPO/app/assets/branding/gravecord/app/gravecord_256.png" "$OUT/gravecord.png"
cp "$REPO/app/assets/branding/gravecord/app/gravecord_256.png" \
   "$OUT/usr/share/icons/hicolor/256x256/apps/gravecord.png"
ln -s gravecord.png "$OUT/.DirIcon"

cat > "$OUT/gravecord.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Gravecord
Comment=Cliente Discord nao oficial, com o plugin FockyTV
Exec=gravecord
Icon=gravecord
Terminal=false
Categories=Network;InstantMessaging;
DESKTOP

cat > "$OUT/AppRun" <<'APPRUN'
#!/usr/bin/env bash
HERE="$(dirname "$(readlink -f "$0")")"
export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$HERE/gravecord" "$@"
APPRUN
chmod +x "$OUT/AppRun" "$OUT/gravecord"

cd "$REPO"
VERSION="$(git -C "$REPO" describe --tags --always 2>/dev/null || echo dev)"
"$HOME/.local/bin/appimagetool-x86_64.AppImage" --appimage-extract-and-run \
    -n "$OUT" "$REPO/gravecord-$VERSION-x86_64.AppImage"
echo "appimage: $REPO/gravecord-$VERSION-x86_64.AppImage"
