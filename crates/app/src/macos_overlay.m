// Native macOS floating click-through, non-activating HUD overlay panel for `cliprs`.
//
// Design:
// - Uses a single reusable borderless `NSPanel` with `NSWindowStyleMaskNonactivatingPanel`,
//   `canBecomeKeyWindow == NO`, `canBecomeMainWindow == NO`, `ignoresMouseEvents = YES`,
//   `level = NSScreenSaverWindowLevel`, `hidesOnDeactivate = NO`, `canHide = NO`, and
//   `NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary
//    | NSWindowCollectionBehaviorStationary | NSWindowCollectionBehaviorIgnoresCycle`.
// - Floats cleanly above fullscreen games (e.g. Roblox) across all Spaces without stealing
//   focus, switching Spaces, or intercepting pointer clicks.
// - Accepts premultiplied BGRA8 pixels directly from `render_overlay_bitmap`, copies them into
//   owned memory before asynchronously dispatching onto the main queue, and animates a smooth
//   180ms slide-in -> hold (`duration_ms`, coalescing rapid updates) -> 260ms fade-out ->
//   `orderOut:nil` (0% CPU when hidden).
// - Safely no-ops when no Cocoa `NSApplication` runloop is running (headless CLI / unit tests).

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <QuartzCore/QuartzCore.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>

static const CGFloat kCliprsOverlayMarginPt = 20.0;
static const CGFloat kCliprsOverlaySlideOffsetPt = 14.0;
static const CGFloat kCliprsOverlayExitDriftFactor = 0.45;
static const NSTimeInterval kCliprsOverlaySlideInSecs = 0.18;
static const NSTimeInterval kCliprsOverlayFadeOutSecs = 0.26;
static const uint32_t kCliprsMaxBitmapDimPx = 4096;

@interface CliprsHudPanel : NSPanel
@end

@implementation CliprsHudPanel
- (BOOL)canBecomeKeyWindow {
    return NO;
}

- (BOOL)canBecomeMainWindow {
    return NO;
}
@end

@interface CliprsHudImageView : NSImageView
@end

@implementation CliprsHudImageView
- (NSView *)hitTest:(NSPoint)point {
    (void)point;
    return nil;
}

- (BOOL)acceptsFirstMouse:(NSEvent *)event {
    (void)event;
    return NO;
}
@end

// All state below is accessed exclusively on the main queue.
static CliprsHudPanel *g_hudPanel = nil;
static CliprsHudImageView *g_hudImageView = nil;
static dispatch_source_t g_holdTimer = nil;
static uint64_t g_generation = 0;

static void cliprs_cancel_hold_timer(void) {
    if (g_holdTimer != nil) {
        dispatch_source_cancel(g_holdTimer);
        g_holdTimer = nil;
    }
}

static NSScreen *cliprs_select_active_screen(void) {
    NSPoint mouseLoc = [NSEvent mouseLocation];
    NSArray<NSScreen *> *screens = [NSScreen screens];
    for (NSScreen *screen in screens) {
        if (NSPointInRect(mouseLoc, screen.frame)) {
            return screen;
        }
    }
    NSScreen *mainScreen = [NSScreen mainScreen];
    if (mainScreen != nil) {
        return mainScreen;
    }
    return [screens firstObject];
}

static void cliprs_compute_frames(
    NSRect visible,
    CGFloat logicalW,
    CGFloat logicalH,
    int32_t corner,
    NSRect *outStartFrame,
    NSRect *outFinalFrame,
    NSRect *outExitFrame
) {
    // corner: 0 = TopRight, 1 = TopLeft, 2 = BottomRight, 3 = BottomLeft
    bool isLeft = (corner == 1 || corner == 3);
    bool isBottom = (corner == 2 || corner == 3);

    CGFloat finalX;
    if (isLeft) {
        finalX = NSMinX(visible) + kCliprsOverlayMarginPt;
    } else {
        finalX = NSMaxX(visible) - logicalW - kCliprsOverlayMarginPt;
        if (finalX < NSMinX(visible)) {
            finalX = NSMinX(visible);
        }
    }

    CGFloat finalY;
    CGFloat startY;
    CGFloat exitY;
    if (isBottom) {
        finalY = NSMinY(visible) + kCliprsOverlayMarginPt;
        startY = finalY - kCliprsOverlaySlideOffsetPt;
        exitY = finalY - (kCliprsOverlaySlideOffsetPt * kCliprsOverlayExitDriftFactor);
    } else {
        finalY = NSMaxY(visible) - logicalH - kCliprsOverlayMarginPt;
        if (finalY < NSMinY(visible)) {
            finalY = NSMinY(visible);
        }
        startY = finalY + kCliprsOverlaySlideOffsetPt;
        exitY = finalY + (kCliprsOverlaySlideOffsetPt * kCliprsOverlayExitDriftFactor);
    }

    *outFinalFrame = NSMakeRect(round(finalX), round(finalY), logicalW, logicalH);
    *outStartFrame = NSMakeRect(round(finalX), round(startY), logicalW, logicalH);
    *outExitFrame = NSMakeRect(round(finalX), round(exitY), logicalW, logicalH);
}

