// SPDX-License-Identifier: GPL-3.0-or-later
// Android gralloc targets share one NT resource across independent VkDevices.
#include <d3d11_1.h>
#include <dxgi1_6.h>
#include <wrl/client.h>
#include <memory>
#include <mutex>
#include <new>
#include <cstdint>
using Microsoft::WRL::ComPtr;

struct Adapter {
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> context;
    std::mutex transfer;
    LUID luid{};
};

static std::shared_ptr<Adapter> adapter(const uint8_t *requested) {
    static std::mutex init;
    static std::weak_ptr<Adapter> current;
    std::lock_guard<std::mutex> guard(init);
    auto a = current.lock();
    if (a && (!requested || !memcmp(requested, &a->luid, sizeof(LUID)))) return a;
    ComPtr<IDXGIFactory6> factory;
    if (FAILED(CreateDXGIFactory1(IID_PPV_ARGS(&factory)))) return {};
    for (UINT i = 0;; ++i) {
        ComPtr<IDXGIAdapter1> gpu;
        if (FAILED(factory->EnumAdapterByGpuPreference(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
                                                      IID_PPV_ARGS(&gpu)))) return {};
        DXGI_ADAPTER_DESC1 desc{};
        if (FAILED(gpu->GetDesc1(&desc)) || (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) ||
            (requested && memcmp(requested, &desc.AdapterLuid, sizeof(LUID)))) continue;
        a = std::make_shared<Adapter>();
        if (FAILED(D3D11CreateDevice(gpu.Get(), D3D_DRIVER_TYPE_UNKNOWN, nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, nullptr, 0, D3D11_SDK_VERSION,
            &a->device, nullptr, &a->context))) continue;
        a->luid = desc.AdapterLuid;
        current = a;
        return a;
    }
}
struct Plane {
    std::shared_ptr<Adapter> gpu;
    ComPtr<ID3D11Texture2D> texture, staging;
    HANDLE handle = nullptr;
    ~Plane() { if (handle) CloseHandle(handle); }
};
extern "C" void trames_plane_free(Plane *p) { delete p; }
extern "C" Plane *trames_plane_create(const uint8_t *luid, UINT width, UINT height,
    UINT format, UINT pitch, const void *initial, HANDLE *handle, LUID *actual) noexcept {
    try {
        auto p = std::make_unique<Plane>();
        p->gpu = adapter(luid);
        if (!p->gpu) return nullptr;
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = width; desc.Height = height;
        desc.MipLevels = desc.ArraySize = desc.SampleDesc.Count = 1;
        desc.Format = format == 37 ? DXGI_FORMAT_R8G8B8A8_UNORM : DXGI_FORMAT_B8G8R8A8_UNORM;
        desc.BindFlags = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        desc.MiscFlags = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED;
        D3D11_SUBRESOURCE_DATA data{initial, pitch, 0};
        ComPtr<IDXGIResource1> resource;
        if (FAILED(p->gpu->device->CreateTexture2D(&desc, initial ? &data : nullptr, &p->texture)) ||
            FAILED(p->texture.As(&resource)) ||
            FAILED(resource->CreateSharedHandle(nullptr, DXGI_SHARED_RESOURCE_READ |
                DXGI_SHARED_RESOURCE_WRITE, nullptr, &p->handle))) return nullptr;
        *handle = p->handle;
        *actual = p->gpu->luid;
        return p.release();
    } catch (...) { return nullptr; }
}
// The caller supplies complete consecutive rows, including CPU stride padding.
extern "C" bool trames_plane_rows(Plane *p, UINT y, UINT rows, UINT pitch,
                                   uint8_t *data, bool write) {
    D3D11_TEXTURE2D_DESC d{};
    p->texture->GetDesc(&d);
    if (y > d.Height || rows > d.Height - y || pitch < d.Width * 4) return false;
    auto *ctx = p->gpu->context.Get();
    D3D11_BOX box{0,y,0,d.Width,y+rows,1};
    std::lock_guard<std::mutex> guard(p->gpu->transfer);
    if (write) {
        ctx->UpdateSubresource(p->texture.Get(), 0, &box, data, pitch, 0);
        ctx->Flush();
        return true;
    }
    if (!p->staging) {
        d.BindFlags = d.MiscFlags = 0;
        d.Usage = D3D11_USAGE_STAGING;
        d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
        if (FAILED(p->gpu->device->CreateTexture2D(&d, nullptr, &p->staging))) return false;
    }
    ctx->CopySubresourceRegion(p->staging.Get(), 0, 0, 0, 0, p->texture.Get(), 0, &box);
    D3D11_MAPPED_SUBRESOURCE m{};
    if (FAILED(ctx->Map(p->staging.Get(), 0, D3D11_MAP_READ, 0, &m))) return false;
    for (size_t i=0; i<rows; ++i)
        memcpy(data + i*pitch, static_cast<uint8_t*>(m.pData) + i*m.RowPitch, d.Width*4);
    ctx->Unmap(p->staging.Get(), 0);
    return true;
}
