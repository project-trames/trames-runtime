// SPDX-License-Identifier: GPL-3.0-or-later
// Reuse one SQ and CQ across multiple shots. Their cursors advance independently.
static int socket_shots(void) {
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,8,&p,0);
    long ring=six(222,0,4096,3,1,fd,0);
    struct dsqe *sq=(void*)six(222,0,4096,3,1,fd,0x10000000);
    struct ring_result *cq=(void*)(ring+p.c.dropped_or_cqes);
    check(fd>=0 && ring>0 && (long)sq>0);
    struct registration reg={.n=8,.flags=1};
    check(!four(427,fd,13,&reg,32));
    const char name[]="\1\0\0trames-shot";
    int listener=call(198,1,1,0),client[2];
    check(listener>=0 && !call(200,listener,name,sizeof(name)) && !call(201,listener,4,0));
    for(unsigned i=0;i<2;i++){
        client[i]=call(198,1,1,0);
        check(client[i]>=0 && !call(203,client[i],name,sizeof(name)));
        check(call(64,client[i],&"xy"[i],1)==1);
    }
    sq[0]=(struct dsqe){.op=13|(1<<16),.fd=listener,.index=~0u,.user=1};
    set(p.s.tail,1);
    check(six(426,fd,1,2,1,0,0)==1 && get(p.c.tail)==2);
    char data[2]={0};
    for(unsigned i=0;i<2;i++){
        check(cq[i].data==1 && cq[i].res==(int)i && (cq[i].flags&2));
        sq[1+i]=(struct dsqe){.op=27|256,.fd=i,.addr=(word)&data[i],.len=1,.user=2+i};
    }
    set(p.c.head,2);
    sq[3]=(struct dsqe){.op=14,.addr=1,.user=4};
    set(p.s.tail,4);
    check(six(426,fd,3,4,1,0,0)==3 && get(p.c.tail)==6);
    unsigned seen=0;
    for(unsigned i=2;i<6;i++){
        word tag=cq[i].data;
        check(tag>=1 && tag<=4 && !(cq[i].flags&2));
        check(cq[i].res==(tag==1?-125:tag==4?0:1));
        seen|=1u<<tag;
    }
    check(seen==30 && data[0]=='x' && data[1]=='y');
    set(p.c.head,6);
    closefd(client[0]);closefd(client[1]);closefd(listener);
    check(!four(427,fd,3,0,0));

    int pair[2];
    check(!four(199,1,2,0,pair));
    check(call(64,pair[1],"",0)==0 && call(64,pair[1],"z",1)==1);
    char buffers[12]={0};
    sq[4]=(struct dsqe){.op=31,.fd=3,.off=10,.addr=(word)buffers,.len=4,.user=5,.pad=9};
    set(p.s.tail,5);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==7 && !cq[6].res);
    set(p.c.head,7);
    sq[5]=(struct dsqe){.op=27|(32<<8)|(2<<16),.fd=pair[0],.user=6,.pad=9};
    set(p.s.tail,6);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==8);
    check(cq[7].data==6 && cq[7].res==0 && !(cq[7].flags&3));
    set(p.c.head,8);
    sq[6]=sq[5];
    set(p.s.tail,7);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==9);
    check(cq[8].data==6 && cq[8].res==1 && (cq[8].flags&3)==3);
    check(cq[8].flags>>16==10 && buffers[0]=='z');
    set(p.c.head,9);
    sq[7]=(struct dsqe){.op=14,.addr=6,.user=7};
    set(p.s.tail,8);
    check(six(426,fd,1,2,1,0,0)==1 && get(p.c.tail)==11);
    check((cq[9].data==6 && cq[9].res==-125 && cq[10].data==7 && !cq[10].res) ||
          (cq[10].data==6 && cq[10].res==-125 && cq[9].data==7 && !cq[9].res));
    set(p.c.head,11);
    // Empty RECV recycles its selection for both single and multiple shots.
    check(call(64,pair[1],"",0)==0);
    sq[0]=(struct dsqe){.op=27|(32<<8),.fd=pair[0],.user=8,.pad=9};
    set(p.s.tail,9);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==12);
    check(cq[11].data==8 && cq[11].res==0 && !(cq[11].flags&3));
    set(p.c.head,12);
    check(call(64,pair[1],"p",1)==1);
    sq[1]=sq[0];
    set(p.s.tail,10);
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==13);
    check(cq[12].res==1 && cq[12].flags>>16==11 && buffers[4]=='p');
    set(p.c.head,13);
    closefd(pair[0]);closefd(pair[1]);
    check(!call(215,ring,4096,0) && !call(215,sq,4096,0));
    closefd(fd);
    return 0;
}
