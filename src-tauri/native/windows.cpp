#ifndef NOMINMAX
#define NOMINMAX
#endif
#include <windows.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <audiopolicy.h>
#include <avrt.h>
#include <endpointvolume.h>
#include <mmdeviceapi.h>
#include <shellapi.h>
#include <wrl.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cwchar>
#include <memory>
#include <string>
#include <type_traits>
#include <vector>

namespace {
using Microsoft::WRL::ClassicCom;
using Microsoft::WRL::ComPtr;
using Microsoft::WRL::FtmBase;
using Microsoft::WRL::Make;
using Microsoft::WRL::RuntimeClass;
using Microsoft::WRL::RuntimeClassFlags;

constexpr unsigned sample_rate = 48000;
constexpr DWORD preflight_timeout = 15000;
constexpr wchar_t watchdog_switch[] = L"--speakup-mute-watchdog";

struct Handle {
    HANDLE value = nullptr;
    explicit Handle(HANDLE handle = nullptr) : value(handle) {}
    Handle(const Handle&) = delete;
    Handle& operator=(const Handle&) = delete;
    void reset() {
        if (value) CloseHandle(value);
        value = nullptr;
    }
    ~Handle() { reset(); }
};

struct ComApartment {
    HRESULT result = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    ~ComApartment() { if (SUCCEEDED(result)) CoUninitialize(); }
};

struct TaskMemory {
    void operator()(void* pointer) const { CoTaskMemFree(pointer); }
};

int fail(char* error, size_t length, const char* message, HRESULT result = S_OK) {
    if (error && length) {
        if (FAILED(result)) {
            std::snprintf(error, length, "%s (0x%08lx)", message,
                          static_cast<unsigned long>(result));
        } else {
            std::snprintf(error, length, "%s", message);
        }
    }
    return 1;
}

HRESULT enumerator(ComPtr<IMMDeviceEnumerator>& result) {
    return CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_INPROC_SERVER,
                            IID_PPV_ARGS(result.ReleaseAndGetAddressOf()));
}

HRESULT default_output(IMMDeviceEnumerator* devices, ComPtr<IMMDevice>& result) {
    return devices->GetDefaultAudioEndpoint(eRender, eMultimedia, result.ReleaseAndGetAddressOf());
}

HRESULT device_id(IMMDevice* device, std::wstring& id) {
    LPWSTR value = nullptr;
    const HRESULT result = device->GetId(&value);
    std::unique_ptr<wchar_t, TaskMemory> owner(value);
    if (SUCCEEDED(result)) id = owner.get();
    return result;
}

HRESULT output_volume(IMMDevice* device, ComPtr<IAudioEndpointVolume>& result) {
    return device->Activate(__uuidof(IAudioEndpointVolume), CLSCTX_ALL, nullptr,
                            reinterpret_cast<void**>(result.ReleaseAndGetAddressOf()));
}

bool same_default_output(IMMDeviceEnumerator* devices, const std::wstring& id) {
    ComPtr<IMMDevice> device;
    std::wstring current_id;
    return SUCCEEDED(default_output(devices, device)) &&
           SUCCEEDED(device_id(device.Get(), current_id)) && current_id == id;
}

