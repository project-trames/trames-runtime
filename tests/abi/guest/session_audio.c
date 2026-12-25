// SPDX-License-Identifier: GPL-3.0-or-later
// Link with the corresponding trames-audio/guest/calls*.S. Output only,
// with silent samples. No attempt to open a microphone if grants differ.
#include "arm_probe.h"
extern long trames_audio_call(word,word *,word);
static word args[16], status[8];
static unsigned char silence[16384];
static long command(word op) { return trames_audio_call(op,args,sizeof args); }

int main(int argc,char **argv) {
    char **env=argv+argc+1;
    while(*env) ++env;
    word caps=0, profile=0;
    for(word *p=(word *)(env+1);p[0];p+=2){
        if(p[0]==0x5452000b) caps=p[1];
        if(p[0]==0x5452000a) profile=p[1];
    }
    if(argc>1 && argv[1][0]=='0') return (caps||profile)?1:0;
    check(profile==0x10008 && caps==1);
    check(command(0)==1);
    long fd=call(19,0,2048,0);
    check(fd>=0);
    args[0]=fd;args[2]=48000;args[3]=2;args[5]=1024;args[6]=4096;
    args[1]=1;
    check(command(1)==-13);
    args[1]=0;
    long stream=command(1);
    check(stream>0);
    args[0]=stream;
    check(command(5)==0);
    args[1]=(word)silence;args[2]=4096;
    check(command(6)==4096);
    check(command(3)==0);
    struct {int fd; short events,revents;} pollfd={(int)fd,1,0};
    for(unsigned i=0;i<64;i++){
        word timeout[2]={3,0},count;
        check(six(73,&pollfd,1,timeout,0,0,0)==1);
        check(call(63,fd,&count,sizeof count)==sizeof count && count);
        args[1]=(word)status;
        check(command(7)==0 && status[5]==48000 && status[6]==2);
        if(status[0]>=4096)break;
    }
    check(status[0]>=4096 && status[1]==0);
    check(command(4)==0);
    check(command(2)==0);
    check(command(7)==-2);
    closefd(fd);
    return 0;
}
