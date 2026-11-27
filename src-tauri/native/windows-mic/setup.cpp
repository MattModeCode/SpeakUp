// Elevated setup has two fixed actions and manages a single root device instance.
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <setupapi.h>
#include <newdev.h>
#include <initguid.h>
#include <devguid.h>
#include <devpkey.h>
#include <string>
#include <filesystem>

namespace fs = std::filesystem;
constexpr wchar_t instance[] = L"ROOT\\SpeakUpMicrophone\\0000";
constexpr wchar_t hardware[] = L"ROOT\\SpeakUpMicrophone\0"; // REG_MULTI_SZ

DWORD install(HDEVINFO devices, SP_DEVINFO_DATA& device, const fs::path& inf)
{
    const bool exists = SetupDiOpenDeviceInfoW(devices, instance, nullptr, 0, &device);
    if (!exists) {
        const DWORD error = GetLastError();
        if (error != ERROR_NO_SUCH_DEVINST) return error;
        if (!SetupDiCreateDeviceInfoW(devices, instance, &GUID_DEVCLASS_MEDIA,
                                      L"SpeakUp Audio", nullptr, 0, &device) ||
            !SetupDiSetDeviceRegistryPropertyW(devices, &device, SPDRP_HARDWAREID,
                reinterpret_cast<const BYTE*>(hardware), sizeof(hardware)) ||
            !SetupDiCallClassInstaller(DIF_REGISTERDEVICE, devices, &device)) {
            return GetLastError();
        }
    }

    BOOL reboot = FALSE;
    if (!UpdateDriverForPlugAndPlayDevicesW(nullptr, hardware, inf.c_str(),
                                             INSTALLFLAG_FORCE, &reboot)) {
        const DWORD error = GetLastError();
        if (!exists) DiUninstallDevice(nullptr, devices, &device, 0, &reboot);
        return error;
    }
    return reboot ? ERROR_SUCCESS_REBOOT_REQUIRED : ERROR_SUCCESS;
}

DWORD removeDevice(HDEVINFO devices, SP_DEVINFO_DATA& device)
{
    if (!SetupDiOpenDeviceInfoW(devices, instance, nullptr, 0, &device)) {
        const DWORD error = GetLastError();
        return error == ERROR_NO_SUCH_DEVINST ? ERROR_SUCCESS : error;
    }
    wchar_t published[MAX_PATH]{};
    DEVPROPTYPE type{};
    if (!SetupDiGetDevicePropertyW(devices, &device, &DEVPKEY_Device_DriverInfPath,
                                   &type, reinterpret_cast<BYTE*>(published),
                                   sizeof(published), nullptr, 0)) {
        const DWORD error = GetLastError();
        if (error != ERROR_NOT_FOUND) return error;
    } else if (type != DEVPROP_TYPE_STRING || fs::path(published).has_parent_path()) {
        return ERROR_INVALID_DATA;
    }

    BOOL rebootDevice = FALSE;
    if (!DiUninstallDevice(nullptr, devices, &device, 0, &rebootDevice)) return GetLastError();
    if (*published && !SetupUninstallOEMInfW(published, 0, nullptr)) return GetLastError();
    return rebootDevice ? ERROR_SUCCESS_REBOOT_REQUIRED : ERROR_SUCCESS;
}

// The app launches setup without waiting for it, so setup reports its own result.
void report(bool installing, DWORD result)
{
    const bool reboot = result == ERROR_SUCCESS_REBOOT_REQUIRED;
    const bool succeeded = result == ERROR_SUCCESS || reboot;
    std::wstring text;
    if (!succeeded) {
        wchar_t code[16]{};
        swprintf_s(code, L"0x%08lX", result);
        text = std::wstring(installing ? L"Microphone setup failed" : L"Microphone removal failed") +
               L" (Windows error " + code + L").";
        if (installing) {
            text += L"\n\nThis driver is test-signed. It needs Windows test mode and the SpeakUp "
                    L"test certificate. See the release notes.";
        }
    } else if (installing) {
        text = L"SpeakUp Microphone setup finished.";
        text += reboot ? L"\n\nRestart Windows to finish."
                       : L"\n\nChoose Refresh devices in SpeakUp. If the microphone does not appear, "
                         L"check SpeakUp Audio in Device Manager. Code 52 means Windows rejected "
                         L"the signature.";
    } else {
        text = L"SpeakUp Microphone was removed.";
        if (reboot) text += L"\n\nRestart Windows to finish.";
    }
    MessageBoxW(nullptr, text.c_str(), L"SpeakUp Microphone",
                MB_OK | MB_SETFOREGROUND | (succeeded ? MB_ICONINFORMATION : MB_ICONERROR));
}

int wmain(int argc, wchar_t* argv[])
{
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (argc != 2) return ERROR_INVALID_PARAMETER;
    const std::wstring action(argv[1]);
    if (action != L"install" && action != L"remove") return ERROR_INVALID_PARAMETER;
    wchar_t module[32768]{};
    const DWORD length = GetModuleFileNameW(nullptr, module, ARRAYSIZE(module));
    if (length == 0 || length == ARRAYSIZE(module)) return ERROR_BAD_PATHNAME;
    HDEVINFO devices = SetupDiCreateDeviceInfoList(&GUID_DEVCLASS_MEDIA, nullptr);
    if (devices == INVALID_HANDLE_VALUE) return GetLastError();
    SP_DEVINFO_DATA device{};
    device.cbSize = sizeof(device);
    const DWORD result = action == L"install"
        ? install(devices, device, fs::path(module).parent_path() / L"SpeakUpMic.inf")
        : removeDevice(devices, device);
    SetupDiDestroyDeviceInfoList(devices);
    report(action == L"install", result);
    return static_cast<int>(result);
}