// Process loopback sees every endpoint. Refuse to forward a competing
// shared-mode playback route when only the selected endpoint can be muted.
HRESULT check_other_outputs(IMMDeviceEnumerator* devices, const std::wstring& muted_id) {
    ComPtr<IMMDeviceCollection> endpoints;
    HRESULT result = devices->EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE,
                                                  endpoints.GetAddressOf());
    if (FAILED(result)) return result;
    UINT count = 0;
    result = endpoints->GetCount(&count);
    if (FAILED(result)) return result;
    for (UINT index = 0; index < count; ++index) {
        ComPtr<IMMDevice> endpoint;
        std::wstring id;
        if (FAILED(result = endpoints->Item(index, endpoint.GetAddressOf())) ||
            FAILED(result = device_id(endpoint.Get(), id))) return result;
        if (id == muted_id) continue;

        ComPtr<IAudioEndpointVolume> volume;
        BOOL muted = FALSE;
        if (SUCCEEDED(output_volume(endpoint.Get(), volume)) &&
            SUCCEEDED(volume->GetMute(&muted)) && muted) continue;

        ComPtr<IAudioSessionManager2> manager;
        result = endpoint->Activate(__uuidof(IAudioSessionManager2), CLSCTX_ALL, nullptr,
                                    reinterpret_cast<void**>(manager.GetAddressOf()));
        if (FAILED(result)) return result;
        ComPtr<IAudioSessionEnumerator> sessions;
        int session_count = 0;
        if (FAILED(result = manager->GetSessionEnumerator(sessions.GetAddressOf())) ||
            FAILED(result = sessions->GetCount(&session_count))) return result;
        for (int session_index = 0; session_index < session_count; ++session_index) {
            ComPtr<IAudioSessionControl> session;
            AudioSessionState state = AudioSessionStateInactive;
            if (FAILED(result = sessions->GetSession(session_index, session.GetAddressOf())) ||
                FAILED(result = session->GetState(&state))) return result;
            if (state == AudioSessionStateActive) {
                // SpeakUp may be feeding the virtual microphone while it shares
                // system audio. Process loopback already excludes our audio.
                ComPtr<IAudioSessionControl2> details;
                DWORD pid = 0;
                if (SUCCEEDED(session.As(&details)) &&
                    details->GetProcessId(&pid) == S_OK && pid == GetCurrentProcessId()) continue;
                return S_FALSE;
            }
        }
    }
    return S_OK;
}

class Activation final
    : public RuntimeClass<RuntimeClassFlags<ClassicCom>, FtmBase,
                          IActivateAudioInterfaceCompletionHandler> {
public:
    Handle complete{CreateEventW(nullptr, TRUE, FALSE, nullptr)};
    AUDIOCLIENT_ACTIVATION_PARAMS settings{};
    PROPVARIANT parameters{};
    HRESULT result = E_UNEXPECTED;
    ComPtr<IAudioClient> client;

    Activation() {
        settings.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        settings.ProcessLoopbackParams.TargetProcessId = GetCurrentProcessId();
        settings.ProcessLoopbackParams.ProcessLoopbackMode =
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
        parameters.vt = VT_BLOB;
        parameters.blob.cbSize = sizeof(settings);
        parameters.blob.pBlobData = reinterpret_cast<BYTE*>(&settings);
    }

    HRESULT STDMETHODCALLTYPE ActivateCompleted(IActivateAudioInterfaceAsyncOperation* operation)
        override {
        HRESULT activation = E_UNEXPECTED;
        ComPtr<IUnknown> audio;
        result = operation->GetActivateResult(&activation, audio.GetAddressOf());
        if (SUCCEEDED(result)) result = activation;
        if (SUCCEEDED(result)) result = audio.As(&client);
        SetEvent(complete.value);
        return S_OK;
    }
};

class MuteObserver final
    : public RuntimeClass<RuntimeClassFlags<ClassicCom>, FtmBase, IAudioEndpointVolumeCallback> {
public:
    GUID owner{};
    HANDLE changed = nullptr;
    std::atomic<bool> tracking{false};
    std::atomic<bool> relinquished{false};

    HRESULT STDMETHODCALLTYPE OnNotify(PAUDIO_VOLUME_NOTIFICATION_DATA notification) override {
        if (!notification) return E_POINTER;
        if (tracking.load() && notification->bMuted == FALSE &&
            !IsEqualGUID(notification->guidEventContext, owner)) {
            relinquished.store(true);
            SetEvent(changed);
        }
        return S_OK;
    }
};

