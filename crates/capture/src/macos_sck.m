#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <CoreGraphics/CoreGraphics.h>
#import <os/lock.h>

#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct CliprsSckDisplayInfo {
    uint32_t display_id;
    uint32_t width;
    uint32_t height;
    uint8_t is_primary;
} CliprsSckDisplayInfo;

typedef void (*CliprsSckVideoCallback)(
    const uint8_t *bgra_data,
    uint32_t stride,
    uint32_t width,
    uint32_t height,
    void *user_data
);

typedef void (*CliprsSckVideoErrorCallback)(
    const char *message,
    void *user_data
);

typedef struct CliprsSckVideoStream CliprsSckVideoStream;

static void cliprs_vid_write_err(char *err_buf, size_t err_buf_len, const char *msg) {
    if (!err_buf || err_buf_len == 0) {
        return;
    }
    if (!msg) {
        err_buf[0] = '\0';
        return;
    }
    snprintf(err_buf, err_buf_len, "%s", msg);
}

static void cliprs_vid_write_nserror(
    char *err_buf,
    size_t err_buf_len,
    const char *prefix,
    NSError *error
) {
    if (!err_buf || err_buf_len == 0) {
        return;
    }
    if (error != nil) {
        NSString *desc = error.localizedDescription ?: @"unknown error";
        NSString *domain = error.domain ?: @"unknown";
        snprintf(
            err_buf,
            err_buf_len,
            "%s: %s (domain=%s, code=%ld)",
            prefix,
            desc.UTF8String,
            domain.UTF8String,
            (long)error.code
        );
    } else {
        snprintf(err_buf, err_buf_len, "%s", prefix);
    }
}

/// Instant, non-prompting macOS Screen Recording permission preflight.
/// Returns 1 when Screen Recording access is already granted, 0 otherwise.
int cliprs_sck_video_preflight_permission(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int cliprs_sck_video_request_permission(void) {
    return CGRequestScreenCaptureAccess() ? 1 : 0;
}

/// Sort `SCDisplay` objects with the main display first, then left-to-right by display ID.
API_AVAILABLE(macos(13.0))
static NSArray<SCDisplay *> *cliprs_sorted_displays(NSArray<SCDisplay *> *displays) {
    if (!displays || displays.count <= 1) {
        return displays ?: @[];
    }
    CGDirectDisplayID mainId = CGMainDisplayID();
    return [displays sortedArrayUsingComparator:^NSComparisonResult(SCDisplay *a, SCDisplay *b) {
        BOOL aMain = (a.displayID == mainId);
        BOOL bMain = (b.displayID == mainId);
        if (aMain != bMain) {
            return aMain ? NSOrderedAscending : NSOrderedDescending;
        }
        if (a.frame.origin.x != b.frame.origin.x) {
            return a.frame.origin.x < b.frame.origin.x ? NSOrderedAscending : NSOrderedDescending;
        }
        if (a.frame.origin.y != b.frame.origin.y) {
            return a.frame.origin.y < b.frame.origin.y ? NSOrderedAscending : NSOrderedDescending;
        }
        if (a.displayID < b.displayID) return NSOrderedAscending;
        if (a.displayID > b.displayID) return NSOrderedDescending;
        return NSOrderedSame;
    }];
}

/// Fetch physical pixel dimensions for a display (falling back to point dimensions).
API_AVAILABLE(macos(13.0))
static void cliprs_display_pixel_size(SCDisplay *display, uint32_t *out_w, uint32_t *out_h) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display.displayID);
    if (mode != NULL) {
        size_t pw = CGDisplayModeGetPixelWidth(mode);
        size_t ph = CGDisplayModeGetPixelHeight(mode);
        CGDisplayModeRelease(mode);
        if (pw >= 2 && ph >= 2) {
            *out_w = (uint32_t)pw;
            *out_h = (uint32_t)ph;
            return;
        }
    }
    uint32_t fw = display.width > 0 ? (uint32_t)display.width : 1920;
    uint32_t fh = display.height > 0 ? (uint32_t)display.height : 1080;
    *out_w = fw;
    *out_h = fh;
}

