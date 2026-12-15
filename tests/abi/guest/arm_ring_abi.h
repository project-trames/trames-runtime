// SPDX-License-Identifier: GPL-3.0-or-later
enum { CQSIZE=8, CLAMP=16, SQE128=1024, CQE32=2048, NO_ARRAY=65536 };
struct offsets { unsigned head,tail,mask,count,flags_or_overflow,dropped_or_cqes,array_or_flags,pad; word addr; };
struct params {
    unsigned sq,cq,flags,cpu,idle,features,wq,reserved[3];
    struct offsets s,c;
};
_Static_assert(sizeof(struct params)==120,"io_uring_params");
#define ptr(at) ((unsigned *)(ring+(at)))
#define get(at) __atomic_load_n(ptr(at),__ATOMIC_ACQUIRE)
#define set(at,v) __atomic_store_n(ptr(at),v,__ATOMIC_RELEASE)
struct ring_op {
    unsigned op; int fd; word off,addr; unsigned len,flags; word data,pad[3];
};
struct ring_result { word data; int res; unsigned flags; };