class MuteWatchdog {
    Handle stop_;
    Handle ready_;
    Handle changed_;
    Handle process_;

public:
    HRESULT start(const std::wstring& id) {
        // Pass only these handles to the child. Using a parent process handle also
        // handles crashes without polling PIDs or accidentally tracking a reused PID.
        SECURITY_ATTRIBUTES inheritable{static_cast<DWORD>(sizeof(SECURITY_ATTRIBUTES)),
                                        nullptr, TRUE};
        Handle parent;
        if (!DuplicateHandle(GetCurrentProcess(), GetCurrentProcess(), GetCurrentProcess(),
                             &parent.value, SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                             TRUE, 0)) return HRESULT_FROM_WIN32(GetLastError());
        stop_.value = CreateEventW(&inheritable, TRUE, FALSE, nullptr);
        ready_.value = CreateEventW(&inheritable, TRUE, FALSE, nullptr);
        changed_.value = CreateEventW(&inheritable, TRUE, FALSE, nullptr);
        if (!stop_.value || !ready_.value || !changed_.value) return E_OUTOFMEMORY;

        HANDLE inherited[] = {parent.value, stop_.value, ready_.value, changed_.value};
        SIZE_T bytes = 0;
        InitializeProcThreadAttributeList(nullptr, 1, 0, &bytes);
        if (!bytes) return E_FAIL;
        std::vector<unsigned char> attribute_memory(bytes);
        auto attributes = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(attribute_memory.data());
        if (!InitializeProcThreadAttributeList(attributes, 1, 0, &bytes)) {
            return HRESULT_FROM_WIN32(GetLastError());
        }
        std::unique_ptr<std::remove_pointer_t<LPPROC_THREAD_ATTRIBUTE_LIST>,
                        decltype(&DeleteProcThreadAttributeList)>
            attribute_owner(attributes, DeleteProcThreadAttributeList);
        if (!UpdateProcThreadAttribute(attributes, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                       inherited, sizeof(inherited), nullptr, nullptr)) {
            return HRESULT_FROM_WIN32(GetLastError());
        }

        std::vector<wchar_t> path(32768);
        const DWORD written = GetModuleFileNameW(nullptr, path.data(), static_cast<DWORD>(path.size()));
        if (!written || written >= path.size() || id.find_first_of(L"\\\"") != std::wstring::npos) {
            return E_FAIL;
        }
        std::wstring command = L"\"" + std::wstring(path.data()) + L"\" " + watchdog_switch;
        for (HANDLE handle : inherited) {
            command += L" " + std::to_wstring(reinterpret_cast<uintptr_t>(handle));
        }
        command += L" \"" + id + L"\"";
        STARTUPINFOEXW startup{};
        startup.StartupInfo.cb = static_cast<DWORD>(sizeof(startup));
        startup.lpAttributeList = attributes;
        PROCESS_INFORMATION child{};
        if (!CreateProcessW(path.data(), command.data(), nullptr, nullptr, TRUE,
                            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW, nullptr, nullptr,
                            &startup.StartupInfo, &child)) return HRESULT_FROM_WIN32(GetLastError());
        process_.value = child.hProcess;
        CloseHandle(child.hThread);
        return S_OK;
    }

    bool ready() const { return WaitForSingleObject(ready_.value, 0) == WAIT_OBJECT_0; }
    bool healthy() const {
        return (!process_.value || WaitForSingleObject(process_.value, 0) == WAIT_TIMEOUT) &&
               (!changed_.value || WaitForSingleObject(changed_.value, 0) == WAIT_TIMEOUT);
    }

    bool release() { return !process_.value || SetEvent(stop_.value); }
    bool stopped() const {
        return !process_.value || WaitForSingleObject(process_.value, 0) == WAIT_OBJECT_0;
    }

    bool finish() {
        if (!process_.value) return true;
        if (!release()) return false;
        if (WaitForSingleObject(process_.value, 2000) != WAIT_OBJECT_0) return false;
        DWORD code = 0;
        const bool restored = GetExitCodeProcess(process_.value, &code) && (code == 0 || code == 1);
        process_.reset();
        stop_.reset();
        ready_.reset();
        changed_.reset();
        return restored;
    }

    ~MuteWatchdog() {
        // If the audio worker leaves unexpectedly, the watchdog still gets a
        // cleanup request. Its inherited parent handle also detects process exit.
        if (process_.value) SetEvent(stop_.value);
    }
};

HANDLE parse_handle(const wchar_t* input) {
    if (!input || *input < L'0' || *input > L'9') return nullptr;
    wchar_t* end = nullptr;
    const auto value = std::wcstoull(input, &end, 10);
    if (*end || value == 0 || value > UINTPTR_MAX) return nullptr;
    const HANDLE handle = reinterpret_cast<HANDLE>(static_cast<uintptr_t>(value));
    DWORD flags;
    return GetHandleInformation(handle, &flags) ? handle : nullptr;
}

