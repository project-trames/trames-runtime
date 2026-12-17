// SPDX-License-Identifier: GPL-3.0-or-later
// Opt-in Linux board backend. An inherited TAP is the whole network
// authority. No interface, namespace, bridge or route is created here.
#include <linux/if.h>
#include <linux/if_tun.h>
#include <linux/vhost.h>
#include <sys/eventfd.h>
#include "session_rings.h"

static int net_tap = -1, net_irq = -1, net_kick[2];
static unsigned net_count;
static int net_options(int argc, char **argv) {
    if (argc != 7 || strcmp(argv[2], "--capture") || strcmp(argv[4], "--tap-fd")) return argc;
    unsigned fd = session_seconds(argv[5]);
    net_count = session_seconds(argv[6]);
    if (fd < 3 || fd > INT32_MAX || !net_depth(net_count)) return -1;
    struct ifreq req = {0};
    net_tap = (int)fd;
    if (ioctl(net_tap, TUNGETIFF, &req) ||
        (req.ifr_flags & (IFF_TAP | IFF_NO_PI | IFF_VNET_HDR)) != (IFF_TAP | IFF_NO_PI))
        return -1;
    return 4;
}
static int net_check(int rc, const char *name) {
    if (rc < 0) { perror(name); exit(2); }
    return rc;
}
#define NET_IOCTL(fd, op, value) net_check(ioctl(fd, op, value), #op)

static int net_start(int vm, void *ram) {
    if (net_tap < 0) return -1;
    struct net_layout layout = net_reserve(ram, net_count);
    size_t base = (uintptr_t)layout.base;
    // Snapshot all offsets before any vCPU runs. Only these newly reserved
    // pages are exposed to vhost, excluding kernel, launch and user pages.
    int dev = net_check(open("/dev/vhost-net", O_RDWR | O_CLOEXEC), "open vhost-net");
    NET_IOCTL(dev, VHOST_SET_OWNER, 0);
    uint64_t features, requested = UINT64_C(1) << VHOST_NET_F_VIRTIO_NET_HDR;
    NET_IOCTL(dev, VHOST_GET_FEATURES, &features);
    if ((features & requested) != requested) {
        fprintf(stderr, "missing vhost-net header support\n");
        exit(2);
    }
    NET_IOCTL(dev, VHOST_SET_FEATURES, &requested);
    struct vhost_memory *map = calloc(1, sizeof(*map) + sizeof(map->regions[0]));
    if (!map) exit(2);
    map->nregions = 1;
    map->regions[0].guest_phys_addr = layout.dma;
    map->regions[0].userspace_addr = base;
    map->regions[0].memory_size = 2 * layout.span;
    NET_IOCTL(dev, VHOST_SET_MEM_TABLE, map);
    free(map);

    struct kvm_irq_routing *routing = calloc(1, sizeof(*routing) + sizeof(routing->entries[0]));
    if (!routing) exit(2);
    routing->nr = 1;
    struct kvm_irq_routing_entry *route = routing->entries;
#ifdef __aarch64__
    route->type = KVM_IRQ_ROUTING_IRQCHIP;
    route->u.irqchip.irqchip = 0;
    route->u.irqchip.pin = 0; // SPI 32
#else
    route->type = KVM_IRQ_ROUTING_MSI;
    route->u.msi.address_lo = 0xfee00000; // xAPIC 0
    route->u.msi.data = 66;
#endif
    NET_IOCTL(vm, KVM_SET_GSI_ROUTING, routing);
    free(routing);
    int irq = net_check(eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK), "net irq");
    struct kvm_irqfd line = {.fd = irq, .gsi = 0};
    NET_IOCTL(vm, KVM_IRQFD, &line);
    for (unsigned i = 0; i < 2; ++i) {
        struct vhost_vring_state state = {.index = i, .num = net_count};
        NET_IOCTL(dev, VHOST_SET_VRING_NUM, &state);
        state.num = 0;
        NET_IOCTL(dev, VHOST_SET_VRING_BASE, &state);
        size_t ring = base + i * layout.span;
        struct vhost_vring_addr addr = {
            .index = i, .desc_user_addr = ring,
            .avail_user_addr = ring + layout.avail, .used_user_addr = ring + layout.used,
        };
        NET_IOCTL(dev, VHOST_SET_VRING_ADDR, &addr);
        int kick = net_check(eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK), "net kick");
        struct kvm_ioeventfd bell = {.fd = kick, .len = 4};
#ifdef __aarch64__
        bell.addr = UINT64_C(0xd0000100) + 4 * i;
#else
        bell.addr = 0xe0 + 4 * i;
        bell.flags = KVM_IOEVENTFD_FLAG_PIO;
#endif
        NET_IOCTL(vm, KVM_IOEVENTFD, &bell);
        struct vhost_vring_file file = {.index = i, .fd = irq};
        NET_IOCTL(dev, VHOST_SET_VRING_CALL, &file);
        file.fd = kick;
        NET_IOCTL(dev, VHOST_SET_VRING_KICK, &file);
        net_kick[i] = kick;
        file.fd = net_tap;
        NET_IOCTL(dev, VHOST_NET_SET_BACKEND, &file);
    }
    net_irq = irq;
    return dev;
}
static void net_stop(int dev) {
    if (dev < 0) return;
    for (unsigned i = 0; i < 2; ++i) {
        struct vhost_vring_file file = {.index = i, .fd = -1};
        NET_IOCTL(dev, VHOST_NET_SET_BACKEND, &file);
    }
    close(dev);
    close(net_irq);
    close(net_kick[0]);
    close(net_kick[1]);
    close(net_tap);
}
#undef NET_IOCTL
