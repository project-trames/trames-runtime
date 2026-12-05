#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Called only after user/mount/PID/net/IPC/UTS isolation. Inner uid 0 maps
# to an unprivileged host uid. No host filesystem is visible to test code.
set -eu
trap 'exit 125' EXIT
base=$1; binaries=$2; work=$3; logs=$4; suite=$5; shift 5
root=$work/root
mount -t tmpfs -o size=256m,mode=755 tmpfs "$root"
cp -R "$base"/. "$root"/
mkdir -p "$root/opt/gvisor" "$root/results" "$root/proc" "$root/sys" "$root/dev/pts" "$root/dev/shm" "$root/tmp" "$root/run" "$root/dev/net"
chmod 1777 "$root/tmp" "$root/dev/shm"
mount --bind "$binaries" "$root/opt/gvisor"
mount -o remount,bind,ro "$root/opt/gvisor"
mount --bind "$logs" "$root/results"
mount -t proc proc "$root/proc"
mount -t sysfs sysfs "$root/sys"
mount -t devpts -o newinstance,ptmxmode=0666,mode=0620 devpts "$root/dev/pts"
ln -sf pts/ptmx "$root/dev/ptmx"
ln -sf /proc/self/fd "$root/dev/fd"
ln -sf /proc/self/fd/0 "$root/dev/stdin"
ln -sf /proc/self/fd/1 "$root/dev/stdout"
ln -sf /proc/self/fd/2 "$root/dev/stderr"
for node in null zero full random urandom tty fuse net/tun; do
    if test -e "/dev/$node"; then
        touch "$root/dev/$node"
        mount --bind "/dev/$node" "$root/dev/$node"
    fi
done
mount -t tmpfs -o mode=1777 tmpfs "$root/dev/shm"
if test "$suite" = socket_ipv4_udp_unbound_external_networking || test "$suite" = socket_ipv6_udp_unbound_external_networking; then
    # Host ip only runs before chroot, against this fresh network namespace.
    ip link set lo multicast on
    ip link set lo up
    ip link add eth0 type dummy
    ip link set eth0 multicast on
    ip link set eth0 up
    ip -4 addr add 10.0.0.2/24 brd + dev eth0
    ip -6 addr add fd00::2/64 dev eth0 nodad
    ip -4 route add default dev eth0
    ip -6 route add default dev eth0
    ip -6 route add ff00::/8 dev lo metric 16
fi
if test "$suite" = ping_socket; then
    # This procfs and sysctl belong only to the fresh test network namespace.
    echo '0 65535' > "$root/proc/sys/net/ipv4/ping_group_range"
fi
# An outer chroot makes Linux reject CLONE_NEWUSER in otherwise valid tests.
# Change the mount root instead, then detach the inherited host tree before
# executing any test code. All operations remain in the mapped user namespace.
mkdir "$root/.old-root"
cd "$root"
pivot_root . .old-root
exec /bin/sh -ec '/bin/busybox umount -l /.old-root; /bin/busybox rmdir /.old-root; exec "$@"' native-root /native-init /bin/sh -ec '
    cd /tmp
    export TEST_TMPDIR=/tmp TEST_SRCDIR=/opt/gvisor/runfiles RUNFILES_DIR=/opt/gvisor/runfiles
    unset TEST_ON_GVISOR GVISOR_SAVE_TEST
    export GVISOR_PLATFORM_SUPPORT=32BIT:TRUE,ALIGNMENT_CHECK:TRUE,INT3:TRUE,VSYSCALL:TRUE,MULTIPROCESS:TRUE
    if test "$1" = concurrency; then export GVISOR_PLATFORM_SUPPORT=MULTIPROCESS:TRUE; fi
    suite=$1; shift
    case "$suite" in
        bind_external|connect_external|pipe_external|ping_socket) exec /opt/gvisor/peer-fixture "$suite" "$@" ;;
    esac
    exec "$@"
' native-gvisor "$suite" "$@"
