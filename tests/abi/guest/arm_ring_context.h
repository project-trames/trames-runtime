// SPDX-License-Identifier: GPL-3.0-or-later
// A registration may read a whole update but fault copying the chosen slot back.
static int ring_context(void){
    struct params p={0};
    long fd=call(425,2,&p,0);
    long base=six(222,0,8192,3,0x22,-1,0);
    check(fd>=0 && base>0);
    struct ringfd *f=(void *)(base+4096-24);
    f[0]=f[1]=(struct ringfd){~0u,0,fd};
    check(call(226,base+4096,4096,1)==0);
    check(four(427,fd,20,f,2)==1 && f[0].slot==0);
    check(six(426,0,0,0,16,0,0)==0);
    check(six(426,1,0,0,16,0,0)==-9);
    check(call(226,base+4096,4096,3)==0);
    f[1]=(struct ringfd){~0u,0,fd};
    check(four(427,fd,20,f+1,1)==1 && f[1].slot==1);
    long child=call(220,17,0,0);
    if(!child){
        int ok=six(426,0,0,0,16,0,0)==-22 && four(427,fd,21,1,1)==0;
        call(93,!ok,0,0);
    }
    check(reap(child));
    closefd(fd);
    long event=call(19,0,0,0);
    check(event==fd && six(426,0,0,0,16,0,0)==0);
    f[0]=(struct ringfd){0,0,0};
    f[1]=(struct ringfd){1,0,0};
    check(four(427,0,0x80000015u,f,2)==2);
    check(six(426,0,0,0,16,0,0)==-9);
    closefd(event);
    check(call(215,base,8192,0)==0);
    return 0;
}
