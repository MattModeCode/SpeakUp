#include <windows.h>
#include <shlobj.h>
#include <shellapi.h>
#include <mfapi.h>
#include <mfidl.h>
#include <mfvirtualcamera.h>
#include <wrl/client.h>
#include <vector>
#include "channel.h"

namespace {
using namespace speakup;
using Microsoft::WRL::ComPtr;

void check(HRESULT hr) { if (FAILED(hr)) throw hr; }
void win(BOOL ok) { if (!ok) throw HRESULT_FROM_WIN32(GetLastError()); }
void reg(LSTATUS result) { if (result != ERROR_SUCCESS) throw HRESULT_FROM_WIN32(result); }

struct Payload {
    HRSRC info = FindResourceW(nullptr, MAKEINTRESOURCEW(101), RT_RCDATA);
    DWORD size = SizeofResource(nullptr, info);
    const void* data = LockResource(LoadResource(nullptr, info));
    Payload() { if (!data || !size) throw E_FAIL; }
};

std::wstring installDirectory() {
    PWSTR path = nullptr;
    check(SHGetKnownFolderPath(FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, nullptr, &path));
    std::wstring dir(path);
    CoTaskMemFree(path);
    return dir + L"\\SpeakUp Camera";
}

bool matches(const std::wstring& dll, const Payload& image) {
    HANDLE file = CreateFileW(dll.c_str(), GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT, nullptr);
    if (file == INVALID_HANDLE_VALUE) return false;
    std::vector<BYTE> bytes(image.size);
    DWORD read = 0;
    LARGE_INTEGER length{};
    bool same = GetFileSizeEx(file, &length) && length.QuadPart == image.size &&
        ReadFile(file, bytes.data(), image.size, &read, nullptr) && read == image.size &&
        memcmp(bytes.data(), image.data, image.size) == 0;
    CloseHandle(file);
    return same;
}

void registerServer(bool remove) {
    // Only fixed destinations and the payload embedded in this executable are
    // used under elevation. Never load or register a DLL from the caller's path.
    const auto dir = installDirectory();
    const auto dll = dir + L"\\SpeakUpCamera.dll";
    if (!remove && !CreateDirectoryW(dir.c_str(), nullptr) && GetLastError() != ERROR_ALREADY_EXISTS)
        throw HRESULT_FROM_WIN32(GetLastError());
    DWORD attrs = GetFileAttributesW(dir.c_str());
    if (attrs == INVALID_FILE_ATTRIBUTES || !(attrs & FILE_ATTRIBUTE_DIRECTORY) ||
        attrs & FILE_ATTRIBUTE_REPARSE_POINT) throw E_ACCESSDENIED;
    if (remove) {
        // Either may already be gone if an earlier removal was interrupted.
        LSTATUS removed = RegDeleteKeyW(HKEY_LOCAL_MACHINE, registration);
        if (removed != ERROR_FILE_NOT_FOUND) reg(removed);
        win(DeleteFileW(dll.c_str()) || GetLastError() == ERROR_FILE_NOT_FOUND);
        RemoveDirectoryW(dir.c_str());
        return;
    }

    Payload image;
    if (!matches(dll, image)) {
        auto staging = dll + L".new";
        DeleteFileW(staging.c_str()); // Left behind by an interrupted setup.
        HANDLE file = CreateFileW(staging.c_str(), GENERIC_WRITE, 0, nullptr, CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL, nullptr);
        win(file != INVALID_HANDLE_VALUE);
        DWORD written = 0;
        BOOL ok = WriteFile(file, image.data, image.size, &written, nullptr);
        CloseHandle(file);
        if (!ok || written != image.size ||
            !MoveFileExW(staging.c_str(), dll.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)) {
            DeleteFileW(staging.c_str());
            throw E_FAIL;
        }
    }
    reg(RegSetKeyValueW(HKEY_LOCAL_MACHINE, registration, L"ThreadingModel", REG_SZ, L"Both", sizeof(L"Both")));
    reg(RegSetKeyValueW(HKEY_LOCAL_MACHINE, registration, nullptr, REG_SZ, dll.c_str(),
        DWORD((dll.size() + 1) * sizeof(wchar_t))));
}

void ensureServer() {
    auto dll = installDirectory() + L"\\SpeakUpCamera.dll";
    wchar_t path[MAX_PATH]{}, threading[16]{};
    DWORD size = sizeof(path), modelSize = sizeof(threading);
    if (RegGetValueW(HKEY_LOCAL_MACHINE, registration, nullptr, RRF_RT_REG_SZ, nullptr, path, &size) == 0 &&
        RegGetValueW(HKEY_LOCAL_MACHINE, registration, L"ThreadingModel", RRF_RT_REG_SZ, nullptr, threading, &modelSize) == 0 &&
        !wcscmp(threading, L"Both") && dll == path && matches(dll, Payload{})) return;

    wchar_t exe[32768]{};
    DWORD n = GetModuleFileNameW(nullptr, exe, ARRAYSIZE(exe));
    if (!n || n >= ARRAYSIZE(exe)) throw E_FAIL;
    SHELLEXECUTEINFOW launch{sizeof(launch)};
    launch.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
    launch.lpVerb = L"runas";
    launch.lpFile = exe;
    launch.lpParameters = L"register-server";
    launch.nShow = SW_HIDE;
    win(ShellExecuteExW(&launch));
    DWORD status = 1;
    WaitForSingleObject(launch.hProcess, INFINITE);
    GetExitCodeProcess(launch.hProcess, &status);
    CloseHandle(launch.hProcess);
    if (status) throw HRESULT(status);
}

std::wstring currentSid() {
    HANDLE token = nullptr;
    win(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token));
    alignas(TOKEN_USER) BYTE buffer[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE]{};
    DWORD used;
    BOOL ok = GetTokenInformation(token, TokenUser, buffer, sizeof(buffer), &used);
    CloseHandle(token);
    win(ok);
    LPWSTR sid = nullptr;
    win(ConvertSidToStringSidW(reinterpret_cast<TOKEN_USER*>(buffer)->User.Sid, &sid));
    std::wstring value(sid);
    LocalFree(sid);
    return value;
}