static void cliprs_ensure_panel(CGFloat logicalW, CGFloat logicalH) {
    if (g_hudPanel != nil && g_hudImageView != nil) {
        return;
    }

    NSRect initialRect = NSMakeRect(0.0, 0.0, logicalW, logicalH);
    NSWindowStyleMask style =
        NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel;

    CliprsHudPanel *panel =
        [[CliprsHudPanel alloc] initWithContentRect:initialRect
                                          styleMask:style
                                            backing:NSBackingStoreBuffered
                                              defer:NO];
    panel.opaque = NO;
    panel.backgroundColor = [NSColor clearColor];
    panel.hasShadow = YES;
    panel.ignoresMouseEvents = YES;
    panel.hidesOnDeactivate = NO;
    panel.canHide = NO;
    panel.floatingPanel = YES;
    panel.becomesKeyOnlyIfNeeded = YES;
    panel.releasedWhenClosed = NO;
    panel.movable = NO;
    panel.animationBehavior = NSWindowAnimationBehaviorNone;
    panel.level = NSScreenSaverWindowLevel;
    panel.collectionBehavior =
        NSWindowCollectionBehaviorCanJoinAllSpaces |
        NSWindowCollectionBehaviorFullScreenAuxiliary |
        NSWindowCollectionBehaviorStationary |
        NSWindowCollectionBehaviorIgnoresCycle;
    panel.alphaValue = 0.0;

    CliprsHudImageView *imageView =
        [[CliprsHudImageView alloc] initWithFrame:initialRect];
    imageView.imageScaling = NSImageScaleAxesIndependently;
    imageView.imageAlignment = NSImageAlignCenter;
    imageView.imageFrameStyle = NSImageFrameNone;
    imageView.editable = NO;
    imageView.animates = NO;
    imageView.wantsLayer = YES;
    imageView.layer.backgroundColor = [NSColor clearColor].CGColor;
    imageView.layer.opaque = NO;
    imageView.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;

    panel.contentView = imageView;
    g_hudPanel = panel;
    g_hudImageView = imageView;
}

static NSImage *cliprs_create_image_from_bgra(
    NSData *pixelData,
    uint32_t widthPx,
    uint32_t heightPx,
    CGFloat logicalW,
    CGFloat logicalH
) {
    CGDataProviderRef provider =
        CGDataProviderCreateWithCFData((__bridge CFDataRef)pixelData);
    if (provider == NULL) {
        return nil;
    }

    CGColorSpaceRef colorSpace = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (colorSpace == NULL) {
        colorSpace = CGColorSpaceCreateDeviceRGB();
    }
    if (colorSpace == NULL) {
        CGDataProviderRelease(provider);
        return nil;
    }

    CGBitmapInfo bitmapInfo =
        (CGBitmapInfo)kCGBitmapByteOrder32Little |
        (CGBitmapInfo)kCGImageAlphaPremultipliedFirst;

    CGImageRef cgImage = CGImageCreate(
        (size_t)widthPx,
        (size_t)heightPx,
        8,
        32,
        (size_t)widthPx * 4,
        colorSpace,
        bitmapInfo,
        provider,
        NULL,
        true,
        kCGRenderingIntentDefault
    );

    CGColorSpaceRelease(colorSpace);
    CGDataProviderRelease(provider);

    if (cgImage == NULL) {
        return nil;
    }

    NSImage *image =
        [[NSImage alloc] initWithCGImage:cgImage size:NSMakeSize(logicalW, logicalH)];
    CGImageRelease(cgImage);
    return image;
}

