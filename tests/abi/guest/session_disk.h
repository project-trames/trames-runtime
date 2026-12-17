// SPDX-License-Identifier: GPL-3.0-or-later
// Monitor-only grant. Keep the window locations outside guest-writable
// memory and select the calling CPU from monitor state, never from an exit.
#include <stdbool.h>
extern uint64_t session_disk_version(void);
extern void *session_disk_open(const char *path, bool initialize);
extern void session_disk_submit(void *device, void *base, size_t size);
extern void session_disk_close(void *device);
static const char *disk_path;
static bool disk_create;
static void *disk_device;
static unsigned char *disk_windows;
enum { DISK_WINDOW = 65536 };

static int disk_options(int argc, char **argv) {
    if (argc < 6 || strcmp(argv[2], "--capture")) return argc;
    disk_create = !strcmp(argv[argc - 2], "--init-disk");
    if (!disk_create && strcmp(argv[argc - 2], "--disk")) return argc;
    disk_path = argv[argc - 1];
    if (!*disk_path) exit(2);
    return argc - 2;
}
static int disk_attach(void *ram) {
    if (!disk_path) return 1;
    uint64_t *h = (uint64_t *)ram + 0x100000 / 8;
    if (session_cpus > (h[2] - 8192 - h[5]) / DISK_WINDOW) return 0;
    disk_device = session_disk_open(disk_path, disk_create);
    if (!disk_device) return 0;
    disk_windows = (unsigned char *)ram + h[5];
    h[23] = session_disk_version();
    h[24] = h[5];
    h[25] = DISK_WINDOW;
    h[26] = disk_create;
    h[5] += (uint64_t)session_cpus * DISK_WINDOW;
    return 1;
}
static int disk_submit(unsigned cpu) {
    if (!disk_device || cpu >= session_cpus) return 0;
    session_disk_submit(disk_device, disk_windows + (size_t)cpu * DISK_WINDOW, DISK_WINDOW);
    return 1;
}
static void disk_detach(void) {
    if (disk_device) session_disk_close(disk_device);
    disk_device = NULL;
}
