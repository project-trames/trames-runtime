// SPDX-License-Identifier: GPL-3.0-or-later
// Linux monitors normally run the primary vCPU inline. A granted external
// screen has a single blocking I/O owner, independent of vCPU lifetimes.
#include <poll.h>
#include <sys/eventfd.h>
static int screen_bell, screen_done, screen_vm;
static pthread_t screen_owner;
static void screen_kick(void) {
    if (eventfd_write(screen_bell, 1)) exit(2);
}
static void screen_raise(void) {
#ifdef __aarch64__
    struct kvm_irq_level line = {
        .irq = (KVM_ARM_IRQ_TYPE_SPI << KVM_ARM_IRQ_TYPE_SHIFT) | 32, .level = 1,
    };
    if (ioctl(screen_vm, KVM_IRQ_LINE, &line) < 0) exit(2);
    line.level = 0;
    if (ioctl(screen_vm, KVM_IRQ_LINE, &line) < 0) exit(2);
#else
    struct kvm_msi msi = {.address_lo = 0xfee00000, .data = 66};
    if (ioctl(screen_vm, KVM_SIGNAL_MSI, &msi) < 0) exit(2);
#endif
}
static void *screen_run(void *unused) {
    (void)unused;
    struct pollfd p[] = {{screen_done, POLLIN, 0}, {screen_bell, POLLIN, 0}, {screen_fd, POLLIN, 0}};
    for (;;) {
        int rc;
        do { rc = poll(p, 3, -1); } while (rc < 0 && errno == EINTR);
        if (rc < 0) exit(2);
        if (p[0].revents) break;
        eventfd_t kicks;
        if (p[1].revents && eventfd_read(screen_bell, &kicks)) exit(2);
#ifdef SESSION_GPU
        if (gpu_device) session_gpu_service(gpu_device);
#endif
#ifdef SESSION_DISK
        if (disk_service()) screen_raise();
#endif
        if (screen_closed) { p[2].fd = -1; continue; }
        int rd = 0, wr = 0;
        if (screen_pump(&rd, &wr)) screen_raise();
        p[2].events = (rd ? POLLIN : 0) | (wr ? POLLOUT : 0);
        p[2].fd = p[2].events ? screen_fd : -1;
    }
    return NULL;
}
static void screen_start(int vm) {
    screen_vm = vm;
#ifdef SESSION_GPU
    if (gpu_device) session_gpu_enable_queue(gpu_device, screen_kick);
#endif
#ifdef SESSION_DISK
    disk_enable_reads(screen_kick);
#endif
    screen_bell = eventfd(0, EFD_CLOEXEC);
    screen_done = eventfd(0, EFD_CLOEXEC);
    screen_connect();
    if (screen_bell < 0 || screen_done < 0 ||
        pthread_create(&screen_owner, NULL, screen_run, NULL)) exit(2);
}
static void screen_stop(void) {
    if (eventfd_write(screen_done, 1) || pthread_join(screen_owner, NULL)) exit(2);
    screen_close();
    close(screen_done);
    close(screen_bell);
}
