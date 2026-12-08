#import "RCMetalRenderer.h"
#import <CoreGraphics/CoreGraphics.h>
#import <QuartzCore/CAMetalLayer.h>
#import <math.h>
#import <os/log.h>

NSErrorDomain const RCMetalRendererErrorDomain = @"com.rabbitcontrol.RCMetalRenderer";

static const MTLPixelFormat kRCMetalRendererPixelFormat = MTLPixelFormatBGRA8Unorm;

static inline NSError *RCMakeRendererError(RCMetalRendererErrorCode code, NSString *description) {
    return [NSError errorWithDomain:RCMetalRendererErrorDomain
                               code:code
                           userInfo:@{NSLocalizedDescriptionKey: description ?: @"RCMetalRenderer error"}];
}

static inline BOOL RCViewportIsValid(CGRect viewport) {
    return isfinite(viewport.origin.x) && isfinite(viewport.origin.y) &&
           isfinite(viewport.size.width) && isfinite(viewport.size.height) &&
           viewport.size.width > 0.0 && viewport.size.height > 0.0;
}

static inline BOOL RCViewportCoversDrawable(CGRect viewport, NSUInteger drawableW, NSUInteger drawableH) {
    if (drawableW == 0 || drawableH == 0) {
        return NO;
    }
    return viewport.origin.x <= 0.0 && viewport.origin.y <= 0.0 &&
           (viewport.origin.x + viewport.size.width) >= (CGFloat)drawableW &&
           (viewport.origin.y + viewport.size.height) >= (CGFloat)drawableH;
}

@implementation RCMetalRenderer {
    id<MTLDevice> _device;
    id<MTLCommandQueue> _queue;
    id<MTLRenderPipelineState> _pipeline;
    CVMetalTextureCacheRef _cache;
    os_log_t _log;
}

- (nullable instancetype)initWithDevice:(id<MTLDevice>)device {
    if (!device) return nil;
    if (!(self = [super init])) return nil;
    _device = device;
    _log = os_log_create("com.rabbitcontrol.apple-media", "metal-renderer");
    _queue = [device newCommandQueue];
    if (!_queue) return nil;
    CVMetalTextureCacheCreate(NULL, NULL, device, NULL, &_cache);
    NSString *source =
        @"#include <metal_stdlib>\n"
        "using namespace metal;\n"
        "struct Vertex { float4 pos [[position]]; float2 uv; };\n"
        "vertex Vertex vmain(uint i [[vertex_id]]) {\n"
        "    float2 p[3] = {float2(-1,-1), float2(3,-1), float2(-1,3)};\n"
        "    return {float4(p[i],0,1), float2((p[i].x+1)*0.5,(1-p[i].y)*0.5)};\n"
        "}\n"
        "fragment float4 fmain(Vertex in [[stage_in]], texture2d<float> luma [[texture(0)]],"
        "                      texture2d<float> chroma [[texture(1)]], constant bool& full [[buffer(0)]]) {\n"
        "    constexpr sampler s(filter::linear);\n"
        "    float y = luma.sample(s,in.uv).r;\n"
        "    float2 uv = chroma.sample(s,in.uv).rg - (128.0 / 255.0);\n"
        "    if (!full) { y = (y-16.0/255)*(255.0/219); uv *= 255.0/224; }\n"
        "    return float4(y+1.5748*uv.y, y-0.1873*uv.x-0.4681*uv.y, y+1.8556*uv.x, 1);\n"
        "}\n";
    id<MTLLibrary> library = [device newLibraryWithSource:source options:nil error:NULL];
    if (!library) return nil;
    MTLRenderPipelineDescriptor *desc = [MTLRenderPipelineDescriptor new];
    desc.vertexFunction = [library newFunctionWithName:@"vmain"];
    desc.fragmentFunction = [library newFunctionWithName:@"fmain"];
    desc.colorAttachments[0].pixelFormat = kRCMetalRendererPixelFormat;
    _pipeline = [device newRenderPipelineStateWithDescriptor:desc error:NULL];
    return _pipeline ? self : nil;
}

- (void)dealloc {
    if (_cache) {
        CVMetalTextureCacheFlush(_cache, 0);
        CFRelease(_cache);
        _cache = NULL;
    }
}

