#import <Foundation/Foundation.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreGraphics/CoreGraphics.h>
#import <os/lock.h>

#include <math.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef void (*CliprsSckAudioCallback)(
    const float *interleaved_samples,
    size_t frame_count,
    uint32_t sample_rate,
    uint16_t channels,
    void *user_data
);

typedef void (*CliprsSckErrorCallback)(
    const char *message,
    void *user_data
);

typedef struct CliprsSckAudioStream CliprsSckAudioStream;

static void cliprs_write_err(char *err_buf, size_t err_buf_len, const char *msg) {
    if (!err_buf || err_buf_len == 0) {
        return;
    }
    if (!msg) {
        err_buf[0] = '\0';
        return;
    }
    snprintf(err_buf, err_buf_len, "%s", msg);
}

static void cliprs_write_nserror(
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

/// Convert `channels` planar float32 channel buffers of `frame_count` frames each
/// into interleaved float32 samples in `out_interleaved` (`frame_count * channels` floats).
/// Non-finite samples are sanitized to `0.0f`.
void cliprs_sck_interleave_planar_f32(
    const float *const *planes,
    uint16_t channels,
    size_t frame_count,
    float *out_interleaved
) {
    if (!planes || !out_interleaved || channels == 0 || frame_count == 0) {
        return;
    }
    if (channels == 2) {
        const float *left = planes[0];
        const float *right = planes[1];
        if (!left || !right) {
            memset(out_interleaved, 0, frame_count * 2 * sizeof(float));
            return;
        }
        for (size_t i = 0; i < frame_count; i++) {
            float l = left[i];
            float r = right[i];
            out_interleaved[i * 2] = isfinite(l) ? l : 0.0f;
            out_interleaved[i * 2 + 1] = isfinite(r) ? r : 0.0f;
        }
        return;
    }
    for (size_t i = 0; i < frame_count; i++) {
        size_t base = i * (size_t)channels;
        for (uint16_t c = 0; c < channels; c++) {
            const float *plane = planes[c];
            float v = plane ? plane[i] : 0.0f;
            out_interleaved[base + c] = isfinite(v) ? v : 0.0f;
        }
    }
}

API_AVAILABLE(macos(13.0))
@interface CliprsSckAudioCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    os_unfair_lock _cbLock;
    BOOL _stopped;
    CliprsSckAudioCallback _audioCb;
    CliprsSckErrorCallback _errorCb;
    void *_userData;
    float *_scratch;
    size_t _scratchCap;
    BOOL _audioOutputAdded;
    BOOL _screenOutputAdded;
}
@property (nonatomic, strong, nullable) SCStream *stream;
@property (nonatomic, strong) dispatch_queue_t audioQueue;
@property (nonatomic, strong) dispatch_queue_t videoQueue;
- (void)quiesceCallbacks;
- (void)detachOutputsAndReleaseStream;
@end

@implementation CliprsSckAudioCapture

- (instancetype)initWithAudioCallback:(CliprsSckAudioCallback)audioCb
                        errorCallback:(CliprsSckErrorCallback)errorCb
                             userData:(void *)userData {
    self = [super init];
    if (self) {
        _cbLock = OS_UNFAIR_LOCK_INIT;
        _stopped = NO;
        _audioCb = audioCb;
        _errorCb = errorCb;
        _userData = userData;
        _scratch = NULL;
        _scratchCap = 0;
        _audioOutputAdded = NO;
        _screenOutputAdded = NO;
        _audioQueue = dispatch_queue_create("com.cliprs.sck.audio", DISPATCH_QUEUE_SERIAL);
        _videoQueue = dispatch_queue_create("com.cliprs.sck.video_dummy", DISPATCH_QUEUE_SERIAL);
    }
    return self;
}

- (void)quiesceCallbacks {
    os_unfair_lock_lock(&_cbLock);
    _stopped = YES;
    _audioCb = NULL;
    _errorCb = NULL;
    _userData = NULL;
    os_unfair_lock_unlock(&_cbLock);
}

