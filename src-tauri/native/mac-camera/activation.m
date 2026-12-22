#import <Foundation/Foundation.h>
#import <Security/Security.h>
#import <SystemExtensions/SystemExtensions.h>

static NSString *const identifier = @"com.mattmodecode.speakup.camera";

@interface CameraSetup : NSObject <OSSystemExtensionRequestDelegate>
@property(nonatomic) int status;
@property(nonatomic, copy) NSString *error;
@end

@implementation CameraSetup
- (OSSystemExtensionReplacementAction)request:(OSSystemExtensionRequest *)request
                 actionForReplacingExtension:(OSSystemExtensionProperties *)existing
                               withExtension:(OSSystemExtensionProperties *)next {
    return OSSystemExtensionReplacementActionReplace;
}
- (void)requestNeedsUserApproval:(OSSystemExtensionRequest *)request {
    self.status = 1;
}
- (void)request:(OSSystemExtensionRequest *)request didFinishWithResult:(OSSystemExtensionRequestResult)result {
    self.status = result == OSSystemExtensionRequestWillCompleteAfterReboot ? 2 : 0;
}
- (void)request:(OSSystemExtensionRequest *)request didFailWithError:(NSError *)error {
    self.status = -1;
    self.error = error.localizedDescription;
}
@end

static BOOL hasInstallEntitlement(void) {
    SecTaskRef task = SecTaskCreateFromSelf(NULL);
    if (!task) return NO;
    id value = CFBridgingRelease(SecTaskCopyValueForEntitlement(task,
        CFSTR("com.apple.developer.system-extension.install"), NULL));
    CFRelease(task);
    return [value isEqual:@YES];
}

// Called on a blocking worker. Keep the delegate alive across the system approval UI.
int speakup_webcam_setup(int action, char *error, size_t len) {
    @autoreleasepool {
        static CameraSetup *setup;
        static dispatch_queue_t queue;
        static dispatch_once_t once;
        dispatch_once(&once, ^{
            setup = [CameraSetup new];
            queue = dispatch_queue_create("com.mattmodecode.speakup.camera.setup", DISPATCH_QUEUE_SERIAL);
        });
        NSString *path = NSBundle.mainBundle.bundlePath;
        NSString *extension = [NSString stringWithFormat:@"%@/Contents/Library/SystemExtensions/%@.systemextension", path, identifier];
        if (!hasInstallEntitlement() || ![NSFileManager.defaultManager fileExistsAtPath:extension]) return 3;
        if (![path.stringByResolvingSymlinksInPath hasPrefix:@"/Applications/"]) return 4;
        __block int status;
        dispatch_sync(queue, ^{
            if (action && setup.status != 1 && setup.status != 2) {
                OSSystemExtensionRequest *request = action == 1
                    ? [OSSystemExtensionRequest activationRequestForExtension:identifier queue:queue]
                    : [OSSystemExtensionRequest deactivationRequestForExtension:identifier queue:queue];
                request.delegate = setup;
                setup.status = 1;
                [OSSystemExtensionManager.sharedManager submitRequest:request];
            }
            status = setup.status;
            if (status == -1) {
                snprintf(error, len, "%s", setup.error.UTF8String);
                setup.status = 0;
            }
        });
        return status;
    }
}