int run_watchdog() {
    int count = 0;
    wchar_t** args = CommandLineToArgvW(GetCommandLineW(), &count);
    if (!args) return 1;
    std::unique_ptr<void, decltype(&LocalFree)> arguments(args, LocalFree);
    if (count != 7 || std::wcscmp(args[1], watchdog_switch) != 0) return 1;
    Handle parent{parse_handle(args[2])};
    Handle stop{parse_handle(args[3])};
    Handle ready{parse_handle(args[4])};
    Handle changed{parse_handle(args[5])};
    if (!parent.value || !stop.value || !ready.value || !changed.value ||
        !GetProcessId(parent.value)) return 1;
    HANDLE shutdown[] = {parent.value, stop.value};

    ComApartment apartment;
    ComPtr<IMMDeviceEnumerator> devices;
    ComPtr<IMMDevice> endpoint;
    ComPtr<IAudioEndpointVolume> volume;
    auto observer = Make<MuteObserver>();
    if (FAILED(apartment.result) || !observer ||
        FAILED(enumerator(devices)) ||
        !same_default_output(devices.Get(), args[6]) ||
        FAILED(devices->GetDevice(args[6], endpoint.GetAddressOf())) ||
        FAILED(output_volume(endpoint.Get(), volume)) ||
        FAILED(CoCreateGuid(&observer->owner))) return 1;
    observer->changed = changed.value;
    if (FAILED(volume->RegisterControlChangeNotify(observer.Get()))) return 1;

    BOOL previously_muted = FALSE;
    HRESULT mutation = E_FAIL;
    if (SUCCEEDED(volume->GetMute(&previously_muted)) &&
        WaitForMultipleObjects(2, shutdown, FALSE, 0) == WAIT_TIMEOUT) {
        observer->tracking.store(true);
        mutation = previously_muted ? S_FALSE : volume->SetMute(TRUE, &observer->owner);
    }

    BOOL muted = FALSE;
    const bool started = SUCCEEDED(mutation) && SUCCEEDED(volume->GetMute(&muted)) &&
                         muted && !observer->relinquished.load() && SetEvent(ready.value);
    if (started) WaitForMultipleObjects(2, shutdown, FALSE, INFINITE);

    // S_OK means we changed the mute bit. S_FALSE leaves pre-existing user
    // settings alone. Never overwrite a newer explicit unmute.
    bool restored = true;
    observer->tracking.store(false);
    if (mutation == S_OK && !observer->relinquished.load()) {
        BOOL current = FALSE;
        restored = SUCCEEDED(volume->GetMute(&current)) &&
                   (!current || SUCCEEDED(volume->SetMute(FALSE, &observer->owner)));
    }
    volume->UnregisterControlChangeNotify(observer.Get());
    return restored ? (started ? 0 : 1) : 2;
}

using Frames = void (*)(void*, const float*, size_t, unsigned);
using Stop = int (*)(void*);
using Receiving = int (*)(void*);
using Status = void (*)(void*, const char*);

enum class Stage { baseline, muting, verify, streaming, duplex };

struct Capture {
    explicit Capture(IAudioClient* audio) : audio_client(audio) {}
    IAudioClient* audio_client;
    bool running = false;
    HANDLE mmcss = nullptr;
    ~Capture() {
        if (mmcss) AvRevertMmThreadCharacteristics(mmcss);
        if (running) audio_client->Stop();
    }
};

HRESULT drain(IAudioCaptureClient* capture, bool forward, Frames frames, void* context,
              unsigned& audible_blocks) {
    UINT32 next = 0;
    HRESULT result;
    while (SUCCEEDED(result = capture->GetNextPacketSize(&next)) && next > 0) {
        BYTE* bytes = nullptr;
        UINT32 count = 0;
        DWORD flags = 0;
        result = capture->GetBuffer(&bytes, &count, &flags, nullptr, nullptr);
        if (FAILED(result)) return result;
        if (!count) return capture->ReleaseBuffer(0);
        const bool silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || !bytes;
        const auto* samples = reinterpret_cast<const int16_t*>(bytes);
        if (!silent) {
            // Measure enough samples to reject transient one-sample noise and
            // quiet endpoint dither. The input here is the captured process mix.
            unsigned above_floor = 0;
            for (size_t index = 0; index < static_cast<size_t>(count) * 2; ++index) {
                if (std::abs(static_cast<int>(samples[index])) >= 32 && ++above_floor >= 12) {
                    if (audible_blocks < 2) ++audible_blocks;
                    break;
                }
            }
        }
        if (forward) {
            std::array<float, 512> converted{};
            for (UINT32 read = 0; read < count;) {
                const UINT32 frames_remaining = count - read;
                const UINT32 chunk = (std::min)(frames_remaining, UINT32{256});
                if (!silent) {
                    for (UINT32 index = 0; index < chunk * 2; ++index) {
                        converted[index] = samples[read * 2 + index] / 32768.0f;
                    }
                }
                frames(context, converted.data(), chunk, sample_rate);
                read += chunk;
            }
        }
        if (FAILED(result = capture->ReleaseBuffer(count))) return result;
    }
    return result;
}

