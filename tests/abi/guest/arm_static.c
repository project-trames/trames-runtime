// SPDX-License-Identifier: GPL-3.0-or-later
// No interpreter or startup library. Inspect the original ELF entry stack.
typedef unsigned long word;
asm(".global _start\n_start:\n mov x0,sp\n bl inspect\n mov x8,#93\n svc #0\n brk #0");
extern void _start(void) __attribute__((visibility("hidden")));
static volatile unsigned char initialized[4384]={[0]=91,[4383]=12};
static volatile unsigned char bss[18000];
static inline long call(word n,word a,word b,word c) {
    register word x0 asm("x0")=a,x1 asm("x1")=b,x2 asm("x2")=c,x8 asm("x8")=n;
    register word x3 asm("x3")=0;
    asm volatile("svc 0":"+r"(x0):"r"(x1),"r"(x2),"r"(x3),"r"(x8):"memory","cc");
    return (long)x0;
}
#define check(c) do {if(!(c))return __LINE__;}while(0)
int inspect(word *stack){
    check(!((word)stack&15) && stack[0]==2 && stack[3]==0);
    char **argv=(void *)(stack+1);
    word *aux=stack+4;
    while(*aux++){}
    word phdr=0,n=0,base=1,entry=0,random=0,file=0;
    for(;*aux;aux+=2){
        switch(aux[0]){
            case 3: phdr=aux[1]; break;
            case 4: check(aux[1]==56); break;
            case 5: n=aux[1]; break;
            case 6: check(aux[1]==4096); break;
            case 7: base=aux[1]; break;
            case 9: entry=aux[1]; break;
            case 25: random=aux[1]; break;
            case 31: file=aux[1]; break;
        }
    }
    check(!base && entry==(word)_start && n && phdr && file && *(char*)file);
    check(random);
    (void)*(volatile unsigned char *)(random+15);
    int loads=0;
    for(word i=0;i<n;i++){
        unsigned type=*(unsigned *)(phdr+56*i);
        check(type!=3);
        if(type==1)loads++;
    }
    check(loads>=2 && initialized[0]==91 && initialized[4383]==12 && !bss[0] && !bss[17999]);
    bss[17999]=98;
    initialized[4383]=99;
    if(argv[1][0]=='r'){
        // An invalid ELF must not replace the caller, close its descriptor
        // or destroy its writable mappings.
        long fd=call(56,-100,(word)"/bin/bad",0x80000);
        check(fd>=0);
        check(call(221,(word)"/bin/bad",(word)argv,0)==-8);
        check(call(25,fd,1,0)==1 && bss[17999]==98 && initialized[4383]==99);
        check(call(57,fd,0,0)==0);
    }
    if(argv[1][0]=='d'){
        // Build pointers at run time. This probe has no startup code
        // to process R_AARCH64_RELATIVE relocations in a PIE.
        char *volatile next[4];
        next[0]="/bin/dash";
        next[1]="-ec";
        next[2]="exec /bin/fixed ok";
        next[3]=0;
        return -call(221,(word)next[0],(word)next,0);
    }
    if(argv[1][0]=='w'){
        long fd=call(26,0x80800,0,0);
        long app=call(27,fd,(word)"/bin/pie",49);
        long ld=call(27,fd,(word)"/lib/ld-linux-aarch64.so.1",49);
        check(fd>=0 && app>0 && ld>0);
        long child=call(220,17,0,0);
        if(!child){
            char *next[]={"/bin/pie","ok",0};
            return -call(221,(word)next[0],(word)next,0);
        }
        unsigned status=1, events[16];
        check(child>0 && call(260,child,(word)&status,0)==child && !status);
        check(call(63,fd,(word)events,sizeof events)==48);
        check(events[0]==app && events[1]==32 && events[4]==app && events[5]==1);
        check(events[8]==app && events[9]==16 && call(63,fd,(word)events,sizeof events)==-11);
        check(!call(57,fd,0,0));
    }
    if(argv[1][0]=='c'){
        long fd=call(56,-100,(word)"/tmp/copied",0x241);
        check(fd>=0);
        long src=call(56,-100,(word)"/bin/pie",0);
        check(src>=0);
        long bytes;
        while((bytes=call(63,src,(word)bss,sizeof bss))>0){
            check(call(64,fd,(word)bss,bytes)==bytes);
        }
        check(!bytes && !call(52,fd,0755,0) && !call(57,fd,0,0) && !call(57,src,0,0));
        char *volatile next[3];
        next[0]="/tmp/copied";
        next[1]="ok";
        next[2]=0;
        return -call(221,(word)next[0],(word)next,0);
    }
    return 0;
}
