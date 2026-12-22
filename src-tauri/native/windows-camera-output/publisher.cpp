#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <mfapi.h>
#include <mfidl.h>
#include <wincodec.h>
#include <wrl/client.h>
#include <algorithm>
#include <cstdio>
#include <memory>
#include <vector>
#include "channel.h"

namespace {
using namespace speakup;
using Microsoft::WRL::ComPtr;

void check(HRESULT value) {
    if (FAILED(value)) throw value;
}

struct Runtime {
    HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    HRESULT mf = SUCCEEDED(com) || com == RPC_E_CHANGED_MODE ? MFStartup(MF_VERSION) : com;
    ~Runtime() {
        if (SUCCEEDED(mf)) MFShutdown();
        if (SUCCEEDED(com)) CoUninitialize();
    }
};

GUID installedChannel() {
    GUID id{};
    DWORD size = sizeof(id);
    if (RegGetValueW(HKEY_CURRENT_USER, settings, L"Channel", RRF_RT_REG_BINARY,
            nullptr, &id, &size) != ERROR_SUCCESS || size != sizeof(id) || id == GUID_NULL)
        throw HRESULT_FROM_WIN32(ERROR_NOT_FOUND);
    return id;
}

struct Devices {
    IMFActivate** entries = nullptr;
    UINT32 count = 0;
    ~Devices() {
        for (UINT32 i = 0; i < count; ++i) entries[i]->Release();
        CoTaskMemFree(entries);
    }
};

bool registeredDevice() {
    installedChannel();
    wchar_t path[MAX_PATH]{};
    DWORD size = sizeof(path);
    if (RegGetValueW(HKEY_LOCAL_MACHINE, registration, nullptr, RRF_RT_REG_SZ,
            nullptr, path, &size) != ERROR_SUCCESS || GetFileAttributesW(path) == INVALID_FILE_ATTRIBUTES)
        return false;

    ComPtr<IMFAttributes> attributes;
    check(MFCreateAttributes(&attributes, 1));
    check(attributes->SetGUID(MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID));
    Devices devices;
    check(MFEnumDeviceSources(attributes.Get(), &devices.entries, &devices.count));
    for (UINT32 i = 0; i < devices.count; ++i) {
        wchar_t friendly[256]{};
        if (SUCCEEDED(devices.entries[i]->GetString(MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                friendly, ARRAYSIZE(friendly), nullptr)) && wcsncmp(friendly, name, wcslen(name)) == 0)
            return true;
    }
    return false;
}

// One producer across processes and interactive sessions. The last handle
// disappears automatically on process exit, even after an unclean shutdown.
struct WriterLock {
    HANDLE handle = nullptr;
    WriterLock() = default;
    WriterLock(const WriterLock&) = delete;
    WriterLock& operator=(const WriterLock&) = delete;
    ~WriterLock() { if (handle) CloseHandle(handle); }

    void acquire(const std::wstring& channel) {
        const auto mutexName = channel + L"-writer";
        handle = CreateMutexW(nullptr, FALSE, mutexName.c_str());
        if (!handle || GetLastError() == ERROR_ALREADY_EXISTS)
            throw HRESULT_FROM_WIN32(ERROR_BUSY);
    }
};

struct Publisher {
    Runtime runtime;
    ComPtr<IWICImagingFactory> factory;
    std::wstring channel;
    WriterLock writer;
    Mapping mapping;
    std::vector<BYTE> rgb, nv12;

    Publisher() {
        check(runtime.mf);
        check(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
            IID_PPV_ARGS(&factory)));
        rgb.resize(width * (height + 1) * 4); // Allow a full final stride after a centred offset.
        nv12.resize(width * rows);
    }

    void connect() {
        if (!registeredDevice()) throw HRESULT_FROM_WIN32(ERROR_NOT_FOUND);
        channel = mappingName(installedChannel());
        writer.acquire(channel);
    }

    void decode(const BYTE* jpeg, size_t len) {
        if (!jpeg || len < 4 || len > 512 * 1024 || jpeg[0] != 0xff || jpeg[1] != 0xd8)
            throw E_INVALIDARG;
        ComPtr<IWICStream> stream;
        check(factory->CreateStream(&stream));
        check(stream->InitializeFromMemory(const_cast<BYTE*>(jpeg), static_cast<DWORD>(len)));
        ComPtr<IWICBitmapDecoder> decoder;
        check(CoCreateInstance(CLSID_WICJpegDecoder, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&decoder)));
        check(decoder->Initialize(stream.Get(), WICDecodeMetadataCacheOnDemand));
        ComPtr<IWICBitmapFrameDecode> image;
        check(decoder->GetFrame(0, &image));
        UINT w, h;
        check(image->GetSize(&w, &h));
        if (!w || !h || w > 4096 || h > 4096 || w * h > 4096 * 2160) throw E_INVALIDARG;

