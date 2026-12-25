#!/usr/bin/env bash
# Builds the Bochs that `scripts/qemu/run_bochs_check.py` needs: several processors, xHCI, `rfb` display.
#
#   bash tools/ci/build_bochs.sh ~/bochs     # then BOCHS=~/bochs/bin/bochs
#
# The packages of the distributions have one processor and no xHCI.
set -euo pipefail

prefix=${1:?folder to install to}
version=3.0
sum=cb6f542b51f35a2cc9206b2a980db5602b7cd1b7cf2e4ed4f116acd5507781aa

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl -fsSL --retry 5 --retry-delay 5 -o "$work/bochs.tar.gz" \
    "https://downloads.sourceforge.net/project/bochs/bochs/$version/bochs-$version.tar.gz"
echo "$sum  $work/bochs.tar.gz" | sha256sum -c -
tar -xzf "$work/bochs.tar.gz" -C "$work"
cd "$work/bochs-$version"
./configure --prefix="$prefix" --with-rfb --with-nogui --enable-x86-64 --enable-smp --enable-pci \
    --enable-all-optimizations --enable-cpu-level=6 --enable-avx --enable-evex --enable-vmx=2 --enable-svm \
    --enable-sound=no --enable-cdrom --enable-e1000 --enable-usb --enable-usb-xhci --enable-usb-ohci \
    --enable-usb-ehci --enable-long-phy-address --enable-show-ips --disable-docbook > configure.txt
make -j"$(nproc)" > make.txt
make install > install.txt
"$prefix/bin/bochs" --help cpu > /dev/null
echo "Bochs $version: $prefix/bin/bochs"
