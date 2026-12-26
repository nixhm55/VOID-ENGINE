#if defined(__APPLE__) && (defined(__arm64__) || defined(__aarch64__))

#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <sys/sysctl.h>

@interface VoidMacosAtmosBridge : NSObject
@property(nonatomic, strong, nullable) AVPlayer *player;
@property(nonatomic, strong, nullable) AVPlayerItem *item;
@property(nonatomic, strong, nullable) id endObserver;
@property(nonatomic, assign) BOOL ended;
@property(nonatomic, assign) float volume;
@end

@implementation VoidMacosAtmosBridge

- (instancetype)init {
    self = [super init];
    if (self) {
        _volume = 1.0f;
        _ended = NO;
    }
    return self;
}

- (void)cleanupLocked {
    if (self.endObserver != nil) {
        [[NSNotificationCenter defaultCenter] removeObserver:self.endObserver];
        self.endObserver = nil;
    }
    if (self.player != nil) {
        [self.player pause];
        [self.player replaceCurrentItemWithPlayerItem:nil];
        self.player = nil;
    }
    self.item = nil;
    self.ended = NO;
}

- (void)dealloc {
    [self cleanupLocked];
}

@end

static bool void_is_apple_silicon(void) {
#if defined(__arm64__) || defined(__aarch64__)
    return true;
#else
    int32_t is_arm64 = 0;
    size_t size = sizeof(is_arm64);
    if (sysctlbyname("hw.optional.arm64", &is_arm64, &size, NULL, 0) == 0 && is_arm64 == 1) {
        return true;
    }
    return false;
#endif
}

bool void_macos_atmos_is_supported(void) {
    @autoreleasepool {
        if (!void_is_apple_silicon()) {
            return false;
        }
        if (@available(macOS 12.0, *)) {
            if (![AVPlayerItem instancesRespondToSelector:@selector(setAllowedAudioSpatializationFormats:)]) {
                return false;
            }
            return true;
        }
        return false;
    }
}

void *void_macos_atmos_create(void) {
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = [[VoidMacosAtmosBridge alloc] init];
        return (__bridge_retained void *)bridge;
    }
}

void void_macos_atmos_destroy(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge_transfer VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            [bridge cleanupLocked];
        }
    }
}

bool void_macos_atmos_open(void *handle, const char *path_utf8, double *out_duration_sec) {
    if (handle == NULL || path_utf8 == NULL) {
        return false;
    }
    if (out_duration_sec != NULL) {
        *out_duration_sec = -1.0;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        NSString *raw = [NSString stringWithUTF8String:path_utf8];
        if (raw == nil || raw.length == 0) {
            return false;
        }

        NSURL *url = nil;
        if ([raw hasPrefix:@"http://"] || [raw hasPrefix:@"https://"] || [raw hasPrefix:@"file://"]) {
            url = [NSURL URLWithString:raw];
        } else {
            url = [NSURL fileURLWithPath:raw];
        }
        if (url == nil) {
            return false;
        }
        if (url.isFileURL && ![[NSFileManager defaultManager] fileExistsAtPath:url.path]) {
            return false;
        }

        AVURLAsset *asset = [AVURLAsset URLAssetWithURL:url
                                                options:@{AVURLAssetPreferPreciseDurationAndTimingKey : @YES}];
        if (asset == nil) {
            return false;
        }

        AVPlayerItem *item = [AVPlayerItem playerItemWithAsset:asset];
        if (item == nil) {
            return false;
        }

        if (@available(macOS 12.0, *)) {
            if ([item respondsToSelector:@selector(setAllowedAudioSpatializationFormats:)]) {
                item.allowedAudioSpatializationFormats =
                    AVAudioSpatializationFormatMonoAndStereo | AVAudioSpatializationFormatMultichannel;
            }
        }

        AVPlayer *player = [AVPlayer playerWithPlayerItem:item];
        if (player == nil) {
            return false;
        }
        player.automaticallyWaitsToMinimizeStalling = NO;

        // Wait briefly for AVPlayerItem status to settle so unplayable files fall back cleanly.
        NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:3.0];
        while (item.status == AVPlayerItemStatusUnknown && [deadline timeIntervalSinceNow] > 0.0) {
            [[NSRunLoop currentRunLoop] runMode:NSDefaultRunLoopMode
                                     beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
        }

        if (item.status != AVPlayerItemStatusReadyToPlay) {
            [player pause];
            [player replaceCurrentItemWithPlayerItem:nil];
            return false;
        }

        double duration = -1.0;
        CMTime itemDuration = item.duration;
        if (!CMTIME_IS_NUMERIC(itemDuration)) {
            itemDuration = asset.duration;
        }
        if (CMTIME_IS_NUMERIC(itemDuration)) {
            double secs = CMTimeGetSeconds(itemDuration);
            if (isfinite(secs) && secs > 0.0 && secs < 86400.0) {
                duration = secs;
            }
        }
        if (out_duration_sec != NULL) {
            *out_duration_sec = duration;
        }

        @synchronized(bridge) {
            [bridge cleanupLocked];
            player.volume = bridge.volume;
            bridge.player = player;
            bridge.item = item;
            bridge.ended = NO;

            __weak VoidMacosAtmosBridge *weakBridge = bridge;
            bridge.endObserver = [[NSNotificationCenter defaultCenter]
                addObserverForName:AVPlayerItemDidPlayToEndTimeNotification
                            object:item
                             queue:nil
                        usingBlock:^(__unused NSNotification *note) {
                            VoidMacosAtmosBridge *strongBridge = weakBridge;
                            if (strongBridge != nil) {
                                @synchronized(strongBridge) {
                                    strongBridge.ended = YES;
                                }
                            }
                        }];
        }

        return true;
    }
}

