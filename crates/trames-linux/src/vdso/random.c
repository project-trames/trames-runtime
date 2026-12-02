// SPDX-License-Identifier: GPL-3.0-or-later
// Opaque per-thread cache of host CSPRNG bytes; no guest PRNG/key stream.
typedef unsigned long u64;
typedef unsigned int u32;
static __attribute__((always_inline)) inline const u64 *data_page(void) {
    const u64 *p;__asm__("adr %0,vdso_data":"=r"(p));return p;
}
// A whole opaque page gives the function ownership of exactly the range whose
// fork/dump policy it changes. Callers may pack only whole returned states.
#define STATE_SIZE 4096
struct state { u64 generation, tick; u32 pos, ready; unsigned char busy; unsigned char padding[39]; unsigned char bytes[512]; };
struct params { u32 size, prot, flags, reserved[13]; };
static __attribute__((always_inline)) inline long random_call(void *out,u64 len,u32 flags) {
    register long x0 __asm__("x0")=(long)out,x1 __asm__("x1")=len,x2 __asm__("x2")=flags,x8 __asm__("x8")=278;
    __asm__ volatile("svc #0":"+r"(x0):"r"(x1),"r"(x2),"r"(x8):"memory","cc");return x0;
}
long __kernel_getrandom(void *out,u64 len,u32 flags,void *opaque,u64 size) {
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
    __asm__ volatile("isb; mrs %0,cntvct_el0":"=r"(tick)::"memory");
    if(!state->ready) {
        // The public query selects dedicated anonymous private pages. Register
        // their existing WIPEONFORK policy before placing any entropy in them.
        register long x0 __asm__("x0")=(u64)state&~4095UL,x1 __asm__("x1")=4096,x2 __asm__("x2")=18,x8 __asm__("x8")=233;
        __asm__ volatile("svc #0":"+r"(x0):"r"(x1),"r"(x2),"r"(x8):"memory","cc");
        if(x0)return random_call(out,len,flags);
        x0=(u64)state&~4095UL;x1=4096;x2=16;x8=233;
        __asm__ volatile("svc #0":"+r"(x0):"r"(x1),"r"(x2),"r"(x8):"memory","cc");
        if(x0)return random_call(out,len,flags);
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