- (void)detachOutputsAndReleaseStream {
    SCStream *stream = self.stream;
    if (stream != nil) {
        if (_audioOutputAdded) {
            NSError *rmAudioErr = nil;
            (void)[stream removeStreamOutput:self type:SCStreamOutputTypeAudio error:&rmAudioErr];
            _audioOutputAdded = NO;
        }
        if (_screenOutputAdded) {
            NSError *rmScreenErr = nil;
            (void)[stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&rmScreenErr];
            _screenOutputAdded = NO;
        }
        self.stream = nil;
    }
}

- (void)dealloc {
    if (_scratch) {
        free(_scratch);
        _scratch = NULL;
        _scratchCap = 0;
    }
}

- (float *)ensureScratchCapacity:(size_t)neededFloats {
    if (neededFloats <= _scratchCap && _scratch != NULL) {
        return _scratch;
    }
    size_t newCap = _scratchCap > 0 ? _scratchCap : 4096;
    while (newCap < neededFloats) {
        if (newCap > SIZE_MAX / 2) {
            newCap = neededFloats;
            break;
        }
        newCap *= 2;
    }
    float *grown = (float *)realloc(_scratch, newCap * sizeof(float));
    if (!grown) {
        return NULL;
    }
    _scratch = grown;
    _scratchCap = newCap;
    return _scratch;
}

