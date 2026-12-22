#import <AVFoundation/AVFoundation.h>
#import <CoreImage/CoreImage.h>
#import <ImageIO/ImageIO.h>
#import <TargetConditionals.h>
#include <stdio.h>

typedef void (*DeviceCallback)(void *, const char *, const char *);
typedef void (*JPEGCallback)(void *, const unsigned char *, size_t);
typedef int (*StopCallback)(void *);

static NSArray<AVCaptureDevice *> *cameras(void) {
    NSMutableArray *types = [NSMutableArray arrayWithObject:AVCaptureDeviceTypeBuiltInWideAngleCamera];
    if (@available(macOS 14.0, iOS 17.0, *)) {
        [types addObject:AVCaptureDeviceTypeExternal];
        [types addObject:AVCaptureDeviceTypeContinuityCamera];
    }
    return [AVCaptureDeviceDiscoverySession discoverySessionWithDeviceTypes:types
                                                                mediaType:AVMediaTypeVideo
                                                                 position:AVCaptureDevicePositionUnspecified].devices;
}

static BOOL available(AVCaptureDevice *camera) {
    return camera.connected && [camera.uniqueID caseInsensitiveCompare:@"B02ED366-BA13-4BAC-8466-DAB51414921F"] != NSOrderedSame;
}

void speakup_cameras(void *ctx, DeviceCallback device) {
    @autoreleasepool {
        NSArray<AVCaptureDevice *> *devices = cameras();
#if TARGET_OS_OSX
        // Prefer the MacBook camera on first use, even with Continuity Camera nearby.
        for (AVCaptureDevice *camera in devices) {
            if (available(camera) && [camera.deviceType isEqualToString:AVCaptureDeviceTypeBuiltInWideAngleCamera]) {
                device(ctx, camera.uniqueID.UTF8String, camera.localizedName.UTF8String);
            }
        }
#endif
        for (AVCaptureDevice *camera in devices) {
#if TARGET_OS_OSX
            if ([camera.deviceType isEqualToString:AVCaptureDeviceTypeBuiltInWideAngleCamera]) continue;
#endif
            if (available(camera)) {
                device(ctx, camera.uniqueID.UTF8String, camera.localizedName.UTF8String);
            }
        }
    }
}

// The delegate only holds the latest buffer. Rust callbacks stay on the capture
// thread, even if AVFoundation delivers a late frame during shutdown.
@interface SpeakUpFrames : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate>
@property(atomic, strong) CIImage *latest;
@end

@implementation SpeakUpFrames
- (void)captureOutput:(AVCaptureOutput *)output didOutputSampleBuffer:(CMSampleBufferRef)sample
       fromConnection:(AVCaptureConnection *)connection {
    @autoreleasepool {
        CVImageBufferRef buffer = CMSampleBufferGetImageBuffer(sample);
        if (buffer) self.latest = [CIImage imageWithCVPixelBuffer:buffer];
    }
}
@end

static NSData *encode(CIContext *encoder, CIImage *image, CGColorSpaceRef colour) {
    CGSize size = image.extent.size;
    CGFloat scale = MIN(1280 / MAX(size.width, size.height), 720 / MIN(size.width, size.height));
    if (scale < 1) image = [image imageByApplyingTransform:CGAffineTransformMakeScale(scale, scale)];
    for (NSNumber *quality in @[@0.72, @0.45]) {
        NSData *frame = [encoder JPEGRepresentationOfImage:image colorSpace:colour
            options:@{(__bridge NSString *)kCGImageDestinationLossyCompressionQuality: quality}];
        if (frame.length && frame.length < 512 * 1024) return frame;
    }
    return nil;
}