int run_capture(void* context, Frames frames, Stop stop, Status status,
                char* error, size_t length, MuteWatchdog& watchdog, Receiving receiving) {
    ComApartment apartment;
    ComPtr<IMMDeviceEnumerator> devices;
    ComPtr<IMMDevice> endpoint;
    ComPtr<IAudioEndpointVolume> volume;
    std::wstring id;
    HRESULT result = apartment.result;
    if (FAILED(result) || FAILED(result = enumerator(devices)) ||
        FAILED(result = default_output(devices.Get(), endpoint)) ||
        FAILED(result = device_id(endpoint.Get(), id)) ||
        FAILED(result = output_volume(endpoint.Get(), volume))) {
        return fail(error, length, "Windows could not open its default audio output.", result);
    }

    auto activation = Make<Activation>();
    ComPtr<IActivateAudioInterfaceAsyncOperation> operation;
    if (!activation || !activation->complete.value) {
        return fail(error, length, "Windows could not start system audio capture.");
    }
    result = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                 __uuidof(IAudioClient), &activation->parameters, activation.Get(),
                 operation.GetAddressOf());
    if (FAILED(result)) {
        return fail(error, length, "Windows could not open process loopback.", result);
    }
    const ULONGLONG activation_deadline = GetTickCount64() + 5000;
    DWORD wait_result = WAIT_TIMEOUT;
    while (wait_result == WAIT_TIMEOUT && GetTickCount64() < activation_deadline) {
        if (stop(context)) return 0;
        wait_result = WaitForSingleObject(activation->complete.value, 50);
    }
    if (wait_result != WAIT_OBJECT_0 || FAILED(activation->result) || !activation->client) {
        return fail(error, length, "Windows process loopback did not become available.",
                    activation->result);
    }

    Handle audio_ready{CreateEventW(nullptr, FALSE, FALSE, nullptr)};
    if (!audio_ready.value) {
        return fail(error, length, "Windows could not create an audio capture event.");
    }
    ComPtr<IAudioClient> audio = activation->client;
    ComPtr<IAudioCaptureClient> client;
    WAVEFORMATEX format{};
    format.wFormatTag = WAVE_FORMAT_PCM;
    format.nChannels = 2;
    format.nSamplesPerSec = sample_rate;
    format.wBitsPerSample = 16;
    format.nBlockAlign = 4;
    format.nAvgBytesPerSec = format.nSamplesPerSec * format.nBlockAlign;
    if (FAILED(result = audio->Initialize(AUDCLNT_SHAREMODE_SHARED,
             AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK |
             AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 0, 0, &format, nullptr)) ||
        FAILED(result = audio->GetService(IID_PPV_ARGS(client.GetAddressOf()))) ||
        FAILED(result = audio->SetEventHandle(audio_ready.value)) ||
        FAILED(result = audio->Start())) {
        return fail(error, length, "Windows could not start shared audio capture.", result);
    }
    Capture capture(audio.Get());
    capture.running = true;
    DWORD task_index = 0;
    capture.mmcss = AvSetMmThreadCharacteristicsW(L"Audio", &task_index);

    Stage stage = Stage::baseline;
    auto deadline = GetTickCount64() + preflight_timeout;
    ULONGLONG next_route_check = 0;
    ULONGLONG settle_until = 0;
    unsigned audible_blocks = 0;
    if (!receiving(context)) {
        status(context, "Play audio on this laptop and leave it playing while SpeakUp! checks mute.");
    }
    while (!stop(context)) {
        const auto now = GetTickCount64();
        if (now >= next_route_check) {
            next_route_check = now + 200;
            if (!same_default_output(devices.Get(), id)) {
                return fail(error, length, "Windows changed the default audio output. Start sharing again.");
            }
            const HRESULT other = check_other_outputs(devices.Get(), id);
            if (other == S_FALSE) {
                return fail(error, length, "An app is playing on another output. Route it to the Windows default output.");
            }
            if (FAILED(other)) {
                return fail(error, length, "Windows could not verify the active audio outputs.", other);
            }
        }

        // Endpoint mute would silence our return stream too. Process loopback
        // already excludes SpeakUp, so the return stream cannot feed back.
        // Only the helper may undo a mute, and only if it owns that change.
        if (stage != Stage::duplex && receiving(context)) {
            if (!watchdog.release()) {
                return fail(error, length, "Windows could not restore playback for two-way audio.");
            }
            stage = Stage::duplex;
            deadline = now + 2000;
            status(context, "ready");
        }
        if (stage == Stage::duplex) {
            // Keep local playback available for the rest of this send.
            // Re-running mute preflight when the return closes would drop
            // audio and time out if the user happened to be silent.
            if (watchdog.stopped()) {
                if (!watchdog.finish()) {
                    return fail(error, length, "Check the Windows output. Volume restoration failed.");
                }
            } else if (now >= deadline) {
                return fail(error, length, "Windows timed out restoring playback.");
            }
        }

        if (stage != Stage::baseline && stage != Stage::duplex && !watchdog.healthy()) {
            return fail(error, length, "The Windows mute check was interrupted. Try again or use a wired input.");
        }
        if (stage == Stage::muting && watchdog.ready()) {
            stage = Stage::verify;
            deadline = now + 5000;
            settle_until = now + 250;
            audible_blocks = 0;
            status(context, "Checking that captured audio continues while the Windows output is muted.");
        }
        if (stage == Stage::verify || stage == Stage::streaming) {
            BOOL muted = FALSE;
            result = volume->GetMute(&muted);
            if (FAILED(result) || !muted) {
                return fail(error, length, "The Windows output is no longer muted. Sharing stopped.", result);
            }
        }
        if (stage != Stage::streaming && stage != Stage::duplex && now >= deadline) {
            if (stage == Stage::baseline) {
                return fail(error, length, "No audio was captured. Play a continuous sound and try again.");
            }
            return fail(error, length, "Windows could not keep capturing audio with local playback muted. Use a wired input or try another output.");
        }

        if (WaitForSingleObject(audio_ready.value, 20) == WAIT_FAILED) {
            return fail(error, length, "Windows lost the audio capture event.",
                        HRESULT_FROM_WIN32(GetLastError()));
        }
        const bool forward = stage == Stage::streaming || stage == Stage::duplex;
        result = drain(client.Get(), forward, frames, context, audible_blocks);
        if (FAILED(result)) return fail(error, length, "Windows audio capture was interrupted.", result);

        if (stage == Stage::baseline && audible_blocks >= 2) {
            status(context, "Muting the Windows output for the sharing check.");
            if (FAILED(result = watchdog.start(id))) {
                return fail(error, length, "Windows could not start the mute recovery helper.", result);
            }
            stage = Stage::muting;
            deadline = GetTickCount64() + 5000;
        } else if (stage == Stage::verify) {
            if (now < settle_until) {
                audible_blocks = 0;
            } else if (audible_blocks >= 2) {
                stage = Stage::streaming;
                status(context, "ready");
            }
        }
    }
    return 0;
}
} // namespace

extern "C" int speakup_capture_run(void* context, Frames frames, Stop stop, Status status,
                                   char* error, size_t error_length, Receiving receiving) {
    MuteWatchdog watchdog;
    int result;
    try {
        result = run_capture(context, frames, stop, status, error, error_length, watchdog, receiving);
    } catch (...) {
        result = fail(error, error_length, "Windows audio capture stopped unexpectedly.");
    }
    if (!watchdog.finish()) {
        return fail(error, error_length, "Windows could not confirm that the original mute setting was restored. Check the sender's system volume.");
    }
    return result;
}

extern "C" int speakup_mute_watchdog() {
    try {
        return run_watchdog();
    } catch (...) {
        return 1;
    }
}
