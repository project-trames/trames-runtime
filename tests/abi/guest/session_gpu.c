// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise the original ICD wire ABI, including a real device queue, a tape
// with many independent fills, completion, and coherent memory readback.
#include "arm_probe.h"
#include "session_vk.h"
#define FRAME(op,n) ((op) | ((word)(n)<<16) | ((word)((n)+1)<<32))
enum { FILLS=256 };
static unsigned properties[256], families[256][6];
static unsigned mapped[32768] __attribute__((aligned(4096)));
static word tape[FILLS*7+10+3+5+6];
// glslangValidator -V -g0 on "#version 450\nlayout(local_size_x=1) in; void main() {}"
static const unsigned compute[]={
    0x7230203,0x10000,0x8000a,0xa,0x0,0x20011,0x1,0x6000b,
    0x1,0x4c534c47,0x6474732e,0x3035342e,0x0,0x3000e,0x0,0x1,
    0x5000f,0x5,0x4,0x6e69616d,0x0,0x60010,0x4,0x11,
    0x1,0x1,0x1,0x40047,0x9,0xb,0x19,0x20013,
    0x2,0x30021,0x3,0x2,0x40015,0x6,0x20,0x0,
    0x40017,0x7,0x6,0x3,0x4002b,0x6,0x8,0x1,
    0x6002c,0x7,0x9,0x8,0x8,0x8,0x50036,0x2,
    0x4,0x0,0x3,0x200f8,0x5,0x100fd,0x10038,
};
static const char entry[256]="main";
int main(void) {
    word instance=0, physical=0, dev=0, queue=0, pool=0, cmd=0, fence=0;
    word buffer=0, memory=0, req[4]={0};
    unsigned count=1;
    VK(1,PTR(&instance));
    VK(3,instance,PTR(&count),PTR(&physical));
    check(count && physical);
    count=256;
    VK(6,physical,PTR(&count),PTR(families));
    unsigned family=0;
    while (family<count && !(families[family][0]&2)) ++family;
    check(family<count);
    VK(8,physical,family,PTR(&dev));
    word bridge=0;
    VK(200,dev,PTR(&bridge));
    // Bit 0 is negotiated independently for retained coherent buffers.
    // This compute-only session must never advertise virtual presentation.
    check((bridge & 12) == 8);
    // Exercise the ICD's shared CPU view and an ordinary staged view in
    // the same graph. A driver can decline the pin without changing bytes.
    word shared=(bridge&1) ? 0x534841524544ul : 0;
    VK(10,dev,family,0,PTR(&queue));
    VK(11,dev,FILLS*4,2,PTR(&buffer));
    VK(13,dev,buffer,PTR(req));
    VK(5,physical,PTR(properties));
    unsigned type=0;
    while (type<properties[0] && (!(req[2]&(1ul<<type)) || (properties[1+2*type]&6)!=6)) ++type;
    check(type<properties[0] && req[0]>=FILLS*4 && req[0]<=sizeof mapped);
    VK(14,dev,sizeof mapped,type,PTR(&memory));
    VK(16,dev,buffer,memory,0);
    word shader=0,layout=0,pipeline=0;
    VK(21,dev,PTR(compute),sizeof compute,PTR(&shader));
    VK(25,dev,0,0,0,0,PTR(&layout));
    VK(27,dev,layout,shader,PTR(entry),PTR(&pipeline));
    check(pipeline);
    VK(22,dev,shader);
    VK(34,dev,family,2,PTR(&pool));
    VK(36,dev,pool,PTR(&cmd));
    VK(48,dev,0,PTR(&fence));
    // Keep a second live allocation inaccessible. Reading it for any queue
    // submit, completion poll or download would fault before reaching Vulkan.
    word idle=0;
    long guard=six(222,0,4096,3,0x22,-1,0);
    check(guard>0);
    VK(14,dev,4096,type,PTR(&idle));
    VK(17,dev,idle,0,4096,(word)guard);
    check(!call(226,guard,4096,0));
    for (unsigned round=0;round<8;round++) {
        if (round) {
            VK(50,dev,fence);
            VK(53,dev,pool,0);
        }
        VK(38,dev,cmd,0);
        unsigned n=0, seed=0x10203040+round*FILLS;
        tape[n++]=FRAME(41,4); tape[n++]=dev; tape[n++]=cmd; tape[n++]=pipeline; tape[n++]=1;
        tape[n++]=FRAME(43,5); tape[n++]=dev; tape[n++]=cmd; tape[n++]=1; tape[n++]=1; tape[n++]=1;
        for (unsigned i=0;i<FILLS;i++) {
            tape[n++]=FRAME(46,6); tape[n++]=dev; tape[n++]=cmd;
            tape[n++]=buffer; tape[n++]=i*4; tape[n++]=4; tape[n++]=seed+i;
        }
        tape[n++]=FRAME(44,9); tape[n++]=dev; tape[n++]=cmd;
        tape[n++]=4096; tape[n++]=16384; tape[n++]=4096; tape[n++]=8192;
        tape[n++]=0; tape[n++]=0; tape[n++]=6;
        tape[n++]=FRAME(39,2); tape[n++]=dev; tape[n++]=cmd;
        VK(277,dev,cmd,PTR(tape),n);
        word submit[9]={0,0,0,PTR(&cmd),1,0,0,0,0};
        if (round==5) {
            VK(52,dev,queue,PTR(&cmd),1,fence);
        } else if (round==6) {
            VK(120,dev,queue,PTR(submit),1,fence);
        } else {
            VK(56,dev,queue,PTR(submit),1,fence);
        }
        if (bridge & 2) {
            VK(201,dev,PTR(&fence),1,1,5000000000ul);
        } else {
            // Stock loaders use the original ICD's sleeping fallback.
            struct duration delay={0,20000};
            for (unsigned tries=0;;tries++) {
                word status=trames_vulkan_call(51,(word[16]){dev,fence},128).value;
                if (!status) break;
                check(status==1 && tries<5000);
                check(call(101,&delay,0,0)==0);
                if (delay.sub<500000) delay.sub*=2;
            }
        }
        VK(51,dev,fence);
        if (round<=4) {
            // Also protect a disjoint page in the very same allocation.
            // Only the buffer binding can participate in rounds 5 through 7.
            VK(17,dev,memory,0,round && round<4 ? req[0] : ~0ul,PTR(mapped),
               round==0 || round==4 ? shared : 0);
            if (round==4 && req[0]<=sizeof mapped-4096)
                check(!call(226,&mapped[31744],4096,0));
        }
        for (unsigned i=0;i<FILLS;i++) check(mapped[i]==seed+i);
        if (!round) mapped[32767]=0xdecafbad;
        if (round==7 && req[0]<=sizeof mapped-4096) {
            check(!call(226,&mapped[31744],4096,3));
            check(mapped[32767]==0xdecafbad);
        }
        if (round<4 || round==7) VK(18,dev,memory);
        if (!round) {
            VK(17,dev,memory,0,~0ul,PTR(mapped));
            check(mapped[32767]==0xdecafbad);
            VK(18,dev,memory);
        }
    }
    check(!call(226,guard,4096,3));
    VK(18,dev,idle);
    VK(15,dev,idle);
    check(!call(215,guard,4096,0));
    VK(49,dev,fence);
    VK(35,dev,pool);
    VK(28,dev,pipeline);
    VK(26,dev,layout);
    VK(12,dev,buffer);
    VK(15,dev,memory);
    VK(9,dev);
    VK(2,instance);
    return 0;
}
