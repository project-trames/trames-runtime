// SPDX-License-Identifier: GPL-3.0-or-later
// Native runs create an anonymous session. All mutations target private fixtures.
#include "arm_probe.h"
#define key(op,a,b,c,d) six(219,op,a,b,c,d,0)
#define add(t,name,p,n,r) six(217,t,name,p,n,r,0)
#define request(name,r) four(218,"user",name,0,r)
#define find(r,t,name,d) key(10,r,t,name,d)
#define readkey(id,p,n) key(11,id,p,n,0)
#define session() key(0,-3,0,0,0)
static const char name[]="trames-private-probe";
static const char data[128]="abcdefghi";
static unsigned char out[128];
#include "arm_watch.h"
static int service(void) {
    long ring=session(),uid=key(0,-4,0,0,0);
    check(ring>0 && uid>0 && ring!=key(0,-5,0,0,0));
    int ids[32];
    long len=readkey(ring,ids,sizeof ids);
    check(len>=4 && len<=(long)sizeof ids && !(len&3));
    for(long i=0;i<len/4;i++) if(ids[i]==uid) return 0;
    return 1;
}
static int cold(char k,long ring){
    long fd=four(56,-100,"tmp/blob",k=='w'?66:0,0600);
    check(fd>=0);
    if(k=='w'){
        check(four(68,fd,data,sizeof data,8188)==128);
        closefd(fd);
        return 0;
    }
    long p=six(222,0,12288,3,2,fd,0);
    check(p>0);
    closefd(fd);
    unsigned char *dst=(void*)(p+8188);
    if(k=='i'){
        long id=add("user",dst,dst,9,ring);
        check(id>0 && request(data,0)==id && readkey(id,out,9)==9 && out[8]=='i');
    }else{
        long id=add("user",name,"12345678",8,ring);
        if(k=='d')check(readkey(-200,dst,8)==-126);
        else check(id>0 && readkey(id,dst,8)==8 && dst[0]=='1' && dst[7]=='8');
    }
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    char k=argv[1][0];
    if(k=='s')return service();
    if(k=='x'){
        long id=request(name,0);
        check(id>0 && readkey(id,out,9)==9 && out[8]=='i');
        return 0;
    }
    long r=key(1,0,0,0,0);
    check(r>0 && session()==r);
    if(k=='w'||k=='i'||k=='o'||k=='d')return cold(k,r);
    if(k=='a'){
        check(key(6,r,out,sizeof out,0)>8 && out[0]=='k' && out[7]==';');
        check(key(5,r,0xffffffff,0,0)==-22);
        check(key(8,r,r,0,0)==-35);
        check(key(1,".reserved",0,0,0)==-1);
        check(readkey(r,out,4)==0);
        return 0;
    }
    if(k=='b'){
        check(add("user",name,data,0,r)==-22);
        check(add("logon",name,data,1,r)==-22);
        check(add("user",name,1,8,r)==-14);
        check(add("user",name,data,1048576,r)==-22);
        check(find(r,"user",name,0)==-126);
        check(request(name,0)==-126);
        return 0;
    }
    if(k=='l'){
        long id=add("logon","trames:private",data,9,r);
        check(id>0 && find(r,"logon","trames:private",0)==id);
        check(readkey(id,out,9)==-95);
        check(key(2,id,"changed",7,0)==0 && readkey(id,out,9)==-95);
        return 0;
    }
    long id=add("user",name,data,9,r);
    check(id>0);
    if(k>='A' && k<='I')return watches(k,r,id);
    switch(k){
    case 'm':{
        long a=add("keyring","src",0,0,r), b=add("keyring","dst",0,0,r);
        check(a>0 && b>0 && key(30,id,r,a,2)==-22);
        check(!key(30,id,r,a,1) && find(a,"user",name,0)==id);
        check(key(30,id,r,b,0)==-2 && !key(30,id,r,r,1));
        long old=add("user",name,"v",1,b);
        check(old>0 && old!=id && key(30,id,a,b,1)==-17);
        check(find(a,"user",name,0)==id && find(b,"user",name,0)==old);
        check(!key(30,id,a,b,0) && find(b,"user",name,0)==id);
        check(find(a,"user",name,0)==-126 && !key(8,id,a,0,0));
        check(key(30,id,a,b,1)==-17 && !key(30,id,a,b,0));
        check(readkey(a,0,0)==0 && readkey(b,0,0)==4);
        check(key(30,b,r,b,0)==-35 && find(r,"keyring","dst",0)==b);
        check(!key(5,id,0x2f010000,0,0) && key(30,id,b,a,0)==-13);
        check(readkey(a,0,0)==0 && readkey(b,0,0)==4);
        break;
    }
    case 'z':{
        // Guest root, hold all objects live across lookup, read and fork.
        char label[6]="k0000";
        long last=0;
        for(int i=0;i<4096;i++){
            for(int j=0,x=i;j<4;j++,x/=10)label[4-j]='0'+x%10;
            last=add("user",label,data,1,r);
            check(last>0);
        }
        check(find(r,"user",label,0)==last && readkey(r,0,0)==4097*4);
        static int list[4097];
        check(readkey(r,list,4)==sizeof list && !list[0]);
        check(readkey(r,list,sizeof list)==sizeof list);
        int found=0;
        for(int j=0;j<4097;j++)found+=list[j]==last;
        check(found==1 && !key(2,last,data,9,0));
        long pid=call(220,17,0,0);
        if(!pid){
            check(readkey(last,out,9)==9 && out[8]=='i');
            check(!key(7,r,0,0,0));
            return 0;
        }
        check(reap(pid) && readkey(r,0,0)==0 && readkey(last,out,9)==-126);
        break;
    }
    case 'u':
        check(readkey(id,0,0)==9 && readkey(id,out,3)==9 && out[2]==0 && out[3]==0);
        check(readkey(id,1,9)==-14 && key(2,id,1,9,0)==-14);
        check(readkey(id,out,9)==9 && out[8]=='i');
        check(add("user",name,"two",3,r)==id && readkey(id,out,9)==3 && out[0]=='t');
        check(key(2,id,"four",4,0)==0 && readkey(id,out,9)==4 && out[0]=='f');
        break;
    case 'g':{
        long child=add("keyring","nested",0,0,r);
        check(child>0 && key(8,r,child,0,0)==-35);
        check(find(r,"user",name,child)==id && key(9,id,r,0,0)==0);
        check(request(name,0)==id && request(name,r)==id);
        check(key(7,child,0,0,0)==0 && find(child,"user",name,0)==-126);
        check(find(r,"user",name,0)==id && key(7,r,0,0,0)==0 && request(name,0)==-126);
        break;
    }
    case 'p':
        check(key(5,id,0x01000000,0,0)==0);
        check(key(2,id,data,1,0)==-13 && key(5,id,0,0,0)==-13);
        check(find(r,"user",name,0)==-13);
        break;
    case 'v':
        check(key(3,id,0,0,0)==0 && readkey(id,out,9)==-128);
        check(find(r,"user",name,0)==-128);
        break;
    case 'n':
        check(key(21,id,0,0,0)==0);
        long missing=find(r,"user",name,0);
        // Linux may still see the invalidated link before asynchronous GC.
        check(missing==-126 || missing==-128);
        break;
    case 'f':{
        long pid=call(220,17,0,0);
        if(!pid){
            check(session()==r && request(name,0)==id && key(2,id,"child",5,0)==0);
            check(key(1,0,0,0,0)>0 && session()!=r && request(name,0)==-126);
            return 0;
        }
        check(!later() && reap(pid) && session()==r);
        check(readkey(id,out,9)==5 && out[0]=='c');
        break;
    }
    case 'e':{
        char *args[]={"/bin/probe","x",0};
        return call(221,args[0],args,0);
    }
    case 'q':
        for(int i=0;i<300;i++){
            check(key(1,0,0,0,0)>0 && add("user",name,data,9,-3)>0);
        }
        check(readkey(id,out,9)==-126);
        break;
    default:return 2;
    }
    return 0;
}
