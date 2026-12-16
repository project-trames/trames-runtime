// SPDX-License-Identifier: GPL-3.0-or-later
// Freestanding ARM64 PIE. Run in a directory containing bin/probe.
typedef unsigned long word;
static long call(long number, word a, word b, word c) {
    register word x0 asm("x0")=a, x1 asm("x1")=b, x2 asm("x2")=c, x8 asm("x8")=number;
    asm volatile("svc 0" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x8) : "memory", "cc");
    return x0;
}
#define check(test) do { if (!(test)) return __LINE__; } while(0)
static char value[131073];
static const char *args[514], *env[258];
static long launch(void) {
    return call(221,(word)"bin/probe",(word)args,(word)env);
}
__attribute__((used)) static int run(word *sp) {
    word argc=*sp;
    char **a=(char **)(sp+1), **e=a+argc+1;
    check(((word)sp&15)==0 && !a[argc]);
    if (argc==400) {
        for(int i=1;i<400;i++) check(a[i][0]=='h' && a[i][99]=='o' && !a[i][100]);
        return 0;
    }
    if (argc==513) {
        check(a[0][0]=='a' && a[512][0]=='z' && !a[512][1]);
        check(e[0][0]=='A' && e[256][0]=='Z' && !e[257]);
        check(a[512]+2==e[0] && e[0]+4==e[1]);
        for (int i=1;i<=17;i++) {
            check(a[i][0]=='x' && a[i][131070]=='x' && !a[i][131071]);
            check(a[i]+131072==a[i+1]);
        }
        for (int i=18;i<512;i++) check(!a[i][0]);
        for (int i=1;i<256;i++) check(e[i][2]=='y');
        word *aux=(word *)(e+258);
        unsigned mask=0;
        for (;*aux;aux+=2) {
            if (*aux==6 && aux[1]==4096) mask|=1;
            if (*aux==25 && aux[1]) mask|=2;
            if (*aux==31 && *(char *)aux[1]=='b') mask|=4;
        }
        check(mask==7);
        return 0;
    }
    for (word i=0;i<131072;i++) value[i]='x';
    args[0]="a";
    args[1]=value;
    check(launch()==-7);
    value[131071]=0;
    args[2]=(char *)-1;
    check(launch()==-14);
    for (int i=1;i<=17;i++) args[i]=value;
    for (int i=18;i<512;i++) args[i]="";
    args[512]="z";
    for (int i=0;i<256;i++) env[i]="A=y";
    env[256]="Z=1";
    word lim[2];
    check(call(163,3,(word)lim,0)==0 && lim[1]>=(16UL<<20));
    lim[0]=8UL<<20;
    check(call(164,3,(word)lim,0)==0);
    check(launch()==-7);
    lim[0]=16UL<<20;
    check(call(164,3,(word)lim,0)==0);
    long result=launch();
    return result<0 ? (int)-result : 127;
}
asm(".global _start\n_start:\n mov x0,sp\n bl run\n mov x8,#94\n svc 0\n");
