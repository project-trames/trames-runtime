// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
#define hint(fd,offset,len,code) four(223,fd,offset,len,code)
#define ahead(fd,offset,len) call(213,fd,offset,len)
#define openat(name,flags) four(56,-100,name,flags,0)

static int matrix(long fd,long read_error,long hint_error){
    check(fd>=0);
    for(int code=0;code<=6;code++){
        long expect=hint_error?hint_error:code==6?-22:0;
        check(hint(fd,0,1,code)==expect);
        check(hint(fd,0,0,(1UL<<32)|code)==expect);
    }
    check(hint(fd,0,-1,0)==(hint_error?hint_error:-22));
    check(hint(fd,-1,0,0)==hint_error);
    check(ahead(fd,0,4096)==read_error && ahead(fd,0,0)==read_error);
    check(ahead(fd,-1,0)==read_error);
    check(ahead(fd,0,-1)==(read_error?read_error:-22));
    closefd(fd);
    check(ahead(fd,0,1)==-9 && hint(fd,0,-1,6)==-9);
    return 0;
}
static int ranges(void){
    long fd=openat("sample",0);
    check(fd>=0 && call(62,fd,2,0)==2);
    check(ahead(fd,0x7fffffffffffffffUL,1)==0);
    check(ahead(fd,1,0x7fffffffffffffffUL)==0);
    check(hint(fd,1,0x7fffffffffffffffUL,4)==0);
    check(ahead((1UL<<32)|fd,0,1)==0);
    check(hint((1UL<<32)|fd,0,1,3)==0);
    check(call(62,fd,0,1)==2);
    check(!matrix(fd,0,0));
    return 0;
}
static int files(void){
    // The Guest sample is on a read-only archive. Use a writable
    // backing inode for the access-mode matrix on both kernels.
    long fd=call(279,"advice",0,0);
    check(fd==3);
    check(!matrix(openat("/proc/self/fd/3",1),-9,0));
    check(!matrix(openat("/proc/self/fd/3",2),0,0));
    check(!matrix(openat("sample",0x200000),-9,-9));
    check(!matrix(openat("/",0),-22,0));
    check(!matrix(fd,0,0));
    return 0;
}
static int devices(void){
    check(!matrix(openat("/dev/null",0),-22,0));
    check(!matrix(openat("/proc/self/status",0),0,0));
    check(!matrix(call(19,0,0,0),-22,0));
    check(!matrix(call(20,0,0,0),-22,0));
    int pair[2];
    check(!four(199,1,1,0,pair));
    check(!matrix(pair[0],-22,0) && !matrix(pair[1],-22,0));
    return 0;
}
static int pipes(void){
    int pair[2];
    check(!call(59,pair,0,0));
    check(!matrix(pair[0],-22,-29) && !matrix(pair[1],-9,-29));
    return 0;
}
static int sharing(void){
    long fd=call(279,"shared",0,0);
    check(fd>=0 && call(64,fd,"abcd",4)==4);
    long other=call(23,fd,0,0),dir=openat("/",0);
    check(other>=0 && dir>=0 && call(62,other,1,0)==1);
    for(int code=0;code<6;code++)check(!hint(fd,0,0,code));
    check(!ahead(fd,0,4096) && call(62,other,0,1)==1);
    check(call(24,dir,fd,0)==fd && ahead(fd,0,1)==-22 && !hint(fd,0,1,0));
    char buf[3];
    check(!ahead(other,0,1) && call(63,other,buf,3)==3);
    check(buf[0]=='b' && buf[1]=='c' && buf[2]=='d');
    return 0;
}
int main(int argc,char **argv){
    check(argc==2);
    switch(argv[1][0]){
        case 'r':return ranges();
        case 'd':return devices();
        case 'f':return files();
        case 'p':return pipes();
        case 's':return sharing();
    }
    return 1;
}
