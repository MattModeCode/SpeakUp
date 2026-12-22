#pragma once
#include "channel.h"
#pragma comment(lib, "advapi32.lib")

// Called by the Media Foundation stream on the Frame Server side. No JPEG
// decoding, camera capture, networking or file input in the service.
class SimpleFrameGenerator {
    speakup::Mapping channel;
    ULONGLONG previous = 0;
public:
    HRESULT Connect(IMFAttributes* activation) noexcept try {
        wchar_t sid[192]{};
        GUID id{};
        RETURN_IF_FAILED(activation->GetString(speakup::ownerKey, sid, ARRAYSIZE(sid), nullptr));
        RETURN_IF_FAILED(activation->GetGUID(speakup::channelKey, &id));
        // Validate and canonicalize the SID before including it in an ACL.
        PSID binary = nullptr;
        RETURN_LAST_ERROR_IF(!ConvertStringSidToSidW(sid, &binary));
        auto freeSid = wil::scope_exit([&] { LocalFree(binary); });
        LPWSTR canonical = nullptr;
        RETURN_LAST_ERROR_IF(!ConvertSidToStringSidW(binary, &canonical));
        auto freeString = wil::scope_exit([&] { LocalFree(canonical); });
        std::wstring acl = L"D:P(A;;GA;;;SY)(A;;GA;;;LS)(A;;0x00020006;;;";
        acl += canonical;
        acl += L")S:(ML;;NW;;;ME)";
        PSECURITY_DESCRIPTOR descriptor = nullptr;
        RETURN_LAST_ERROR_IF(!ConvertStringSecurityDescriptorToSecurityDescriptorW(
            acl.c_str(), SDDL_REVISION_1, &descriptor, nullptr));
        auto freeDescriptor = wil::scope_exit([&] { LocalFree(descriptor); });
        SECURITY_ATTRIBUTES access{sizeof(access), descriptor, FALSE};
        auto objectName = speakup::mappingName(id);
        HANDLE section = CreateFileMappingW(INVALID_HANDLE_VALUE, &access, PAGE_READWRITE,
            0, sizeof(speakup::Frame), objectName.c_str());
        RETURN_LAST_ERROR_IF(!section);
        return channel.attach(section, binary) ? S_OK : E_ACCESSDENIED;
    } catch (...) { return E_FAIL; }

    HRESULT Initialize(IMFMediaType* type) {
        GUID subtype{};
        UINT w, h;
        RETURN_IF_FAILED(type->GetGUID(MF_MT_SUBTYPE, &subtype));
        RETURN_IF_FAILED(MFGetAttributeSize(type, MF_MT_FRAME_SIZE, &w, &h));
        return subtype == MFVideoFormat_NV12 && w == speakup::width && h == speakup::height
            ? S_OK : MF_E_INVALIDMEDIATYPE;
    }

    HRESULT CreateFrame(BYTE* out, DWORD length, LONG pitch, ULONG) {
        using namespace speakup;
        if (!out || pitch < LONG(width) || UINT(pitch) > length / rows) return E_INVALIDARG;
        const ULONGLONG now = GetTickCount64();
        if (now < previous + 33) Sleep(DWORD(previous + 33 - now));
        previous = GetTickCount64();

        auto* frame = channel.frame;
        for (int attempt = 0; frame && attempt < 2; ++attempt) {
            LONG seq = InterlockedCompareExchange(&frame->sequence, 0, 0);
            ULONGLONG stamp = InterlockedCompareExchange64(&frame->timestamp, 0, 0);
            if ((seq & 1) || !stamp || GetTickCount64() - stamp > 1000) break;
            for (UINT r = 0; r < rows; ++r)
                memcpy(out + r * pitch, frame->pixels + r * width, width);
            if (seq == InterlockedCompareExchange(&frame->sequence, 0, 0)) return S_OK;
        }
        memset(out, 16, pitch * height);
        memset(out + pitch * height, 128, pitch * (rows - height));
        return S_OK;
    }
};