- (void)deliverSamples:(const float *)samples
            frameCount:(size_t)frames
            sampleRate:(uint32_t)sr
              channels:(uint16_t)ch {
    if (!samples || frames == 0 || sr == 0 || ch == 0) {
        return;
    }
    os_unfair_lock_lock(&_cbLock);
    if (!_stopped && _audioCb != NULL) {
        _audioCb(samples, frames, sr, ch, _userData);
    }
    os_unfair_lock_unlock(&_cbLock);
}

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (type != SCStreamOutputTypeAudio) {
        return;
    }

    os_unfair_lock_lock(&_cbLock);
    BOOL alreadyStopped = _stopped;
    os_unfair_lock_unlock(&_cbLock);
    if (alreadyStopped) {
        return;
    }

    if (!sampleBuffer || !CMSampleBufferIsValid(sampleBuffer) ||
        !CMSampleBufferDataIsReady(sampleBuffer)) {
        return;
    }

    CMItemCount rawNumFrames = CMSampleBufferGetNumSamples(sampleBuffer);
    if (rawNumFrames <= 0) {
        return;
    }
    size_t numFrames = (size_t)rawNumFrames;

    CMFormatDescriptionRef fmtDesc = CMSampleBufferGetFormatDescription(sampleBuffer);
    const AudioStreamBasicDescription *asbd =
        fmtDesc ? CMAudioFormatDescriptionGetStreamBasicDescription(fmtDesc) : NULL;
    if (!asbd || asbd->mFormatID != kAudioFormatLinearPCM ||
        asbd->mSampleRate <= 0.0 || asbd->mChannelsPerFrame == 0) {
        return;
    }
    if ((asbd->mFormatFlags & kAudioFormatFlagIsBigEndian) != 0) {
        return;
    }

    uint32_t sampleRate = (uint32_t)(asbd->mSampleRate + 0.5);
    BOOL isFloat = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    BOOL isSignedInt = (asbd->mFormatFlags & kAudioFormatFlagIsSignedInteger) != 0;
    BOOL isNonInterleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    uint32_t bitsPerChannel = asbd->mBitsPerChannel;

    // Query required AudioBufferList size first so multi-buffer planar layouts never overflow.
    size_t ablSize = 0;
    OSStatus status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        &ablSize,
        NULL,
        0,
        NULL,
        NULL,
        0,
        NULL
    );
    if (status != noErr || ablSize < sizeof(AudioBufferList)) {
        return;
    }

    _Alignas(AudioBufferList) uint8_t stackAbl[sizeof(AudioBufferList) + sizeof(AudioBuffer) * 8];
    AudioBufferList *abl = NULL;
    void *heapAbl = NULL;
    if (ablSize <= sizeof(stackAbl)) {
        abl = (AudioBufferList *)stackAbl;
    } else {
        heapAbl = malloc(ablSize);
        if (!heapAbl) {
            return;
        }
        abl = (AudioBufferList *)heapAbl;
    }

    CMBlockBufferRef blockBuffer = NULL;
    status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        ablSize,
        NULL,
        NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &blockBuffer
    );

    if (status != noErr || abl->mNumberBuffers == 0) {
        if (blockBuffer) {
            CFRelease(blockBuffer);
        }
        if (heapAbl) {
            free(heapAbl);
        }
        return;
    }

    BOOL treatAsPlanar = isNonInterleaved || (abl->mNumberBuffers > 1);

    if (isFloat && bitsPerChannel == 32) {
        if (treatAsPlanar) {
            UInt32 numBufs = abl->mNumberBuffers;
            if (numBufs > 0 && numBufs <= 16) {
                const float *planes[16];
                size_t validFrames = numFrames;
                for (UInt32 b = 0; b < numBufs; b++) {
                    const AudioBuffer *ab = &abl->mBuffers[b];
                    if (ab->mData == NULL) {
                        validFrames = 0;
                        break;
                    }
                    planes[b] = (const float *)ab->mData;
                    size_t avail = (size_t)ab->mDataByteSize / sizeof(float);
                    if (avail < validFrames) {
                        validFrames = avail;
                    }
                }
                if (validFrames > 0) {
                    size_t totalFloats = validFrames * (size_t)numBufs;
                    float *dst = [self ensureScratchCapacity:totalFloats];
                    if (dst) {
                        cliprs_sck_interleave_planar_f32(
                            planes,
                            (uint16_t)numBufs,
                            validFrames,
                            dst
                        );
                        [self deliverSamples:dst
                                  frameCount:validFrames
                                  sampleRate:sampleRate
                                    channels:(uint16_t)numBufs];
                    }
                }
            }
        } else {
            const AudioBuffer *ab = &abl->mBuffers[0];
            uint32_t ch = ab->mNumberChannels > 0 ? ab->mNumberChannels : asbd->mChannelsPerFrame;
            if (ab->mData != NULL && ch > 0 && ch <= 16) {
                size_t avail = (size_t)ab->mDataByteSize / (sizeof(float) * (size_t)ch);
                size_t validFrames = numFrames < avail ? numFrames : avail;
                if (validFrames > 0) {
                    [self deliverSamples:(const float *)ab->mData
                              frameCount:validFrames
                              sampleRate:sampleRate
                                channels:(uint16_t)ch];
                }
            }
        }
    } else if (isSignedInt && bitsPerChannel == 16) {
        if (treatAsPlanar) {
            UInt32 numBufs = abl->mNumberBuffers;
            if (numBufs > 0 && numBufs <= 16) {
                size_t validFrames = numFrames;
                for (UInt32 b = 0; b < numBufs; b++) {
                    const AudioBuffer *ab = &abl->mBuffers[b];
                    if (ab->mData == NULL) {
                        validFrames = 0;
                        break;
                    }
                    size_t avail = (size_t)ab->mDataByteSize / sizeof(int16_t);
                    if (avail < validFrames) {
                        validFrames = avail;
                    }
                }
                if (validFrames > 0) {
                    float *dst = [self ensureScratchCapacity:validFrames * (size_t)numBufs];
                    if (dst) {
                        for (size_t i = 0; i < validFrames; i++) {
                            for (UInt32 c = 0; c < numBufs; c++) {
                                const int16_t *plane = (const int16_t *)abl->mBuffers[c].mData;
                                int16_t s = plane[i];
                                dst[i * (size_t)numBufs + c] =
                                    (s == INT16_MIN) ? -1.0f : ((float)s / 32768.0f);
                            }
                        }
                        [self deliverSamples:dst
                                  frameCount:validFrames
                                  sampleRate:sampleRate
                                    channels:(uint16_t)numBufs];
                    }
                }
            }
        } else {
            const AudioBuffer *ab = &abl->mBuffers[0];
            uint32_t ch = ab->mNumberChannels > 0 ? ab->mNumberChannels : asbd->mChannelsPerFrame;
            if (ab->mData != NULL && ch > 0 && ch <= 16) {
                size_t avail = (size_t)ab->mDataByteSize / (sizeof(int16_t) * (size_t)ch);
                size_t validFrames = numFrames < avail ? numFrames : avail;
                if (validFrames > 0) {
                    size_t total = validFrames * (size_t)ch;
                    float *dst = [self ensureScratchCapacity:total];
                    if (dst) {
                        const int16_t *src = (const int16_t *)ab->mData;
                        for (size_t i = 0; i < total; i++) {
                            int16_t s = src[i];
                            dst[i] = (s == INT16_MIN) ? -1.0f : ((float)s / 32768.0f);
                        }
                        [self deliverSamples:dst
                                  frameCount:validFrames
                                  sampleRate:sampleRate
                                    channels:(uint16_t)ch];
                    }
                }
            }
        }
    } else if (isSignedInt && bitsPerChannel == 32) {
        if (treatAsPlanar) {
            UInt32 numBufs = abl->mNumberBuffers;
            if (numBufs > 0 && numBufs <= 16) {
                size_t validFrames = numFrames;
                for (UInt32 b = 0; b < numBufs; b++) {
                    const AudioBuffer *ab = &abl->mBuffers[b];
                    if (ab->mData == NULL) {
                        validFrames = 0;
                        break;
                    }
                    size_t avail = (size_t)ab->mDataByteSize / sizeof(int32_t);
                    if (avail < validFrames) {
                        validFrames = avail;
                    }
                }
                if (validFrames > 0) {
                    float *dst = [self ensureScratchCapacity:validFrames * (size_t)numBufs];
                    if (dst) {
                        for (size_t i = 0; i < validFrames; i++) {
                            for (UInt32 c = 0; c < numBufs; c++) {
                                const int32_t *plane = (const int32_t *)abl->mBuffers[c].mData;
                                dst[i * (size_t)numBufs + c] =
                                    (float)((double)plane[i] / 2147483648.0);
                            }
                        }
                        [self deliverSamples:dst
                                  frameCount:validFrames
                                  sampleRate:sampleRate
                                    channels:(uint16_t)numBufs];
                    }
                }
            }
        } else {
            const AudioBuffer *ab = &abl->mBuffers[0];
            uint32_t ch = ab->mNumberChannels > 0 ? ab->mNumberChannels : asbd->mChannelsPerFrame;
            if (ab->mData != NULL && ch > 0 && ch <= 16) {
                size_t avail = (size_t)ab->mDataByteSize / (sizeof(int32_t) * (size_t)ch);
                size_t validFrames = numFrames < avail ? numFrames : avail;
                if (validFrames > 0) {
                    size_t total = validFrames * (size_t)ch;
                    float *dst = [self ensureScratchCapacity:total];
                    if (dst) {
                        const int32_t *src = (const int32_t *)ab->mData;
                        for (size_t i = 0; i < total; i++) {
                            dst[i] = (float)((double)src[i] / 2147483648.0);
                        }
                        [self deliverSamples:dst
                                  frameCount:validFrames
                                  sampleRate:sampleRate
                                    channels:(uint16_t)ch];
                    }
                }
            }
        }
    }

    if (blockBuffer) {
        CFRelease(blockBuffer);
    }
    if (heapAbl) {
        free(heapAbl);
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    NSString *msg = error ? (error.localizedDescription ?: @"SCStream stopped with error")
                          : @"SCStream stopped unexpectedly";
    os_unfair_lock_lock(&_cbLock);
    if (!_stopped && _errorCb != NULL) {
        _errorCb(msg.UTF8String, _userData);
    }
    os_unfair_lock_unlock(&_cbLock);
}

