// SPDX-License-Identifier: GPL-3.0-or-later
// Android 13 LP64 hardware.h/audio.h ABI. Reuse the image's default device
// (including its silent input) and replace only the primary mixer output.
// No NDK dependency: the Android linker provides libc and libdl.
typedef unsigned long U;
typedef unsigned I;
typedef struct { long sec, ns; } Time;
typedef struct { int fd; short events, revents; } Poll;
extern long trames_audio_call(U, U *, U);
extern U getauxval(U);
extern int eventfd(I, int), close(int), poll(Poll *, I, int);
extern long read(int, void *, U);
extern int clock_gettime(int, Time *), clock_nanosleep(int, int, const Time *, Time *);
extern void *calloc(U,U), free(void *), *dlopen(const char *,int), *dlsym(void *,const char *);
extern char *strdup(const char *);
extern int pthread_mutex_lock(void *), pthread_mutex_unlock(void *), pthread_mutex_destroy(void *);

typedef struct Module Module;
typedef struct Device Device;
typedef struct Output Output;
typedef struct { I rate, channels, format; } Config;
typedef int (*Open)(Module *, const char *, Device **);
struct Module {
    I tag;
    unsigned short version, hal;
    const char *id, *name, *author;
    Open *methods;
    void *handle;
    U reserved[25];
};
struct Device {
    I tag, version;
    Module *module;
    U reserved[12];
    void *close, *before_output[11];
    int (*open)(Device *, int, I, I, Config *, Output **, const char *);
    void (*release)(Device *, Output *);
};
typedef struct {
    I (*rate)(Output *);
    int (*set_rate)(Output *, I);
    U (*size)(Output *);
    I (*channels)(Output *), (*format)(Output *);
    int (*set_format)(Output *, I), (*standby)(Output *), (*dump)(Output *, int);
    I (*device)(Output *);
    int (*set_device)(Output *, I), (*params)(Output *, const char *);
    char *(*query)(Output *, const char *);
    int (*add)(Output *, void *), (*remove)(Output *, void *);
    I (*latency)(Output *);
    int (*volume)(Output *, float, float);
    long (*write)(Output *, const void *, U);
    int (*render)(Output *, I *), (*next)(Output *, long *);
    void *callback;
    int (*pause)(Output *), (*resume)(Output *), (*drain)(Output *, int), (*flush)(Output *);
    int (*position)(Output *, U *, Time *);
    void *optional[16];
} Methods;
_Static_assert(__builtin_offsetof(Device,open)==208 && __builtin_offsetof(Methods,position)==192,
               "Android audio LP64 layout");
