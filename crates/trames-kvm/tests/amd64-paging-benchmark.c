// SPDX-License-Identifier: GPL-3.0-or-later
#define _GNU_SOURCE
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <assert.h>
static pthread_barrier_t gate;
static int memory_mode;
static uint64_t result[64];
static uint64_t ns(void) { struct timespec t; assert(!clock_gettime(CLOCK_MONOTONIC, &t)); return (uint64_t)t.tv_sec*1000000000+t.tv_nsec; }
static void *worker(void *arg) {
    uintptr_t id=(uintptr_t)arg; uint64_t value=id+1;
    pthread_barrier_wait(&gate);
    if (!memory_mode) {
        for (unsigned i=0; i<32000000; i++) { value ^= value>>13; value*=0x9e3779b185ebca87ULL; value^=value<<7; }
    } else {
        for(unsigned r=0;r<64;r++) {
            size_t len=2*1024*1024;
            volatile uint64_t *p=mmap(0,len,PROT_READ|PROT_WRITE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);
            assert(p!=MAP_FAILED);
            for(unsigned page=0;page<32;page++) p[page*512]=id+r+page+1;
            assert(!mprotect((void *)p,len,PROT_READ)); value+=p[0];
            assert(!mprotect((void *)p,len,PROT_READ|PROT_WRITE));
            assert(!madvise((void *)p,(r&1)?65536:4096,MADV_DONTNEED)); assert(p[0]==0);
            assert(!munmap((void *)p,len));
        }
    }
    result[id]=value; return 0;
}
int main(int argc,char **argv) {
    assert(argc==3); int n=atoi(argv[2]); assert(n>0&&n<=64); memory_mode=!strcmp(argv[1],"memory");
    pthread_t threads[64]; assert(!pthread_barrier_init(&gate,0,n+1));
    for(int i=0;i<n;i++) assert(!pthread_create(&threads[i],0,worker,(void *)(uintptr_t)i));
    uint64_t start=ns(); pthread_barrier_wait(&gate);
    for(int i=0;i<n;i++) assert(!pthread_join(threads[i],0));
    uint64_t elapsed=ns()-start,sum=0; for(int i=0;i<n;i++)sum+=result[i];
    printf("{\"mode\":\"%s\",\"threads\":%d,\"ns\":%llu,\"checksum\":%llu}\n",argv[1],n,(unsigned long long)elapsed,(unsigned long long)sum);
    return 0;
}
