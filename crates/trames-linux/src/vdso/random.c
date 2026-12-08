// SPDX-License-Identifier: GPL-3.0-or-later
// Opaque per-thread cache of host CSPRNG bytes; no guest PRNG/key stream.
#include "abi.h"
// A whole opaque page gives the function ownership of exactly the range whose
// fork/dump policy it changes. Callers may pack only whole returned states.
#define STATE_SIZE 4096
struct state { u64 generation, tick; u32 pos, ready; unsigned char busy; unsigned char padding[39]; unsigned char bytes[512]; };
struct params { u32 size, prot, flags, reserved[13]; };
static __attribute__((always_inline)) inline long random_call(void *out,u64 len,u32 flags) {
    return call3(NR_GETRANDOM,(long)out,len,flags);
}
long VDSO_GETRANDOM(void *out,u64 len,u32 flags,void *opaque,u64 size) {
    struct state *state=opaque;
    if(!out && !len && !flags && size==~0UL){
        struct params *p=(void*)state;p->size=STATE_SIZE;p->prot=3;p->flags=0x22;
        for(unsigned i=0;i<13;i++)p->reserved[i]=0;return 0;
    }
    if((u64)state&(STATE_SIZE-1))return -14;
    if(size!=STATE_SIZE || flags&~7U || (flags&6)==6 || len>512)
        return random_call(out,len,flags);
    if(!len)return 0;
    const u64 *vdso_data=data_page();
    u64 frequency=__atomic_load_n(vdso_data+2,__ATOMIC_RELAXED),tick;
    u64 generation=__atomic_load_n(vdso_data+10,__ATOMIC_RELAXED);
    if(!frequency || !generation)return random_call(out,len,flags);
    tick=counter();
    if(!state->ready) {
        // The public query selects dedicated anonymous private pages. Register
        // their existing WIPEONFORK policy before placing any entropy in them.
        if(call3(NR_MADVISE,(u64)state&~4095UL,4096,18))return random_call(out,len,flags);
        if(call3(NR_MADVISE,(u64)state&~4095UL,4096,16))return random_call(out,len,flags);
    }
    if(*(volatile unsigned char*)&state->busy)return random_call(out,len,flags);
    *(volatile unsigned char*)&state->busy=1;
    __atomic_signal_fence(__ATOMIC_ACQ_REL);
    // Publish this generation before filling bytes. A fork advances the shared
    // generation before its child can run, so a signal cannot resurrect a
    // cleared cache by reseeding the same opaque state under an older caller.
    if(*(volatile u64*)&state->generation!=generation || !state->ready || state->pos>512 || len>512-state->pos || tick<state->tick || tick-state->tick>frequency*5){
        state->ready=0;
        *(volatile u64*)&state->generation=generation;
        __atomic_signal_fence(__ATOMIC_ACQ_REL);
        long got=random_call(state->bytes,512,flags);
        if(got!=512 || *(volatile u64*)&state->generation!=generation || __atomic_load_n(vdso_data+10,__ATOMIC_RELAXED)!=generation){state->ready=0;__atomic_signal_fence(__ATOMIC_RELEASE);*(volatile unsigned char*)&state->busy=0;return random_call(out,len,flags);}
        state->tick=tick;state->pos=0;state->ready=1;
    }
    unsigned pos=state->pos;
    for(u64 i=0;i<len;i++){
        ((unsigned char*)out)[i]=*(volatile unsigned char*)&state->bytes[pos+i];
        *(volatile unsigned char*)&state->bytes[pos+i]=0;
    }
    state->pos=pos+len;
    __atomic_signal_fence(__ATOMIC_ACQ_REL);
    int intact=*(volatile u64*)&state->generation==generation && __atomic_load_n(vdso_data+10,__ATOMIC_RELAXED)==generation;
    if(!intact)state->ready=0;
    __atomic_signal_fence(__ATOMIC_RELEASE);
    *(volatile unsigned char*)&state->busy=0;
    return intact?(long)len:random_call(out,len,flags);
}