@end

CliprsSckAudioStream *cliprs_sck_audio_start(
    uint32_t sample_rate,
    uint16_t channels,
    CliprsSckAudioCallback audio_cb,
    CliprsSckErrorCallback error_cb,
    void *user_data,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!audio_cb) {
                cliprs_write_err(err_buf, err_buf_len, "audio callback must not be null");
                return NULL;
            }
            if (!CGPreflightScreenCaptureAccess()) {
                cliprs_write_err(
                    err_buf,
                    err_buf_len,
                    "Screen Recording permission not granted for system audio capture"
                );
                return NULL;
            }

            __block SCShareableContent *shareableContent = nil;
            __block NSError *contentError = nil;
            dispatch_semaphore_t contentSem = dispatch_semaphore_create(0);

            [SCShareableContent
                getShareableContentExcludingDesktopWindows:YES
                                       onScreenWindowsOnly:NO
                                         completionHandler:^(
                                             SCShareableContent *_Nullable content,
                                             NSError *_Nullable error
                                         ) {
                                             shareableContent = content;
                                             contentError = error;
                                             dispatch_semaphore_signal(contentSem);
                                         }];

            dispatch_time_t contentTimeout =
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(contentSem, contentTimeout) != 0) {
                cliprs_write_err(
                    err_buf,
                    err_buf_len,
                    "timed out querying SCShareableContent (check Screen Recording permission)"
                );
                return NULL;
            }

            if (contentError != nil || shareableContent == nil) {
                cliprs_write_nserror(
                    err_buf,
                    err_buf_len,
                    "SCShareableContent query failed",
                    contentError
                );
                return NULL;
            }

            SCDisplay *display = shareableContent.displays.firstObject;
            if (display == nil) {
                cliprs_write_err(
                    err_buf,
                    err_buf_len,
                    "no active macOS display available for ScreenCaptureKit system audio"
                );
                return NULL;
            }

            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];

            SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
            // Minimal 16x16 1fps dummy video so GPU overhead is ~0% while audio streams cleanly.
            config.width = 16;
            config.height = 16;
            config.minimumFrameInterval = CMTimeMake(1, 1);
            config.queueDepth = 1;
            config.showsCursor = NO;
            config.capturesAudio = YES;
            config.excludesCurrentProcessAudio = YES;
            config.sampleRate = (NSInteger)(sample_rate > 0 ? sample_rate : 48000);
            config.channelCount = (NSInteger)(channels == 1 ? 1 : 2);

            CliprsSckAudioCapture *capture =
                [[CliprsSckAudioCapture alloc] initWithAudioCallback:audio_cb
                                                       errorCallback:error_cb
                                                            userData:user_data];

            SCStream *stream =
                [[SCStream alloc] initWithFilter:filter configuration:config delegate:capture];
            capture.stream = stream;

            NSError *addAudioErr = nil;
            if (![stream addStreamOutput:capture
                                    type:SCStreamOutputTypeAudio
                      sampleHandlerQueue:capture.audioQueue
                                   error:&addAudioErr]) {
                [capture quiesceCallbacks];
                [capture detachOutputsAndReleaseStream];
                cliprs_write_nserror(
                    err_buf,
                    err_buf_len,
                    "SCStream addStreamOutput(Audio) failed",
                    addAudioErr
                );
                return NULL;
            }
            capture->_audioOutputAdded = YES;

            // Attach a no-op screen output so ScreenCaptureKit does not spam missing-output warnings.
            NSError *addScreenErr = nil;
            if ([stream addStreamOutput:capture
                                   type:SCStreamOutputTypeScreen
                     sampleHandlerQueue:capture.videoQueue
                                  error:&addScreenErr]) {
                capture->_screenOutputAdded = YES;
            }

            __block NSError *startErr = nil;
            dispatch_semaphore_t startSem = dispatch_semaphore_create(0);
            [stream startCaptureWithCompletionHandler:^(NSError *_Nullable error) {
                startErr = error;
                dispatch_semaphore_signal(startSem);
            }];

            dispatch_time_t startTimeout =
                dispatch_time(DISPATCH_TIME_NOW, (int64_t)(5 * NSEC_PER_SEC));
            if (dispatch_semaphore_wait(startSem, startTimeout) != 0) {
                [capture quiesceCallbacks];
                [stream stopCaptureWithCompletionHandler:nil];
                [capture detachOutputsAndReleaseStream];
                cliprs_write_err(
                    err_buf,
                    err_buf_len,
                    "timed out starting ScreenCaptureKit audio stream"
                );
                return NULL;
            }

            if (startErr != nil) {
                [capture quiesceCallbacks];
                [capture detachOutputsAndReleaseStream];
                cliprs_write_nserror(
                    err_buf,
                    err_buf_len,
                    "SCStream startCapture failed",
                    startErr
                );
                return NULL;
            }

            return (__bridge_retained CliprsSckAudioStream *)capture;
        } else {
            cliprs_write_err(
                err_buf,
                err_buf_len,
                "ScreenCaptureKit audio capture requires macOS 13.0 or later"
            );
            return NULL;
        }
    }
}