/// Query shareable displays synchronously with a bounded timeout.
API_AVAILABLE(macos(13.0))
static NSArray<SCDisplay *> *cliprs_fetch_displays(char *err_buf, size_t err_buf_len) {
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block NSArray<SCDisplay *> *result = nil;
    __block NSError *fetchErr = nil;

    [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                               onScreenWindowsOnly:YES
                                                 completionHandler:^(SCShareableContent *content, NSError *error) {
        if (error != nil) {
            fetchErr = error;
        } else if (content != nil) {
            result = content.displays;
        }
        dispatch_semaphore_signal(sem);
    }];

    dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2500 * NSEC_PER_MSEC));
    if (dispatch_semaphore_wait(sem, timeout) != 0) {
        cliprs_vid_write_err(err_buf, err_buf_len, "timed out querying ScreenCaptureKit displays");
        return nil;
    }

    if (fetchErr != nil) {
        cliprs_vid_write_nserror(err_buf, err_buf_len, "SCShareableContent failed", fetchErr);
        return nil;
    }

    return cliprs_sorted_displays(result);
}

int cliprs_sck_list_displays(
    CliprsSckDisplayInfo *out_displays,
    size_t max_displays,
    size_t *out_count,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_count) {
        *out_count = 0;
    }
    if (!CGPreflightScreenCaptureAccess()) {
        cliprs_vid_write_err(err_buf, err_buf_len, "Screen Recording permission denied");
        return -1;
    }
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            NSArray<SCDisplay *> *displays = cliprs_fetch_displays(err_buf, err_buf_len);
            if (!displays) {
                return -1;
            }
            CGDirectDisplayID mainId = CGMainDisplayID();
            size_t count = displays.count;
            if (out_count) {
                *out_count = count;
            }
            if (out_displays && max_displays > 0) {
                size_t to_copy = count < max_displays ? count : max_displays;
                for (size_t i = 0; i < to_copy; i++) {
                    SCDisplay *d = displays[i];
                    uint32_t pw = 0;
                    uint32_t ph = 0;
                    cliprs_display_pixel_size(d, &pw, &ph);
                    out_displays[i].display_id = d.displayID;
                    out_displays[i].width = pw;
                    out_displays[i].height = ph;
                    out_displays[i].is_primary = (d.displayID == mainId) ? 1 : 0;
                }
            }
            return 0;
        }
    }
    cliprs_vid_write_err(err_buf, err_buf_len, "ScreenCaptureKit requires macOS 13.0 or newer");
    return -2;
}

API_AVAILABLE(macos(13.0))
@interface CliprsSckVideoCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    os_unfair_lock _cbLock;
    BOOL _stopped;
    CliprsSckVideoCallback _frameCb;
    CliprsSckVideoErrorCallback _errorCb;
    void *_userData;
    BOOL _screenOutputAdded;
}
@property (nonatomic, strong, nullable) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t videoQueue;
- (void)quiesceCallbacks;
- (void)detachOutputsAndReleaseStream;
@end

@implementation CliprsSckVideoCapture

- (instancetype)initWithFrameCallback:(CliprsSckVideoCallback)frameCb
                        errorCallback:(CliprsSckVideoErrorCallback)errorCb
                             userData:(void *)userData {
    self = [super init];
    if (self) {
        _cbLock = OS_UNFAIR_LOCK_INIT;
        _stopped = NO;
        _frameCb = frameCb;
        _errorCb = errorCb;
        _userData = userData;
        _screenOutputAdded = NO;
        _videoQueue = dispatch_queue_create("com.cliprs.sck.video", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

- (void)quiesceCallbacks {
    os_unfair_lock_lock(&_cbLock);
    _stopped = YES;
    _frameCb = NULL;
    _errorCb = NULL;
    _userData = NULL;
    os_unfair_lock_unlock(&_cbLock);
}

- (void)detachOutputsAndReleaseStream {
    SCStream *stream = self.stream;
    if (stream != nil) {
        if (_screenOutputAdded) {
            NSError *rmErr = nil;
            (void)[stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&rmErr];
            _screenOutputAdded = NO;
        }
        self.stream = nil;
    }
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeScreen) {
        return;
    }

    os_unfair_lock_lock(&_cbLock);
    BOOL stopped = _stopped;
    os_unfair_lock_unlock(&_cbLock);
    if (stopped) {
        return;
    }

    if (!sampleBuffer || !CMSampleBufferIsValid(sampleBuffer) ||
        !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }

    // Ignore idle/blank/suspended frames emitted by ScreenCaptureKit.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict != NULL) {
            CFTypeRef statusRef = CFDictionaryGetValue(dict, SCStreamFrameInfoStatus);
            if (statusRef != NULL && CFGetTypeID(statusRef) == CFNumberGetTypeID()) {
                NSInteger statusVal = 0;
                if (CFNumberGetValue((CFNumberRef)statusRef, kCFNumberNSIntegerType, &statusVal)) {
                    if (statusVal != SCFrameStatusComplete) {
                        return;
                    }
                }
            }
        }
    }

    CVImageBufferRef imageBuffer = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (imageBuffer == NULL) {
        return;
    }

    CVPixelBufferRef pixelBuffer = (CVPixelBufferRef)imageBuffer;
    if (CVPixelBufferLockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        return;
    }

    OSType pixFmt = CVPixelBufferGetPixelFormatType(pixelBuffer);
    if (pixFmt == kCVPixelFormatType_32BGRA) {
        const uint8_t *baseAddr = (const uint8_t *)CVPixelBufferGetBaseAddress(pixelBuffer);
        size_t bytesPerRow = CVPixelBufferGetBytesPerRow(pixelBuffer);
        size_t w = CVPixelBufferGetWidth(pixelBuffer);
        size_t h = CVPixelBufferGetHeight(pixelBuffer);

        if (baseAddr != NULL && w >= 2 && h >= 2 && bytesPerRow >= w * 4) {
            os_unfair_lock_lock(&_cbLock);
            if (!_stopped && _frameCb != NULL) {
                _frameCb(baseAddr, (uint32_t)bytesPerRow, (uint32_t)w, (uint32_t)h, _userData);
            }
            os_unfair_lock_unlock(&_cbLock);
        }
    }

    CVPixelBufferUnlockBaseAddress(pixelBuffer, kCVPixelBufferLock_ReadOnly);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    if (error == nil) {
        return;
    }
    NSString *desc = error.localizedDescription ?: @"ScreenCaptureKit video stream stopped";
    const char *utf8 = desc.UTF8String;
    os_unfair_lock_lock(&_cbLock);
    if (!_stopped && _errorCb != NULL && utf8 != NULL) {
        _errorCb(utf8, _userData);
    }
    os_unfair_lock_unlock(&_cbLock);
}

