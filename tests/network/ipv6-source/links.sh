#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# In Linux use a fresh network namespace. In the OCI fixture the process
# sees only its own virtual network and has no host network privileges.
set -eu
probe=$1
case "$2" in
    linux)
        test "$(readlink /proc/self/ns/net)" != "$(readlink /proc/1/ns/net)"
        test "$(ip -o link show | wc -l)" -eq 1
        ip link show lo >/dev/null
        ;;
    virtual) ;;
    *) exit 2 ;;
esac
for dev in src6a src6b; do
    ip link add "$dev" type dummy
    if [ "$2" = linux ]; then
        ip link set dev "$dev" addrgenmode none
    fi
    ip link set "$dev" up
done
# Control the link-local address and avoid waiting for DAD on the dummy
# Linux devices. Trames installs these static addresses immediately.
mode=$2
addr() {
    if [ "$mode" = linux ]; then
        ip -6 addr add "$1/64" dev "$2" nodad
    else
        ip -6 addr add "$1/64" dev "$2"
    fi
}
addr fd00:1::5 src6a
addr 2001:db8:1::5 src6a
addr 2001:db8:3::5 src6a
addr fe80::5 src6a
addr fd00:2::5 src6b
addr 2001:db8:4::5 src6b
for prefix in 2001:db8::/32 fd00::/8; do
    ip -6 route add "$prefix" dev src6a metric 80
    ip -6 route add "$prefix" dev src6b metric 100
done
"$probe" first
ip -6 addr del 2001:db8:3::5/64 dev src6a
"$probe" removed
ip link set src6a down
"$probe" switched
