// SPDX-License-Identifier: GPL-3.0-or-later
// Run unchanged on native Linux, Hosted and the Guest probe image.
struct enter_arg { word mask; unsigned size,minimum_us; word timeout; };
_Static_assert(sizeof(struct enter_arg)==24,"io_uring_getevents_arg");
static volatile int enter_signal;
static void enter_handler(int number){enter_signal=number;}
static int enter_tests(void){
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,4,&p,0);
    check(fd>=0);
    long ring=six(222,0,4096,3,1,fd,0);
    struct ring_op *sq=(void*)six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && (long)sq>0);
    struct duration zero={0},delay={0,1000000};
    struct enter_arg arg={.mask=1,.size=4,.timeout=1};
    check(!six(426,fd,0,1,2|4|8|32|64|128,1,3));
    check(six(426,fd,0,0,9,1,3)==-22);
    check(six(426,fd,0,0,9,1,24)==-14);
    check(six(426,fd,0,0,9|64,0,24)==-22);
    check(six(426,fd,0,0,9|64,0,64)==-14);
    check(six(426,fd,0,0,9,&arg,24)==-14);
    check(six(426,fd,0,1,9,&arg,24)==-14);
    arg.timeout=(word)&zero;
    check(!six(426,fd,0,0,9,&arg,24));
    check(six(426,fd,0,1,9,&arg,24)==-22);
    check(six(426,fd,0,1,1,1,8)==-14);
    check(six(426,fd,0,1,1,1,4)==-22);
    arg.mask=0;
    check(six(426,fd,0,1,9|32|128,&arg,24)==-62);
    arg.timeout=(word)&delay;
    arg.minimum_us=100;
    check(six(426,fd,0,1,9,&arg,24)==-62);
    arg.timeout=0;
    check(six(426,fd,0,1,9,&arg,24)==-62);
    sq[0]=(struct ring_op){.data=100};
    set(p.s.tail,1);
    check(six(426,fd,1,0,256,0,0)==-22 && !get(p.s.head));
    check(six(426,fd,1,2,9,1,24)==1 && get(p.s.head)==1);
    check(!six(426,fd,0,1,1,1,3));
    arg.timeout=1;
    check(six(426,fd,0,1,9,&arg,24)==-14);
    arg.timeout=0;
    check(!six(426,fd,0,2,9,&arg,24));
    check(get(p.c.tail)==1);
    set(p.c.head,1);
    check(!six(426,fd,1,1,9,1,24));

    word previous=0, blocked=1UL<<9, empty=0, after=0;
    word action[4]={(word)enter_handler,0,0,0},old[4]={0};
#ifdef __x86_64__
    action[1]=0x04000000; // SA_RESTORER
    action[2]=(word)restore_rt;
#endif
    check(!four(134,10,action,old,8));
    check(!four(135,2,&blocked,&previous,8));
    arg=(struct enter_arg){.mask=(word)&empty,.size=8,.timeout=(word)&delay};
    check(six(426,fd,0,1,9,&arg,24)==-62);
    check(!four(135,0,0,&after,8) && after==blocked);
    long pid=call(172,0,0,0);
    for(unsigned i=0;i<3;i++){
        enter_signal=0;
        check(!call(129,pid,10,0) && !enter_signal);
        if(i==2){
            sq[1]=(struct ring_op){.data=101};
            set(p.s.tail,2);
        }
        long result=i==0?six(426,fd,0,1,1,&empty,8):six(426,fd,i==2,2,9,&arg,24);
        check(result==(i==2?1:-4));
        check(enter_signal==10);
        check(!four(135,0,0,&after,8) && after==blocked);
    }
    check(get(p.s.head)==2 && get(p.c.tail)==2);
    set(p.c.head,2);
    check(!four(135,2,&previous,0,8) && !four(134,10,old,0,8));

    struct {unsigned slot,pad; word file;} entry={~0u,0,fd};
    check(four(427,fd,20,&entry,1)==1);
    closefd(fd);
    arg=(struct enter_arg){.timeout=(word)&zero};
    check(six(426,entry.slot,0,1,9|16,&arg,24)==-62);
    entry.file=0;
    check(four(427,entry.slot,0x80000015u,&entry,1)==1);
    check(!call(215,ring,4096,0) && !call(215,sq,4096,0));
    return 0;
}