@end

struct CliprsSckVideoStream {
    void *capture_owner;
};

static uint32_t cliprs_round_even(uint32_t v) {
    uint32_t rounded = v & ~1u;
    return rounded < 2 ? 2 : rounded;
}

int cliprs_sck_video_start(
    int32_t display_index,
    uint32_t target_width,
    uint32_t target_height,
    uint32_t fps,
    int capture_cursor,
    CliprsSckVideoCallback frame_cb,
    CliprsSckVideoErrorCallback err_cb,
    void *user_data,
    CliprsSckVideoStream **out_stream,
    uint32_t *out_width,
    uint32_t *out_height,
    uint32_t *out_display_id,
    char *err_buf,
    size_t err_buf_len
) {
    if (!out_stream) {
        cliprs_vid_write_err(err_buf, err_buf_len, "out_stream must not be null");
        return -1;
    }
    *out_stream = NULL;

    if (!CGPreflightScreenCaptureAccess()) {
        cliprs_vid_write_err(err_buf, err_buf_len, "Screen Recording permission denied");
        return -3;
    }

    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            NSArray<SCDisplay *> *displays = cliprs_fetch_displays(err_buf, err_buf_len);
            if (!displays || displays.count == 0) {
                if (err_buf && err_buf[0] == '\0') {
                    cliprs_vid_write_err(err_buf, err_buf_len, "no macOS displays reported by ScreenCaptureKit");
                }
                return -1;
            }

            size_t idx = display_index >= 0 ? (size_t)display_index : 0;
            if (idx >= displays.count) {
                snprintf(
                    err_buf,
                    err_buf_len,
                    "macOS display index %zu out of range (%zu display(s) available)",
                    idx,
                    (size_t)displays.count
                );
                return -1;
            }

            SCDisplay *display = displays[idx];
            uint32_t native_w = 0;
            uint32_t native_h = 0;
            cliprs_display_pixel_size(display, &native_w, &native_h);

            uint32_t cfg_w = target_width > 0 ? target_width : native_w;
            uint32_t cfg_h = target_height > 0 ? target_height : native_h;
            cfg_w = cliprs_round_even(cfg_w);
            cfg_h = cliprs_round_even(cfg_h);

            // Prevent runaway raw BGRA frame sizes on 5K/6K Retina Source preset.
            const uint32_t max_w = 3840;
            const uint32_t max_h = 2160;
            if (cfg_w > max_w || cfg_h > max_h) {
                double sx = (double)max_w / (double)cfg_w;
                double sy = (double)max_h / (double)cfg_h;
                double scale = sx < sy ? sx : sy;
                cfg_w = cliprs_round_even((uint32_t)((double)cfg_w * scale));
                cfg_h = cliprs_round_even((uint32_t)((double)cfg_h * scale));
            }

            uint32_t clamped_fps = fps < 1 ? 1 : (fps > 120 ? 120 : fps);

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display
                                                              excludingWindows:@[]];

            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            cfg.width = cfg_w;
            cfg.height = cfg_h;
            cfg.pixelFormat = kCVPixelFormatType_32BGRA;
            cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)clamped_fps);
            cfg.queueDepth = 4;
            cfg.showsCursor = (capture_cursor != 0) ? YES : NO;
            cfg.scalesToFit = YES;
            cfg.capturesAudio = NO;
            cfg.colorSpaceName = kCGColorSpaceSRGB;

            CliprsSckVideoCapture *capture = [[CliprsSckVideoCapture alloc] initWithFrameCallback:frame_cb
                                                                                   errorCallback:err_cb
                                                                                        userData:user_data];

            SCStream *stream = [[SCStream alloc] initWithFilter:filter
                                                  configuration:cfg
                                                       delegate:capture];
            capture.stream = stream;

            NSError *addErr = nil;
            BOOL added = [stream addStreamOutput:capture
                                            type:SCStreamOutputTypeScreen
                              sampleHandlerQueue:capture.videoQueue
                                           error:&addErr];
            if (!added) {
                cliprs_vid_write_nserror(err_buf, err_buf_len, "addStreamOutput(screen) failed", addErr);
                [capture detachOutputsAndReleaseStream];
                return -1;
            }
            capture->_screenOutputAdded = YES;

            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            __block NSError *startErr = nil;
            [stream startCaptureWithCompletionHandler:^(NSError *error) {
                startErr = error;
                dispatch_semaphore_signal(startSem);
            }];

            dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(3000 * NSEC_PER_MSEC));
            if (dispatch_semaphore_wait(startSem, timeout) != 0) {
                cliprs_vid_write_err(err_buf, err_buf_len, "timed out starting ScreenCaptureKit video capture");
                [capture quiesceCallbacks];
                [capture detachOutputsAndReleaseStream];
                return -1;
            }

            if (startErr != nil) {
                cliprs_vid_write_nserror(err_buf, err_buf_len, "SCStream startCapture failed", startErr);
                [capture quiesceCallbacks];
                [capture detachOutputsAndReleaseStream];
                return -1;
            }

            CliprsSckVideoStream *handle = (CliprsSckVideoStream *)malloc(sizeof(CliprsSckVideoStream));
            if (!handle) {
                cliprs_vid_write_err(err_buf, err_buf_len, "out of memory allocating SCK video handle");
                [capture quiesceCallbacks];
                [stream stopCaptureWithCompletionHandler:^(__unused NSError *e) {}];
                [capture detachOutputsAndReleaseStream];
                return -1;
            }
            handle->capture_owner = (void *)CFBridgingRetain(capture);

            if (out_width) *out_width = cfg_w;
            if (out_height) *out_height = cfg_h;
            if (out_display_id) *out_display_id = display.displayID;
            *out_stream = handle;
            return 0;
        }
    }

    cliprs_vid_write_err(err_buf, err_buf_len, "ScreenCaptureKit requires macOS 13.0 or newer");
    return -2;
}

