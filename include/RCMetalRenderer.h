#if defined(__OBJC__) && defined(__APPLE__)
#import <TargetConditionals.h>
#if TARGET_OS_IOS && !TARGET_OS_MACCATALYST
#import <Foundation/Foundation.h>
#import <MetalKit/MetalKit.h>
#import <CoreVideo/CoreVideo.h>

NS_ASSUME_NONNULL_BEGIN

extern NSErrorDomain const RCMetalRendererErrorDomain API_AVAILABLE(ios(13.0));

typedef NS_ERROR_ENUM(RCMetalRendererErrorDomain, RCMetalRendererErrorCode) {
    RCMetalRendererErrorInvalidView = 1,
    RCMetalRendererErrorDeviceMismatch = 2,
    RCMetalRendererErrorPixelFormatMismatch = 3,
    RCMetalRendererErrorInvalidViewport = 4,
    RCMetalRendererErrorInvalidPixelBuffer = 5,
    RCMetalRendererErrorTextureCreationFailed = 6,
    RCMetalRendererErrorDrawableUnavailable = 7,
    RCMetalRendererErrorCommandBufferUnavailable = 8,
    RCMetalRendererErrorEncoderCreationFailed = 9,
} API_AVAILABLE(ios(13.0));

/// Renders a decoded NV12 (video-range or full-range) frame into an `MTKView`
/// configured with `MTLPixelFormatBGRA8Unorm`. Use one renderer per view.
API_AVAILABLE(ios(13.0))
@interface RCMetalRenderer : NSObject
- (nullable instancetype)initWithDevice:(id<MTLDevice>)device;
- (instancetype)init NS_UNAVAILABLE;

/// Configures `view` with this renderer's `device`, `MTLPixelFormatBGRA8Unorm`,
/// `framebufferOnly = YES`, and an explicit `kCGColorSpaceSRGB` colorspace on
/// its backing `CAMetalLayer` (matching the sRGB/BT.709 capture contract). Call
/// once during view setup; `drawFrame:` will not silently overwrite `view.framebufferOnly`.
- (void)configureView:(MTKView *)view NS_SWIFT_NAME(configure(view:));

/// An absent frame clears the drawable. Returns `NO` on pixel-format/device
/// mismatch or invalid inputs (use `drawFrame:inView:viewport:error:` for typed errors).
- (BOOL)drawFrame:(nullable CVPixelBufferRef)frame
           inView:(MTKView *)view
         viewport:(CGRect)viewport NS_SWIFT_NAME(draw(frame:in:viewport:));

/// Same as `drawFrame:inView:viewport:` with structured `NSError` diagnostics.
- (BOOL)drawFrame:(nullable CVPixelBufferRef)frame
           inView:(MTKView *)view
         viewport:(CGRect)viewport
            error:(NSError * _Nullable * _Nullable)error
    NS_SWIFT_NAME(drawChecked(frame:in:viewport:));
@end
NS_ASSUME_NONNULL_END
#endif
#endif
