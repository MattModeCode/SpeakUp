// The receiving app owns one publisher per approved route. No physical capture here.
#import <CoreMedia/CoreMedia.h>
#import <CoreMediaIO/CMIOHardware.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>

enum { Width = 1280, Height = 720 };

typedef struct {
    CMIODeviceID device;
    CMIOStreamID sink;
    CMSimpleQueueRef queue;
    CVPixelBufferPoolRef pool;
    CMVideoFormatDescriptionRef format;
    CFAbsoluteTime fullSince;
} Publisher;

static bool locate(Publisher *p) {
    CFStringRef uid = CFSTR("B02ED366-BA13-4BAC-8466-DAB51414921F");
    AudioValueTranslation lookup = { &uid, sizeof(uid), &p->device, sizeof(p->device) };
    CMIOObjectPropertyAddress address = { kCMIOHardwarePropertyDeviceForUID, kCMIOObjectPropertyScopeGlobal, 0 };
    UInt32 size;
    if (CMIOObjectGetPropertyData(kCMIOObjectSystemObject, &address, 0, NULL,
                                  sizeof(lookup), &size, &lookup) || !p->device) return false;

    // The extension has exactly one source and one sink. Stream order is unspecified.
    CMIOStreamID streams[2];
    address.mSelector = kCMIODevicePropertyStreams;
    if (CMIOObjectGetPropertyData(p->device, &address, 0, NULL, sizeof(streams), &size, streams)
        || size != sizeof(streams)) return false;
    address.mSelector = kCMIOStreamPropertyDirection;
    for (int i = 0; i < 2; i++) {
        UInt32 direction = 1;
        if (!CMIOObjectGetPropertyData(streams[i], &address, 0, NULL, sizeof(direction), &size, &direction)
            && direction == 0) {
            p->sink = streams[i];
            return true;
        }
    }
    return false;
}

int speakup_webcam_ready(void) {
    @autoreleasepool {
        Publisher p = {0};
        return locate(&p);
    }
}

static void dispose(Publisher *p) {
    if (p->queue) CFRelease(p->queue);
    if (p->format) CFRelease(p->format);
    if (p->pool) CVPixelBufferPoolRelease(p->pool);
    free(p);
}

static bool makePool(Publisher *p) {
    NSDictionary *attributes = @{
        (id)kCVPixelBufferWidthKey: @(Width),
        (id)kCVPixelBufferHeightKey: @(Height),
        (id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA),
        (id)kCVPixelBufferIOSurfacePropertiesKey: @{},
        (id)kCVPixelBufferCGBitmapContextCompatibilityKey: @YES,
    };
    return !CVPixelBufferPoolCreate(NULL, NULL, (__bridge CFDictionaryRef)attributes, &p->pool)
        && !CMVideoFormatDescriptionCreate(NULL, kCVPixelFormatType_32BGRA, Width, Height, NULL, &p->format);
}

// The producer polls capacity on each frame and needs no callback state.
static void queueChanged(CMIOStreamID stream, void *token, void *context) {
    (void)stream;
    (void)token;
    (void)context;
}

void *speakup_webcam_open(char *error, size_t error_len) {
    @autoreleasepool {
        Publisher *p = calloc(1, sizeof(*p));
        if (!p || !makePool(p)) {
            snprintf(error, error_len, "Could not allocate SpeakUp Camera buffers.");
        } else if (!locate(p)) {
            snprintf(error, error_len, "Enable the SpeakUp Camera extension in System Settings.");
        } else {
            OSStatus status = CMIOStreamCopyBufferQueue(p->sink, queueChanged, NULL, &p->queue);
            if (!status && p->queue) {
                status = CMIODeviceStartStream(p->device, p->sink);
                if (!status) return p;
            }
            snprintf(error, error_len, "Could not start SpeakUp Camera (CoreMediaIO %d).", (int)status);
        }
        if (p) dispose(p);
        return NULL;
    }
}

