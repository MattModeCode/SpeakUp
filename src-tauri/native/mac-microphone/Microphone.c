// A clocked, mono Core Audio loopback. The application's output and every
// recording client's input share the same sample timeline, including silence.
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreAudio/AudioHardwareBase.h>
#include <CoreFoundation/CFPlugInCOM.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <stdint.h>
#include <string.h>
#include <math.h>

typedef AudioServerPlugInDriverRef Driver;
typedef AudioObjectPropertyAddress Address;
typedef const AudioServerPlugInClientInfo *Client;
typedef const AudioServerPlugInIOCycleInfo *Cycle;

enum { Plugin = kAudioObjectPlugInObject, Device = 2, Mic = 3, Feed = 4 };
enum { Rate = 48000, Period = 512, Delay = 256, RingSize = 32768 };
static atomic_uint clients, references = 1;
static atomic_uint stream_active[2] = {1, 1};
static _Atomic(uint64_t) ring[RingSize];
static _Atomic(uint64_t) last_end;
static uint64_t epoch;
static double ticks_per_frame;
static AudioServerPlugInHostRef host;
static AudioServerPlugInDriverInterface interface;
static AudioServerPlugInDriverInterface *implementation = &interface;
static Driver driver = &implementation;

static CFStringRef uid(void) { return CFSTR("com.mattmodecode.speakup.microphone"); }
static AudioStreamBasicDescription format(void) {
    return (AudioStreamBasicDescription){
        .mSampleRate = Rate, .mFormatID = kAudioFormatLinearPCM,
        .mFormatFlags = kAudioFormatFlagsNativeFloatPacked, .mFramesPerPacket = 1,
        .mBytesPerFrame = 4, .mBytesPerPacket = 4, .mChannelsPerFrame = 1,
        .mBitsPerChannel = 32
    };
}