int speakup_camera_run(const char *id, void *ctx, JPEGCallback jpeg, StopCallback stopped,
                       char *error, size_t error_len) {
    @autoreleasepool {
        if (stopped(ctx)) return 0;
        AVCaptureDevice *camera = nil;
        NSString *selected = [NSString stringWithUTF8String:id];
        for (AVCaptureDevice *candidate in cameras()) {
            if ([candidate.uniqueID isEqualToString:selected] && available(candidate)) {
                camera = candidate;
                break;
            }
        }
        if (!camera) {
            snprintf(error, error_len, "The selected camera disconnected. Refresh cameras and try again.");
            return -1;
        }

        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] == AVAuthorizationStatusNotDetermined) {
            // A pending system prompt can outlive this route. Never capture ctx in the block.
            dispatch_semaphore_t answered = dispatch_semaphore_create(0);
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
                (void)granted;
                dispatch_semaphore_signal(answered);
            }];
            while (dispatch_semaphore_wait(answered, dispatch_time(DISPATCH_TIME_NOW, 75 * NSEC_PER_MSEC))) {
                if (stopped(ctx)) return 0;
            }
        }
        if (stopped(ctx)) return 0;
        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] != AVAuthorizationStatusAuthorized) {
            snprintf(error, error_len, "Allow camera access for SpeakUp! in Privacy & Security and try again.");
            return -1;
        }

        AVCaptureSession *session = [[AVCaptureSession alloc] init];
#if TARGET_OS_IOS
        session.automaticallyConfiguresApplicationAudioSession = NO;
#endif
        AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:camera error:NULL];
        AVCaptureVideoDataOutput *output = [[AVCaptureVideoDataOutput alloc] init];
        output.alwaysDiscardsLateVideoFrames = YES;
        if (!input || ![session canAddInput:input]) {
            snprintf(error, error_len, "Could not open the selected camera. Check if another app is using it.");
            return -1;
        }
        [session addInput:input];
        if ([session canSetSessionPreset:AVCaptureSessionPreset1280x720]) {
            session.sessionPreset = AVCaptureSessionPreset1280x720;
        }
        if (![session canAddOutput:output]) {
            snprintf(error, error_len, "The selected camera cannot deliver video.");
            return -1;
        }
        [session addOutput:output];
#if TARGET_OS_IOS
        if (@available(iOS 17.0, *)) {
            AVCaptureConnection *video = [output connectionWithMediaType:AVMediaTypeVideo];
            AVCaptureDeviceRotationCoordinator *rotation =
                [[AVCaptureDeviceRotationCoordinator alloc] initWithDevice:camera previewLayer:nil];
            CGFloat angle = rotation.videoRotationAngleForHorizonLevelCapture;
            if ([video isVideoRotationAngleSupported:angle]) video.videoRotationAngle = angle;
        }
#endif
        SpeakUpFrames *frames = [[SpeakUpFrames alloc] init];
        dispatch_queue_t queue = dispatch_queue_create("com.mattmodecode.speakup.camera", DISPATCH_QUEUE_SERIAL);
        [output setSampleBufferDelegate:frames queue:queue];
        if (stopped(ctx)) return 0;
        [session startRunning];

        CIContext *encoder = [CIContext contextWithOptions:nil];
        CGColorSpaceRef colour = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        CIImage *previous = nil;
        NSTimeInterval last = NSProcessInfo.processInfo.systemUptime;
        int result = 0;
        while (!stopped(ctx)) {
            @autoreleasepool {
                NSTimeInterval now = NSProcessInfo.processInfo.systemUptime;
                if (!session.running || !camera.connected || now - last > 5) {
                    snprintf(error, error_len, "Camera video stopped. Check the camera and request sharing again.");
                    result = -1;
                    break;
                }
                CIImage *image = frames.latest;
                if (image && image != previous) {
                    previous = image;
                    NSData *frame = encode(encoder, image, colour);
                    if (frame && !stopped(ctx)) {
                        jpeg(ctx, frame.bytes, frame.length);
                        last = now;
                    }
                }
                NSTimeInterval delay = (1.0 / 15) - (NSProcessInfo.processInfo.systemUptime - now);
                if (delay > 0) [NSThread sleepForTimeInterval:delay];
            }
        }
        [output setSampleBufferDelegate:nil queue:NULL];
        [session stopRunning];
        CGColorSpaceRelease(colour);
        return result;
    }
}
