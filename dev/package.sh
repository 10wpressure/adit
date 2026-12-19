#!/bin/sh
# Local release dry run. Only unpack trusted archives built by this project.
set -eu
[ "$#" = 4 ] || { echo "usage: $0 pack|check TARGET EXECUTABLE ARCHIVE.tar.gz" >&2; exit 2; }
mode=$1 target=$2 executable=$3 archive=$4
binary=$(basename "$executable")
[ -f "$executable" ] && [ -x "$executable" ] || { echo "missing executable" >&2; exit 1; }
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export COPYFILE_DISABLE=1
cargo run --quiet --frozen --example notices -- "$target" "$binary" "${VENDOR:-target/vendor}" "$tmp/expected"
cp LICENSE-APACHE LICENSE-MIT "$tmp/expected/"
case "$mode" in
    pack)
        [ ! -e "$archive" ] || { echo "archive exists" >&2; exit 1; }
        cp "$executable" "$tmp/expected/$binary"
        tar -czf "$tmp/package.tar.gz" -C "$tmp/expected" .
        ;;
    check) cp "$archive" "$tmp/package.tar.gz" ;;
    *) echo "expected pack or check" >&2; exit 2 ;;
esac
mkdir "$tmp/actual"
tar -xzf "$tmp/package.tar.gz" -C "$tmp/actual"
[ -z "$(find "$tmp/actual" -type l -print)" ] || { echo "unexpected symbolic link" >&2; exit 1; }
[ -f "$tmp/actual/$binary" ] && [ -x "$tmp/actual/$binary" ]
cmp "$executable" "$tmp/actual/$binary"
for file in LICENSE-APACHE LICENSE-MIT THIRD-PARTY-NOTICES.txt; do
    cmp "$tmp/expected/$file" "$tmp/actual/$file"
done
diff -qr "$tmp/expected/sources" "$tmp/actual/sources"
if [ "$mode" = pack ]; then
    (set -C; cat "$tmp/package.tar.gz" >"$archive")
fi
