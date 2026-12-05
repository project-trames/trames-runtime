#define _GNU_SOURCE
#include <sys/mman.h>
#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <errno.h>
#include <string.h>
static size_t maps(void) {
 FILE *f=fopen("/proc/self/maps","r"); if(!f)return 0;
 size_t n=0;int c;while((c=fgetc(f))!=EOF)if(c=='\n')n++;
 fclose(f);return n;
}
int main(int argc,char **argv) {
 const size_t bytes=1ul<<30, granule=(size_t)sysconf(_SC_PAGESIZE), count=bytes/granule;
 int random=argc>1&&!strcmp(argv[1],"random");
 void *source=mmap(NULL,bytes,PROT_READ|PROT_WRITE,MAP_SHARED|MAP_ANONYMOUS,-1,0);
 void *target=mmap(NULL,bytes,PROT_NONE,MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE,-1,0);
 if(source==MAP_FAILED||target==MAP_FAILED){perror("reserve");return 3;}
 if(mremap(source,0,bytes,MREMAP_MAYMOVE|MREMAP_FIXED,target)!=target){perror("clone");return 3;}
 uint32_t *order=malloc(count*sizeof(*order));if(!order)return 3;
 for(size_t i=0;i<count;i++)order[i]=(uint32_t)i;
 uint64_t seed=0x1234567812345678ull;
 if(random)for(size_t i=count-1;i;i--){seed^=seed<<13;seed^=seed>>7;seed^=seed<<17;size_t j=seed%(i+1);uint32_t x=order[i];order[i]=order[j];order[j]=x;}
 printf("mode=%s pages=%zu granule=%zu before_vmas=%zu\n",random?"random":"ordered",count,granule,maps());fflush(stdout);
 size_t retired=0;int error=0;
 for(;retired<count;retired++){
  void *p=(char*)target+(size_t)order[retired]*granule;
  if(mmap(p,granule,PROT_NONE,MAP_PRIVATE|MAP_ANONYMOUS|MAP_FIXED|MAP_NORESERVE,-1,0)!=p){error=errno;break;}
 }
 printf("retired=%zu errno=%d vmas=%zu message=%s\n",retired,error,maps(),strerror(error));
 munmap(target,bytes);munmap(source,bytes);free(order);return error?2:0;
}
