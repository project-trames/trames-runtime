// SPDX-License-Identifier: GPL-3.0-or-later
// Launch the stock daemon in the foreground. Its address pipe is the
// readiness notification. Supply its actual GUID to each new client.
#include "arm_probe.h"

static int clients(int fd, char **env) {
    char address[256]="--bus=";
    int used=6;
    while (used<(int)sizeof address) {
        long n=call(63,fd,address+used,sizeof address-used);
        check(n>0);
        used+=n;
        if (address[used-1]=='\n') break;
    }
    closefd(fd);
    check(used>7 && address[used-1]=='\n');
    address[used-1]=0;
    for (int i=0;i<2;i++) {
        long client=call(220,17,0,0);
        if (client==0) {
            char *cmd[]={"/bin/dbus-send",address,"--print-reply=literal","--reply-timeout=1500",
                         "--dest=org.freedesktop.DBus","/org/freedesktop/DBus",
                         i ? "org.freedesktop.DBus.NameHasOwner" : "org.freedesktop.DBus.ListNames",
                         i ? "string:org.freedesktop.DBus" : 0,0};
            call(221,cmd[0],cmd,env);
            call(94,102,0,0);
            __builtin_unreachable();
        }
        check(reap(client));
    }
    return 0;
}

int main(int argc, char **argv, char **env) {
    (void)argc;
    (void)argv;
    (void)later;
    int pipe[2];
    check(call(59,pipe,0,0)==0);
    long daemon=call(220,17,0,0);
    check(daemon>=0);
    if (daemon==0) {
        closefd(pipe[0]);
        check(call(24,pipe[1],1,0)==1);
        closefd(pipe[1]);
        char *cmd[]={"/bin/dbus-daemon","--config-file=/etc/bus.conf","--nofork",
                     "--nopidfile","--print-address=1",0};
        call(221,cmd[0],cmd,env);
        return 101;
    }
    closefd(pipe[1]);
    int code=clients(pipe[0],env);
    check(call(129,daemon,15,0)==0);
    check(reap(daemon));
    return code;
}
