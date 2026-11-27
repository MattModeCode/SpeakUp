// The stereo render pin and mono capture pin use 48 kHz signed 16-bit PCM.
// Windows' shared audio engine multiplexes application clients on each pin.
#pragma once

// These methods raise IRQL with a spinlock, and pageable code calls clear().
// Keep them out of line in non-paged code, or a page fault can bugcheck Windows.
// build.ps1 checks their placement in the linker map.
#pragma code_seg(push)
#pragma code_seg()

struct MicrophoneFeed {
    static constexpr ULONG Capacity = 960; // At most 20 ms of audio.
    KSPIN_LOCK lock;
    SHORT samples[Capacity];
    ULONG head;
    ULONG available;

    __declspec(noinline) void clear()
    {
        KIRQL irql;
        KeAcquireSpinLock(&lock, &irql);
        head = 0;
        available = 0;
        KeReleaseSpinLock(&lock, irql);
    }

    __declspec(noinline) void write(const SHORT* stereo, ULONG frames)
    {
        if (frames > Capacity) {
            stereo += (frames - Capacity) * 2;
            frames = Capacity;
        }
        KIRQL irql;
        KeAcquireSpinLock(&lock, &irql);
        for (ULONG i = 0; i < frames; ++i) {
            samples[head] = static_cast<SHORT>((static_cast<LONG>(stereo[2*i]) + stereo[2*i+1]) / 2);
            head = (head + 1) % Capacity;
        }
        available = min(Capacity, available + frames);
        KeReleaseSpinLock(&lock, irql);
    }

    __declspec(noinline) void read(SHORT* mono, ULONG frames)
    {
        KIRQL irql;
        KeAcquireSpinLock(&lock, &irql);
        ULONG count = min(available, frames);
        ULONG tail = (head + Capacity - available) % Capacity;
        for (ULONG i = 0; i < count; ++i) {
            mono[i] = samples[tail];
            tail = (tail + 1) % Capacity;
        }
        available -= count;
        KeReleaseSpinLock(&lock, irql);
        RtlZeroMemory(mono + count, (frames - count) * sizeof(SHORT));
    }
};

#pragma code_seg(pop)
