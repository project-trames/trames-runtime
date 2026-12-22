// SPDX-License-Identifier: GPL-3.0-or-later
#include "arm_probe.h"
struct result {word wall,cpu,n;};
static struct result seen[1];
static word clock_ns(int which) {
    long t[2];
    if (call(113, which, t, 0)) { call(94,202,0,0); __builtin_unreachable(); }
    return t[0]*1000000000UL+t[1];
}
struct __attribute__((packed)) offset {long pos;};
int main(int argc,char **argv) {
  check(argc==2);
  int mode=argv[1][0]-'0';
  long input=call(279,"input",0,0),output=call(279,"output",0,0);
  check(input>=0 && output>=0 && call(64,input,"xy",2)==2 && call(64,output,"--",2)==2);
  for(int warm=1;warm>=0;--warm){
    int rounds=warm?128:32768;
    word wall=clock_ns(1), cpu=clock_ns(3);
    for(int n=0;n<rounds;++n){
      long from=n&1,to=n&1;
      if (mode==0) {
          check(six(285,input,&from,output,&to,1,1)==-22 && from==to && to==(n&1));
      } else if(mode==1) {
          check(six(285,input,&from,output,&to,0,0)==0 && from==to && to==(n&1));
      } else if(mode==2){
          check(six(285,input,&from,output,&to,1,0)==1 && from==to && to==(n&1)+1);
      } else {
          char c;
          check(four(67,input,&c,1,from)==1 && four(68,output,&c,1,to)==1);
      }
    }
    cpu=clock_ns(3)-cpu;wall=clock_ns(1)-wall;
    char last[2];
    check(four(67,output,last,2,0)==2 && last[0]==(mode<2?'-':'x') && last[1]==(mode<2?'-':'y'));
    check(call(62,output,0,1)==2 && call(62,input,0,1)==2);
    if(!warm)seen[0]=(struct result){wall,cpu,rounds};
  }
  check(call(64,1,seen,sizeof seen)==sizeof seen);
  closefd(output); closefd(input);
  return 0;
}
