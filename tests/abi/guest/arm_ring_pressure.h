// SPDX-License-Identifier: GPL-3.0-or-later
// Exercise lifetime and submission limits independently of the mapped ring size.
static int pressure(unsigned flags){
    struct params p={.flags=flags};
    long fd=call(425,2,&p,0);
    check(fd>=0 && p.sq==2 && p.cq==4);
    long ring=six(222,0,4096,3,1,fd,0), sqes=six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    word *sq=(word *)sqes, *cq=(word *)(ring+p.c.dropped_or_cqes);
    unsigned *index=ptr(p.s.array_or_flags);
    index[0]=2;
    index[1]=1;
    set(p.s.tail,2);
    check(!six(426,fd,2,1,1,0,0));
    check(get(p.s.head)==1 && get(p.s.dropped_or_cqes)==1 && !get(p.c.tail));
    check(six(426,fd,1,1,1,0,0)==1 && get(p.s.head)==2);
    set(p.c.head,1);
    index[0]=0;
    sq[0]=255;
    sq[4]=123;
    sq[12]=456;
    set(p.s.tail,4);
    check(six(426,fd,2,0,0,0,0)==(flags?2:1));
    if(!flags)check(six(426,fd,1,0,0,0,0)==1);
    check(!six(426,fd,0,2,1,0,0));
    check(cq[2]==123 && (int)cq[3]==-22 && cq[4]==456 && !cq[5]);
    set(p.c.head,3);
    sq[0]=0;
    set(p.s.tail,7);
    check(six(426,fd,3,0,0,0,0)==2 && get(p.s.head)==6);
    check(six(426,fd,1,0,0,0,0)==1 && get(p.s.head)==7);
    set(p.c.head,6);
    for(unsigned i=0;i<512;i++){
        sq[((7+i)&1)*8+4]=i;
        set(p.s.tail,8+i);
        check(six(426,fd,1,0,0,0,0)==1);
    }
    check((get(p.s.flags_or_overflow)&2) && get(p.c.tail)==10);
    for(unsigned i=0;i<512;i++){
        if(get(p.c.tail)==6+i)check(!six(426,fd,0,1,1,0,0));
        unsigned slot=((6+i)&3)*2;
        check(get(p.c.tail)>6+i && cq[slot]==i && !cq[slot+1]);
        set(p.c.head,7+i);
    }
    check(!(get(p.s.flags_or_overflow)&2) && !get(p.c.flags_or_overflow));
    long event=call(19,0,0,0);
    check(event>=0);
    for(unsigned i=0;i<128;i++){
        word *s=sq+((519+i)&1)*8;
        s[0]=6|((word)event<<32);
        s[3]=1UL<<32;
        s[4]=i;
        set(p.s.tail,520+i);
        check(six(426,fd,1,0,0,0,0)==1);
    }
    check(get(p.c.tail)==518);
    sq[8]=14;
    sq[11]=5UL<<32;
    sq[12]=128;
    set(p.s.tail,648);
    check(six(426,fd,1,0,0,0,0)==1);
    unsigned char seen[129]={0};
    for(unsigned i=0;i<129;i++){
        if(get(p.c.tail)==518+i)check(!six(426,fd,0,1,1,0,0));
        unsigned slot=((518+i)&3)*2;
        word id=cq[slot];
        check(id<=128 && !seen[id]++);
        check((int)cq[slot+1]==(id==128?128:-125));
        set(p.c.head,519+i);
    }
    // A malformed chain tail must cancel the head even for a hard link.
    sq[0]=8<<8;
    sq[3]=0;
    sq[4]=1;
    sq[8]=255;
    sq[11]=0;
    sq[12]=2;
    set(p.s.tail,650);
    check(six(426,fd,2,2,1,0,0)==2);
    check(cq[6]==1 && (int)cq[7]==-125 && cq[0]==2 && (int)cq[1]==-22);
    set(p.c.head,649);
    // An immediately ready multishot poll cannot post MORE into a full CQ.
    sq[0]=sq[8]=0;
    for(unsigned i=0;i<2;i++){
        set(p.s.tail,652+2*i);
        check(six(426,fd,2,0,0,0,0)==2);
    }
    word one=1;
    check(call(64,event,&one,8)==8);
    sq[0]=6|((word)event<<32);
    sq[3]=(1UL<<32)|1;
    sq[4]=99;
    set(p.s.tail,655);
    check(six(426,fd,1,0,1,0,0)==1);
    check(get(p.c.tail)==653 && (get(p.s.flags_or_overflow)&2));
    set(p.c.head,653);
    check(!six(426,fd,0,1,1,0,0));
    check(get(p.c.tail)==654 && cq[2]==99 && cq[3]==1);
    closefd(event);
    check(!call(215,sqes,4096,0) && !call(215,ring,4096,0));
    closefd(fd);
    return 0;
}
