#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <mfapi.h>
#include <mferror.h>
#include <mfidl.h>
#include <mfreadwrite.h>
#include <wincodec.h>
#include <wrl.h>

#include <algorithm>
#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

namespace {
using namespace Microsoft::WRL;
constexpr DWORD video = MF_SOURCE_READER_FIRST_VIDEO_STREAM;
constexpr UINT max_bytes = 512 * 1024;

void check(HRESULT result) {
    if (FAILED(result)) throw result;
}

struct Runtime {
    HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    HRESULT mf = SUCCEEDED(com) ? MFStartup(MF_VERSION) : com;
    ~Runtime() {
        if (SUCCEEDED(mf)) MFShutdown();
        if (SUCCEEDED(com)) CoUninitialize();
    }
};

std::string attribute(IMFActivate* device, REFGUID key) {
    LPWSTR value = nullptr;
    UINT32 length = 0;
    if (FAILED(device->GetAllocatedString(key, &value, &length))) return {};
    std::unique_ptr<void, decltype(&CoTaskMemFree)> owned(value, CoTaskMemFree);
    const int bytes = WideCharToMultiByte(CP_UTF8, 0, value, -1, nullptr, 0, nullptr, nullptr);
    if (!bytes) return {};
    std::string text(bytes, '\0');
    WideCharToMultiByte(CP_UTF8, 0, value, -1, text.data(), bytes, nullptr, nullptr);
    text.pop_back();
    return text;
}

struct Devices {
    IMFActivate** items = nullptr;
    UINT32 count = 0;
    ~Devices() {
        for (UINT32 i = 0; i < count; ++i) items[i]->Release();
        CoTaskMemFree(items);
    }