static CGImageRef decode(const unsigned char *jpeg, size_t len) {
    if (!jpeg || len < 4 || len > 512 * 1024 || jpeg[0] != 0xff || jpeg[1] != 0xd8) return NULL;
    NSData *data = [NSData dataWithBytesNoCopy:(void *)jpeg length:len freeWhenDone:NO];
    CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)data, NULL);
    if (!source) return NULL;
    NSDictionary *properties = CFBridgingRelease(CGImageSourceCopyPropertiesAtIndex(source, 0, NULL));
    NSInteger w = [properties[(id)kCGImagePropertyPixelWidth] integerValue];
    NSInteger h = [properties[(id)kCGImagePropertyPixelHeight] integerValue];
    CGImageRef image = NULL;
    if (w > 0 && w <= 1280 && h > 0 && h <= 1280 && CGImageSourceGetType(source)
        && CFEqual(CGImageSourceGetType(source), CFSTR("public.jpeg"))) {
        image = CGImageSourceCreateImageAtIndex(source, 0, NULL);
    }
    CFRelease(source);
    return image;
}

static bool draw(CVPixelBufferRef pixels, CGImageRef image) {
    if (CVPixelBufferLockBaseAddress(pixels, 0)) return false;
    CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
    CGContextRef context = CGBitmapContextCreate(CVPixelBufferGetBaseAddress(pixels), Width, Height, 8,
        CVPixelBufferGetBytesPerRow(pixels), space, kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst);
    CGColorSpaceRelease(space);
    if (context) {
        CGContextSetRGBFillColor(context, 0, 0, 0, 1);
        CGContextFillRect(context, CGRectMake(0, 0, Width, Height));
        CGFloat w = CGImageGetWidth(image), h = CGImageGetHeight(image);
        CGFloat scale = MIN(Width / w, Height / h);
        w = round(w * scale);
        h = round(h * scale);
        CGContextDrawImage(context, CGRectMake(floor((Width - w) / 2), floor((Height - h) / 2), w, h), image);
        CGContextRelease(context);
    }
    CVPixelBufferUnlockBaseAddress(pixels, 0);
    return context != NULL;
}

int speakup_webcam_write(void *ctx, const unsigned char *jpeg, size_t len) {
    @autoreleasepool {
        Publisher *p = ctx;
        if (!p) return -1;
        // Drop under transient backpressure. Reopen after a lost extension connection.
        if (CMSimpleQueueGetCount(p->queue) >= CMSimpleQueueGetCapacity(p->queue)) {
            CFAbsoluteTime now = CFAbsoluteTimeGetCurrent();
            if (!p->fullSince) p->fullSince = now;
            return now - p->fullSince > 1 ? -1 : 0;
        }
        p->fullSince = 0;
        CGImageRef image = decode(jpeg, len);
        if (!image) return -1;
        NSDictionary *limits = @{ (id)kCVPixelBufferPoolAllocationThresholdKey: @8 };
        CVPixelBufferRef pixels = NULL;
        CVReturn status = CVPixelBufferPoolCreatePixelBufferWithAuxAttributes(NULL, p->pool,
            (__bridge CFDictionaryRef)limits, &pixels);
        bool rendered = !status && draw(pixels, image);
        CGImageRelease(image);
        if (!pixels) return status == kCVReturnWouldExceedAllocationThreshold ? 0 : -1;

        CMSampleTimingInfo timing = { CMTimeMake(1, 15), CMClockGetTime(CMClockGetHostTimeClock()), kCMTimeInvalid };
        CMSampleBufferRef sample = NULL;
        if (rendered) CMSampleBufferCreateReadyWithImageBuffer(NULL, pixels, p->format, &timing, &sample);
        CVPixelBufferRelease(pixels);
        if (!sample) return -1;
        // Transfer the create reference to the sink when enqueue succeeds.
        if (CMSimpleQueueEnqueue(p->queue, sample)) {
            CFRelease(sample);
            return -1;
        }
        return 0;
    }
}

void speakup_webcam_close(void *ctx) {
    @autoreleasepool {
        Publisher *p = ctx;
        if (!p) return;
        CMIODeviceStopStream(p->device, p->sink);
        dispose(p);
    }
}
