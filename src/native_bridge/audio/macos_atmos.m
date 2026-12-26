#if defined(__APPLE__) && (defined(__arm64__) || defined(__aarch64__))

#import <AVFoundation/AVFoundation.h>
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

#endif // defined(__APPLE__) && (defined(__arm64__) || defined(__aarch64__))
