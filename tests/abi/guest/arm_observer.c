// SPDX-License-Identifier: GPL-3.0-or-later
// Link against the same Debian libsystemd as the guest tools. The
// extracted runtime image does not include development headers.
#ifdef __aarch64__
#include "arm_probe.h"
#else
// Link the distribution's Scrt1.o for the native libc entry.
typedef unsigned long word;
#define check(c) do { if (!(c)) return (__LINE__%250)+1; } while (0)
#endif
extern int open(const char *, int, ...);
extern int close(int);
typedef struct sd_bus sd_bus;
typedef struct sd_bus_slot sd_bus_slot;
typedef struct sd_bus_message sd_bus_message;
typedef struct sd_bus_error sd_bus_error;
extern int sd_bus_new(sd_bus **);
extern int sd_bus_set_address(sd_bus *, const char *);
extern int sd_bus_open_system(sd_bus **);
extern int sd_bus_add_match(sd_bus *, sd_bus_slot **, const char *,
                            int (*)(sd_bus_message *, void *, sd_bus_error *), void *);
extern const char *sd_bus_message_get_path(sd_bus_message *);
extern int sd_bus_message_enter_container(sd_bus_message *, char, const char *);
extern int sd_bus_message_exit_container(sd_bus_message *);
extern int sd_bus_message_skip(sd_bus_message *, const char *);
extern int sd_bus_start(sd_bus *);
extern int sd_bus_call_method(sd_bus *, const char *, const char *, const char *,
                              const char *, sd_bus_error *, sd_bus_message **, const char *, ...);
extern int sd_bus_add_filter(sd_bus *, sd_bus_slot **,
                             int (*)(sd_bus_message *, void *, sd_bus_error *), void *);
extern int sd_bus_message_is_signal(sd_bus_message *, const char *, const char *);
extern int sd_bus_message_read(sd_bus_message *, const char *, ...);
extern int sd_bus_process(sd_bus *, sd_bus_message **);
extern int sd_bus_wait(sd_bus *, word);
extern sd_bus *sd_bus_flush_close_unref(sd_bus *);
extern int sd_notify(int, const char *);
extern int strcmp(const char *, const char *);
extern int dprintf(int, const char *, ...);

#define MANAGER "org.freedesktop.systemd1.Manager"
static int logfd, finished;
static int observe(sd_bus_message *m, void *arg, sd_bus_error *error) {
    (void)arg;
    (void)error;
    if (sd_bus_message_is_signal(m, MANAGER, "JobRemoved") > 0) {
        unsigned id;
        const char *job, *unit, *result;
        if (sd_bus_message_read(m, "uoss", &id, &job, &unit, &result) <= 0)
            return -1;
        if (dprintf(logfd, "%u %s %s %s\n", id, job, unit, result) < 0)
            return -1;
        if (!strcmp(unit, "finish.service"))
            finished = 1;
    } else if (sd_bus_message_is_signal(m, MANAGER, "Reloading") > 0) {
        int active;
        if (sd_bus_message_read(m, "b", &active) <= 0 || dprintf(logfd, "reload %d\n", active) < 0)
            return -1;
    } else if (sd_bus_message_is_signal(m, "org.freedesktop.DBus.Properties", "PropertiesChanged") > 0) {
        const char *path = sd_bus_message_get_path(m), *iface;
        if (strcmp(path, "/org/freedesktop/systemd1/unit/demo_2eservice"))
            return 0;
        if (sd_bus_message_read(m, "s", &iface) <= 0)
            return -1;
        if (strcmp(iface, "org.freedesktop.systemd1.Unit"))
            return 0;
        if (sd_bus_message_enter_container(m, 'a', "{sv}") <= 0)
            return -1;
        int r;
        while ((r = sd_bus_message_enter_container(m, 'e', "sv")) > 0) {
            const char *key, *state;
            if (sd_bus_message_read(m, "s", &key) <= 0)
                return -1;
            if (!strcmp(key, "ActiveState")) {
                if (sd_bus_message_read(m, "v", "s", &state) <= 0 ||
                    dprintf(logfd, "demo %s\n", state) < 0)
                    return -1;
            } else if (sd_bus_message_skip(m, "v") < 0)
                return -1;
            if (sd_bus_message_exit_container(m) < 0)
                return -1;
        }
        if (r < 0 || sd_bus_message_exit_container(m) < 0)
            return -1;
    }
    return 0;
}

static int subscription(sd_bus *bus, const char *method) {
    return sd_bus_call_method(bus, "org.freedesktop.systemd1", "/org/freedesktop/systemd1",
                              MANAGER, method, 0, 0, "");
}

int main(int argc, char **argv) {
#ifdef __aarch64__
    (void)later;
    (void)reap;
#endif
    sd_bus *bus;
    logfd = open("/tmp/events", 0x800c1, 0600);
    check(logfd >= 0);
    if (argc == 2 && !strcmp(argv[1], "system")) {
        check(sd_bus_open_system(&bus) >= 0);
        check(sd_bus_add_match(bus, 0, "type='signal',sender='org.freedesktop.systemd1'",
                               observe, 0) >= 0);
    } else {
        check(argc == 1);
        check(sd_bus_new(&bus) >= 0);
        check(sd_bus_set_address(bus, "unix:path=/run/systemd/private") >= 0);
        check(sd_bus_start(bus) >= 0);
        check(sd_bus_add_filter(bus, 0, observe, 0) >= 0);
    }
    check(subscription(bus, "Subscribe") >= 0);
    check(sd_notify(0, "READY=1") > 0);
    while (!finished) {
        int r = sd_bus_process(bus, 0);
        check(r >= 0);
        if (!r)
            check(sd_bus_wait(bus, 3000000) > 0);
    }
    check(subscription(bus, "Unsubscribe") >= 0);
    sd_bus_flush_close_unref(bus);
    check(close(logfd) == 0);
    return 0;
}
