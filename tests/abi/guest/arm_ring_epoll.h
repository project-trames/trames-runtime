// SPDX-License-Identifier: GPL-3.0-or-later
// Use the actual epoll_event ABI and check the observable interest list.
static int ring_epoll(void){
    struct params p={0};
    int fd=call(425,8,&p,0), ep=call(20,0,0,0), event=call(19,1,0,0);
    check(fd>=0 && ep>=0 && event>=0);
    unsigned char probe[16+8*30]={0};
    check(four(427,fd,8,probe,30)==0 && (probe[16+8*29+2]&1));
    long ring=six(222,0,4096,3,1,fd,0);
    struct ring_op *sq=(void*)six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && (long)sq>0);
    struct ring_result *cq=(void*)(ring+p.c.dropped_or_cqes);
    struct event input={1,0xdecafbad12345678UL},output={0};
    struct {unsigned op; int expected;} steps[]={
        {1,0},{1,-17},{3,0},{2,0},{3,-2},{2,-2},{1,-14},{1,-9}
    };
    for(unsigned i=0;i<sizeof(steps)/sizeof(steps[0]);i++){
        unsigned op=steps[i].op;
        ptr(p.s.array_or_flags)[i]=i;
        input.data++;
        sq[i]=(struct ring_op){.op=29,.fd=ep,.off=i==7?~0UL:(word)event,
            .addr=(op==2 || i==6)?0:(word)&input,.len=op,.data=i+1};
        set(p.s.tail,i+1);
        check(six(426,fd,1,1,1,0,0)==1);
        check(get(p.c.tail)==i+1 && cq[i].data==i+1 && cq[i].res==steps[i].expected);
        set(p.c.head,i+1);
        check(wait(ep,&output,1,0)==(i<3));
        if(i<3)check(output.mask==1 && output.data==input.data-(i==1));
    }
    check(!call(215,ring,4096,0) && !call(215,sq,4096,0));
    closefd(event);
    closefd(ep);
    closefd(fd);
    return 0;
}
