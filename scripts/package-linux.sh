#!/usr/bin/env bash
# Build target/package/dataforge-<version>-linux-<arch>.tar.gz:
#
#   dataforge-<version>/
#     bin/dataforge
#     share/applications/dataforge.desktop
#     share/icons/hicolor/{256x256,512x512}/apps/dataforge.png
#     install.sh      # copies the tree into ~/.local (or PREFIX)
#
# Run on Linux. The binary needs at least the glibc of the build machine, so
# release builds go through scripts/package-linux-docker.sh (Ubuntu 22.04).
# Runtime needs: a Wayland session (no X11), Vulkan driver, libxkbcommon,
# fontconfig, and a Secret Service (gnome-keyring / KWallet) for saved
# passwords.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

version="$(cargo metadata --no-deps --format-version 1 \
  | python3 -c 'import json,sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"]=="dataforge-app"))')"
arch="$(uname -m)"
target_dir="${CARGO_TARGET_DIR:-target}"

cargo build --release -p dataforge-app --locked

name="dataforge-$version"
out="target/package"
stage="$out/$name"
rm -rf "$stage"
mkdir -p "$stage/bin" "$stage/share/applications"

install -m 755 "$target_dir/release/dataforge" "$stage/bin/dataforge"
install -m 644 packaging/linux/dataforge.desktop "$stage/share/applications/dataforge.desktop"
for size in 256 512; do
  dir="$stage/share/icons/hicolor/${size}x${size}/apps"
  mkdir -p "$dir"
  if command -v magick >/dev/null; then
    magick packaging/icons/dataforge.png -resize ${size}x${size} "$dir/dataforge.png"
  elif command -v convert >/dev/null; then
    convert packaging/icons/dataforge.png -resize ${size}x${size} "$dir/dataforge.png"
  else
    install -m 644 packaging/icons/dataforge.png "$dir/dataforge.png"
  fi
done

cat > "$stage/install.sh" <<'INSTALL'
#!/usr/bin/env bash
# Install into PREFIX (default ~/.local).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
prefix="${PREFIX:-$HOME/.local}"
mkdir -p "$prefix"
cp -R "$here/bin" "$here/share" "$prefix/"
command -v update-desktop-database >/dev/null && update-desktop-database "$prefix/share/applications" || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -q "$prefix/share/icons/hicolor" || true
echo "已安裝到 $prefix；確認 $prefix/bin 在 PATH 中。"
INSTALL
chmod 755 "$stage/install.sh"

tarball="$out/$name-linux-$arch.tar.gz"
tar -C "$out" -czf "$tarball" "$name"
echo "$tarball"