- (void)configureView:(MTKView *)view {
    if (!view) return;
    view.device = _device;
    view.colorPixelFormat = kRCMetalRendererPixelFormat;
    view.framebufferOnly = YES;
    if ([view.layer isKindOfClass:[CAMetalLayer class]]) {
        CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (srgb) {
            ((CAMetalLayer *)view.layer).colorspace = srgb;
            CGColorSpaceRelease(srgb);
        }
    }
}

- (id<MTLTexture>)texture:(CVPixelBufferRef)frame plane:(size_t)i
                  buffers:(NSMutableArray *)buffers {
    size_t w = CVPixelBufferGetWidthOfPlane(frame, i);
    size_t h = CVPixelBufferGetHeightOfPlane(frame, i);
    if (w == 0 || h == 0) {
        return nil;
    }
    MTLPixelFormat format = i ? MTLPixelFormatRG8Unorm : MTLPixelFormatR8Unorm;
    CVMetalTextureRef cv = NULL;
    if (_cache && CVMetalTextureCacheCreateTextureFromImage(NULL, _cache, frame, NULL,
            format, w, h, i, &cv) == kCVReturnSuccess && cv) {
        id<MTLTexture> texture = CVMetalTextureGetTexture(cv);
        [buffers addObject:CFBridgingRelease(cv)];
        if (texture) return texture;
    }
    // Simulator decoder buffers need not have an IOSurface.
    if (CVPixelBufferLockBaseAddress(frame, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess)
        return nil;
    id<MTLTexture> texture = nil;
    void *bytes = CVPixelBufferGetBaseAddressOfPlane(frame, i);
    size_t bytesPerRow = CVPixelBufferGetBytesPerRowOfPlane(frame, i);
    if (bytes && bytesPerRow > 0) {
        MTLTextureDescriptor *desc = [MTLTextureDescriptor
            texture2DDescriptorWithPixelFormat:format width:w height:h mipmapped:NO];
        desc.storageMode = MTLStorageModeShared;
        desc.usage = MTLTextureUsageShaderRead;
        texture = [_device newTextureWithDescriptor:desc];
        if (texture) {
            [texture replaceRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0
                         withBytes:bytes bytesPerRow:bytesPerRow];
        }
    }
    CVPixelBufferUnlockBaseAddress(frame, kCVPixelBufferLock_ReadOnly);
    return texture;
}

- (BOOL)drawFrame:(nullable CVPixelBufferRef)frame inView:(MTKView *)view viewport:(CGRect)viewport {
    NSError *err = nil;
    BOOL ok = [self drawFrame:frame inView:view viewport:viewport error:&err];
    if (!ok && err && _log) {
        os_log_error(_log, "RCMetalRenderer drawFrame failed (code=%ld): %{public}@",
                     (long)err.code, err.localizedDescription);
    }
    return ok;
}

- (BOOL)drawFrame:(nullable CVPixelBufferRef)frame
           inView:(MTKView *)view
         viewport:(CGRect)viewport
            error:(NSError * _Nullable * _Nullable)error {
    // Keep error strongly retained outside @autoreleasepool to avoid returning
    // a dangling autoreleased NSError* after the pool drains under ARC.
    NSError *localError = nil;
    BOOL ok = NO;

    @autoreleasepool {
        if (!view) {
            localError = RCMakeRendererError(RCMetalRendererErrorInvalidView, @"MTKView is nil");
        } else if (!view.device || view.device != _device) {
            localError = RCMakeRendererError(RCMetalRendererErrorDeviceMismatch,
                                             @"MTKView.device is nil or does not match RCMetalRenderer device");
        } else if (view.colorPixelFormat != kRCMetalRendererPixelFormat) {
            localError = RCMakeRendererError(
                RCMetalRendererErrorPixelFormatMismatch,
                [NSString stringWithFormat:@"MTKView.colorPixelFormat (%lu) does not match pipeline pixel format (%lu BGRA8Unorm)",
                                           (unsigned long)view.colorPixelFormat,
                                           (unsigned long)kRCMetalRendererPixelFormat]);
        } else {
            OSType pixelFormat = frame ? CVPixelBufferGetPixelFormatType(frame) : 0;
            BOOL isFullRange = (pixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
            BOOL isVideoRange = (pixelFormat == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);

            if (frame && !RCViewportIsValid(viewport)) {
                localError = RCMakeRendererError(RCMetalRendererErrorInvalidViewport,
                                                 @"viewport must have finite coordinates and positive width/height");
            } else if (frame && (CVPixelBufferGetPlaneCount(frame) != 2 || (!isFullRange && !isVideoRange))) {
                localError = RCMakeRendererError(RCMetalRendererErrorInvalidPixelBuffer,
                                                 @"CVPixelBuffer must be 2-plane NV12 (420v or 420f)");
            } else {
                // Create Y/UV textures BEFORE dequeuing view.currentDrawable so texture
                // creation failures never acquire an unpresented CAMetalDrawable.
                NSMutableArray *buffers = frame ? [NSMutableArray arrayWithCapacity:3] : nil;
                id<MTLTexture> y = nil;
                id<MTLTexture> uv = nil;
                if (frame) {
                    y = [self texture:frame plane:0 buffers:buffers];
                    uv = [self texture:frame plane:1 buffers:buffers];
                }
                if (frame && (!y || !uv)) {
                    localError = RCMakeRendererError(RCMetalRendererErrorTextureCreationFailed,
                                                     @"failed to bind Y/UV Metal textures from CVPixelBuffer");
                } else {
                    MTLRenderPassDescriptor *pass = view.currentRenderPassDescriptor;
                    id<CAMetalDrawable> drawable = view.currentDrawable;
                    if (!pass || !drawable) {
                        localError = RCMakeRendererError(RCMetalRendererErrorDrawableUnavailable,
                                                         @"MTKView has no currentRenderPassDescriptor or currentDrawable");
                    } else {
                        id<MTLTexture> colorTex = pass.colorAttachments[0].texture;
                        if (colorTex && colorTex.pixelFormat != kRCMetalRendererPixelFormat) {
                            localError = RCMakeRendererError(
                                RCMetalRendererErrorPixelFormatMismatch,
                                [NSString stringWithFormat:@"drawable texture pixelFormat (%lu) does not match pipeline pixel format (%lu BGRA8Unorm)",
                                                           (unsigned long)colorTex.pixelFormat,
                                                           (unsigned long)kRCMetalRendererPixelFormat]);
                        } else {
                            id<MTLCommandBuffer> cmd = [_queue commandBuffer];
                            if (!cmd) {
                                localError = RCMakeRendererError(RCMetalRendererErrorCommandBufferUnavailable,
                                                                 @"failed to allocate MTLCommandBuffer");
                            } else {
                                if (frame && colorTex &&
                                    RCViewportCoversDrawable(viewport, colorTex.width, colorTex.height)) {
                                    // Fullscreen triangle overwrites 100% of drawable pixels: skip redundant tile clear.
                                    pass.colorAttachments[0].loadAction = MTLLoadActionDontCare;
                                } else {
                                    pass.colorAttachments[0].loadAction = MTLLoadActionClear;
                                }
                                id<MTLRenderCommandEncoder> enc = [cmd renderCommandEncoderWithDescriptor:pass];
                                if (!enc) {
                                    localError = RCMakeRendererError(RCMetalRendererErrorEncoderCreationFailed,
                                                                     @"failed to create MTLRenderCommandEncoder");
                                } else {
                                    if (frame) {
                                        [buffers addObject:(__bridge id)frame];
                                        [cmd addCompletedHandler:^(__unused id<MTLCommandBuffer> completed) {
                                            [buffers removeAllObjects];
                                        }];
                                        uint8_t fullFlag = isFullRange ? 1 : 0;
                                        [enc setViewport:(MTLViewport){viewport.origin.x, viewport.origin.y,
                                                                       viewport.size.width, viewport.size.height, 0, 1}];
                                        [enc setRenderPipelineState:_pipeline];
                                        [enc setFragmentTexture:y atIndex:0];
                                        [enc setFragmentTexture:uv atIndex:1];
                                        [enc setFragmentBytes:&fullFlag length:sizeof(fullFlag) atIndex:0];
                                        [enc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
                                    }
                                    [enc endEncoding];
                                    [cmd presentDrawable:drawable];
                                    [cmd commit];
                                    if (_cache) {
                                        CVMetalTextureCacheFlush(_cache, 0);
                                    }
                                    ok = YES;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if (!ok && error) {
        *error = localError;
    }
    return ok;
}
@end
