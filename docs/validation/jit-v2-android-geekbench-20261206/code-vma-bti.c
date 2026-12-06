#include <sys/mman.h>
#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <errno.h>
#define CHUNK (1024*1024)
#define CODE (768*1024)
static int count_maps(void){FILE*f=fopen("/proc/self/maps","r");if(!f)return-1;char b[4096];int n=0;while(fgets(b,sizeof b,f))n++;fclose(f);return n;}
int main(int argc,char**argv){int packed=argc>1;size_t page=(size_t)sysconf(_SC_PAGESIZE);int before=count_maps();for(int n=0;n<32;n++){unsigned char*p=mmap(0,CHUNK,packed?PROT_READ|PROT_WRITE:PROT_NONE,MAP_PRIVATE|MAP_ANONYMOUS,-1,0);if(p==MAP_FAILED){perror("mmap");return 1;}if(packed){*(volatile unsigned char*)p=0;}else if(mprotect(p+CODE,CHUNK-CODE,PROT_READ|PROT_WRITE)){perror("link mprotect");return 1;}*(volatile unsigned char*)(p+CODE)=0;for(size_t off=0;off<CODE;off+=page){if(mprotect(p+off,page,PROT_READ|PROT_WRITE)){perror("write mprotect");return 1;}*(volatile unsigned char*)(p+off)=0;if(mprotect(p+off,page,PROT_READ|PROT_EXEC|0x10)){perror("exec mprotect");return 1;}}}printf("mode=%s page=%zu chunks=32 publications=%zu before=%d after=%d delta=%d\n",packed?"rw-anchor":"none-per-page",page,32*CODE/page,before,count_maps(),count_maps()-before);return 0;}
