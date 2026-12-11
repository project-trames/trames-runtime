// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <assert.h>
#include <pthread.h>
#include <signal.h>
#include <setjmp.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sched.h>
static _Atomic int ready, go, caught;
static _Thread_local sigjmp_buf recover;
static volatile uint64_t *old=(void *)0x4000000000ULL;
static void handler(int sig,siginfo_t *info,void *ctx) {
    (void)ctx; assert(sig==SIGSEGV && info->si_addr==(void *)old);
    atomic_fetch_add(&caught,1); siglongjmp(recover,1);
}
static void *reader(void *ignored) {
    (void)ignored; assert(*old==0x1122334455667788ULL);
    atomic_fetch_add(&ready,1); while(!atomic_load(&go)) sched_yield();
    if(!sigsetjmp(recover,1)) { volatile uint64_t stale=*old; (void)stale; assert(!"revoked VA stayed readable"); }
    return 0;
}
int main(void) {
    struct sigaction a={.sa_sigaction=handler,.sa_flags=SA_SIGINFO}; sigemptyset(&a.sa_mask); assert(!sigaction(SIGSEGV,&a,0));
    for(int round=0;round<32;round++) {
        atomic_store(&ready,0); atomic_store(&go,0);
        assert(mmap((void *)old,4096,PROT_READ|PROT_WRITE,MAP_FIXED|MAP_ANONYMOUS|MAP_PRIVATE,-1,0)==(void *)old);
        *old=0x1122334455667788ULL; pthread_t threads[4];
        for(int i=0;i<4;i++) assert(!pthread_create(&threads[i],0,reader,0));
        while(atomic_load(&ready)!=4) sched_yield();
        assert(!munmap((void *)old,4096));
        volatile uint64_t *other=mmap((void *)0x5000000000ULL,4096,PROT_READ|PROT_WRITE,MAP_FIXED|MAP_ANONYMOUS|MAP_PRIVATE,-1,0);
        assert(other==(void *)0x5000000000ULL); *other=0xeeddccbbaa998877ULL;
        atomic_store(&go,1);
        for(int i=0;i<4;i++)assert(!pthread_join(threads[i],0));
        assert(*other==0xeeddccbbaa998877ULL); assert(!munmap((void *)other,4096));
    }
    assert(atomic_load(&caught)==128); puts("ordered_unmap actual_guest_sigsegv=128 rounds=32 readers=4 ok"); return 0;
}
