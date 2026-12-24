#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Explicit systemd migration, run inside a stopped workload's environment.
# Stage before a Guest boot. Remove with the same arguments before Hosted.
# No host listeners, firewall rules, existing units or grants are modified.
# "listen PORT" requires a private eth0 and a loopback-only host publication.
# "upstream NAME PORT" requires a host grant and an existing loopback proxy.
# "after-docker NAME" fixes sockets enabled under multi-user.target that
# depend on Docker. This last change is also applicable to Hosted.
set -eu
die() { echo "$*" >&2; exit 1; }
case "${1-}" in install|remove) action=$1; shift ;; *) die 'expected install or remove' ;; esac
case "$#:${1-}" in
    2:listen) port=$2; name=trames-loopback-$port ;;
    3:upstream) name=$2; port=$3 ;;
    2:after-docker) name=$2 ;;
    *) die 'expected listen PORT, upstream NAME PORT or after-docker NAME' ;;
esac
if [ "$1" != after-docker ]; then
    case "$port" in ''|0*|*[!0-9]*|??????*) die 'invalid port' ;; esac
    [ "$port" -le 65535 ] || die 'invalid port'
fi
case "$name" in ''|-*|*[!A-Za-z0-9_-]*) die 'invalid unit name' ;; esac
proxy=/usr/lib/systemd/systemd-socket-proxyd
cd /etc/systemd/system
check() {
    [ ! -L "$1" ] || die "symlink at $1"
    if [ -e "$1" ]; then
        [ -f "$1" ] && [ "$(cat "$1")" = "$2" ] || die "conflict at $1"
    fi
}
apply() {
    check "$1" "$2"
    if [ "$action" = install ]; then
        [ -e "$1" ] || (set -C; printf '%s\n' "$2" > "$1")
    elif [ -f "$1" ]; then
        rm -- "$1"
    fi
}
if [ "$action" = install ] && [ "$1" != after-docker ]; then
    [ -x "$proxy" ] || die 'systemd-socket-proxyd required'
fi
if [ "$1" = listen ]; then
    socket="[Socket]
ListenStream=10.0.0.2:$port
BindToDevice=eth0

[Install]
WantedBy=multi-user.target"
    service="[Service]
ExecStart=$proxy 127.0.0.1:$port"
    check "$name.socket" "$socket"
    check "$name.service" "$service"
    [ ! -L multi-user.target.wants ] || die 'unexpected symlink at target directory'
    link=multi-user.target.wants/$name.socket
    if [ -e "$link" ] || [ -L "$link" ]; then
        [ "$(readlink "$link")" = "../$name.socket" ] || die "conflict at $link"
    fi
    if [ "$action" = remove ] && [ -L "$link" ]; then rm -- "$link"; fi
    apply "$name.socket" "$socket"
    apply "$name.service" "$service"
    if [ "$action" = install ] && [ ! -L "$link" ]; then
        mkdir -p multi-user.target.wants
        ln -s "../$name.socket" "$link"
    fi
    exit 0
fi
if [ "$1" = upstream ]; then
    dir=$name.service.d
    text="[Service]
ExecStart=
ExecStart=$proxy 192.0.2.2:$port"
else
    dir=$name.socket.d
    # Keep the normal init and shutdown edges. Before=sockets.target would
    # form a cycle through basic.target and docker.service.
    text="[Unit]
DefaultDependencies=no
Requires=sysinit.target
After=sysinit.target
Before=shutdown.target
Conflicts=shutdown.target"
fi
[ ! -L "$dir" ] || die "symlink at $dir"
file=$dir/50-trames-$1.conf
if [ "$action" = install ]; then
    if [ "$1" = upstream ]; then
        [ "$(grep '^ExecStart=' "$name.service")" = "ExecStart=$proxy 127.0.0.1:$port" ] ||
            die 'expected a single matching loopback proxy'
    else
        grep -qx 'After=docker.service' "$name.socket" &&
            grep -qx 'WantedBy=multi-user.target' "$name.socket" ||
            die 'expected a multi-user socket ordered after Docker'
    fi
    mkdir -p "$dir"
fi
apply "$file" "$text"
