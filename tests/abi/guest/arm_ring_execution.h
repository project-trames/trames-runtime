// SPDX-License-Identifier: GPL-3.0-or-later
// Compare CQEs by identity. Native async cancellation can publish the
// cancel CQE before the target, or after it.
struct ring_op {
    unsigned op; int fd; word off,addr; unsigned len,flags; word data,pad[3];
};
struct ring_result { word data; int res; unsigned flags; };
static int execution(void){
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,16,&p,0), ev=call(19,0,NB,0);
    long ring=six(222,0,4096,3,1,fd,0);
    struct ring_op *sq=(void *)six(222,0,4096,3,1,fd,0x10000000);
    struct ring_result *cq=(void *)(ring+p.c.dropped_or_cqes);
    check(fd>=0 && ev>=0 && ring>0 && (long)sq>0);
    struct duration zero={0,0}, later_time={600,0};
    sq[0]=(struct ring_op){.op=11|(4<<8),.addr=(word)&zero,.len=1,.flags=32,.data=11};
    sq[1]=(struct ring_op){.op=0,.data=12};
    set(p.s.tail,2);
    check(six(426,fd,2,2,1,0,0)==2);
    check(cq[0].data==11 && cq[0].res==-62);
    check(cq[1].data==12 && !cq[1].res);
    set(p.c.head,2);
    for(int i=2;i<=4;i++)sq[i]=(struct ring_op){.op=6,.fd=ev,.flags=1,.data=100+i};
    set(p.s.tail,5);
    check(six(426,fd,3,0,0,0,0)==3 && get(p.c.tail)==2);
    sq[5]=(struct ring_op){.op=7,.addr=102,.off=120,.len=6,.flags=1,.data=20};
    set(p.s.tail,6);
    check(six(426,fd,1,1,1,0,0)==1 && cq[2].data==20 && !cq[2].res);
    set(p.c.head,3);
    sq[6]=(struct ring_op){.op=14,.fd=ev,.addr=120,.len=6,.flags=2|16|32,.data=21};
    set(p.s.tail,7);
    check(six(426,fd,1,2,1,0,0)==1);
    int seen=0;
    for(int i=3;i<5;i++){
        if(cq[i].data==120 && cq[i].res==-125)seen|=1;
        if(cq[i].data==21 && !cq[i].res)seen|=2;
    }
    check(seen==3);
    set(p.c.head,5);
    sq[7]=(struct ring_op){.op=14,.len=6,.flags=1|32,.data=22};
    set(p.s.tail,8);
    check(six(426,fd,1,3,1,0,0)==1);
    seen=0;
    for(int i=5;i<8;i++){
        if(cq[i].data==103 && cq[i].res==-125)seen|=1;
        if(cq[i].data==104 && cq[i].res==-125)seen|=2;
        if(cq[i].data==22 && cq[i].res==2)seen|=4;
    }
    check(seen==7);
    set(p.c.head,8);
    sq[8]=(struct ring_op){.op=14,.flags=4,.data=23};
    set(p.s.tail,9);
    check(six(426,fd,1,1,1,0,0)==1 && cq[8].data==23 && !cq[8].res);
    set(p.c.head,9);
    sq[9]=(struct ring_op){.op=11,.addr=(word)&later_time,.len=1,.data=24};
    set(p.s.tail,10);
    check(six(426,fd,1,0,0,0,0)==1);
    sq[10]=(struct ring_op){.op=12,.addr=24,.off=(word)&zero,.flags=2,.data=25};
    set(p.s.tail,11);
    check(six(426,fd,1,2,1,0,0)==1);
    seen=0;
    for(int i=9;i<11;i++){
        if(cq[i].data==24 && cq[i].res==-62)seen|=1;
        if(cq[i].data==25 && !cq[i].res)seen|=2;
    }
    check(seen==3);
    set(p.c.head,11);
    sq[11]=(struct ring_op){.op=12,.addr=400,.off=(word)&zero,.flags=18,.data=26};
    set(p.s.tail,12);
    check(six(426,fd,1,1,1,0,0)==1 && cq[11].res==-2);
    set(p.c.head,12);
    sq[12]=(struct ring_op){.op=12,.addr=400,.off=(word)&zero,.flags=2|8,.data=27};
    set(p.s.tail,13);
    check(six(426,fd,1,1,1,0,0)==1 && cq[12].res==-22);
    closefd(ev);
    check(!call(215,sq,4096,0) && !call(215,ring,4096,0));
    closefd(fd);
    return 0;
}
