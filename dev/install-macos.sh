#!/bin/sh
# Build a user-local app bundle. Pass a temporary home for install/update tests.
set -eu
fail() { echo "$*" >&2; exit 1; }
[ "$(uname -s)" = Darwin ] || fail "Adit.app requires macOS"
cd "$(dirname "$0")/.."
home=${1:-$HOME}
case "$home" in /*) ;; *) fail "Expected an absolute home directory" ;; esac
app="$home/Applications/Adit.app"
link="$home/.local/bin/adit-gui"
binary="$app/Contents/MacOS/adit-gui"
id=io.adit.desktop

if [ -e "$link" ] || [ -L "$link" ]; then
    [ "$(readlink "$link")" = "$binary" ] || fail "Refusing to replace $link"
fi
build=1
[ ! -L "$app" ] || fail "Refusing to replace symlink $app"
if [ -e "$app" ]; then
    plist="$app/Contents/Info.plist"
    [ "$(plutil -extract CFBundleIdentifier raw "$plist")" = "$id" ] &&
        [ "$(plutil -extract CFBundleExecutable raw "$plist")" = adit-gui ] ||
        fail "Refusing to replace unknown bundle $app"
    previous=$(plutil -extract CFBundleVersion raw "$plist")
    case "$previous" in ''|*[!0-9]*) fail "Invalid bundle version" ;; esac
    build=$((previous + 1))
fi

cargo build --locked --release --features gui --bin adit-gui
metadata=$(cargo metadata --locked --no-deps --format-version 1)
target=$(printf '%s' "$metadata" | plutil -extract target_directory raw -)
version=$(printf '%s' "$metadata" | plutil -extract packages.0.version raw -)

mkdir -p "$home/Applications" "$home/.local/bin"
stage=$(mktemp -d "$home/Applications/.adit.XXXXXX")
cleanup() {
    if [ -d "$stage/old" ] && [ ! -e "$app" ]; then
        mv "$stage/old" "$app" || return 1
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
contents="$stage/Adit.app/Contents"
icons="$stage/Adit.iconset"
mkdir -p "$contents/MacOS" "$contents/Resources" "$icons"
install -m 755 "$target/release/adit-gui" "$contents/MacOS/adit-gui"
for size in 16 32 128 256 512; do
    base="$icons/icon_${size}x$size"
    double=$((size * 2))
    sips -z "$size" "$size" assets/Adit.png --out "$base.png" >/dev/null
    sips -z "$double" "$double" assets/Adit.png --out "$base@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$contents/Resources/Adit.icns"

plist="$contents/Info.plist"
plutil -create xml1 "$plist"
plutil -insert CFBundleIdentifier -string "$id" "$plist"
plutil -insert CFBundleExecutable -string adit-gui "$plist"
plutil -insert CFBundleName -string Adit "$plist"
plutil -insert CFBundleDisplayName -string Adit "$plist"
plutil -insert CFBundlePackageType -string APPL "$plist"
plutil -insert CFBundleShortVersionString -string "$version" "$plist"
plutil -insert CFBundleVersion -string "$build" "$plist"
plutil -insert CFBundleIconFile -string Adit.icns "$plist"
plutil -insert NSHighResolutionCapable -bool YES "$plist"
codesign --force --sign - "$stage/Adit.app"
codesign --verify --strict "$stage/Adit.app"
"$contents/MacOS/adit-gui" --help >/dev/null

[ -L "$link" ] || ln -s "$binary" "$link"
if [ "$build" -gt 1 ]; then mv "$app" "$stage/old"; fi
mv "$stage/Adit.app" "$app"
echo "Installed $app ($version build $build)"
