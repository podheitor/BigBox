#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Heitor Faria
#
# Download the repo's current WebKitGTK for BigBox alone, without upgrading the
# system. For Arch/Manjaro hosts still on 2.52.x, whose BitmapTexturePool leaks
# GPU memory (https://bugs.webkit.org/show_bug.cgi?id=329400).
# No root. scripts/bigbox-launch.sh picks the result up at the next start.
set -euo pipefail

dest="${1:-$HOME/.local/lib/bigbox/webkit}"
packages=(webkit2gtk-4.1 openssl libjxl librice)

for tool in patchelf bwrap bsdtar curl; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/root" "$work/out"

for package in "${packages[@]}"; do
  url=$(pacman -Sddp --print-format '%n %l' "$package" | awk -v n="$package" '$1 == n { print $2 }')
  file="$work/$package.pkg.tar.zst"
  curl -sfL -o "$file" "$url"
  expected=$(pacman -Si "$package" | awk -F' : ' '/^SHA-256 Sum/ { print $2; exit }')
  if [ -n "$expected" ]; then
    echo "$expected  $file" | sha256sum -c --quiet
  else
    curl -sfL -o "$file.sig" "$url.sig"
    pacman-key --verify "$file.sig" "$file" >/dev/null 2>&1 || { echo "bad signature: $package" >&2; exit 1; }
  fi
  bsdtar -xf "$file" -C "$work/root" usr/lib .PKGINFO
  [ "$package" = webkit2gtk-4.1 ] && awk -F' = ' '/^pkgver/ { print $2 }' "$work/root/.PKGINFO" > "$work/out/version"
done

lib="$work/root/usr/lib"
cp -a "$lib"/lib{webkit2gtk-4.1,javascriptcoregtk-4.1,crypto,ssl,jxl,jxl_cms,rice-io,rice-proto}.so.* "$work/out/"
cp -a "$lib/webkit2gtk-4.1" "$work/out/"

# Private paths only for these files: an LD_LIBRARY_PATH would leak into the
# browser that BigBox opens for external links.
find "$work/out" -type f \( -name '*.so*' -o -name 'WebKit*Process' \) -print0 |
  xargs -0 -n1 patchelf --force-rpath --set-rpath "$dest"

mkdir -p "$(dirname "$dest")"
rm -rf "$dest.new"
cp -a "$work/out" "$dest.new"
# Never edit a copy in use: running processes keep the old directory's inodes.
[ -d "$dest" ] && { rm -rf "$dest.old"; mv "$dest" "$dest.old"; }
mv "$dest.new" "$dest"
echo "WebKitGTK $(cat "$dest/version") ready in $dest"
