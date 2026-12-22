#!/usr/bin/env bash
# Build target/package/Dataforge.app (unsigned) and a zip of it.
#
#   scripts/package-macos.sh            # host architecture
#   TARGET=aarch64-apple-darwin scripts/package-macos.sh
#
# Signing and notarization come later; until then Gatekeeper asks on first
# launch (right-click → Open).
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

version="$(cargo metadata --no-deps --format-version 1 \
  | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="dataforge-app"))')"

build_args=(build --release -p dataforge-app --locked)
bin_dir="target/release"
if [[ -n "${TARGET:-}" ]]; then
  build_args+=(--target "$TARGET")
  bin_dir="target/$TARGET/release"
fi
cargo "${build_args[@]}"

out="target/package"
app="$out/Dataforge.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

cp "$bin_dir/dataforge" "$app/Contents/MacOS/dataforge"
sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"

# Icon: every size iconutil wants, from the 1024 px master.
iconset="$(mktemp -d)/Dataforge.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size packaging/icons/dataforge.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z $double $double packaging/icons/dataforge.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/Dataforge.icns"
rm -rf "$(dirname "$iconset")"

# Ad-hoc signature so the bundle is consistent; not a Developer ID.
codesign --force --sign - "$app" >/dev/null 2>&1 || true

zip_name="dataforge-$version-macos-$(uname -m).zip"
rm -f "$out/$zip_name"
(cd "$out" && ditto -c -k --keepParent Dataforge.app "$zip_name")

echo "$app"
echo "$out/$zip_name"
