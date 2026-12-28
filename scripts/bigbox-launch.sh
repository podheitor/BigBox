#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Copyright (C) 2025 Heitor Faria
#
# User-level BigBox launcher. When the system WebKitGTK is older than the
# private copy from fetch-private-webkit.sh, BigBox alone sees the private one,
# bound over the system files. Once the system catches up it is ignored.
# BIGBOX_SYSTEM_WEBKIT=1 skips it.

# Each WebKit process would otherwise dump ~6 GB into the cwd on exit.
ulimit -c 0

base="$HOME/.local/lib/bigbox"
bin="${BIGBOX_BIN:-$base/bigbox}"
webkit="$base/webkit"
data="${XDG_DATA_HOME:-$HOME/.local/share}/bigbox"
backup="$data-before-webkit-2.54"

private_webkit_is_newer() {
  [ -z "${BIGBOX_SYSTEM_WEBKIT:-}" ] && [ -r "$webkit/version" ] && command -v bwrap >/dev/null || return 1
  local system
  system=$(pacman -Q webkit2gtk-4.1 2>/dev/null | awk '{ print $2 }')
  [ -n "$system" ] && [ "$(vercmp "$(cat "$webkit/version")" "$system")" -gt 0 ]
}

# WebKit migrates site databases forward only: keep the logins of the old
# version once, minus the caches it can rebuild.
back_up_sessions_once() {
  [ -d "$data" ] && [ ! -e "$backup" ] && ! pgrep -u "$UID" -x bigbox >/dev/null || return 0
  mkdir -p "$backup.partial" &&
    tar -C "$data" --exclude=WebKitCache --exclude=CacheStorage --exclude=serviceworkers -cf - . |
      tar -C "$backup.partial" -xf - &&
    mv "$backup.partial" "$backup"
}

if ! private_webkit_is_newer; then
  exec "$bin" "$@"
fi

back_up_sessions_once
soname() { readlink -f "/usr/lib/$1"; }
exec bwrap --dev-bind / / \
  --ro-bind "$webkit/libwebkit2gtk-4.1.so.0" "$(soname libwebkit2gtk-4.1.so.0)" \
  --ro-bind "$webkit/libjavascriptcoregtk-4.1.so.0" "$(soname libjavascriptcoregtk-4.1.so.0)" \
  --ro-bind "$webkit/webkit2gtk-4.1" /usr/lib/webkit2gtk-4.1 \
  "$bin" "$@"