        const double scale = std::min(double(width) / w, double(height) / h);
        w = std::max(1u, UINT(w * scale + 0.5));
        h = std::max(1u, UINT(h * scale + 0.5));
        ComPtr<IWICBitmapScaler> scaler;
        check(factory->CreateBitmapScaler(&scaler));
        check(scaler->Initialize(image.Get(), w, h, WICBitmapInterpolationModeLinear));
        ComPtr<IWICFormatConverter> converter;
        check(factory->CreateFormatConverter(&converter));
        check(converter->Initialize(scaler.Get(), GUID_WICPixelFormat32bppBGR, WICBitmapDitherTypeNone,
            nullptr, 0, WICBitmapPaletteTypeCustom));
        const UINT offset = ((height - h) / 2 * width + (width - w) / 2) * 4;
        std::fill(rgb.begin(), rgb.end(), 0);
        check(converter->CopyPixels(nullptr, width * 4, UINT(rgb.size()) - offset, rgb.data() + offset));

        // Limited-range BT.601, interleaved chroma at half resolution.
        for (UINT y = 0; y < height; ++y) {
            for (UINT x = 0; x < width; ++x) {
                const UINT i = y * width + x;
                const int b = rgb[4*i], g = rgb[4*i+1], r = rgb[4*i+2];
                nv12[i] = BYTE(((66*r + 129*g + 25*b + 128) >> 8) + 16);
                if (((x | y) & 1) == 0) {
                    const UINT uv = width * (height + y/2) + x;
                    nv12[uv] = BYTE(((-38*r - 74*g + 112*b + 128) >> 8) + 128);
                    nv12[uv+1] = BYTE(((112*r - 94*g - 18*b + 128) >> 8) + 128);
                }
            }
        }
    }

    void publish(bool live) {
        auto* f = mapping.frame;
        if (!f) return;
        // Resume even after a previous producer died mid-write.
        LONG sequence = InterlockedOr(&f->sequence, 1);
        if (live) memcpy(f->pixels, nv12.data(), nv12.size());
        else SecureZeroMemory(f->pixels, sizeof(f->pixels));
        InterlockedExchange64(&f->timestamp, live ? LONG64(GetTickCount64()) : 0);
        InterlockedExchange(&f->sequence, LONG((DWORD(sequence) | 1u) + 1u));
    }

    ~Publisher() { publish(false); }
};
}

extern "C" int speakup_webcam_ready() {
    try {
        Runtime runtime;
        return SUCCEEDED(runtime.mf) && registeredDevice();
    } catch (...) { return 0; }
}

extern "C" void* speakup_webcam_open(char* error, size_t len) {
    try {
        auto publisher = std::make_unique<Publisher>();
        publisher->connect();
        return publisher.release();
    } catch (HRESULT hr) {
        if (error && len) std::snprintf(error, len, "%s", hr == HRESULT_FROM_WIN32(ERROR_BUSY)
            ? "Another SpeakUp instance is already using this camera."
            : "Install or repair SpeakUp Camera in settings.");
        return nullptr;
    } catch (...) {
        if (error && len) std::snprintf(error, len, "Install or repair SpeakUp Camera in settings.");
        return nullptr;
    }
}

extern "C" int speakup_webcam_write(void* ctx, const unsigned char* jpeg, size_t len) {
    if (!ctx) return -1;
    auto& p = *static_cast<Publisher*>(ctx);
    try {
        if (!p.mapping.frame) {
            HANDLE handle = OpenFileMappingW(FILE_MAP_WRITE | READ_CONTROL, FALSE, p.channel.c_str());
            if (!handle && GetLastError() == ERROR_FILE_NOT_FOUND) return 0; // No consumer yet.
            if (!p.mapping.attach(handle)) return -1;
        }
        p.decode(jpeg, len);
        p.publish(true);
        return 0;
    } catch (...) {
        p.publish(false);
        return -1;
    }
}

extern "C" void speakup_webcam_close(void* ctx) {
    delete static_cast<Publisher*>(ctx);
}
