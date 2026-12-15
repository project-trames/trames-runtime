// SPDX-License-Identifier: GPL-3.0-or-later
// Run each control against the same file and check the shared position.
// A failed preparation may stop the submission batch, so submit those alone.
static int ring_file(void){
    struct params p={.flags=NO_ARRAY};
    int fd=call(425,8,&p,0), file=call(279,"ring-metadata",2,0);
    long ring=six(222,0,4096,3,1,fd,0);
    struct ring_op *sq=(void *)six(222,0,4096,3,1,fd,0x10000000);
    struct ring_result *cq=(void *)(ring+p.c.dropped_or_cqes);
    check(fd>=0 && file>=0 && ring>0 && (long)sq>0);
    unsigned tail=0;
#define submit_file(code,f,pos,addr_,len_,flags_,expected) do { \
    sq[tail&7]=(struct ring_op){.op=(code),.fd=(f),.off=(pos),.addr=(addr_),.len=(len_),.flags=(flags_),.data=tail+42}; \
    set(p.s.tail,tail+1); \
    check(six(426,fd,1,1,1,0,0)==1 && get(p.c.tail)==tail+1); \
    check(cq[tail&15].data==tail+42 && cq[tail&15].res==(expected)); \
    ++tail;set(p.c.head,tail); \
} while(0)
    word word1=0xfe01020304050607UL, got=0;
    check(call(64,file,&word1,8)==8);
    submit_file(17,file,8192,4096,1,0,0);
    check(call(62,file,0,1)==8 && call(62,file,0,2)==8);
    submit_file(17,file,4096,4096,0,0,0);
    check(call(62,file,0,1)==8 && call(62,file,0,2)==8192);
    submit_file(3,file,4,0,7,1,0);
    submit_file(3,file,0,0,0,0,0);
    for(unsigned i=0;i<8;i++)submit_file(8,file,1,0,4096,i,0);
    check(!call(84,file,0,0) && four(84,file,0,8,8)==-22);
    submit_file(8,file,0,0,1,8,-22);
    submit_file(8,file,-1,0,0,2,-22);
    submit_file(8,file,0x7fffffffffffffffUL,0,1,2,-22);
    submit_file(8,file,0,1,0,0,-22);
    submit_file(3,file,0,0,0,2,-22);
    submit_file(3,file,-1,0,0,0,-22);
    submit_file(3,file,0,1,0,0,-22);
    submit_file(17,file,0,8,0,1,-22);
    submit_file(17,file,0,0,0,0,-22);
    submit_file(55,file,8,1,0,0,-22);
    submit_file(55,file,8,0,1,0,-22);
    submit_file(55,file,8,0,0,1,-22);
    submit_file(55,file,-1,0,0,0,-22);
    check(call(62,file,0,1)==8192 && call(62,file,0,2)==8192);
    submit_file(55,file,5,0,0,0,0);
    check(call(62,file,0,1)==8192 && call(62,file,0,2)==5);
    submit_file(55,file,4096,0,0,0,0);
    check(four(67,file,&got,8,0)==8 && got==(word1&0xffffffffffUL));
    check(!call(25,file,1033,6));
    submit_file(17,file,4096,1,0,0,-1);
    submit_file(55,file,1,0,0,0,-1);
    submit_file(55,file,4097,0,0,0,-1);
    check(!four(427,fd,2,&file,1));
    closefd(file);
    submit_file(3|(1<<8),0,0,0,0,1,0);
    submit_file(8|(1<<8),0,0,0,0,7,0);
    submit_file(55|(1<<8),0,4096,0,0,0,0);
    submit_file(17|(1<<8),0,2,4,0,0,0);
    check(!four(427,fd,3,0,0));
    submit_file(8|(1<<8),0,0,0,1,7,-9);
    int ends[2];
    check(!call(59,ends,0,0));
    submit_file(8,ends[0],0,0,8,7,-29);
    submit_file(3,ends[1],0,0,0,0,-22);
    submit_file(17,ends[1],0,8,0,0,-29);
    submit_file(55,ends[1],0,0,0,0,-22);
    closefd(ends[0]);closefd(ends[1]);closefd(fd);
    check(!call(215,ring,4096,0) && !call(215,sq,4096,0));
#undef submit_file
    return 0;
}
