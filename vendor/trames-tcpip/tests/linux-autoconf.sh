#!/bin/sh
# Use a disposable Linux network namespace with dnsmasq and iproute2.
# The helper refuses to serve on the original host network.
set -eu
if [ "$(readlink /proc/self/ns/net)" = "$(readlink /proc/1/ns/net)" ]; then
    echo "run this fixture inside unshare -n" >&2
    exit 1
fi
if ip link show echo0 >/dev/null 2>&1; then
    echo "echo0 must not already exist" >&2
    exit 1
fi
ip link set lo up
dnsmasq --no-daemon --conf-file=/dev/null --port=0 --no-hosts --no-resolv \
    --pid-file= --leasefile-ro --no-ping --interface=echo0 --bind-dynamic \
    --dhcp-range=192.0.2.2,192.0.2.2,255.255.255.0,5m --dhcp-option=6,192.0.2.1 \
    --enable-ra --dhcp-range=2001:db8:1::,ra-only,64,5m &
server=$!
trap 'kill "$server" 2>/dev/null || : ; wait "$server" || :' EXIT
trap 'exit 1' INT TERM
python3 -I "$(dirname "$0")/linux-interop.py" "$@" --tap --autoconf