void void_macos_atmos_play(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            if (bridge.player != nil) {
                bridge.ended = NO;
                bridge.player.volume = bridge.volume;
                [bridge.player play];
            }
        }
    }
}

void void_macos_atmos_pause(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            if (bridge.player != nil) {
                [bridge.player pause];
            }
        }
    }
}

void void_macos_atmos_stop(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            [bridge cleanupLocked];
        }
    }
}

bool void_macos_atmos_seek(void *handle, double seconds) {
    if (handle == NULL || !isfinite(seconds)) {
        return false;
    }
    if (seconds < 0.0) {
        seconds = 0.0;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        AVPlayer *player = nil;
        @synchronized(bridge) {
            player = bridge.player;
            if (player == nil) {
                return false;
            }
            bridge.ended = NO;
        }

        CMTime target = CMTimeMakeWithSeconds(seconds, 600);
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block BOOL ok = NO;
        [player seekToTime:target
              toleranceBefore:kCMTimeZero
               toleranceAfter:kCMTimeZero
            completionHandler:^(BOOL finished) {
                ok = finished;
                dispatch_semaphore_signal(sem);
            }];
        dispatch_time_t timeout = dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC));
        dispatch_semaphore_wait(sem, timeout);
        return ok ? true : true;
    }
}

void void_macos_atmos_set_volume(void *handle, float volume) {
    if (handle == NULL || !isfinite(volume)) {
        return;
    }
    if (volume < 0.0f) volume = 0.0f;
    if (volume > 1.0f) volume = 1.0f;
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            bridge.volume = volume;
            if (bridge.player != nil) {
                bridge.player.volume = volume;
            }
        }
    }
}

double void_macos_atmos_position_sec(void *handle) {
    if (handle == NULL) {
        return 0.0;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        AVPlayer *player = nil;
        @synchronized(bridge) {
            player = bridge.player;
        }
        if (player == nil) {
            return 0.0;
        }
        CMTime t = player.currentTime;
        if (CMTIME_IS_NUMERIC(t)) {
            double secs = CMTimeGetSeconds(t);
            if (isfinite(secs) && secs >= 0.0) {
                return secs;
            }
        }
        return 0.0;
    }
}

double void_macos_atmos_duration_sec(void *handle) {
    if (handle == NULL) {
        return -1.0;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        AVPlayerItem *item = nil;
        @synchronized(bridge) {
            item = bridge.item;
        }
        if (item == nil) {
            return -1.0;
        }
        CMTime dur = item.duration;
        if (CMTIME_IS_NUMERIC(dur)) {
            double secs = CMTimeGetSeconds(dur);
            if (isfinite(secs) && secs > 0.0 && secs < 86400.0) {
                return secs;
            }
        }
        return -1.0;
    }
}

bool void_macos_atmos_is_playing(void *handle) {
    if (handle == NULL) {
        return false;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            return bridge.player != nil && bridge.player.rate > 0.0f && !bridge.ended;
        }
    }
}

