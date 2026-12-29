#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
set -eu
probe=$1
case "$2" in
    linux)
        test "$(readlink /proc/self/ns/net)" != "$(readlink /proc/1/ns/net)"
        test "$(ip -o link show | wc -l)" -eq 1
        ip link set lo up
        ip link add eth0 type dummy
        ip link set eth0 addrgenmode none
        ip link set eth0 multicast on up
        ip addr add 10.0.0.2/24 dev eth0
        ip -6 addr add fd00::2/64 dev eth0 nodad
        if test -n "${SUDO_UID:-}" && test "$(id -u)" -eq 0; then
            exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups "$probe"
        fi
        ;;
    virtual)
        # MacEnvironment starts this in a fresh guest network namespace.
        ip link show lo >/dev/null
        if ip link show dev eth0 >/dev/null 2>&1; then exit 2; fi
        ip link add eth0 type bridge
        ip link set eth0 up
        ip addr add 10.0.0.2/24 dev eth0
        ip -6 addr add fd00::2/64 dev eth0
        ;;
    *) exit 2 ;;
esac
exec "$probe"
