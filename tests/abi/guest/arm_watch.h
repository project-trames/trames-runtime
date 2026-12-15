// SPDX-License-Identifier: GPL-3.0-or-later
// Private anonymous session, synthetic keys only.
#define watch(id,fd,tag) key(32,id,fd,tag,0)
#define sizeq(fd,n) call(29,fd,0x5760,n)
#define filterq(fd,p) call(29,fd,0x5761,p)
#define change(id) key(2,id,"next",4,0)
struct note { unsigned kind,info,id,aux; };
static int matches(struct note n, unsigned sub, unsigned tag, unsigned id, unsigned aux){
    return n.kind==(1u|(sub<<24)) && n.info==(16u|(tag<<8)) && n.id==id && n.aux==aux;
}
static int watches(char k,long ring,long id){
    static struct note msg[520];
    int p[2],other[2],n=-1;
    check(call(59,p,0x80|NB|CE,0)==0);
    int r=p[0],w=p[1];
    if(k=='A'){
        static unsigned char caps[8200];
        caps[1]=caps[8199]=255;
        check(key(31,0,0,0,0)==2 && key(31,caps,1,0,0)==2);
        check((caps[0]&0xa1)==0xa1 && caps[1]==255);
        check(key(31,caps,sizeof caps,0,0)==2 && (caps[1]&5)==5 && !caps[8199]);
        check(key(31,-1,2,0,0)==-14);
        check(call(25,r,3,0)==NB && call(25,w,3,0)==(1|NB));
        check(call(25,w,1031,4096)==-16 && call(64,w,"x",1)==-18);
        check(!call(59,other,NB,0));
        check(sizeq(other[0],1)==-19 && filterq(other[1],0)==-19);
        check(sizeq(w,0)==-22 && sizeq(r,513)==-22);
        check(!sizeq(w,33) && call(25,r,1032,0)==8192 && sizeq(r,1)==-16);
        check(readkey(-200,msg,8)==-126);
        check(watch(id,-1,4)==-22 && watch(id,other[0],4)==-22);
        check(watch(id,r,256)==-22 && watch(id,r,-2)==-22);
        check(watch(id,r,-1)==-57 && watch(-200,r,4)==-22);
        check(!watch(id,w,255) && watch(id,r,0)==-16);
        check(!watch(id,r,-1) && watch(id,w,-1)==-57);
        check(call(63,r,msg,sizeof msg)==16 && !msg[0].kind && msg[0].info==0xff10 && msg[0].id==id && !msg[0].aux);
        return 0;
    }
    check(!sizeq(r,k=='G'?512:1));
    if(k=='I'){
        // Private Guest UID. A one-page queue can have more subscriptions
        // than its note capacity, up to the caller's current NOFILE.
        unsigned long lim[2];
        check(!four(261,0,7,0,lim) && lim[1]>=600);
        lim[0]=600;
        check(!four(261,0,7,lim,0));
        char label[5]="w000";
        long last=0;
        for(int i=0;i<600;i++){
            for(int j=0,x=i;j<3;j++,x/=10)label[3-j]='0'+x%10;
            last=add("user",label,"x",1,ring);
            check(last>0 && !watch(last,r,i&255));
        }
        check(watch(id,w,5)==-11 && !change(last));
        check(call(63,r,msg,16)==16 && matches(msg[0],1,599&255,last,0));
        check(!watch(last,r,-1) && !watch(id,w,5) && !change(id));
        check(call(63,r,msg,32)==32 && msg[0].id==last && matches(msg[1],1,5,id,0));
        check(!call(59,other,0x80|NB,0) && !sizeq(other[0],1));
        closefd(w);
        lim[0]=1;
        check(!four(261,0,7,lim,0));
        check(watch(last,other[0],9)==-11);
        closefd(r);
        check(!watch(last,other[0],9) && !change(last));
        check(call(63,other[0],msg,16)==16 && matches(msg[0],1,9,last,0));
        return 0;
    }
    if(k=='B'){
        check(!watch(id,w,9) && !change(id));
        check(!call(29,r,0x541b,&n) && n==16);
        check(call(63,r,msg,15)==-105 && call(63,r,-1,16)==-14);
        check(!key(5,id,0x3f010000,0,0) && !key(3,id,0,0,0));
        check(call(63,r,msg,31)==16 && matches(msg[0],1,9,id,0));
        struct vector v[]={{msg,3},{(char*)msg+3,29}};
        check(call(65,r,v,2)==32 && matches(msg[0],7,9,id,0) && matches(msg[1],5,9,id,0));
        check(call(63,r,msg,8)==-11);
        return 0;
    }
    if(k=='C'){
        long child=add("keyring","child",0,0,ring);
        check(child>0 && !watch(ring,r,1) && !watch(child,w,2));
        check(!key(30,id,ring,child,0));
        check(!key(8,id,ring,0,0) && !key(9,id,child,0,0));
        check(!key(7,child,0,0,0));
        check(call(63,r,msg,sizeof msg)==80);
        check(matches(msg[0],3,1,ring,id) && matches(msg[1],2,2,child,id));
        check(matches(msg[2],2,1,ring,id) && matches(msg[3],3,2,child,id) && matches(msg[4],4,2,child,0));
        return 0;
    }
    if(k=='D'){
        unsigned filter[13]={1,0,1,7<<8,255<<8,2};
        check(!watch(id,w,7) && !watch(ring,w,6));
        check(filterq(r,-1)==-14 && !filterq(w,filter));
        check(add("user","another","a",1,ring)>0 && !key(5,id,0x3f010000,0,0));
        check(call(63,r,msg,16)==-11 && !change(id));
        check(call(63,r,msg,16)==16 && matches(msg[0],1,7,id,0));
        filter[4]|=1;
        check(filterq(r,filter)==-22);
        filter[4]=0;
        check(filterq(r,filter)==-22);
        filter[0]=17;
        check(filterq(r,filter)==-22);
        filter[0]=0;
        check(filterq(r,filter)==-22);
        filter[0]=filter[1]=1;
        check(filterq(r,filter)==-22);
        filter[1]=filter[3]=0;filter[2]=900;
        check(!filterq(r,filter) && !change(id) && call(63,r,msg,16)==-11);
        check(!watch(ring,r,-1) && call(63,r,msg,16)==16 && msg[0].kind==0);
        check(!filterq(r,0) && !change(id) && call(63,r,msg,16)==16);
        return 0;
    }
    if(k=='E'||k=='G'){
        int total=k=='G'?512:32;
        check(!watch(id,r,0));
        for(int i=0;i<total+5;i++)check(!change(id));
        check(!call(29,r,0x541b,&n) && n==total*16);
        check(call(63,r,msg,sizeof msg)==total*16);
        for(int i=0;i<total;i++)check(matches(msg[i],1,0,id,0));
        check(!call(29,r,0x541b,&n) && n==0);
        struct duration now={0,0};
        struct pollfd fd={r,1,0};
        check(!call(73,&fd,1,&now) && !fd.ready);
        check(call(63,r,msg,7)==-105 && call(63,r,msg,8)==8);
        check(msg[0].kind==(1u<<24) && msg[0].info==8);
        check(!change(id) && call(63,r,msg,16)==16 && matches(msg[0],1,0,id,0));
        return 0;
    }
    if(k=='F'){
        check(!watch(id,r,17) && !call(25,r,4,0));
        long pid=call(220,17,0,0);
        if(!pid){check(!later() && !change(id));return 0;}
        check(pid>0 && call(63,r,msg,sizeof msg)==16 && matches(msg[0],1,17,id,0));
        check(reap(pid));
        return 0;
    }
    if(k=='H'){
        check(!call(59,other,0x80|NB,0) && !sizeq(other[1],8));
        check(!watch(id,w,11) && !watch(id,other[1],22));
        long alias=call(23,r,0,0);
        closefd(r);closefd(w);
        check(!change(id));
        check(call(63,alias,msg,16)==16 && matches(msg[0],1,11,id,0));
        closefd(alias);
        check(!change(id) && call(63,other[0],msg,32)==32);
        check(matches(msg[0],1,22,id,0) && matches(msg[1],1,22,id,0));
        check(!key(21,id,0,0,0) && call(63,other[0],msg,16)==16 && matches(msg[0],6,22,id,0));
        return 0;
    }
    return 2;
}
