// Build as a standalone executable so the test can use the internal publisher.
#include "publisher.cpp"
#include <mfreadwrite.h>
#include <cstring>
#include <fstream>
#include <iterator>

namespace {
constexpr LONG pitch = width + 32;

struct Centre {
    int y, u, v;
    Centre(const BYTE* nv12, LONG stride) {
        const BYTE* uv = nv12 + stride * (height + height / 4) + width / 2;
        y = nv12[stride * (height / 2) + width / 2];
        u = uv[0];
        v = uv[1];
    }
    bool is(bool red) const {
        return red ? (y >= 77 && y <= 87 && u >= 85 && u <= 95 && v >= 235 && v <= 245)
                   : (y == 16 && u == 128 && v == 128);
    }
};

bool expectFrame(Frame* frame, const char* phase, bool red) {
    std::vector<BYTE> client(pitch * rows, 0xff);
    check(render(frame, client.data(), pitch));
    const Centre c(client.data(), pitch);
    if (c.is(red)) return true;
    std::fprintf(stderr, "%s: unexpected centre YUV (%d, %d, %d)\n", phase, c.y, c.u, c.v);
    return false;
}

// Open the registered camera through Frame Server, as a calling app does.
ComPtr<IMFSourceReader> openInstalled() {
    ComPtr<IMFAttributes> filter;
    check(MFCreateAttributes(&filter, 1));
    check(filter->SetGUID(MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID));
    Devices devices;
    check(MFEnumDeviceSources(filter.Get(), &devices.entries, &devices.count));
    for (UINT32 i = 0; i < devices.count; ++i) {
        wchar_t friendly[256]{};
        devices.entries[i]->GetString(MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, friendly, ARRAYSIZE(friendly), nullptr);
        if (wcsncmp(friendly, name, wcslen(name))) continue;
        ComPtr<IMFMediaSource> media;
        check(devices.entries[i]->ActivateObject(IID_PPV_ARGS(&media)));
        ComPtr<IMFSourceReader> reader;
        check(MFCreateSourceReaderFromMediaSource(media.Get(), nullptr, &reader));
        return reader;
    }
    throw HRESULT_FROM_WIN32(ERROR_NOT_FOUND);
}

bool readUntil(IMFSourceReader* reader, void* writer, const std::vector<BYTE>& jpeg, bool red) {
    Centre last(std::vector<BYTE>(width * rows).data(), width);
    for (const auto end = GetTickCount64() + 10000; GetTickCount64() < end;) {
        if (writer && speakup_webcam_write(writer, jpeg.data(), jpeg.size())) {
            std::fprintf(stderr, "Installed camera rejected a frame\n");
            return false;
        }
        DWORD flags = 0;
        ComPtr<IMFSample> sample;
        check(reader->ReadSample(DWORD(MF_SOURCE_READER_FIRST_VIDEO_STREAM), 0, nullptr, &flags, nullptr, &sample));
        if (flags & (MF_SOURCE_READERF_ERROR | MF_SOURCE_READERF_ENDOFSTREAM)) throw E_FAIL;
        if (!sample) continue;
        ComPtr<IMFMediaBuffer> buffer;
        check(sample->ConvertToContiguousBuffer(&buffer));
        BYTE* data = nullptr;
        DWORD length = 0;
        check(buffer->Lock(&data, nullptr, &length));
        if (length >= width * rows) last = Centre(data, width);
        check(buffer->Unlock());
        if (length < width * rows) throw E_UNEXPECTED;
        if (last.is(red)) return true;
    }
    std::fprintf(stderr, "Installed camera never turned %s. Last centre YUV (%d, %d, %d)\n",
        red ? "red" : "black", last.y, last.u, last.v);
    return false;
}

bool testInstalled(const std::vector<BYTE>& jpeg) {
    Runtime runtime;
    check(runtime.mf);
    char error[256]{};
    std::unique_ptr<void, decltype(&speakup_webcam_close)> writer(
        speakup_webcam_open(error, sizeof(error)), speakup_webcam_close);
    if (!writer) {
        std::fprintf(stderr, "Installed camera is not ready: %s\n", error);
        return false;
    }
    auto reader = openInstalled();
    if (!readUntil(reader.Get(), writer.get(), jpeg, true)) return false;
    writer.reset();
    return readUntil(reader.Get(), nullptr, jpeg, false);
}
}

int main(int argc, char** argv) try {
    const bool live = argc == 3 && !std::strcmp(argv[2], "installed");
    if (argc != 2 && !live) return 2;
    std::ifstream file(argv[1], std::ios::binary);
    std::vector<BYTE> jpeg(std::istreambuf_iterator<char>{file}, {});
    if (jpeg.empty()) {
        std::fprintf(stderr, "Cannot read JPEG fixture\n");
        return 2;
    }

    if (live) return testInstalled(jpeg) ? 0 : 1;

    // Anonymous section with independent producer and consumer views.
    Mapping reader;
    {
        Publisher writer;
        reader.handle = CreateFileMappingW(INVALID_HANDLE_VALUE, nullptr, PAGE_READWRITE,
            0, sizeof(Frame), nullptr);
        if (!reader.handle) throw HRESULT_FROM_WIN32(GetLastError());
        for (Mapping* view : {&reader, &writer.mapping}) {
            view->frame = static_cast<Frame*>(MapViewOfFile(reader.handle, FILE_MAP_WRITE,
                0, 0, sizeof(Frame)));
            if (!view->frame) throw HRESULT_FROM_WIN32(GetLastError());
        }
        if (speakup_webcam_write(&writer, jpeg.data(), jpeg.size()) != 0) {
            std::fprintf(stderr, "Receiver rejected JPEG\n");
            return 1;
        }
        if (!expectFrame(reader.frame, "live", true)) return 1;
        InterlockedExchange64(&reader.frame->timestamp, LONG64(GetTickCount64()) - 1001);
        if (!expectFrame(reader.frame, "stalled", false)) return 1;
        writer.publish(true);
        if (!expectFrame(reader.frame, "resumed", true)) return 1;
    }
    return expectFrame(reader.frame, "stopped", false) ? 0 : 1;
} catch (HRESULT hr) {
    std::fprintf(stderr, "Receiver failed with HRESULT 0x%08lx\n", static_cast<unsigned long>(hr));
    return 1;
}