struct Output {
    Methods methods;
    U mutex[5]; // bionic pthread_mutex_t, PTHREAD_MUTEX_INITIALIZER
    int fd;
    long stream;
    U written, base, presented, since_standby;
    long deadline, retry;
    _Bool running, paused;
};
enum { RATE=48000, PERIOD=1024, CAPACITY=4096, FRAME=4, SECOND=1000000000 };
static long now(void) {
    Time t;
    clock_gettime(1,&t);
    return t.sec*SECOND+t.ns;
}
static long call(Output *s,U op,U a,U b) {
    U args[16]={s->stream,a,b};
    return trames_audio_call(op,args,sizeof args);
}
static void disconnect(Output *s) {
    if(s->stream>0) call(s,2,0,0);
    if(s->fd>=0) close(s->fd);
    s->fd=-1;
    s->stream=0;
    s->running=0;
}
static int connect_pcm(Output *s) {
    if(s->stream>0) return 1;
    if(now()<s->retry) return 0;
    if(getauxval(0x5452000a)!=0x10008 || !(getauxval(0x5452000b)&1)) {
        s->retry=__LONG_MAX__;
        return 0;
    }
    s->fd=eventfd(0,0x80800);
    if(s->fd<0) return 0;
    U args[16]={s->fd,0,RATE,2,0,PERIOD,CAPACITY};
    s->stream=trames_audio_call(1,args,sizeof args);
    if(s->stream<=0) {
        disconnect(s);
        s->retry=now()+SECOND;
        return 0;
    }
    s->base=s->written;
    s->deadline=0;
    return 1;
}
static int wait_pcm(Output *s,long end) {
    long left=end-now();
    if(left<=0) return 0;
    Poll fd={s->fd,1,0};
    U n;
    return poll(&fd,1,(left+999999)/1000000)>0 && read(s->fd,&n,sizeof n)==sizeof n;
}
static long write_pcm(Output *s,const void *data,U bytes) {
    if(bytes%FRAME || !bytes) return bytes ? -22 : 0;
    pthread_mutex_lock(s->mutex);
    if(s->paused) { pthread_mutex_unlock(s->mutex); return -11; }
    U frames=bytes/FRAME, done=0;
    long start=now(), duration=frames*SECOND/RATE;
    if(connect_pcm(s)) {
        while(done<frames) {
            long n=call(s,6,(U)data+done*FRAME,frames-done);
            if(n==-11 && wait_pcm(s,start+duration+50000000)) continue;
            if(n<=0) break;
            done+=n;
            if(!s->running && call(s,3,0,0)<0) { done=0; break; }
            s->running=1;
        }
        if(done<frames) {
            disconnect(s);
            s->retry=now()+SECOND;
        }
    }
    if(!s->stream) {
        // No device or playback disabled. Pace silence against an absolute
        // monotonic deadline so time spent waiting is not charged twice.
        if(s->deadline<start-duration) s->deadline=start;
        s->deadline+=duration;
        Time t={s->deadline/SECOND,s->deadline%SECOND};
        while(clock_nanosleep(1,1,&t,0)==4) {}
        s->presented=s->written+frames;
    }
    s->written+=frames;
    pthread_mutex_unlock(s->mutex);
    return bytes;
}
static int position(Output *s,U *frames,Time *t) {
    pthread_mutex_lock(s->mutex);
    U a[8];
    if(s->stream && call(s,7,(U)a,0)==0 && s->base+a[0]>s->presented)
        s->presented=s->base+a[0];
    *frames=s->presented;
    clock_gettime(1,t);
    pthread_mutex_unlock(s->mutex);
    return 0;
}
static int render(Output *s,I *frames) {
    Time t;
    U n;
    position(s,&n,&t);
    pthread_mutex_lock(s->mutex);
    *frames=n>s->since_standby?n-s->since_standby:0;
    pthread_mutex_unlock(s->mutex);
    return 0;
}
static int standby(Output *s) {
    pthread_mutex_lock(s->mutex);
    disconnect(s);
    s->presented=s->since_standby=s->written;
    s->retry=s->deadline=s->paused=0;
    pthread_mutex_unlock(s->mutex);
    return 0;
}
static int set_pause(Output *s,int paused) {
    pthread_mutex_lock(s->mutex);
    int ret=0;
    if(s->running && s->paused!=paused) ret=call(s,8,paused,0);
    if(!ret) s->paused=paused;
    s->deadline=0;
    pthread_mutex_unlock(s->mutex);
    return ret;
}
static int pause_output(Output *s) { return set_pause(s,1); }
static int resume_output(Output *s) { return set_pause(s,0); }
static I rate(Output *s) { return RATE; }
static U size(Output *s) { return PERIOD*FRAME; }
static I channels(Output *s) { return 3; }
static I format(Output *s) { return 1; }
static I device(Output *s) { return 2; }
static I latency(Output *s) { return CAPACITY*1000/RATE; }
static int fixed(Output *s,I v) { return -38; }
static int volume(Output *s,float l,float r) { return -38; }
static int next(Output *s,long *n) { return -38; }
static int params(Output *s,const char *p) { return 0; }
static char *query(Output *s,const char *p) { return strdup(""); }
static int effect(Output *s,void *e) { return 0; }
static int dump(Output *s,int fd) { return 0; }
static int open_output(Device *d,int handle,I devices,I flags,Config *c,Output **out,const char *addr) {
    *out=0;
    int invalid=(c->rate && c->rate!=RATE)||(c->channels && c->channels!=3)||(c->format && c->format!=1);
    *c=(Config){RATE,3,1};
    if(invalid) return -22;
    Output *s=calloc(1,sizeof *s);
    if(!s) return -12;
    s->fd=-1;
    s->methods=(Methods){rate,fixed,size,channels,format,fixed,standby,dump,device,fixed,
        params,query,effect,effect,latency,volume,write_pcm,render,next,0,pause_output,
        resume_output,0,standby,position,{0}};
    *out=s;
    return 0;
}
static void release(Device *d,Output *s) {
    standby(s);
    pthread_mutex_destroy(s->mutex);
    free(s);
}
static int open_device(Module *m,const char *name,Device **out) {
    // libhardware keeps the device module loaded for the service lifetime.
    void *handle=dlopen("/vendor/lib64/hw/audio.primary.default.so",2);
    Module *base=handle?dlsym(handle,"HMI"):0;
    if(!base) return -19;
    int result=(*base->methods)(base,name,out);
    if(!result) {
        (*out)->open=open_output;
        (*out)->release=release;
    }
    return result;
}
static Open methods=open_device;
__attribute__((visibility("default"))) Module HMI={
    0x48574d54,1,0x100,"audio","Trames PCM","Trames",&methods,0,{0}
};
