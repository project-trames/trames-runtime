// SPDX-License-Identifier: GPL-3.0-or-later
// Keep notification checks separate from CQE counts. One CQ publication
// can cover several completions, or be silent for an async-only listener.
static int registrations(void){
    struct params p={0};
    long fd=call(425,2,&p,0);
    check(fd>=0);
    static unsigned char probe[16+256*8];
    check(four(427,fd,8,0,0)==-22);
    check(four(427,fd,8,probe,257)==-22);
    probe[16]=3;
    check(four(427,fd,8,probe,1)==-22 && !probe[0]);
    probe[16]=0;
    check(!four(427,fd,8,probe,256) && probe[1]>=63 && probe[18]==1);
    for(int op=22;op<=26;op++)check(four(427,fd,op,0,op==25?0:1)==-22);
    long ring=six(222,0,4096,3,1,fd,0), sqes=six(222,0,4096,3,1,fd,0x10000000);
    check(ring>0 && sqes>0);
    ptr(p.s.array_or_flags)[0]=0;
    ptr(p.s.array_or_flags)[1]=1;
    int event=call(19,0,NB,0);
    check(event>=0);
    check(four(427,fd,5,0,0)==-6);
    check(four(427,fd,4,&event,0)==-22);
    check(four(427,fd,4,0,1)==-14);
    check(!four(427,fd,4,&event,1));
    check(four(427,fd,7,0,1)==-16);
    check(four(427,fd,5,&event,0)==-22);
    word count=0;
    set(p.s.tail,2);
    check(six(426,fd,2,2,1,0,0)==2 && get(p.c.tail)==2);
    check(call(63,event,&count,8)==8 && count==1);
    set(p.c.head,2);
    set(p.c.array_or_flags,1);
    set(p.s.tail,3);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==3);
    check(call(63,event,&count,8)==-11);
    set(p.c.array_or_flags,0);
    set(p.c.head,3);
    check(!four(427,fd,5,0,0));
    check(!four(427,fd,7,&event,1));
    set(p.s.tail,4);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==4);
    check(call(63,event,&count,8)==-11);
    set(p.c.head,4);
    *(unsigned *)sqes=16<<8;
    set(p.s.tail,5);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==5);
    struct duration delay={0,200000000};
    struct pollfd f={event,1,0};
    check(call(73,&f,1,&delay)==1 && call(63,event,&count,8)==8 && count==1);
    check(!four(427,fd,5,0,0));
    closefd(event);
    check(!call(215,sqes,4096,0) && !call(215,ring,4096,0));
    closefd(fd);
    return 0;
}
