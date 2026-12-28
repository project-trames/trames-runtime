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
v4="--dhcp-range=192.0.2.2,192.0.2.2,255.255.255.0,5m --dhcp-option=6,192.0.2.1"
v6=2001:db8:1::,ra-only,64,5m
for arg in "$@"; do
    case "$arg" in
        --ipv6-only) v4= ;;
        --dhcpv6=stateful|stateful) v6=2001:db8:1::a,2001:db8:1::a,slaac,64,5m ;;
        --dhcpv6=stateless|stateless) v6=2001:db8:1::,ra-stateless,64,5m ;;
    esac
done
# Only the two constant IPv4 arguments above are word split.
dnsmasq --no-daemon --conf-file=/dev/null --port=0 --no-hosts --no-resolv \
    --pid-file= --leasefile-ro --no-ping --interface=echo0 --bind-dynamic \
    --dhcp-duid=32473,00:01:02:03:04:05 \
    $v4 --enable-ra --dhcp-range="$v6" \
    '--dhcp-option=option6:dns-server,[2001:db8:1::53]' \
    --dhcp-option=option6:domain-search,dev.example &
server=$!
trap 'kill "$server" 2>/dev/null || : ; wait "$server" || :' EXIT
trap 'exit 1' INT TERM
python3 -I "$(dirname "$0")/linux-interop.py" "$@" --tap --autoconf
