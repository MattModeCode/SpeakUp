#import <CoreAudio/AudioHardware.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <Foundation/Foundation.h>

#include <mach/mach_time.h>
#include <math.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#include <unistd.h>

typedef void (*FramesCallback)(void *, const float *, size_t, unsigned int);
typedef int (*StopCallback)(void *);
typedef void (*StatusCallback)(void *, const char *);

enum { capture_buffer_frames = 128, monitor_interval_ms = 75 };

typedef struct {
    void *context;
    FramesCallback frames;
    unsigned int rate;
    bool planar;
    atomic_bool enabled;
    atomic_bool confirmed_signal;
    atomic_bool closing;
    atomic_bool bad_layout;
    atomic_uint callbacks;
    atomic_uint active_calls;
} TapInput;

typedef struct {
    AudioObjectID output;
    AudioObjectID alerts;
} OutputRoute;

static AudioObjectPropertyAddress address(AudioObjectPropertySelector selector) {
    return (AudioObjectPropertyAddress){
        selector, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain,
    };
}

static OSStatus property(AudioObjectID object, AudioObjectPropertySelector selector,
                         void *value, UInt32 size) {
    AudioObjectPropertyAddress query = address(selector);
    return AudioObjectGetPropertyData(object, &query, 0, NULL, &size, value);
}

static OSStatus read_route(OutputRoute *route) {
    OSStatus result = property(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultOutputDevice,
                               &route->output, sizeof(route->output));
    if (result == noErr) {
        result = property(kAudioObjectSystemObject, kAudioHardwarePropertyDefaultSystemOutputDevice,
                          &route->alerts, sizeof(route->alerts));
    }
    return result;
}

static void prefer_small_capture_buffer(AudioObjectID device) {
    AudioValueRange range = {0};
    OSStatus result = property(device, kAudioDevicePropertyBufferFrameSizeRange, &range, sizeof(range));
    if (result != noErr || range.mMinimum > capture_buffer_frames || range.mMaximum < 1) {
        return;
    }

    UInt32 desired = (UInt32)fmin(capture_buffer_frames, range.mMaximum);
    AudioObjectPropertyAddress query = address(kAudioDevicePropertyBufferFrameSize);
    Boolean writable = false;
    if (AudioObjectIsPropertySettable(device, &query, &writable) == noErr && writable) {
        AudioObjectSetPropertyData(device, &query, 0, NULL, sizeof(desired), &desired);
    }
}

static bool receive_buffers(TapInput *capture, const AudioBufferList *input) {
    if (input == NULL || input->mNumberBuffers == 0 || input->mBuffers[0].mData == NULL
        || input->mBuffers[0].mDataByteSize == 0) {
        return false;
    }

    const AudioBuffer *left = &input->mBuffers[0];
    bool valid = capture->planar
        ? input->mNumberBuffers == 2 && left->mNumberChannels == 1
            && input->mBuffers[1].mNumberChannels == 1 && input->mBuffers[1].mData != NULL
            && input->mBuffers[1].mDataByteSize == left->mDataByteSize
            && left->mDataByteSize % sizeof(float) == 0
        : input->mNumberBuffers == 1 && left->mNumberChannels == 2
            && left->mDataByteSize % (2 * sizeof(float)) == 0;
    if (!valid) {
        atomic_store_explicit(&capture->bad_layout, true, memory_order_relaxed);
        return false;
    }

    if (!atomic_load_explicit(&capture->enabled, memory_order_acquire)) {
        return true;
    }
    // Wait for actual playback. Forward the first audible buffer itself
    // instead of losing its attack to the 75 ms permission monitor.
    if (!atomic_load_explicit(&capture->confirmed_signal, memory_order_relaxed)) {
        for (UInt32 buffer = 0; buffer < input->mNumberBuffers; ++buffer) {
            const AudioBuffer *audio = &input->mBuffers[buffer];
            const float *samples = audio->mData;
            const size_t length = audio->mDataByteSize / sizeof(float);
            for (size_t index = 0; index < length; ++index) {
                if (isfinite(samples[index]) && fabsf(samples[index]) > 0.000316f) {
                    atomic_store_explicit(&capture->confirmed_signal, true, memory_order_relaxed);
                    goto forward;
                }
            }
        }
        return true;
    }

forward:
    if (!capture->planar) {
        size_t frames = left->mDataByteSize / (2 * sizeof(float));
        capture->frames(capture->context, left->mData, frames, capture->rate);
        return true;
    }

    const float *left_samples = left->mData;
    const float *right_samples = input->mBuffers[1].mData;
    size_t remaining = left->mDataByteSize / sizeof(float);
    while (remaining != 0) {
        float stereo[2 * capture_buffer_frames];
        size_t frames = remaining < capture_buffer_frames ? remaining : capture_buffer_frames;
        for (size_t index = 0; index < frames; ++index) {
            stereo[2 * index] = left_samples[index];
            stereo[2 * index + 1] = right_samples[index];
        }
        capture->frames(capture->context, stereo, frames, capture->rate);
        left_samples += frames;
        right_samples += frames;
        remaining -= frames;
    }
    return true;
}