static ULONG retain_driver(void *ref) { return atomic_fetch_add(&references, 1) + 1; }
static ULONG release_driver(void *ref) { return atomic_fetch_sub(&references, 1) - 1; }
static HRESULT query(void *ref, REFIID uuid, LPVOID *out) {
    if (!out) return E_POINTER;
    CFUUIDRef requested = CFUUIDCreateFromUUIDBytes(NULL, uuid);
    Boolean valid = CFEqual(requested, IUnknownUUID) ||
                    CFEqual(requested, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(requested);
    *out = valid ? driver : NULL;
    if (valid) retain_driver(driver);
    return valid ? S_OK : E_NOINTERFACE;
}

void *SpeakUpMicrophoneFactory(CFAllocatorRef allocator, CFUUIDRef type) {
    if (!CFEqual(type, kAudioServerPlugInTypeUUID)) return NULL;
    retain_driver(driver);
    return driver;
}

static OSStatus initialise(Driver ref, AudioServerPlugInHostRef plug_host) {
    host = plug_host;
    mach_timebase_info_data_t scale;
    mach_timebase_info(&scale);
    ticks_per_frame = 1e9 / Rate * scale.denom / scale.numer;
    epoch = mach_absolute_time();
    return noErr;
}
static OSStatus create_device(Driver d, CFDictionaryRef desc, Client c, AudioObjectID *id) {
    return kAudioHardwareUnsupportedOperationError;
}
static OSStatus destroy_device(Driver d, AudioObjectID id) {
    return kAudioHardwareUnsupportedOperationError;
}
static OSStatus client_event(Driver d, AudioObjectID id, Client c) {
    return id == Device ? noErr : kAudioHardwareBadDeviceError;
}
static OSStatus configuration(Driver d, AudioObjectID id, UInt64 action, void *info) {
    return id == Device ? noErr : kAudioHardwareBadDeviceError;
}

// The same descriptor path serves HasProperty, GetPropertyDataSize and
// GetPropertyData, so a property cannot advertise a different size or type.
static OSStatus copy_value(UInt32 cap, UInt32 *size, void *dest, const void *src, UInt32 len) {
    *size = len;
    if (!dest) return noErr;
    if (cap < len) return kAudioHardwareBadPropertySizeError;
    if (len) memcpy(dest, src, len);
    return noErr;
}
static OSStatus property(AudioObjectID id, const Address *addr,
                         UInt32 qualifier_size, const void *qualifier,
                         UInt32 cap, UInt32 *size, void *dest) {
    if (!addr || !size) return kAudioHardwareIllegalOperationError;
    if (id < Plugin || id > Feed) return kAudioHardwareBadObjectError;
    UInt32 integer = 0;
    CFStringRef string = NULL;
    AudioObjectID objects[2];
    UInt32 count = 0;
    AudioObjectPropertyScope scope = addr->mScope;
    AudioObjectPropertySelector key = addr->mSelector;
    switch (key) {
    case kAudioObjectPropertyBaseClass: integer = kAudioObjectClassID; break;
    case kAudioObjectPropertyClass:
        integer = id == Plugin ? kAudioPlugInClassID : id == Device ? kAudioDeviceClassID : kAudioStreamClassID;
        break;
    case kAudioObjectPropertyOwner:
        integer = id == Plugin ? kAudioObjectUnknown : id == Device ? Plugin : Device;
        break;
    case kAudioObjectPropertyManufacturer: string = CFSTR("SpeakUp!"); break;
    case kAudioObjectPropertyName:
        string = id == Feed ? CFSTR("SpeakUp Microphone Feed") : CFSTR("SpeakUp Microphone"); break;
    case kAudioObjectPropertyOwnedObjects:
        if (id == Plugin) objects[count++] = Device;
        else if (id == Device) {
            if (scope != kAudioObjectPropertyScopeOutput) objects[count++] = Mic;
            if (scope != kAudioObjectPropertyScopeInput) objects[count++] = Feed;
        }
        return copy_value(cap, size, dest, objects, count * sizeof(*objects));
    default:
        if (id == Plugin) {
            switch (key) {
            case kAudioPlugInPropertyBundleID: string = uid(); break;
            case kAudioPlugInPropertyDeviceList: integer = Device; break;
            case kAudioPlugInPropertyTranslateUIDToDevice:
                if (dest && (!qualifier || qualifier_size != sizeof(CFStringRef)))
                    return kAudioHardwareBadPropertySizeError;
                if (qualifier && qualifier_size == sizeof(CFStringRef)) {
                    CFStringRef requested = *(const CFStringRef *)qualifier;
                    integer = requested && CFEqual(requested, uid()) ? Device : kAudioObjectUnknown;
                }
                break;
            case kAudioPlugInPropertyBoxList:
            case kAudioPlugInPropertyClockDeviceList: return copy_value(cap,size,dest,NULL,0);
            default: return kAudioHardwareUnknownPropertyError;
            }
        } else if (id == Device) {
            switch (key) {
            case kAudioDevicePropertyDeviceUID:
            case kAudioDevicePropertyModelUID: string = uid(); break;
            case kAudioDevicePropertyTransportType: integer = kAudioDeviceTransportTypeVirtual; break;
            case kAudioDevicePropertyRelatedDevices: integer = Device; break;
            case kAudioDevicePropertyDeviceIsAlive: integer = 1; break;
            case kAudioDevicePropertyDeviceIsRunning: integer = atomic_load(&clients) > 0; break;
            case kAudioDevicePropertyDeviceCanBeDefaultDevice: integer = scope == kAudioObjectPropertyScopeInput; break;
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertySafetyOffset: integer = 0; break;
            case kAudioDevicePropertyLatency: integer = scope == kAudioObjectPropertyScopeInput ? Delay : 0; break;
            case kAudioDevicePropertyZeroTimeStampPeriod: integer = Period; break;
            case kAudioObjectPropertyControlList: return copy_value(cap,size,dest,NULL,0);
            case kAudioDevicePropertyStreams:
                if (scope != kAudioObjectPropertyScopeOutput) objects[count++] = Mic;
                if (scope != kAudioObjectPropertyScopeInput) objects[count++] = Feed;
                return copy_value(cap,size,dest,objects,count * sizeof(*objects));
            case kAudioDevicePropertyNominalSampleRate: {
                Float64 rate = Rate;
                return copy_value(cap,size,dest,&rate,sizeof(rate));
            }
            case kAudioDevicePropertyAvailableNominalSampleRates: {
                AudioValueRange range = {Rate, Rate};
                return copy_value(cap,size,dest,&range,sizeof(range));
            }
            default: return kAudioHardwareUnknownPropertyError;
            }
        } else {
            switch (key) {
            case kAudioStreamPropertyIsActive: integer = atomic_load(&stream_active[id - Mic]); break;
            case kAudioStreamPropertyDirection: integer = id == Mic; break;
            case kAudioStreamPropertyTerminalType:
                integer = id == Mic ? kAudioStreamTerminalTypeMicrophone : kAudioStreamTerminalTypeLine;
                break;
            case kAudioStreamPropertyStartingChannel: integer = 1; break;
            case kAudioStreamPropertyLatency: integer = 0; break;
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat: {
                AudioStreamBasicDescription f = format();
                return copy_value(cap,size,dest,&f,sizeof(f));
            }
            case kAudioStreamPropertyAvailableVirtualFormats:
            case kAudioStreamPropertyAvailablePhysicalFormats: {
                AudioStreamRangedDescription f = {format(), {Rate, Rate}};
                return copy_value(cap,size,dest,&f,sizeof(f));
            }
            default: return kAudioHardwareUnknownPropertyError;
            }
        }
    }
    if (string) {
        OSStatus status = copy_value(cap,size,dest,&string,sizeof(string));
        if (dest && status == noErr) CFRetain(string);
        return status;
    }
    return copy_value(cap,size,dest,&integer,sizeof(integer));
}

static Boolean has(Driver d, AudioObjectID id, pid_t pid, const Address *addr) {
    UInt32 size;
    return property(id,addr,0,NULL,0,&size,NULL) == noErr;
}
static OSStatus settable(Driver d, AudioObjectID id, pid_t pid, const Address *addr, Boolean *out) {
    if (!out || !has(d,id,pid,addr)) return kAudioHardwareUnknownPropertyError;
    *out = id >= Mic && addr->mSelector == kAudioStreamPropertyIsActive;
    return noErr;
}
static OSStatus data_size(Driver d, AudioObjectID id, pid_t pid, const Address *addr,
                          UInt32 qsize, const void *q, UInt32 *size) {
    return property(id,addr,qsize,q,0,size,NULL);
}
static OSStatus get(Driver d, AudioObjectID id, pid_t pid, const Address *addr,
                    UInt32 qsize, const void *q, UInt32 cap, UInt32 *size, void *out) {
    return property(id,addr,qsize,q,cap,size,out);
}
static OSStatus set(Driver d, AudioObjectID id, pid_t pid, const Address *addr,
                    UInt32 qsize, const void *q, UInt32 len, const void *value) {
    Boolean writable;
    if (settable(d,id,pid,addr,&writable) != noErr || !writable)
        return kAudioHardwareUnknownPropertyError;
    if (len != sizeof(UInt32) || !value) return kAudioHardwareBadPropertySizeError;
    unsigned active = *(const UInt32 *)value != 0;
    if (atomic_exchange(&stream_active[id - Mic], active) != active && host)
        host->PropertiesChanged(host, id, 1, addr);
    return noErr;
}

static OSStatus start(Driver d, AudioObjectID id, UInt32 client) {
    if (id != Device) return kAudioHardwareBadDeviceError;
    atomic_fetch_add(&clients, 1);
    return noErr;
}
static OSStatus stop(Driver d, AudioObjectID id, UInt32 client) {
    if (id != Device) return kAudioHardwareBadDeviceError;
    atomic_fetch_sub(&clients, 1);
    return noErr;
}
static OSStatus timestamp(Driver d, AudioObjectID id, UInt32 client, Float64 *sample, UInt64 *ticks, UInt64 *seed) {
    uint64_t periods = (mach_absolute_time() - epoch) / (ticks_per_frame * Period);
    *sample = (double)periods * Period;
    *ticks = epoch + (uint64_t)(*sample * ticks_per_frame);
    *seed = 1;
    return noErr;
}
static OSStatus will_do(Driver d, AudioObjectID id, UInt32 client, UInt32 op, Boolean *will, Boolean *in_place) {
    *will = op == kAudioServerPlugInIOOperationReadInput || op == kAudioServerPlugInIOOperationWriteMix;
    *in_place = true;
    return noErr;
}
static OSStatus boundary(Driver d, AudioObjectID id, UInt32 client, UInt32 op, UInt32 frames, Cycle cycle) {
    return noErr;
}
static OSStatus perform(Driver d, AudioObjectID id, AudioObjectID stream, UInt32 client, UInt32 op,
                        UInt32 frames, Cycle cycle, void *buffer, void *secondary) {
    if (id != Device || !cycle || !buffer) return kAudioHardwareIllegalOperationError;
    float *samples = buffer;
    if (stream == Feed && op == kAudioServerPlugInIOOperationWriteMix) {
        uint64_t start = (uint64_t)(int64_t)cycle->mOutputTime.mSampleTime;
        if (!atomic_load(&stream_active[1])) return noErr;
        for (UInt32 i = 0; i < frames; ++i) {
            uint64_t index = start + i;
            uint32_t bits;
            memcpy(&bits, &samples[i], sizeof(bits));
            atomic_store_explicit(&ring[index % RingSize], (index << 32) | bits, memory_order_relaxed);
        }
        atomic_store_explicit(&last_end, start + frames, memory_order_release);
    } else if (stream == Mic && op == kAudioServerPlugInIOOperationReadInput) {
        uint64_t start = (uint64_t)(int64_t)cycle->mInputTime.mSampleTime - Delay;
        uint64_t end = atomic_load_explicit(&last_end, memory_order_acquire);
        Boolean active = atomic_load(&stream_active[0]);
        for (UInt32 i = 0; i < frames; ++i) {
            uint64_t index = start + i;
            uint64_t tagged = atomic_load_explicit(&ring[index % RingSize], memory_order_relaxed);
            uint32_t bits = active && index < end && end - index <= RingSize &&
                (uint32_t)(tagged >> 32) == (uint32_t)index ? (uint32_t)tagged : 0;
            memcpy(&samples[i], &bits, sizeof(bits));
        }
    }
    return noErr;
}

static AudioServerPlugInDriverInterface interface = {
    NULL, query, retain_driver, release_driver, initialise,
    create_device, destroy_device, client_event, client_event, configuration, configuration,
    has, settable, data_size, get, set, start, stop, timestamp, will_do,
    boundary, perform, boundary
};