bool void_macos_atmos_has_ended(void *handle) {
    if (handle == NULL) {
        return false;
    }
    @autoreleasepool {
        VoidMacosAtmosBridge *bridge = (__bridge VoidMacosAtmosBridge *)handle;
        @synchronized(bridge) {
            return bridge.ended ? true : false;
        }
    }
}

// ============================================================================
// Native 7.1.4 LPCM Spatial Audio Renderer (AVSampleBufferAudioRenderer)
// Enables Apple Spatial Audio / Dolby Atmos for ALL Atmos formats including
// Blu-ray TrueHD (.mka/.mkv/.thd/.mlp) and raw .ec3/.eac3 decoded to 12ch 7.1.4.
// ============================================================================

@interface VoidMacosAtmos714Renderer : NSObject
@property(nonatomic, strong, nullable) AVSampleBufferAudioRenderer *renderer;
@property(nonatomic, strong, nullable) AVSampleBufferRenderSynchronizer *synchronizer;
@property(nonatomic, assign) CMAudioFormatDescriptionRef formatDesc;
@property(nonatomic, assign) uint32_t sampleRate;
@property(nonatomic, assign) int64_t enqueuedFrames;
@property(nonatomic, assign) BOOL playing;
@property(nonatomic, assign) BOOL failed;
@property(nonatomic, assign) float volume;
@end

@implementation VoidMacosAtmos714Renderer

- (nullable instancetype)initWithSampleRate:(uint32_t)sampleRate {
    self = [super init];
    if (!self) {
        return nil;
    }
    if (sampleRate < 8000 || sampleRate > 192000) {
        sampleRate = 48000;
    }
    _sampleRate = sampleRate;
    _enqueuedFrames = 0;
    _playing = NO;
    _failed = NO;
    _volume = 1.0f;

    AudioStreamBasicDescription asbd;
    memset(&asbd, 0, sizeof(asbd));
    asbd.mSampleRate = (Float64)sampleRate;
    asbd.mFormatID = kAudioFormatLinearPCM;
    asbd.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
    asbd.mBytesPerPacket = 12 * sizeof(float);
    asbd.mFramesPerPacket = 1;
    asbd.mBytesPerFrame = 12 * sizeof(float);
    asbd.mChannelsPerFrame = 12;
    asbd.mBitsPerChannel = 32;

    AudioChannelLayout layout;
    memset(&layout, 0, sizeof(layout));
    layout.mChannelLayoutTag = kAudioChannelLayoutTag_Atmos_7_1_4;

    CMAudioFormatDescriptionRef fmt = NULL;
    OSStatus status = CMAudioFormatDescriptionCreate(
        kCFAllocatorDefault,
        &asbd,
        sizeof(layout),
        &layout,
        0,
        NULL,
        NULL,
        &fmt
    );
    if (status != noErr || fmt == NULL) {
        return nil;
    }
    _formatDesc = fmt;

    AVSampleBufferAudioRenderer *renderer = [[AVSampleBufferAudioRenderer alloc] init];
    if (renderer == nil) {
        CFRelease(_formatDesc);
        _formatDesc = NULL;
        return nil;
    }
    if (@available(macOS 12.0, *)) {
        if ([renderer respondsToSelector:@selector(setAllowedAudioSpatializationFormats:)]) {
            renderer.allowedAudioSpatializationFormats = AVAudioSpatializationFormatMultichannel;
        }
    }
    renderer.volume = 1.0f;

    AVSampleBufferRenderSynchronizer *sync = [[AVSampleBufferRenderSynchronizer alloc] init];
    if (sync == nil) {
        CFRelease(_formatDesc);
        _formatDesc = NULL;
        return nil;
    }
    [sync addRenderer:renderer];
    [sync setRate:0.0f time:kCMTimeZero];

    _renderer = renderer;
    _synchronizer = sync;
    return self;
}

- (void)cleanupLocked {
    if (self.synchronizer != nil) {
        self.synchronizer.rate = 0.0f;
        if (self.renderer != nil) {
            [self.renderer flush];
            [self.synchronizer removeRenderer:self.renderer atTime:kCMTimeInvalid completionHandler:nil];
        }
    }
    self.renderer = nil;
    self.synchronizer = nil;
    if (self.formatDesc != NULL) {
        CFRelease(self.formatDesc);
        self.formatDesc = NULL;
    }
    self.playing = NO;
    self.enqueuedFrames = 0;
}

