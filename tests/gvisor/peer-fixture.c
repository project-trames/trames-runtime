// SPDX-License-Identifier: GPL-3.0-or-later
// Independent peers for unmodified upstream external-IPC tests. Under KVM
// these are guest peers, not an implementation of host socket passthrough.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <fnmatch.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static pid_t peers[24];
static int count;
static void fail(const char *what);
static const char *selection="*";
static int selected(const char *name) {
    char *patterns=strdup(selection),*save=0; if(!patterns) fail("filter allocation");
    int found=0;
    for(char *p=strtok_r(patterns,":",&save);p;p=strtok_r(0,":",&save)) if(!fnmatch(p,name,0)) found=1;
    free(patterns);return found;
}
static void fail(const char *what) { perror(what); exit(125); }
static void check(int rc, const char *what) { if (rc < 0) fail(what); }
static void path(char *dst, const char *root, const char *name) {
    if (snprintf(dst, 108, "%s/%s", root, name) >= 108) { errno=ENAMETOOLONG; fail("peer path"); }
}
static void mkdir_ok(const char *p) { if (mkdir(p,0777)<0 && errno!=EEXIST) fail("mkdir"); }
static void write_all(int fd, const void *data, size_t size) {
    const char *p=data;
    while (size) { ssize_t n=write(fd,p,size); if(n<0 && errno==EINTR) continue; if(n<=0) fail("peer write"); p+=n; size-=n; }
}
static void echo(int fd) {
    char buf[8192];
    for (;;) { ssize_t n=read(fd,buf,sizeof(buf)); if(n<0 && errno==EINTR) continue; if(n<0) fail("peer read"); if(!n) break; write_all(fd,buf,n); }
}
static struct sockaddr_un address(const char *p) {
    struct sockaddr_un a={.sun_family=AF_UNIX};
    if(strlen(p)>=sizeof(a.sun_path)) { errno=ENAMETOOLONG; fail("socket path"); }
    strcpy(a.sun_path,p); return a;
}
// Parent waits for complete listener/FIFO setup, not an arbitrary startup delay.
static int spawn(void) {
    int ready[2]; check(pipe(ready),"ready pipe");
    pid_t pid=fork(); check(pid,"fork peer");
    if(!pid) {
        close(ready[0]); check(setpgid(0,0),"peer group");
        check(prctl(PR_SET_PDEATHSIG,SIGKILL),"peer parent death");
        signal(SIGPIPE,SIG_DFL); return ready[1];
    }
    close(ready[1]); peers[count++]=pid;
    char byte; ssize_t n; do { n=read(ready[0],&byte,1); } while(n<0 && errno==EINTR);
    close(ready[0]); if(n!=1) { errno=EIO; fail("peer startup"); } return -1;
}
static void ready(int fd) { write_all(fd,"R",1); close(fd); }
static void socket_peer(const char *p, int type, int mode) {
    int r=spawn(); if(r<0) return;
    int fd=socket(AF_UNIX,type,0); check(fd,"peer socket");
    struct sockaddr_un a=address(p);
    if(mode==2) {
        ready(r);
        struct timespec delay={.tv_nsec=10000000};
        int rc=-1;
        for(int i=0;i<1000;i++) { rc=connect(fd,(void*)&a,sizeof(a)); if(!rc) break; if(errno!=ENOENT && errno!=ECONNREFUSED) fail("connector connect"); nanosleep(&delay,0); }
        check(rc,"connector deadline"); echo(fd); close(fd); _exit(0);
    }
    check(bind(fd,(void*)&a,sizeof(a)),"peer bind");
    check(chmod(p,mode==3?0660:0777),"peer mode");
    if(mode==3) check(chown(p,0,65533),"peer group ownership");
    if(type!=SOCK_DGRAM && mode!=1) check(listen(fd,16),"peer listen");
    ready(r);
    if(mode==1) { for(;;) pause(); }
    if(type==SOCK_DGRAM) { char buf[8192]; for(;;) { ssize_t n=read(fd,buf,sizeof(buf)); if(n<0 && errno!=EINTR) fail("datagram sink"); } }
    signal(SIGCHLD,SIG_IGN);
    for(;;) {
        int c=accept(fd,0,0); if(c<0 && errno==EINTR) continue; check(c,"peer accept");
        pid_t child=fork(); check(child,"echo fork");
        if(!child) { close(fd); echo(c); close(c); _exit(0); } close(c);
    }
}
static void fifo_peer(const char *p, int output) {
    int r=spawn(); if(r<0) return;
    check(mkfifo(p,0666),"mkfifo"); ready(r);
    int fd=open(p,output?O_RDONLY:O_WRONLY); check(fd,"fifo open");
    unsigned char buf[1024]; size_t done=0;
    while(done<1024*1024) {
        if(output) {
            ssize_t n=read(fd,buf,sizeof(buf)); if(n<0 && errno==EINTR) continue;
            if(n<=0) { errno=EIO; fail("short FIFO stream"); }
            for(ssize_t i=0;i<n;i++) if(buf[i]!=(unsigned char)(done+i)) { errno=EIO; fail("FIFO payload"); }
            done+=n;
        } else {
            for(size_t i=0;i<sizeof(buf);i++) buf[i]=(unsigned char)(done+i);
            write_all(fd,buf,sizeof(buf)); done+=sizeof(buf);
        }
    }
    close(fd); _exit(0);
}
int main(int argc, char **argv) {
    if(argc<3) return 125;
    const char *suite=argv[1];
    for(int i=2;i<argc;i++) if(!strncmp(argv[i],"--gtest_filter=",15)) selection=argv[i]+15;
    // Resource fixture, not a change to the product's default descriptor limit.
    if(!strcmp(suite,"ping_socket")) {
        struct rlimit lim; check(getrlimit(RLIMIT_NOFILE,&lim),"getrlimit");
        if(lim.rlim_max<131072) { errno=EMFILE; fail("ping descriptor ceiling"); }
        lim.rlim_cur=131072; check(setrlimit(RLIMIT_NOFILE,&lim),"ping descriptor budget");
        execv(argv[2],argv+2); fail("exec test");
    }
    umask(0);
    const char *root="/tmp/gvisor-peers", *attach="/tmp/gvisor-peers-attach";
    mkdir_ok(root); mkdir_ok(attach);
    char p[108],q[108];
    if(!strcmp(suite,"connect_external") || !strcmp(suite,"bind_external")) {
        path(p,root,"stream");mkdir_ok(p); path(p,root,"seqpacket");mkdir_ok(p);path(p,root,"dgram");mkdir_ok(p);
        if(!strcmp(suite,"connect_external")) {
            for(int i=0;i<2;i++) {
                const char *dir=i?"seqpacket":"stream";int type=i?SOCK_SEQPACKET:SOCK_STREAM;
                snprintf(q,sizeof(q),"%s/echo",dir);path(p,root,q);socket_peer(p,type,0);
                snprintf(q,sizeof(q),"%s/nonlistening",dir);path(p,root,q);socket_peer(p,type,1);
            }
            path(p,root,"stream/echo-group");socket_peer(p,SOCK_STREAM,3);
            path(p,root,"dgram/null");socket_peer(p,SOCK_DGRAM,0);
            check(mount(root,attach,0,MS_BIND,0),"socket attach mount");
            setenv("TEST_UDS_TREE",root,1);setenv("TEST_UDS_ATTACH_TREE",attach,1);
        } else {
            for(int i=0;i<2;i++) for(int j=0;j<2;j++) {
                snprintf(q,sizeof(q),"%s/created-in-sandbox%s",i?"seqpacket":"stream",j?"-epoll":"");
                path(p,root,q);socket_peer(p,i?SOCK_SEQPACKET:SOCK_STREAM,2);
            }
            setenv("TEST_CONNECTOR_TREE",root,1);
        }
    } else if(!strcmp(suite,"pipe_external")) {
        // Each path has its own finite checked peer so both upstream parameters
        // exercise a complete independent one-MiB stream.
        if(selected("Paths/HostPipeTest.Read/0")) {path(p,root,"in");fifo_peer(p,0);}
        if(selected("Paths/HostPipeTest.Write/0")) {path(p,root,"out");fifo_peer(p,1);}
        if(selected("Paths/HostPipeTest.Read/1")) {path(p,attach,"in");fifo_peer(p,0);}
        if(selected("Paths/HostPipeTest.Write/1")) {path(p,attach,"out");fifo_peer(p,1);}
        setenv("TEST_FIFO_TREE",root,1);setenv("TEST_FIFO_ATTACH_TREE",attach,1);
    } else return 125;
    pid_t test=fork(); check(test,"fork test");
    if(!test) { execv(argv[2],argv+2); fail("exec test"); }
    int status; while(waitpid(test,&status,0)<0) if(errno!=EINTR) fail("wait test");
    int bad=0;
    for(int i=0;i<count;i++) {
        int s=0;
        if(!strcmp(suite,"pipe_external")) alarm(5);
        pid_t done;do {done=waitpid(peers[i],&s,!strcmp(suite,"pipe_external")?0:WNOHANG);} while(done<0 && errno==EINTR);
        alarm(0);
        if(done==peers[i] && (!WIFEXITED(s) || WEXITSTATUS(s))) bad=1;
        kill(-peers[i],SIGTERM); if(!done) while(waitpid(peers[i],&s,0)<0 && errno==EINTR) {}
    }
    if(bad) { fputs("peer fixture failed\n",stderr); return 125; }
    return WIFEXITED(status)?WEXITSTATUS(status):128+WTERMSIG(status);
}
