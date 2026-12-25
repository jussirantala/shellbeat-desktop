#!/bin/sh
# Build Shellbeat.app and a disk image in dist/.
#   tools/package-macos.sh [rust target...]    several targets make a universal application

set -e
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- "$(rustc -vV | sed -n 's/^host: //p')"

export MACOSX_DEPLOYMENT_TARGET=11.0
version="$(cargo metadata --locked --no-deps --format-version 1 | plutil -extract packages.0.version raw -)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
app="$work/image/Shellbeat.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" "$work/icon.iconset" dist

for target in "$@"; do
  cargo build --locked --release --target "$target"
  cp "target/$target/release/shellbeat" "$work/shellbeat-$target"
done
lipo -create "$work"/shellbeat-* -output "$app/Contents/MacOS/shellbeat"

for size in 16 32 128 256 512; do
  sips -z $size $size assets/icon.png --out "$work/icon.iconset/icon_${size}x${size}.png" > /dev/null
  double=$((size * 2))
  sips -z $double $double assets/icon.png --out "$work/icon.iconset/icon_${size}x${size}@2x.png" > /dev/null
done
iconutil -c icns "$work/icon.iconset" -o "$app/Contents/Resources/icon.icns"
cp LICENSE.md THIRD-PARTY-NOTICES.md "$app/Contents/Resources/"
sed "s/@VERSION@/$version/g" assets/Info.plist > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

# Ad-hoc signature: Apple silicon refuses unsigned code. It is not notarized.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

ln -s /Applications "$work/image/Applications"
image="dist/Shellbeat-$version-macos.dmg"
# On GitHub's machines this fails now and then with "Resource busy".
tries=5
until hdiutil create -ov -volname Shellbeat -srcfolder "$work/image" -format UDZO "$image"; do
  tries=$((tries - 1))
  [ $tries -gt 0 ] || exit 1
  sleep 5
done
echo "$image"