void cliprs_macos_overlay_show(
    const uint8_t *bgra_premul,
    uint32_t width_px,
    uint32_t height_px,
    float scale,
    int32_t corner,
    uint32_t duration_ms
) {
    if (bgra_premul == NULL || width_px == 0 || height_px == 0) {
        return;
    }
    if (width_px > kCliprsMaxBitmapDimPx || height_px > kCliprsMaxBitmapDimPx) {
        return;
    }
    // Never enqueue work onto an un-pumped main queue in headless CLI or test binaries.
    if (NSApp == nil) {
        return;
    }

    @autoreleasepool {
        size_t byteCount = (size_t)width_px * (size_t)height_px * 4;
        NSData *pixelData = [[NSData alloc] initWithBytes:bgra_premul length:byteCount];
        if (pixelData == nil) {
            return;
        }

        CGFloat safeScale =
            (isfinite(scale) && scale >= 0.5f && scale <= 4.0f) ? (CGFloat)scale : 2.0;
        CGFloat logicalW = round((CGFloat)width_px / safeScale);
        CGFloat logicalH = round((CGFloat)height_px / safeScale);
        if (logicalW < 16.0 || logicalH < 16.0) {
            return;
        }

        int32_t safeCorner = (corner >= 0 && corner <= 3) ? corner : 0;
        uint32_t clampedDurationMs = duration_ms;
        if (clampedDurationMs < 500) {
            clampedDurationMs = 500;
        } else if (clampedDurationMs > 10000) {
            clampedDurationMs = 10000;
        }

        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                if (NSApp == nil || ![NSApp isRunning]) {
                    return;
                }

                NSScreen *screen = cliprs_select_active_screen();
                if (screen == nil) {
                    return;
                }

                NSRect visible = screen.visibleFrame;
                if (NSIsEmptyRect(visible)) {
                    visible = screen.frame;
                }
                if (NSIsEmptyRect(visible)) {
                    return;
                }

                NSImage *image = cliprs_create_image_from_bgra(
                    pixelData, width_px, height_px, logicalW, logicalH
                );
                if (image == nil) {
                    return;
                }

                cliprs_ensure_panel(logicalW, logicalH);
                if (g_hudPanel == nil || g_hudImageView == nil) {
                    return;
                }

                g_generation += 1;
                uint64_t myGen = g_generation;
                cliprs_cancel_hold_timer();

                NSRect startFrame;
                NSRect finalFrame;
                NSRect exitFrame;
                cliprs_compute_frames(
                    visible, logicalW, logicalH, safeCorner, &startFrame, &finalFrame, &exitFrame
                );

                // Refresh image content and guarantee topmost non-activating panel settings.
                g_hudImageView.frame = NSMakeRect(0.0, 0.0, logicalW, logicalH);
                g_hudImageView.image = image;
                g_hudPanel.level = NSScreenSaverWindowLevel;
                g_hudPanel.ignoresMouseEvents = YES;

                // Cancel any in-flight animator animations cleanly before starting entrance.
                [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
                    ctx.duration = 0.0;
                    ctx.allowsImplicitAnimation = NO;
                    [g_hudPanel.animator setAlphaValue:0.0];
                    [g_hudPanel.animator setFrame:startFrame display:YES];
                } completionHandler:nil];
                [g_hudPanel setFrame:startFrame display:YES];
                g_hudPanel.alphaValue = 0.0;

                // NEVER call makeKeyAndOrderFront: — orderFrontRegardless preserves game focus.
                [g_hudPanel orderFrontRegardless];
                [g_hudPanel invalidateShadow];

                // Smooth 180ms ease-out slide-in + fade-in.
                [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
                    ctx.duration = kCliprsOverlaySlideInSecs;
                    ctx.timingFunction =
                        [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseOut];
                    [g_hudPanel.animator setAlphaValue:1.0];
                    [g_hudPanel.animator setFrame:finalFrame display:YES];
                } completionHandler:^{
                    if (g_generation == myGen && g_hudPanel != nil) {
                        [g_hudPanel invalidateShadow];
                    }
                }];

                // Schedule hold expiration (coalesced cleanly if another notification arrives).
                uint64_t totalHoldNs =
                    ((uint64_t)(kCliprsOverlaySlideInSecs * 1000.0) + (uint64_t)clampedDurationMs) *
                    NSEC_PER_MSEC;

                dispatch_source_t timer = dispatch_source_create(
                    DISPATCH_SOURCE_TYPE_TIMER, 0, 0, dispatch_get_main_queue()
                );
                if (timer != nil) {
                    g_holdTimer = timer;
                    dispatch_source_set_timer(
                        timer,
                        dispatch_time(DISPATCH_TIME_NOW, (int64_t)totalHoldNs),
                        DISPATCH_TIME_FOREVER,
                        15 * NSEC_PER_MSEC
                    );
                    dispatch_source_set_event_handler(timer, ^{
                        @autoreleasepool {
                            if (g_generation != myGen || g_hudPanel == nil) {
                                return;
                            }
                            cliprs_cancel_hold_timer();

                            // Smooth 260ms ease-in fade-out with subtle edge drift -> orderOut.
                            [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
                                ctx.duration = kCliprsOverlayFadeOutSecs;
                                ctx.timingFunction = [CAMediaTimingFunction
                                    functionWithName:kCAMediaTimingFunctionEaseIn];
                                [g_hudPanel.animator setAlphaValue:0.0];
                                [g_hudPanel.animator setFrame:exitFrame display:YES];
                            } completionHandler:^{
                                if (g_generation == myGen && g_hudPanel != nil) {
                                    [g_hudPanel orderOut:nil];
                                }
                            }];
                        }
                    });
                    dispatch_resume(timer);
                }
            }
        });
    }
}

void cliprs_macos_overlay_hide(void) {
    if (NSApp == nil) {
        return;
    }

    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            if (NSApp == nil || ![NSApp isRunning]) {
                return;
            }
            g_generation += 1;
            cliprs_cancel_hold_timer();
            if (g_hudPanel != nil) {
                [NSAnimationContext runAnimationGroup:^(NSAnimationContext *ctx) {
                    ctx.duration = 0.0;
                    ctx.allowsImplicitAnimation = NO;
                    [g_hudPanel.animator setAlphaValue:0.0];
                } completionHandler:nil];
                g_hudPanel.alphaValue = 0.0;
                [g_hudPanel orderOut:nil];
            }
        }
    });
}