- (void)dealloc {
    [self cleanupLocked];
}

@end

void *void_macos_atmos_714_create(uint32_t sample_rate) {
    @autoreleasepool {
        if (!void_macos_atmos_is_supported()) {
            return NULL;
        }
        VoidMacosAtmos714Renderer *r = [[VoidMacosAtmos714Renderer alloc] initWithSampleRate:sample_rate];
        if (r == nil) {
            return NULL;
        }
        return (__bridge_retained void *)r;
    }
}

void void_macos_atmos_714_destroy(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge_transfer VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            [r cleanupLocked];
        }
    }
}

void void_macos_atmos_714_start(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            if (r.synchronizer != nil && !r.failed) {
                r.playing = YES;
                r.synchronizer.rate = 1.0f;
            }
        }
    }
}

void void_macos_atmos_714_pause(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            r.playing = NO;
            if (r.synchronizer != nil) {
                r.synchronizer.rate = 0.0f;
            }
        }
    }
}

void void_macos_atmos_714_flush(void *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            if (r.synchronizer != nil && r.renderer != nil) {
                BOOL wasPlaying = r.playing;
                r.synchronizer.rate = 0.0f;
                [r.renderer flush];
                r.enqueuedFrames = 0;
                [r.synchronizer setRate:(wasPlaying ? 1.0f : 0.0f) time:kCMTimeZero];
            }
        }
    }
}

void void_macos_atmos_714_set_volume(void *handle, float volume) {
    if (handle == NULL || !isfinite(volume)) {
        return;
    }
    if (volume < 0.0f) volume = 0.0f;
    if (volume > 1.0f) volume = 1.0f;
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            r.volume = volume;
            if (r.renderer != nil) {
                r.renderer.volume = volume;
            }
        }
    }
}

bool void_macos_atmos_714_is_ready_for_more(void *handle) {
    if (handle == NULL) {
        return false;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            if (r.renderer == nil || r.failed) {
                return false;
            }
            if (r.renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
                r.failed = YES;
                return false;
            }
            return r.renderer.isReadyForMoreMediaData ? true : false;
        }
    }
}

bool void_macos_atmos_714_has_failed(void *handle) {
    if (handle == NULL) {
        return true;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            if (r.renderer == nil) {
                return true;
            }
            if (r.renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
                r.failed = YES;
            }
            return r.failed ? true : false;
        }
    }
}

bool void_macos_atmos_714_enqueue(void *handle, const float *interleaved_12ch, uint32_t frame_count) {
    if (handle == NULL || interleaved_12ch == NULL || frame_count == 0) {
        return false;
    }
    @autoreleasepool {
        VoidMacosAtmos714Renderer *r = (__bridge VoidMacosAtmos714Renderer *)handle;
        @synchronized(r) {
            if (r.renderer == nil || r.formatDesc == NULL || r.failed) {
                return false;
            }
            if (r.renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
                r.failed = YES;
                return false;
            }

            size_t byteLen = (size_t)frame_count * 12 * sizeof(float);
            CMBlockBufferRef blockBuf = NULL;
            OSStatus status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                NULL,
                byteLen,
                kCFAllocatorDefault,
                NULL,
                0,
                byteLen,
                0,
                &blockBuf
            );
            if (status != kCMBlockBufferNoErr || blockBuf == NULL) {
                return false;
            }

            status = CMBlockBufferReplaceDataBytes(interleaved_12ch, blockBuf, 0, byteLen);
            if (status != kCMBlockBufferNoErr) {
                CFRelease(blockBuf);
                return false;
            }

            CMTime pts = CMTimeMake(r.enqueuedFrames, (int32_t)r.sampleRate);
            CMSampleBufferRef sampleBuf = NULL;
            status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                kCFAllocatorDefault,
                blockBuf,
                r.formatDesc,
                (CMItemCount)frame_count,
                pts,
                NULL,
                &sampleBuf
            );
            CFRelease(blockBuf);
            if (status != noErr || sampleBuf == NULL) {
                return false;
            }

            [r.renderer enqueueSampleBuffer:sampleBuf];
            CFRelease(sampleBuf);
            r.enqueuedFrames += (int64_t)frame_count;

            if (r.renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
                r.failed = YES;
                return false;
            }
            return true;
        }
    }
}

#endif // defined(__APPLE__) && (defined(__arm64__) || defined(__aarch64__))
