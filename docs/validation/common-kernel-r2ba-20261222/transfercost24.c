// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
struct result {word wall,cpu,n;};
static struct result seen[4];
static word clock_ns(int which) {
    long t[2];
    if (call(113, which, t, 0)) { call(94,202,0,0); __builtin_unreachable(); }
    return t[0]*1000000000UL+t[1];
}
struct __attribute__((packed)) offset {long pos;};
int main(void) {
  long input=call(279,"input",0,0), output=call(279,"output",0,0);
  check(input>=0 && output>=0 && call(64,input,"xy",2)==2);
  long pages=six(222,0,8192,3,0x22,-1,0);
  check(pages>0);
  for(int slot=0;slot<4;++slot){
    struct offset *from=(void*)(pages+((slot&1)?4092:64));
    for(int warm=1;warm>=0;--warm){
      int rounds=warm?160:8192;
      check(!call(62,output,0,0));
      word wall=clock_ns(1), cpu=clock_ns(3);
      for(int n=0;n<rounds;++n){
        from->pos=n&1;
        if(slot&2){
          long to=n;
          check(six(285,input,from,output,&to,1,0)==1 && to==n+1);
        }else{
          check(four(71,output,input,from,1)==1);
        }
        check(from->pos==1+(n&1));
      }
      cpu=clock_ns(3)-cpu;wall=clock_ns(1)-wall;
      char last[2];
      check(four(67,output,last,2,rounds-2)==2 && last[0]=='x' && last[1]=='y');
      check(call(62,output,0,1)==((slot&2)?0:rounds));
      if(!warm)seen[slot]=(struct result){wall,cpu,rounds};
    }
  }
  check(call(64,1,seen,sizeof seen)==sizeof seen);
  closefd(output); closefd(input);
  return 0;
}