void cliprs_sck_video_stop(CliprsSckVideoStream *stream) {
    if (!stream) {
        return;
    }
    if (@available(macOS 13.0, *)) {
        @autoreleasepool {
            CliprsSckVideoCapture *capture =
                (CliprsSckVideoCapture *)CFBridgingRelease(stream->capture_owner);
            stream->capture_owner = NULL;
            free(stream);

            if (!capture) {
                return;
            }

            [capture quiesceCallbacks];

            SCStream *scStream = capture.stream;
            if (scStream != nil) {
                dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
                [scStream stopCaptureWithCompletionHandler:^(__unused NSError *error) {
                    dispatch_semaphore_signal(stopSem);
                }];
                dispatch_time_t timeout =
                    dispatch_time(DISPATCH_TIME_NOW, (int64_t)(3000 * NSEC_PER_MSEC));
                (void)dispatch_semaphore_wait(stopSem, timeout);
            }

            [capture detachOutputsAndReleaseStream];
        }
    } else {
        free(stream);
    }
}

// Read the foreground process without launching helper processes on every poll.
int32_t cliprs_frontmost_app(char *name, char *bundle, char *path, size_t capacity) {
    @autoreleasepool {
        NSRunningApplication *app = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (!app || app.terminated) return 0;
        strlcpy(name, app.localizedName.UTF8String ?: "", capacity);
        strlcpy(bundle, app.bundleIdentifier.UTF8String ?: "", capacity);
        strlcpy(path, app.executableURL.path.UTF8String ?: "", capacity);
        return app.processIdentifier;
    }
}