static OSStatus tap_io(AudioObjectID device, const AudioTimeStamp *now,
                       const AudioBufferList *input, const AudioTimeStamp *input_time,
                       AudioBufferList *output, const AudioTimeStamp *output_time, void *client_data) {
    (void)device;
    (void)now;
    (void)input_time;
    (void)output;
    (void)output_time;

    TapInput *capture = client_data;
    atomic_fetch_add(&capture->active_calls, 1);
    if (!atomic_load(&capture->closing) && receive_buffers(capture, input)) {
        atomic_fetch_add_explicit(&capture->callbacks, 1, memory_order_relaxed);
    }
    atomic_fetch_sub(&capture->active_calls, 1);
    return noErr;
}

static bool is_stereo_float(AudioStreamBasicDescription format) {
    bool planar = (format.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    return format.mFormatID == kAudioFormatLinearPCM
        && (format.mFormatFlags & kAudioFormatFlagIsFloat) != 0
        && (format.mFormatFlags & kAudioFormatFlagIsBigEndian) == 0
        && format.mBitsPerChannel == 32
        && format.mChannelsPerFrame == 2
        && format.mBytesPerFrame == (planar ? sizeof(float) : 2 * sizeof(float))
        && format.mSampleRate >= 8000
        && format.mSampleRate <= 384000;
}

static bool matches_format(AudioStreamBasicDescription current, AudioStreamBasicDescription previous) {
    return current.mSampleRate == previous.mSampleRate
        && current.mFormatID == previous.mFormatID
        && current.mFormatFlags == previous.mFormatFlags
        && current.mBytesPerFrame == previous.mBytesPerFrame
        && current.mChannelsPerFrame == previous.mChannelsPerFrame
        && current.mBitsPerChannel == previous.mBitsPerChannel;
}

static bool captured_recently(TapInput *capture, unsigned int *last_count,
                              uint64_t now, uint64_t *last_activity) {
    unsigned int count = atomic_load_explicit(&capture->callbacks, memory_order_relaxed);
    if (count == *last_count) {
        return false;
    }
    *last_count = count;
    *last_activity = now;
    return true;
}

static int run_tap(TapInput *capture, StopCallback should_stop, StatusCallback status,
                   char *error, size_t error_len) API_AVAILABLE(macos(14.2));

static int run_tap(TapInput *capture, StopCallback should_stop, StatusCallback status,
                   char *error, size_t error_len) {
    AudioObjectID tap = kAudioObjectUnknown;
    AudioObjectID aggregate = kAudioObjectUnknown;
    AudioDeviceIOProcID io_proc = NULL;
    OutputRoute initial_route = {0};
    bool started = false;
    bool ready = false;
    OSStatus audio_error = noErr;
    const char *failure = NULL;
    AudioStreamBasicDescription format = {0};

    // Declare owned objects before the error paths so ARC can release them on every exit.
    NSArray<NSNumber *> *excluded = nil;
    CATapDescription *description = nil;
    NSDictionary *composition = nil;

    audio_error = read_route(&initial_route);
    if (audio_error != noErr || initial_route.output == kAudioObjectUnknown) {
        failure = "Connect a Mac audio output before sharing.";
        goto cleanup;
    }

    pid_t pid = getpid();
    AudioObjectID own_process = kAudioObjectUnknown;
    AudioObjectPropertyAddress query = address(kAudioHardwarePropertyTranslatePIDToProcessObject);
    UInt32 process_size = sizeof(own_process);
    audio_error = AudioObjectGetPropertyData(kAudioObjectSystemObject, &query, sizeof(pid),
                                             &pid, &process_size, &own_process);
    if (audio_error != noErr) {
        failure = "Could not identify SpeakUp! in Core Audio.";
        goto cleanup;
    }

    // A process without Core Audio I/O does not yet have an object to exclude.
    excluded = own_process == kAudioObjectUnknown ? @[] : @[@(own_process)];
    description = [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:excluded];
    description.name = @"SpeakUp! system audio";
    description.privateTap = YES;
    description.muteBehavior = CATapMutedWhenTapped;

    audio_error = AudioHardwareCreateProcessTap(description, &tap);
    if (audio_error != noErr) {
        failure = "Could not create the Mac system audio tap.";
        goto cleanup;
    }

    composition = @{
        @kAudioAggregateDeviceNameKey: @"SpeakUp! private capture",
        @kAudioAggregateDeviceUIDKey: [[NSUUID UUID] UUIDString],
        @kAudioAggregateDeviceIsPrivateKey: @1,
        @kAudioAggregateDeviceTapAutoStartKey: @0,
        @kAudioAggregateDeviceTapListKey: @[@{
            @kAudioSubTapUIDKey: [description.UUID UUIDString],
            @kAudioSubTapDriftCompensationKey: @1,
        }],
    };

    audio_error = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)composition, &aggregate);
    if (audio_error != noErr) {
        failure = "Could not open the private Mac capture device.";
        goto cleanup;
    }

    audio_error = property(tap, kAudioTapPropertyFormat, &format, sizeof(format));
    if (audio_error != noErr || !is_stereo_float(format)) {
        failure = "The Mac system audio tap did not provide a supported stereo format.";
        goto cleanup;
    }

    capture->rate = (unsigned int)lround(format.mSampleRate);
    capture->planar = (format.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    prefer_small_capture_buffer(aggregate);
    audio_error = AudioDeviceCreateIOProcID(aggregate, tap_io, capture, &io_proc);
    if (audio_error != noErr) {
        failure = "Could not register the Mac capture callback.";
        goto cleanup;
    }

    if (should_stop(capture->context)) {
        goto cleanup;
    }

    status(capture->context, "Allow system audio recording if macOS asks, then play audio.");
    audio_error = AudioDeviceStart(aggregate, io_proc);
    if (audio_error != noErr) {
        failure = "Could not start capture. Check SpeakUp!’s access in Privacy & Security > Screen & System Audio Recording.";
        goto cleanup;
    }
    started = true;
    // Starting the aggregate registers this client even when the application
    // did not previously own a Core Audio process object. Exclude it before
    // opening the forwarding gate: a later virtual mic feed is our playback.
    if (own_process == kAudioObjectUnknown) {
        audio_error = AudioObjectGetPropertyData(kAudioObjectSystemObject, &query, sizeof(pid),
                                                 &pid, &process_size, &own_process);
        if (audio_error != noErr || own_process == kAudioObjectUnknown) {
            failure = "Could not isolate SpeakUp!’s microphone feed from system audio.";
            goto cleanup;
        }
        description.processes = @[@(own_process)];
        AudioObjectPropertyAddress tap_description = address(kAudioTapPropertyDescription);
        CFTypeRef tap_value = (__bridge CFTypeRef)description;
        audio_error = AudioObjectSetPropertyData(tap, &tap_description, 0, NULL,
                                                sizeof(tap_value), &tap_value);
        if (audio_error != noErr) {
            failure = "Could not exclude SpeakUp!’s microphone feed from system audio.";
            goto cleanup;
        }
        atomic_store(&capture->confirmed_signal, false);
    }

    // Do not arm forwarding until this process has been excluded.
    status(capture->context, "armed");
    atomic_store_explicit(&capture->enabled, true, memory_order_release);
    mach_timebase_info_data_t timebase;
    mach_timebase_info(&timebase);
    double nanoseconds_per_tick = (double)timebase.numer / timebase.denom;
    const uint64_t started_at = mach_continuous_time();
    uint64_t last_activity = started_at;
    uint64_t last_check = last_activity;
    unsigned int last_count = 0;

    while (!should_stop(capture->context)) {
        uint64_t now = mach_continuous_time();
        if ((now - last_check) * nanoseconds_per_tick > 2000000000.0) {
            failure = "Mac audio sharing stopped after sleep. Start sharing again to reconnect.";
            break;
        }
        last_check = now;

        OutputRoute route = {0};
        audio_error = read_route(&route);
        if (audio_error != noErr || route.output != initial_route.output || route.alerts != initial_route.alerts) {
            failure = "The Mac audio output changed. Start sharing again when the new output is ready.";
            break;
        }

        AudioStreamBasicDescription current = {0};
        audio_error = property(tap, kAudioTapPropertyFormat, &current, sizeof(current));
        if (audio_error != noErr || !matches_format(current, format)
            || atomic_load_explicit(&capture->bad_layout, memory_order_relaxed)) {
            failure = "The Mac capture format changed. Start sharing again to reconnect.";
            break;
        }

        captured_recently(capture, &last_count, now, &last_activity);
        if (!ready && atomic_load_explicit(&capture->confirmed_signal, memory_order_relaxed)) {
            status(capture->context, "ready");
            ready = true;
        }

        if (ready && (now - last_activity) * nanoseconds_per_tick > 3000000000.0) {
            failure = "The Mac capture device stopped responding. Start sharing again to reconnect.";
            break;
        }
        if (!ready && (now - started_at) * nanoseconds_per_tick > 25000000000.0) {
            failure = "No Mac audio was detected. Check SpeakUp!’s system audio recording permission and play audio while starting again.";
            break;
        }
        const struct timespec delay = {0, monitor_interval_ms * 1000 * 1000};
        nanosleep(&delay, NULL);
    }

cleanup:
    atomic_store(&capture->closing, true);
    if (started) {
        OSStatus stop_error = AudioDeviceStop(aggregate, io_proc);
        if (failure == NULL && stop_error != noErr) {
            audio_error = stop_error;
            failure = "Could not stop the Mac capture device cleanly.";
        }
    }

    bool callback_removed = true;
    if (io_proc != NULL) {
        OSStatus remove_error = AudioDeviceDestroyIOProcID(aggregate, io_proc);
        callback_removed = remove_error == noErr;
        if (!callback_removed && failure == NULL) {
            audio_error = remove_error;
            failure = "Could not remove the Mac capture callback.";
        }
    }

    if (aggregate != kAudioObjectUnknown) {
        OSStatus destroy_error = AudioHardwareDestroyAggregateDevice(aggregate);
        if (failure == NULL && destroy_error != noErr) {
            audio_error = destroy_error;
            failure = "Could not remove the private Mac capture device.";
        }
    }

    if (tap != kAudioObjectUnknown) {
        OSStatus destroy_error = AudioHardwareDestroyProcessTap(tap);
        if (failure == NULL && destroy_error != noErr) {
            audio_error = destroy_error;
            failure = "Could not remove the Mac audio tap. Quit SpeakUp! to restore local playback.";
        }
    }

    // If Core Audio could not unregister the IOProc, a later callback may still access
    // its own state. Wait for any callback already using the Rust context, then leave
    // the disabled state alive for those late callbacks.
    while (atomic_load(&capture->active_calls) != 0) {
        const struct timespec delay = {0, 1000000};
        nanosleep(&delay, NULL);
    }
    if (callback_removed) {
        free(capture);
    }

    if (failure != NULL) {
        if (audio_error == kAudioDevicePermissionsError) {
            failure = "Allow SpeakUp! in Privacy & Security > Screen & System Audio Recording, then try again.";
        }
        if (audio_error != noErr) {
            snprintf(error, error_len, "%s (Core Audio %d)", failure, (int)audio_error);
        } else {
            snprintf(error, error_len, "%s", failure);
        }
        return 1;
    }
    return 0;
}

int speakup_capture_run(void *context, FramesCallback frames, StopCallback should_stop,
                        StatusCallback status, char *error, size_t error_len) {
    if (@available(macOS 14.2, *)) {
        @autoreleasepool {
            TapInput *capture = calloc(1, sizeof(*capture));
            if (capture == NULL) {
                snprintf(error, error_len, "Could not allocate the Mac audio capture buffer.");
                return 1;
            }

            capture->context = context;
            capture->frames = frames;
            atomic_init(&capture->enabled, false);
            atomic_init(&capture->confirmed_signal, false);
            atomic_init(&capture->closing, false);
            atomic_init(&capture->bad_layout, false);
            atomic_init(&capture->callbacks, 0);
            atomic_init(&capture->active_calls, 0);
            return run_tap(capture, should_stop, status, error, error_len);
        }
    }

    snprintf(error, error_len, "System audio sharing requires macOS 14.2 or later.");
    return 1;
}