ComPtr<IMFVirtualCamera> openCamera() {
    ComPtr<IMFVirtualCamera> camera;
    check(MFCreateVirtualCamera(MFVirtualCameraType_SoftwareCameraSource,
        MFVirtualCameraLifetime_System, MFVirtualCameraAccess_CurrentUser,
        name, source, nullptr, 0, &camera));
    return camera;
}

void configure(bool install) {
    auto camera = openCamera();
    if (install) {
        // Start reopens an existing camera with its old channel. Remove it so a
        // repair always registers the channel saved below. Fails if none exists.
        camera->Remove();
        camera->Shutdown();
        camera = openCamera();
        GUID channel{};
        DWORD size = sizeof(channel);
        if (RegGetValueW(HKEY_CURRENT_USER, settings, L"Channel", RRF_RT_REG_BINARY,
                nullptr, &channel, &size) != ERROR_SUCCESS || size != sizeof(channel) || channel == GUID_NULL)
            check(CoCreateGuid(&channel));
        // Save first. A retry after an interrupted setup then reuses this channel.
        reg(RegSetKeyValueW(HKEY_CURRENT_USER, settings, L"Channel", REG_BINARY, &channel, sizeof(channel)));
        check(camera->SetString(ownerKey, currentSid().c_str()));
        check(camera->SetGUID(channelKey, channel));
        check(camera->Start(nullptr));
    } else {
        check(camera->Remove());
        RegDeleteKeyValueW(HKEY_CURRENT_USER, settings, L"Channel");
    }
    check(camera->Shutdown());
}
}

int WINAPI wWinMain(HINSTANCE, HINSTANCE, PWSTR command, int) {
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(result)) return result;
    bool started = false;
    try {
        if (!wcscmp(command, L"register-server") || !wcscmp(command, L"remove-server")) {
            registerServer(!wcscmp(command, L"remove-server"));
        } else {
            bool install = !wcscmp(command, L"install");
            if (!install && wcscmp(command, L"remove")) throw E_INVALIDARG;
            check(MFStartup(MF_VERSION));
            started = true;
            if (install) ensureServer();
            configure(install);
        }
    } catch (HRESULT hr) { result = hr; }
    catch (...) { result = E_FAIL; }
    if (started) MFShutdown();
    CoUninitialize();
    return result;
}
