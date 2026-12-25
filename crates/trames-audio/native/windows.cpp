// SPDX-License-Identifier: GPL-3.0-or-later
// WinMM owns submitted buffers until the completion callback. The callback
// never calls wave APIs, takes a stream lock, or reads guest memory.
#define NOMINMAX
#include <windows.h>
#include <mmsystem.h>
#include <mmreg.h>
#include <algorithm>
#include <atomic>
#include <cstdint>
#include <memory>
#include <vector>

namespace {
using Callback = void (*)(void *);
struct Block {
    WAVEHDR header{};
    std::atomic<bool> done{false};
    bool prepared=false;
    DWORD offset=0;
};
struct PCM {
    HWAVEIN in=nullptr;
    HWAVEOUT out=nullptr;
    Callback notify,release;
    void *data;
    unsigned rate,channels,frame,capacity,period,count;
    std::vector<char> storage;
    std::unique_ptr<Block[]> blocks;
    unsigned head=0,queued=0,pending=0;
    uint64_t transferred=0;
    std::atomic<uint64_t> completed{0};
    bool active=false;
    static void CALLBACK callback(HWAVE,UINT msg,DWORD_PTR instance,DWORD_PTR param,DWORD_PTR) {
        if(msg!=WIM_DATA && msg!=WOM_DONE) return;
        auto &p=*reinterpret_cast<PCM*>(instance);
        auto &h=*reinterpret_cast<WAVEHDR*>(param);
        auto &b=*reinterpret_cast<Block*>(h.dwUser);
        p.completed.fetch_add((msg==WIM_DATA?h.dwBytesRecorded:h.dwBufferLength)/p.frame);
        b.done.store(true,std::memory_order_release);
        p.notify(p.data);
    }
    bool submit(Block &b,DWORD bytes) {
        b.offset=0;
        b.header.dwBytesRecorded=0;
        b.header.dwBufferLength=bytes;
        b.done.store(false,std::memory_order_relaxed);
        return !(in?waveInAddBuffer(in,&b.header,sizeof(WAVEHDR)):waveOutWrite(out,&b.header,sizeof(WAVEHDR)));
    }
    // One header per period, independent of the application's write size.
    // Start/drain must also publish a final short period.
    bool flush() {
        if(!pending)return true;
        if(!submit(blocks[(head+queued)%count],pending))return false;
        pending=0;
        ++queued;
        return true;
    }
    bool reset() {
        active=false;
        if(in?waveInReset(in):waveOutReset(out)) return false;
        if(out && waveOutPause(out)) return false;
        transferred=0;
        completed.store(0);
        head=queued=pending=0;
        return true;
    }
    ~PCM() {
        if(in||out) {
            reset();
            for(unsigned i=0;i<count;i++) if(blocks[i].prepared) {
                auto h=&blocks[i].header;
                if(in) waveInUnprepareHeader(in,h,sizeof(*h));
                else waveOutUnprepareHeader(out,h,sizeof(*h));
            }
            if(in) waveInClose(in); else waveOutClose(out);
        }
        if(release) release(data);
    }
    void reap() {
        while(queued && blocks[head].done.load(std::memory_order_acquire)) {
            head=(head+1)%count;
            --queued;
        }
    }
};
}
extern "C" void *trames_audio_new(const uint64_t *a,Callback notify,Callback release,void *data,int64_t *error) {
    *error=-12;
    try {
        auto p=std::make_unique<PCM>();
        p->notify=notify;
        p->data=data;
        WAVEFORMATEX fmt{};
        fmt.wFormatTag=a[4]?WAVE_FORMAT_IEEE_FLOAT:WAVE_FORMAT_PCM;
        fmt.nChannels=static_cast<WORD>(a[3]);
        fmt.nSamplesPerSec=static_cast<DWORD>(a[2]);
        fmt.wBitsPerSample=a[4]?32:16;
        fmt.nBlockAlign=static_cast<WORD>(fmt.nChannels*fmt.wBitsPerSample/8);
        fmt.nAvgBytesPerSec=fmt.nSamplesPerSec*fmt.nBlockAlign;
        p->rate=fmt.nSamplesPerSec;
        p->channels=fmt.nChannels;
        p->frame=fmt.nBlockAlign;
        p->capacity=static_cast<unsigned>(a[6]);
        p->period=static_cast<unsigned>(a[5]);
        p->count=static_cast<unsigned>((a[6]+a[5]-1)/a[5]);
        // Allow a partial start and a partial tail without reducing ALSA capacity.
        if(!a[1])p->count+=2;
        p->storage.resize(size_t(p->count)*p->period*p->frame);
        p->blocks=std::make_unique<Block[]>(p->count);
        auto cb=reinterpret_cast<DWORD_PTR>(&PCM::callback);
        auto ctx=reinterpret_cast<DWORD_PTR>(p.get());
        MMRESULT result=a[1]?waveInOpen(&p->in,WAVE_MAPPER,&fmt,cb,ctx,CALLBACK_FUNCTION)
            :waveOutOpen(&p->out,WAVE_MAPPER,&fmt,cb,ctx,CALLBACK_FUNCTION);
        if(result){*error=result==MMSYSERR_NOTENABLED?-13:result==WAVERR_BADFORMAT?-22:-19;return nullptr;}
        *error=-5;
        if(p->out && waveOutPause(p->out))return nullptr;
        for(unsigned i=0;i<p->count;i++){
            auto &b=p->blocks[i];
            auto &h=b.header;
            h.dwUser=reinterpret_cast<DWORD_PTR>(&b);
            h.lpData=p->storage.data()+size_t(i)*p->period*p->frame;
            h.dwBufferLength=(p->in?std::min(p->period,p->capacity-i*p->period):p->period)*p->frame;
            if(p->in?waveInPrepareHeader(p->in,&h,sizeof(h)):waveOutPrepareHeader(p->out,&h,sizeof(h)))return nullptr;
            b.prepared=true;
        }
        p->release=release;
        return p.release();
    } catch(...) {return nullptr;}
}
extern "C" void trames_audio_free(PCM *p){delete p;}
extern "C" int64_t trames_audio_control(PCM *p,uint64_t op) {
    if(op==4||op==5)return p->reset()?0:-5;
    if(op==8){
        if(p->in?waveInStop(p->in):waveOutPause(p->out))return -5;
        p->active=false;
        return 0;
    }
    if(op!=3)return -22;
    if(p->in)while(p->queued<p->count){
        auto &b=p->blocks[p->queued];
        if(!p->submit(b,b.header.dwBufferLength))return -5;
        ++p->queued;
    }
    if(p->out && !p->flush())return -5;
    if(p->in?waveInStart(p->in):waveOutRestart(p->out))return -5;
    p->active=true;
    return 0;
}
extern "C" int64_t trames_audio_transfer(PCM *p,uint8_t *bytes,size_t len){
    size_t done=0;
    if(p->out){
        auto used=p->transferred-p->completed.load();
        p->reap();
        len=std::min<size_t>(len,(p->capacity-used)*p->frame);
    }
    while(done<len){
        if(p->in){
            auto &b=p->blocks[p->head];
            if(!p->queued||!b.done.load(std::memory_order_acquire))break;
            auto n=std::min<size_t>(len-done,b.header.dwBytesRecorded-b.offset);
            memcpy(bytes+done,b.header.lpData+b.offset,n);
            b.offset+=static_cast<DWORD>(n);
            if(b.offset==b.header.dwBytesRecorded){
                if(!p->submit(b,b.header.dwBufferLength))return -5;
                p->head=(p->head+1)%p->count;
            }
            done+=n;
            if(!n)break;
        }else{
            if(p->queued==p->count)break;
            unsigned i=(p->head+p->queued)%p->count;
            auto &b=p->blocks[i];
            auto size=p->period*p->frame;
            auto n=std::min<size_t>(len-done,size-p->pending);
            memcpy(b.header.lpData+p->pending,bytes+done,n);
            p->pending+=static_cast<unsigned>(n);
            if(p->pending==size && !p->flush())return -5;
            done+=n;
        }
    }
    if(p->out && p->active && !p->queued && !p->flush())return -5;
    p->transferred+=done/p->frame;
    return done?static_cast<int64_t>(done):-11;
}
extern "C" void trames_audio_status(PCM *p,uint64_t *s){
    uint64_t pos=p->completed.load();
    s[0]=pos;
    s[1]=p->in?pos-p->transferred:p->transferred-pos;
    s[2]=p->in?s[1]:p->capacity-s[1];
    s[3]=s[4]=0;
    s[5]=p->rate;
    s[6]=p->channels;
    s[7]=p->active;
}
