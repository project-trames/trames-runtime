// SPDX-License-Identifier: GPL-3.0-or-later
// Progressive H.264 VLD using short slice control. Each decoder has its own
// DPB. A GPU snapshot decouples output lifetime from DPB slot reuse.
#define NOMINMAX
#include <windows.h>
#include <d3d11_4.h>
#include <d3dcompiler.h>
#include <dxgi1_6.h>
#include <initguid.h>
#include <dxva.h>
#include <wrl/client.h>
#include <algorithm>
#include <array>
#include <memory>
#include <vector>
#include <cstdio>
#include "../guest/picture.h"
using Microsoft::WRL::ComPtr;
extern "C" void trames_video_complete(void*, int, void*);
extern "C" void trames_video_free_bytes(void*);
static_assert(sizeof(TramesPicture) == 372 && sizeof(TramesMatrix) == 224);
namespace {
bool good(HRESULT hr, int line) {
    if (FAILED(hr) && GetEnvironmentVariableA("TRAMES_VIDEO_TRACE", nullptr, 0))
        fprintf(stderr, "D3D11VA line %d HRESULT %08lx\n", line, hr);
    return SUCCEEDED(hr);
}
#define OK(expr) good((expr), __LINE__)
const GUID profile = D3D11_DECODER_PROFILE_H264_VLD_NOFGT;
struct Engine {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    ComPtr<ID3D11VideoDevice> video;
    ComPtr<ID3D11VideoContext> submit;
    ComPtr<IDXGIDevice2> timeline;
    LUID luid{};
    ComPtr<ID3D11VertexShader> vertex;
    ComPtr<ID3D11PixelShader> pixel;
    // Match the two ordinary R8/RG8 images expected by Linux clients. The
    // dedicated decoder context does no other rendering. Load uses integer
    // positions and never samples the macroblock padding or converts YUV.
    bool shaders() {
        static const char source[] = R"(
            float4 vs(uint id : SV_VertexID) : SV_Position {
                return float4(id == 2 ? 3 : -1, id == 1 ? 3 : -1, 0, 1);
            }
            Texture2D<float4> plane;
            float4 ps(float4 p : SV_Position) : SV_Target {
                return plane.Load(int3(p.xy,0));
            }
        )";
        ComPtr<ID3DBlob> vs, ps;
        return OK(D3DCompile(source, sizeof source - 1, nullptr, nullptr, nullptr, "vs", "vs_4_0",
                             0, 0, &vs, nullptr)) &&
               OK(D3DCompile(source, sizeof source - 1, nullptr, nullptr, nullptr, "ps", "ps_4_0",
                             0, 0, &ps, nullptr)) &&
               OK(device->CreateVertexShader(vs->GetBufferPointer(), vs->GetBufferSize(), nullptr,
                                             &vertex)) &&
               OK(device->CreatePixelShader(ps->GetBufferPointer(), ps->GetBufferSize(), nullptr,
                                            &pixel));
    }
    bool extract(ID3D11Texture2D* source, UINT w, UINT h, UINT index, ID3D11Texture2D** plane,
                 HANDLE* shared) {
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = w >> index;
        desc.Height = h >> index;
        desc.Format = index ? DXGI_FORMAT_R8G8_UNORM : DXGI_FORMAT_R8_UNORM;
        desc.ArraySize = desc.MipLevels = desc.SampleDesc.Count = 1;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED;
        if (!OK(device->CreateTexture2D(&desc, nullptr, plane)))
            return false;
        ComPtr<IDXGIResource1> resource;
        if (!OK((*plane)->QueryInterface(IID_PPV_ARGS(&resource))) ||
            !OK(resource->CreateSharedHandle(
                nullptr, DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE, nullptr, shared)))
            return false;
        D3D11_SHADER_RESOURCE_VIEW_DESC read{};
        read.Format = desc.Format;
        read.ViewDimension = D3D11_SRV_DIMENSION_TEXTURE2D;
        read.Texture2D.MipLevels = 1;
        ComPtr<ID3D11ShaderResourceView> srv;
        ComPtr<ID3D11RenderTargetView> rtv;
        if (!OK(device->CreateShaderResourceView(source, &read, &srv)) ||
            !OK(device->CreateRenderTargetView(*plane, nullptr, &rtv)))
            return false;
        D3D11_VIEWPORT vp = {0, 0, float(desc.Width), float(desc.Height), 0, 1};
        context->RSSetViewports(1, &vp);
        context->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        context->VSSetShader(vertex.Get(), nullptr, 0);
        context->PSSetShader(pixel.Get(), nullptr, 0);
        context->PSSetShaderResources(0, 1, srv.GetAddressOf());
        context->OMSetRenderTargets(1, rtv.GetAddressOf(), nullptr);
        context->Draw(3, 0);
        context->OMSetRenderTargets(0, nullptr, nullptr);
        ID3D11ShaderResourceView* empty = nullptr;
        context->PSSetShaderResources(0, 1, &empty);
        return true;
    }
    bool open(const BYTE* preferred) {
        ComPtr<IDXGIFactory6> factory;
        if (!OK(CreateDXGIFactory1(IID_PPV_ARGS(&factory))))
            return false;
        wchar_t filter[256] = {};
        if (GetEnvironmentVariableW(L"TRAMES_VULKAN_DEVICE", filter, 256) >= 256)
            return false;
        for (UINT i = 0;; i++) {
            ComPtr<IDXGIAdapter1> adapter;
            if (FAILED(factory->EnumAdapterByGpuPreference(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                                                           IID_PPV_ARGS(&adapter))))
                return false;
            DXGI_ADAPTER_DESC1 desc{};
            if (FAILED(adapter->GetDesc1(&desc)) || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE))
                continue;
            // DXGI can enumerate multiple adapters with the same name.
            if (preferred && memcmp(preferred, &desc.AdapterLuid, sizeof(LUID)))
                continue;
            if (*filter &&
                FindStringOrdinal(FIND_FROMSTART, desc.Description, -1, filter, -1, TRUE) < 0)
                continue;
            if (!OK(D3D11CreateDevice(adapter.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
                                      D3D11_CREATE_DEVICE_VIDEO_SUPPORT, nullptr, 0,
                                      D3D11_SDK_VERSION, &device, nullptr, &context)))
                return false;
            ComPtr<ID3D11Multithread> mt;
            if (!OK(context.As(&mt)) || !OK(device.As(&video)) || !OK(context.As(&submit)) ||
                !OK(device.As(&timeline)))
                return false;
            luid = desc.AdapterLuid;
            mt->SetMultithreadProtected(TRUE);
            BOOL supported = FALSE;
            if (!OK(video->CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12, &supported)) ||
                !supported)
                return false;
            if (GetEnvironmentVariableA("TRAMES_VIDEO_TRACE", nullptr, 0))
                fprintf(stderr, "D3D11VA adapter %04x:%04x LUID %08lx:%08lx\n", desc.VendorId,
                        desc.DeviceId, desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart);
            return true;
        }
    }
};
struct Frame {
    std::shared_ptr<Engine> gpu;
    ComPtr<ID3D11Texture2D> texture;
    UINT width, height;
    void* job;
    HANDLE event = nullptr;
    ComPtr<ID3D11Texture2D> planes[2];
    HANDLE handles[2]{};
    ~Frame() {
        for (auto handle : handles)
            if (handle)
                CloseHandle(handle);
        if (event)
            CloseHandle(event);
    }
};
void CALLBACK ready(PTP_CALLBACK_INSTANCE, void* opaque, PTP_WAIT wait, TP_WAIT_RESULT) {
    std::unique_ptr<Frame> frame(static_cast<Frame*>(opaque));
    CloseThreadpoolWait(wait);
    auto job = frame->job;
    if (FAILED(frame->gpu->device->GetDeviceRemovedReason()))
        trames_video_complete(job, -5, nullptr);
    else
        trames_video_complete(job, 0, frame.release());
}
struct Decoder {
    std::shared_ptr<Engine> gpu = std::make_shared<Engine>();
    ComPtr<ID3D11VideoDecoder> decoder;
    ComPtr<ID3D11Texture2D> buffer;
    std::vector<ComPtr<ID3D11VideoDecoderOutputView>> views;
    std::vector<uint32_t> owners;
    D3D11_TEXTURE2D_DESC desc{};
    UINT sequence = 0, width = 0, height = 0;
    bool share = false;
    bool init(UINT w, UINT h, const BYTE* preferred = nullptr) {
        if (!w || !h || (w | h) & 1 || w > 16384 || h > 16384 || !gpu->open(preferred))
            return false;
        share = gpu->shaders();
        width = w;
        height = h;
        desc.Width = (w + 15) & ~15u;
        desc.Height = (h + 15) & ~15u;
        desc.Format = DXGI_FORMAT_NV12;
        desc.MipLevels = 1;
        desc.SampleDesc.Count = 1;
        desc.BindFlags = D3D11_BIND_DECODER;
        D3D11_VIDEO_DECODER_DESC format{profile, desc.Width, desc.Height, desc.Format};
        UINT count = 0;
        if (!OK(gpu->video->GetVideoDecoderConfigCount(&format, &count)))
            return false;
        for (UINT i = 0; i < count; i++) {
            D3D11_VIDEO_DECODER_CONFIG cfg{};
            if (!OK(gpu->video->GetVideoDecoderConfig(&format, i, &cfg)))
                continue;
            if (cfg.ConfigBitstreamRaw != 2 || cfg.guidConfigBitstreamEncryption != DXVA_NoEncrypt)
                continue;
            if (!OK(gpu->video->CreateVideoDecoder(&format, &cfg, &decoder)))
                continue;
            desc.ArraySize = std::max<UINT>(17, cfg.ConfigMinRenderTargetBuffCount);
            break;
        }
        if (!decoder || desc.ArraySize > 127 ||
            !OK(gpu->device->CreateTexture2D(&desc, nullptr, &buffer)))
            return false;
        views.resize(desc.ArraySize);
        owners.resize(desc.ArraySize, UINT32_MAX);
        for (UINT i = 0; i < desc.ArraySize; i++) {
            D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC v{};
            v.DecodeProfile = profile;
            v.ViewDimension = D3D11_VDOV_DIMENSION_TEXTURE2D;
            v.Texture2D.ArraySlice = i;
            if (!OK(gpu->video->CreateVideoDecoderOutputView(buffer.Get(), &v, &views[i])))
                return false;
        }
        return true;
    }
    bool upload(D3D11_VIDEO_DECODER_BUFFER_DESC& d, D3D11_VIDEO_DECODER_BUFFER_TYPE type,
                const void* data, size_t n) {
        UINT cap = 0;
        void* dst = nullptr;
        if (!OK(gpu->submit->GetDecoderBuffer(decoder.Get(), type, &cap, &dst)))
            return false;
        if (cap >= n)
            memcpy(dst, data, n);
        d.BufferType = type;
        d.DataSize = static_cast<UINT>(n);
        return OK(gpu->submit->ReleaseDecoderBuffer(decoder.Get(), type)) && cap >= n;
    }
    bool decode(const TramesPicture& p, const TramesMatrix& q, const uint8_t* data, size_t n,
                void* job) {
        if (p.version != 1 || p.target == UINT32_MAX || p.width_mbs != desc.Width / 16 ||
            p.height_mbs != desc.Height / 16 || p.refs > 16 || p.frame_num > 65535 ||
            p.log_frame > 12 || p.log_poc > 12 || p.l0 > 31 || p.l1 > 31 ||
            (p.poc_type != 0 && p.poc_type != 2) || !n || n > UINT32_MAX - 128)
            return false;
        DXVA_PicParams_H264 pic{};
        pic.wFrameWidthInMbsMinus1 = USHORT(p.width_mbs - 1);
        pic.wFrameHeightInMbsMinus1 = USHORT(p.height_mbs - 1);
        pic.num_ref_frames = BYTE(p.refs);
        pic.wBitFields = USHORT(0x5810 | (p.flags & 0xa7c0));
        pic.Reserved16Bits = 3;
        pic.StatusReportFeedbackNumber = ++sequence;
        pic.CurrFieldOrderCnt[0] = p.top;
        pic.CurrFieldOrderCnt[1] = p.bottom;
        pic.pic_init_qp_minus26 = p.init_qp;
        pic.pic_init_qs_minus26 = p.init_qs;
        pic.chroma_qp_index_offset = p.chroma;
        pic.second_chroma_qp_index_offset = p.second_chroma;
        pic.ContinuationFlag = 1;
        pic.num_ref_idx_l0_active_minus1 = p.l0;
        pic.num_ref_idx_l1_active_minus1 = p.l1;
        pic.frame_num = USHORT(p.frame_num);
        pic.log2_max_frame_num_minus4 = p.log_frame;
        pic.pic_order_cnt_type = p.poc_type;
        pic.log2_max_pic_order_cnt_lsb_minus4 = p.log_poc;
        pic.direct_8x8_inference_flag = !!p.direct;
        pic.entropy_coding_mode_flag = !!p.entropy;
        pic.pic_order_present_flag = !!p.present;
        pic.deblocking_filter_control_present_flag = !!p.deblock;
        pic.redundant_pic_cnt_present_flag = !!p.redundant;
        std::array<bool, 128> used{};
        for (unsigned i = 0; i < 16; i++) {
            auto& ref = p.ref[i];
            pic.RefFrameList[i].bPicEntry = 0xff;
            if (ref.id == UINT32_MAX)
                continue;
            auto it = std::find(owners.begin(), owners.end(), ref.id);
            if (it == owners.end() || ref.id == p.target || ref.index > 65535)
                return false;
            auto slot = it - owners.begin();
            used[slot] = true;
            pic.RefFrameList[i].bPicEntry = BYTE(slot | (ref.long_term ? 128 : 0));
            pic.FieldOrderCntList[i][0] = ref.top;
            pic.FieldOrderCntList[i][1] = ref.bottom;
            pic.FrameNumList[i] = USHORT(ref.index);
            pic.UsedForReferenceFlags |= 3u << (2 * i);
        }
        UINT slot = 0;
        while (used[slot])
            ++slot;
        pic.CurrPic.bPicEntry = BYTE(slot);
        DXVA_Qmatrix_H264 matrix{};
        static constexpr BYTE scan4[] = {0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15};
        static constexpr BYTE scan8[] = {
            0,  1,  8,  16, 9,  2,  3,  10, 17, 24, 32, 25, 18, 11, 4,  5,  12, 19, 26, 33, 40, 48,
            41, 34, 27, 20, 13, 6,  7,  14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23,
            30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63};
        for (int i = 0; i < 6; i++)
            for (int j = 0; j < 16; j++)
                matrix.bScalingLists4x4[i][j] = q.four_by_four[i][scan4[j]];
        for (int i = 0; i < 2; i++)
            for (int j = 0; j < 64; j++)
                matrix.bScalingLists8x8[i][j] = q.eight_by_eight[i][scan8[j]];
        std::vector<BYTE> bytes;
        std::vector<DXVA_Slice_H264_Short> slices;
        for (size_t pos = 0; pos < n;) {
            if (n - pos < 5)
                return false;
            uint32_t size = uint32_t(data[pos]) << 24 | uint32_t(data[pos + 1]) << 16 |
                            uint32_t(data[pos + 2]) << 8 | data[pos + 3];
            pos += 4;
            if (!size || size > n - pos || ((data[pos] & 31) != 1 && (data[pos] & 31) != 5))
                return false;
            DXVA_Slice_H264_Short s{};
            s.BSNALunitDataLocation = UINT(bytes.size());
            s.SliceBytesInBuffer = size + 3;
            slices.push_back(s);
            bytes.insert(bytes.end(), {0, 0, 1});
            bytes.insert(bytes.end(), data + pos, data + pos + size);
            pos += size;
        }
        const auto pad = 128 - bytes.size() % 128;
        slices.back().SliceBytesInBuffer += UINT(pad);
        bytes.resize(bytes.size() + pad);
        auto frame = std::make_unique<Frame>();
        frame->gpu = gpu;
        frame->width = width;
        frame->height = height;
        frame->job = job;
        auto out = desc;
        out.ArraySize = 1;
        out.BindFlags = D3D11_BIND_SHADER_RESOURCE;
        if (!OK(gpu->device->CreateTexture2D(&out, nullptr, &frame->texture)))
            return false;
        if (!OK(gpu->submit->DecoderBeginFrame(decoder.Get(), views[slot].Get(), 0, nullptr)))
            return false;
        D3D11_VIDEO_DECODER_BUFFER_DESC b[4]{};
        bool sent =
            upload(b[0], D3D11_VIDEO_DECODER_BUFFER_PICTURE_PARAMETERS, &pic, sizeof pic) &&
            upload(b[1], D3D11_VIDEO_DECODER_BUFFER_INVERSE_QUANTIZATION_MATRIX, &matrix,
                   sizeof matrix) &&
            upload(b[2], D3D11_VIDEO_DECODER_BUFFER_SLICE_CONTROL, slices.data(),
                   slices.size() * sizeof(slices[0])) &&
            upload(b[3], D3D11_VIDEO_DECODER_BUFFER_BITSTREAM, bytes.data(), bytes.size()) &&
            OK(gpu->submit->SubmitDecoderBuffers(decoder.Get(), 4, b));
        if (!OK(gpu->submit->DecoderEndFrame(decoder.Get())) || !sent)
            return false;
        for (auto& id : owners)
            if (id == p.target)
                id = UINT32_MAX;
        owners[slot] = p.target;
        gpu->context->CopySubresourceRegion(frame->texture.Get(), 0, 0, 0, 0, buffer.Get(), slot,
                                            nullptr);
        // Order GPU plane writes before the existing asynchronous completion.
        // Unsupported sharing leaves CPU access to the NV12 snapshot available.
        if (share)
            for (UINT i = 0; i < 2; i++) {
                if (!gpu->extract(frame->texture.Get(), width, height, i, &frame->planes[i],
                                  &frame->handles[i])) {
                    share = false;
                    for (auto& handle : frame->handles)
                        if (handle) {
                            CloseHandle(handle);
                            handle = nullptr;
                        }
                    break;
                }
            }
        frame->event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
        if (!frame->event || !OK(gpu->timeline->EnqueueSetEvent(frame->event)))
            return false;
        auto wait = CreateThreadpoolWait(ready, frame.get(), nullptr);
        if (!wait)
            return false;
        HANDLE event = frame.release()->event;
        SetThreadpoolWait(wait, event, nullptr);
        return true;
    }
};
} // namespace
extern "C" uint64_t trames_video_caps() {
    static const uint64_t caps = []() -> uint64_t {
        try {
            Decoder d;
            return d.init(1280, 720) ? 1 | TRAMES_H264_PICTURE : 0;
        } catch (...) {
            return 0;
        }
    }();
    return caps;
}
extern "C" void* trames_video_decoder_new(UINT w, UINT h, UINT codec, const BYTE* preferred) {
    try {
        auto d = std::make_unique<Decoder>();
        if (codec)
            return nullptr;
        if (d->init(w, h, preferred))
            return d.release();
        // Keep independent video/readback available without a usable Vulkan adapter.
        if (!preferred)
            return nullptr;
        d = std::make_unique<Decoder>();
        return d->init(w, h) ? d.release() : nullptr;
    } catch (...) {
        return nullptr;
    }
}
extern "C" void trames_video_decoder_free(void* ptr) { delete static_cast<Decoder*>(ptr); }
extern "C" void trames_video_submit(void* ptr, const BYTE* cfg, size_t cn, const BYTE* mat,
                                    size_t mn, const BYTE* data, size_t n, void* owned, void* job) {
    bool accepted = false;
    if (cn == sizeof(TramesPicture) && mn == sizeof(TramesMatrix)) {
        TramesPicture p;
        TramesMatrix q;
        memcpy(&p, cfg, cn);
        memcpy(&q, mat, mn);
        try {
            accepted = static_cast<Decoder*>(ptr)->decode(p, q, data, n, job);
        } catch (...) {
        }
    }
    trames_video_free_bytes(owned);
    if (!accepted)
        trames_video_complete(job, -5, nullptr);
}
extern "C" void trames_video_submit_bitstream(void*, const BYTE*, size_t, const BYTE*, size_t,
                                              void* bytes, void* job) {
    trames_video_free_bytes(bytes);
    trames_video_complete(job, -95, nullptr);
}
extern "C" void trames_video_frame_size(Frame* f, UINT* size) {
    size[0] = f->width;
    size[1] = f->height;
}
extern "C" void trames_video_frame_free(Frame* f) { delete f; }
extern "C" HANDLE trames_video_frame_plane(Frame* f, UINT index, BYTE* luid) {
    if (index >= 2)
        return nullptr;
    memcpy(luid, &f->gpu->luid, 8);
    return f->handles[index];
}
extern "C" int trames_video_frame_copy(Frame* f, BYTE* dst, size_t len) {
    if (GetEnvironmentVariableA("TRAMES_VIDEO_TRACE", nullptr, 0))
        fprintf(stderr, "D3D11VA CPU readback\n");
    D3D11_TEXTURE2D_DESC desc{};
    f->texture->GetDesc(&desc);
    if (len != size_t(f->width) * f->height * 3 / 2)
        return -1;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    desc.BindFlags = 0;
    ComPtr<ID3D11Texture2D> staging;
    if (!OK(f->gpu->device->CreateTexture2D(&desc, nullptr, &staging)))
        return -1;
    auto& context = f->gpu->context;
    context->CopyResource(staging.Get(), f->texture.Get());
    D3D11_MAPPED_SUBRESOURCE map{};
    if (!OK(context->Map(staging.Get(), 0, D3D11_MAP_READ, 0, &map)))
        return -1;
    for (UINT y = 0; y < f->height * 3 / 2; y++) {
        UINT row = y < f->height ? y : y - f->height + desc.Height;
        memcpy(dst + size_t(y) * f->width,
               static_cast<BYTE*>(map.pData) + size_t(row) * map.RowPitch, f->width);
    }
    context->Unmap(staging.Get(), 0);
    return 0;
}
