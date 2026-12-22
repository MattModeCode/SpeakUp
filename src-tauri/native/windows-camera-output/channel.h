#pragma once

#include <windows.h>
#include <aclapi.h>
#include <bcrypt.h>
#pragma comment(lib, "bcrypt.lib")
#include <sddl.h>
#include <string>

namespace speakup {
constexpr wchar_t source[] = L"{9A582752-6BA2-47CC-82DB-44F72D95B28D}";
constexpr wchar_t name[] = L"SpeakUp Camera";
constexpr wchar_t settings[] = L"Software\\SpeakUp\\Camera";
constexpr wchar_t registration[] =
    L"Software\\Classes\\CLSID\\{9A582752-6BA2-47CC-82DB-44F72D95B28D}\\InprocServer32";
constexpr GUID ownerKey = {0xec7cacc6,0xa17a,0x455e,{0x89,0x0a,0x40,0x0f,0xbc,0x74,0xfa,0x52}};
constexpr GUID channelKey = {0x5b579f82,0x6074,0x4fe8,{0xbb,0x74,0x4b,0xfd,0x03,0xa2,0x4c,0x49}};
constexpr UINT width = 1280, height = 720, rows = height * 3 / 2;

// One NV12 frame, no pointers or user-controlled lengths cross into Frame Server.
struct Frame {
    volatile LONG sequence;
    volatile LONG64 timestamp;
    BYTE pixels[width * rows];
};

// The random registration ID is a capability stored in HKCU and the
// current-user camera's activation attributes. Global object names can be
// enumerated by other accounts, so never embed that capability in a name.
inline std::wstring mappingName(GUID id) {
    BYTE digest[32]{};
    if (id == GUID_NULL || BCryptHash(BCRYPT_SHA256_ALG_HANDLE, nullptr, 0,
            reinterpret_cast<PUCHAR>(&id), sizeof(id), digest, sizeof(digest)) < 0)
        throw E_FAIL;
    std::wstring result = L"Global\\SpeakUpCamera-v2-";
    constexpr wchar_t hex[] = L"0123456789abcdef";
    for (BYTE b : digest) {
        result += hex[b >> 4];
        result += hex[b & 15];
    }
    return result;
}

struct Mapping {
    HANDLE handle = nullptr;
    Frame* frame = nullptr;
    Mapping() = default;
    Mapping(const Mapping&) = delete;
    Mapping& operator=(const Mapping&) = delete;
    ~Mapping() {
        if (frame) UnmapViewOfFile(frame);
        if (handle) CloseHandle(handle);
    }

    // Reconnect only to a section already granted to this publisher SID.
    static bool grantsPublisher(PACL acl, PSID user) {
        if (!acl) return false;
        for (DWORD i = 0; i < acl->AceCount; ++i) {
            void* raw = nullptr;
            if (!GetAce(acl, i, &raw)) return false;
            auto* ace = static_cast<ACCESS_ALLOWED_ACE*>(raw);
            if (ace->Header.AceType == ACCESS_ALLOWED_ACE_TYPE &&
                (ace->Mask & SECTION_MAP_WRITE) && EqualSid(&ace->SidStart, user)) return true;
        }
        return false;
    }

    bool attach(HANDLE section, PSID user = nullptr) {
        if (!section) return false;
        PSID owner = nullptr;
        PACL acl = nullptr;
        PSECURITY_DESCRIPTOR descriptor = nullptr;
        if (GetSecurityInfo(section, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &owner, nullptr, &acl, nullptr, &descriptor) == ERROR_SUCCESS) {
            if (owner && (!user || grantsPublisher(acl, user)) &&
                (IsWellKnownSid(owner, WinLocalServiceSid) ||
                          IsWellKnownSid(owner, WinLocalSystemSid))) {
                frame = static_cast<Frame*>(MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, sizeof(Frame)));
            }
            LocalFree(descriptor);
        }
        if (!frame) CloseHandle(section);
        else handle = section;
        return frame != nullptr;
    }
};

// Copy a stable frame into a client's pitched NV12 buffer, or blank stale video.
inline HRESULT render(Frame* frame, BYTE* out, LONG pitch) {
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
}