void cliprs_sck_audio_stop(CliprsSckAudioStream *handle) {
    if (!handle) {
        return;
    }
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            CliprsSckAudioCapture *capture = (__bridge_transfer CliprsSckAudioCapture *)handle;

            // Atomically quiesce callbacks under _cbLock before stopping the stream so no
            // callback can touch Rust user_data once this lock is released.
            [capture quiesceCallbacks];

            SCStream *stream = capture.stream;
            if (stream != nil) {
                dispatch_semaphore_t stopSem = dispatch_semaphore_create(0);
                [stream stopCaptureWithCompletionHandler:^(NSError *_Nullable error) {
                    (void)error;
                    dispatch_semaphore_signal(stopSem);
                }];
                dispatch_time_t stopTimeout =
                    dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2 * NSEC_PER_SEC));
                (void)dispatch_semaphore_wait(stopSem, stopTimeout);
                [capture detachOutputsAndReleaseStream];
            }
        }
    }
}

typedef struct {
    float *out;
    size_t capacity_floats;
    size_t written_frames;
    uint32_t sample_rate;
    uint16_t channels;
} CliprsSckTestSink;

static void cliprs_sck_test_capture_cb(
    const float *interleaved_samples,
    size_t frame_count,
    uint32_t sample_rate,
    uint16_t channels,
    void *user_data
) {
    CliprsSckTestSink *sink = (CliprsSckTestSink *)user_data;
    if (!sink || !interleaved_samples) {
        return;
    }
    size_t floats = frame_count * (size_t)channels;
    if (floats > sink->capacity_floats) {
        return;
    }
    memcpy(sink->out, interleaved_samples, floats * sizeof(float));
    sink->written_frames = frame_count;
    sink->sample_rate = sample_rate;
    sink->channels = channels;
}