    template<typename Visit>
    void each(Visit visit) {
        ComPtr<IMFAttributes> filter;
        check(MFCreateAttributes(&filter, 1));
        check(filter->SetGUID(MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                              MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID));
        check(MFEnumDeviceSources(filter.Get(), &items, &count));
        for (UINT32 i = 0; i < count; ++i) {
            auto label = attribute(items[i], MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            auto id = attribute(items[i], MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
            if (id.empty() || label.empty() || _strnicmp(label.c_str(), "SpeakUp Camera", sizeof("SpeakUp Camera") - 1) == 0)
                continue;
            visit(items[i], id.c_str(), label.c_str());
        }
    }
};

// Only one read is outstanding. The callback has no pointer to Rust state,
// so a late completion during unplug or shutdown is harmless.
struct Completion final : RuntimeClass<RuntimeClassFlags<ClassicCom>, IMFSourceReaderCallback, FtmBase> {
    HANDLE ready = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    HRESULT status = E_FAIL;
    ComPtr<IMFSample> sample;
    ~Completion() { if (ready) CloseHandle(ready); }
    STDMETHODIMP OnReadSample(HRESULT result, DWORD, DWORD flags, LONGLONG, IMFSample* frame) override {
        status = result;
        if (SUCCEEDED(status) && (flags & (MF_SOURCE_READERF_ERROR |
                MF_SOURCE_READERF_ENDOFSTREAM | MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED)))
            status = MF_E_INVALIDMEDIATYPE;
        sample = frame;
        SetEvent(ready);
        return S_OK;
    }
    STDMETHODIMP OnEvent(DWORD, IMFMediaEvent*) override { return S_OK; }
    STDMETHODIMP OnFlush(DWORD) override { return S_OK; }
};

struct VideoFormat {
    UINT32 width = 0, height = 0;
    LONG stride = 0;
};

VideoFormat configure(IMFSourceReader* reader) {
    ComPtr<IMFMediaType> best;
    VideoFormat fmt;
    for (DWORD index = 0;; ++index) {
        ComPtr<IMFMediaType> type;
        HRESULT result = reader->GetNativeMediaType(video, index, &type);
        if (result == MF_E_NO_MORE_TYPES) break;
        check(result);
        UINT32 w, h;
        if (FAILED(MFGetAttributeSize(type.Get(), MF_MT_FRAME_SIZE, &w, &h)) ||
            std::max(w, h) > 1280 || std::min(w, h) > 720 || w * h <= fmt.width * fmt.height)
            continue;
        best = type;
        fmt = {w, h, 0};
    }
    if (!best) throw HRESULT(MF_E_INVALIDMEDIATYPE);
    check(reader->SetCurrentMediaType(video, nullptr, best.Get()));
    ComPtr<IMFMediaType> rgb;
    check(MFCreateMediaType(&rgb));
    check(rgb->SetGUID(MF_MT_MAJOR_TYPE, MFMediaType_Video));
    check(rgb->SetGUID(MF_MT_SUBTYPE, MFVideoFormat_RGB32));
    check(MFSetAttributeSize(rgb.Get(), MF_MT_FRAME_SIZE, fmt.width, fmt.height));
    check(reader->SetCurrentMediaType(video, nullptr, rgb.Get()));
    ComPtr<IMFMediaType> output;
    check(reader->GetCurrentMediaType(video, &output));
    fmt.stride = static_cast<LONG>(MFGetAttributeUINT32(output.Get(), MF_MT_DEFAULT_STRIDE,
                                                       0u - fmt.width * 4));
    return fmt;
}

// WIC's JPEG encoder expects packed top-down BGR. Media Foundation RGB
// buffers can be bottom-up and row padded.
void pixels(IMFSample* sample, VideoFormat fmt, BYTE* dest) {
    ComPtr<IMFMediaBuffer> buffer;
    check(sample->ConvertToContiguousBuffer(&buffer));
    ComPtr<IMF2DBuffer2> surface;
    BYTE *row, *start;
    DWORD length;
    LONG pitch = fmt.stride;
    if (SUCCEEDED(buffer.As(&surface))) {
        check(surface->Lock2DSize(MF2DBuffer_LockFlags_Read, &row, &pitch, &start, &length));
    } else {
        check(buffer->Lock(&start, nullptr, &length));
        row = start;
    }
    const auto step = static_cast<long long>(pitch);
    const auto delta = (fmt.height - 1) * step;
    const auto first = surface ? row - start : std::max(0LL, -delta);
    const auto last = first + delta;
    const bool valid = std::min(first, last) >= 0 && std::max(first, last) + fmt.width * 4 <= length;
    if (valid) {
        for (UINT32 y = 0; y < fmt.height; ++y) {
            const BYTE* src = start + (first + y * step);
            for (UINT32 x = 0; x < fmt.width; ++x, src += 4) {
                *dest++ = src[0];
                *dest++ = src[1];
                *dest++ = src[2];
            }
        }
    }
    check(surface ? surface->Unlock2D() : buffer->Unlock());
    if (!valid) throw HRESULT(MF_E_BUFFERTOOSMALL);
}

size_t encode(IWICImagingFactory* factory, VideoFormat fmt, BYTE* bgr, BYTE* out) {
    ComPtr<IWICStream> stream;
    check(factory->CreateStream(&stream));
    check(stream->InitializeFromMemory(out, max_bytes));
    ComPtr<IWICBitmapEncoder> encoder;
    check(factory->CreateEncoder(GUID_ContainerFormatJpeg, nullptr, &encoder));
    check(encoder->Initialize(stream.Get(), WICBitmapEncoderNoCache));
    ComPtr<IWICBitmapFrameEncode> frame;
    check(encoder->CreateNewFrame(&frame, nullptr));
    check(frame->Initialize(nullptr));
    check(frame->SetSize(fmt.width, fmt.height));
    WICPixelFormatGUID format = GUID_WICPixelFormat24bppBGR;
    check(frame->SetPixelFormat(&format));
    if (format != GUID_WICPixelFormat24bppBGR) throw HRESULT(WINCODEC_ERR_UNSUPPORTEDPIXELFORMAT);
    check(frame->WritePixels(fmt.height, fmt.width * 3, fmt.width * fmt.height * 3, bgr));
    check(frame->Commit());
    check(encoder->Commit());
    ULARGE_INTEGER end{};
    check(stream->Seek({}, STREAM_SEEK_CUR, &end));
    if (!end.QuadPart || end.QuadPart >= max_bytes) throw HRESULT(MF_E_BUFFERTOOSMALL);
    return static_cast<size_t>(end.QuadPart);
}

struct Source {
    ComPtr<IMFMediaSource> value;
    ~Source() { if (value) value->Shutdown(); }
};
} // namespace

extern "C" void speakup_cameras(void* ctx, void (*device)(void*, const char*, const char*)) {
    try {
        Runtime runtime;
        check(runtime.mf);
        Devices devices;
        devices.each([&](IMFActivate*, const char* id, const char* label) {
            device(ctx, id, label);
        });
    } catch (...) {
        // Listing is best effort, including on Windows N without media support.
    }
}

extern "C" int speakup_camera_run(const char* id, void* ctx,
    void (*jpeg)(void*, const unsigned char*, size_t), int (*stopped)(void*),
    char* error, size_t error_len) {
    try {
        Runtime runtime;
        check(runtime.mf);
        Devices devices;
        ComPtr<IMFActivate> selected;
        devices.each([&](IMFActivate* item, const char* key, const char*) {
            if (std::strcmp(id, key) == 0) selected = item;
        });
        if (stopped(ctx)) return 0;
        if (!selected) throw HRESULT(HRESULT_FROM_WIN32(ERROR_DEVICE_NOT_CONNECTED));
        Source source;
        check(selected->ActivateObject(IID_PPV_ARGS(&source.value)));
        auto completion = Make<Completion>();
        if (!completion || !completion->ready) throw HRESULT(E_OUTOFMEMORY);
        ComPtr<IMFAttributes> config;
        check(MFCreateAttributes(&config, 2));
        check(config->SetUnknown(MF_SOURCE_READER_ASYNC_CALLBACK,
                                 static_cast<IMFSourceReaderCallback*>(completion.Get())));
        check(config->SetUINT32(MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, TRUE));
        ComPtr<IMFSourceReader> reader;
        check(MFCreateSourceReaderFromMediaSource(source.value.Get(), config.Get(), &reader));
        const auto format = configure(reader.Get());
        ComPtr<IWICImagingFactory> factory;
        check(CoCreateInstance(CLSID_WICImagingFactory, nullptr, CLSCTX_INPROC_SERVER,
                               IID_PPV_ARGS(&factory)));
        std::vector<BYTE> bgr(format.width * format.height * 3), encoded(max_bytes);
        ULONGLONG last = GetTickCount64();
        ULONGLONG next = last;
        while (!stopped(ctx)) {
            completion->sample.Reset();
            check(reader->ReadSample(video, 0, nullptr, nullptr, nullptr, nullptr));
            for (;;) {
                if (stopped(ctx)) return 0;
                if (GetTickCount64() - last > 5000) throw HRESULT(HRESULT_FROM_WIN32(ERROR_TIMEOUT));
                DWORD wait = WaitForSingleObject(completion->ready, 30);
                if (wait == WAIT_OBJECT_0) break;
                if (wait != WAIT_TIMEOUT) throw HRESULT(E_FAIL);
            }
            check(completion->status);
            const auto now = GetTickCount64();
            if (!completion->sample || now < next) continue;
            pixels(completion->sample.Get(), format, bgr.data());
            completion->sample.Reset();
            size_t length = encode(factory.Get(), format, bgr.data(), encoded.data());
            if (!stopped(ctx)) jpeg(ctx, encoded.data(), length);
            last = now;
            next = now + 65;
        }
        return 0;
    } catch (HRESULT result) {
        const char* message = result == E_ACCESSDENIED
            ? "Allow desktop apps to access the camera in Windows camera privacy settings."
            : "Camera unavailable. Check the connection, close other camera apps and refresh cameras.";
        std::snprintf(error, error_len, "%s (0x%08lx)", message, static_cast<unsigned long>(result));
    } catch (...) {
        std::snprintf(error, error_len, "Camera capture failed.");
    }
    return stopped(ctx) ? 0 : 1;
}
