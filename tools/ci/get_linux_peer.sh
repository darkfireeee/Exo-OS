#!/usr/bin/env bash
# Takes a kernel of Linux and BusyBox out of the packages of Ubuntu, without installing them, for
# `scripts/qemu/run_ipv6_check.py`.
#
# Usage: get_linux_peer.sh DIRECTORY
set -euo pipefail

target="${1:?usage: get_linux_peer.sh DIRECTORY}"
packages="$(mktemp -d)"
trap 'rm -r -- "$packages"' EXIT

kernel="$(apt-cache depends linux-image-virtual | sed -n 's/.*Depends: linux-image-//p' | head -n 1)"
[ -n "$kernel" ] || { echo "no linux-image-virtual: run apt-get update first" >&2; exit 1; }
(cd "$packages" && apt-get download "linux-image-$kernel" "linux-modules-$kernel" busybox-static)
mkdir -p "$target"
for package in "$packages"/*.deb; do
    dpkg-deb -x "$package" "$target"
done
ls "$target"/boot/vmlinuz-*