/// Exercise the full `CMSampleBuffer` -> `AudioBufferList` -> callback extraction path in
/// `CliprsSckAudioCapture` for both planar (`planar != 0`, ScreenCaptureKit's native format)
/// and interleaved (`planar == 0`) float32 stereo buffers.
/// Returns the number of extracted stereo frames (`0` on error).
size_t cliprs_sck_test_extract_cmsamplebuffer(
    const float *left_or_interleaved,
    const float *right_if_planar,
    size_t frame_count,
    uint32_t sample_rate,
    int planar,
    float *out_interleaved,
    size_t out_capacity_floats
) {
    @autoreleasepool {
        if (@available(macOS 13.0, *)) {
            if (!left_or_interleaved || !out_interleaved || frame_count == 0 || sample_rate == 0) {
                return 0;
            }
            if (planar && !right_if_planar) {
                return 0;
            }

            AudioStreamBasicDescription asbd;
            memset(&asbd, 0, sizeof(asbd));
            asbd.mSampleRate = (Float64)sample_rate;
            asbd.mFormatID = kAudioFormatLinearPCM;
            asbd.mChannelsPerFrame = 2;
            asbd.mBitsPerChannel = 32;
            asbd.mFramesPerPacket = 1;
            if (planar) {
                asbd.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked |
                                    kAudioFormatFlagIsNonInterleaved;
                asbd.mBytesPerFrame = sizeof(float);
                asbd.mBytesPerPacket = sizeof(float);
            } else {
                asbd.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
                asbd.mBytesPerFrame = sizeof(float) * 2;
                asbd.mBytesPerPacket = sizeof(float) * 2;
            }

            CMAudioFormatDescriptionRef fmtDesc = NULL;
            OSStatus st = CMAudioFormatDescriptionCreate(
                kCFAllocatorDefault,
                &asbd,
                0,
                NULL,
                0,
                NULL,
                NULL,
                &fmtDesc
            );
            if (st != noErr || !fmtDesc) {
                return 0;
            }

            CMSampleTimingInfo timing;
            timing.duration = CMTimeMake(1, (int32_t)sample_rate);
            timing.presentationTimeStamp = CMTimeMake(0, (int32_t)sample_rate);
            timing.decodeTimeStamp = kCMTimeInvalid;

            CMSampleBufferRef sbuf = NULL;
            st = CMSampleBufferCreate(
                kCFAllocatorDefault,
                NULL,
                false,
                NULL,
                NULL,
                fmtDesc,
                (CMItemCount)frame_count,
                1,
                &timing,
                0,
                NULL,
                &sbuf
            );
            if (st != noErr || !sbuf) {
                CFRelease(fmtDesc);
                return 0;
            }

            if (planar) {
                _Alignas(AudioBufferList) uint8_t ablStorage[sizeof(AudioBufferList) + sizeof(AudioBuffer)];
                AudioBufferList *abl = (AudioBufferList *)ablStorage;
                abl->mNumberBuffers = 2;
                abl->mBuffers[0].mNumberChannels = 1;
                abl->mBuffers[0].mDataByteSize = (UInt32)(frame_count * sizeof(float));
                abl->mBuffers[0].mData = (void *)left_or_interleaved;
                abl->mBuffers[1].mNumberChannels = 1;
                abl->mBuffers[1].mDataByteSize = (UInt32)(frame_count * sizeof(float));
                abl->mBuffers[1].mData = (void *)right_if_planar;

                st = CMSampleBufferSetDataBufferFromAudioBufferList(
                    sbuf,
                    kCFAllocatorDefault,
                    kCFAllocatorDefault,
                    0,
                    abl
                );
            } else {
                AudioBufferList abl;
                abl.mNumberBuffers = 1;
                abl.mBuffers[0].mNumberChannels = 2;
                abl.mBuffers[0].mDataByteSize = (UInt32)(frame_count * 2 * sizeof(float));
                abl.mBuffers[0].mData = (void *)left_or_interleaved;

                st = CMSampleBufferSetDataBufferFromAudioBufferList(
                    sbuf,
                    kCFAllocatorDefault,
                    kCFAllocatorDefault,
                    0,
                    &abl
                );
            }

            size_t extracted = 0;
            if (st == noErr) {
                CliprsSckTestSink sink;
                sink.out = out_interleaved;
                sink.capacity_floats = out_capacity_floats;
                sink.written_frames = 0;
                sink.sample_rate = 0;
                sink.channels = 0;

                CliprsSckAudioCapture *capture = [[CliprsSckAudioCapture alloc]
                    initWithAudioCallback:cliprs_sck_test_capture_cb
                            errorCallback:NULL
                                 userData:&sink];
                // Feed the real CMSampleBuffer through the exact SCStreamOutput delegate method.
                SCStream *nilStream = nil;
                [capture stream:nilStream
                    didOutputSampleBuffer:sbuf
                                   ofType:SCStreamOutputTypeAudio];
                if (sink.sample_rate == sample_rate && sink.channels == 2) {
                    extracted = sink.written_frames;
                }
            }

            CFRelease(sbuf);
            CFRelease(fmtDesc);
            return extracted;
        }
        return 0;
    }
}
