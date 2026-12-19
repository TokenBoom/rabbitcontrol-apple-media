//! RabbitControl Apple 媒体库 FFI:VT 解码 + 帧泵渲染注册与帧取放。
//!
//! 架构:经 core 的平台注册接口单向接入——
//! - `AppleMediaProvider`(rc-pipeline `PlatformMediaProvider`)提供 VT 硬件解码器;
//! - `AppleMediaHooks`(rc-client-core `ClientPlatformHooks`)提供 `FramePumpRenderer`;
//! - `FramePumpRenderer` 实现 `Renderer`:每帧 CFRetain 后换入全局槽位,
//!   客户端经 `rc_apple_media_frame_take_raw`（推荐，零堆分配）或 `rc_apple_media_frame_take`
//!   取走 CVPixelBuffer 指针(所有权转移),用 CoreImage/Metal 显示,用毕必须调 `rc_apple_media_frame_release`。
//!
//! 限制(v1):全局单帧槽,假定同一时刻只有一路会话。

use std::io::Write;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rc_capture::FrameTexture;
use rc_decode::DecodedFrame;
use rc_encode::{BitstreamFormat, Codec};
use rc_pipeline::{
    ChromaSubsampling, CodecAccelerationEvidence, CodecAttemptPolicy, CodecCapability,
    CodecDirection, CodecEvidence, CodecEvidenceSnapshot, CodecRestrictionReason, CreatedDecoder,
    CreatedEncoder, LatencyTier, PipelineConfig, PlatformMediaProvider,
};
use rc_render::Renderer;
use rc_types::{Error, Result, Timestamp};

#[cfg(any(target_os = "ios", test))]
mod clipboard;
mod ffi_guard;
pub mod hw_fingerprint;
pub mod net_iface;
#[cfg(any(target_os = "ios", test))]
mod playback;
mod proxy;

pub use net_iface::{rc_net_iface_clear_snapshot, rc_net_iface_set_snapshot_json};

#[cfg(target_os = "ios")]
struct PlaybackProvider;

#[cfg(target_os = "ios")]
impl rc_audio::AudioBackendProvider for PlaybackProvider {
    fn create_system_audio_capture(
        &self,
    ) -> std::result::Result<Box<dyn rc_audio::AudioCapture>, String> {
        Err("controller does not capture local audio".into())
    }

    fn create_audio_player(
        &self,
        rate: u32,
        channels: u8,
    ) -> std::result::Result<Box<dyn rc_audio::AudioPlayer>, String> {
        Ok(Box::new(playback::SessionAudioOutput::new(rate, channels)?))
    }
}

// ── CoreFoundation 引用计数(手工 FFI,避免额外依赖)──

type CFTypeRef = *const std::ffi::c_void;

extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

#[cfg(any(target_os = "ios", test))]
fn to_c_string(s: String) -> *mut c_char {
    match std::ffi::CString::new(s) {
        Ok(cs) => cs.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn empty_json_object_c_string() -> *mut c_char {
    // 单次 3 字节堆分配，严格由 CString 构造以保持与 rc_apple_media_string_free 完全等价。
    match std::ffi::CString::from_vec_with_nul(b"{}\0".to_vec()) {
        Ok(cs) => cs.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn format_frame_json_c_string(frame: RcAppleFrame) -> *mut c_char {
    let mut buf = Vec::with_capacity(96);
    if write!(
        &mut buf,
        r#"{{"ptr":{},"width":{},"height":{},"seq":{}}}"#,
        frame.ptr, frame.width, frame.height, frame.seq
    )
    .is_err()
    {
        return empty_json_object_c_string();
    }
    buf.push(0);
    match std::ffi::CString::from_vec_with_nul(buf) {
        Ok(cs) => cs.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// 释放 `rc_apple_media_frame_take`/JSON 字符串缓冲区。
///
/// # Safety
/// `ptr` 必须为本库返回且尚未释放的字符串指针。
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_apple_media_string_free(ptr: *mut c_char) {
    ffi_guard::catch_unwind_void(|| {
        if !ptr.is_null() {
            unsafe {
                drop(std::ffi::CString::from_raw(ptr));
            }
        }
    });
}

// ── 全局帧槽 ──

/// 零分配 C ABI 帧输出结构体（供 `rc_apple_media_frame_take_raw` 使用）。
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RcAppleFrame {
    /// `CVPixelBufferRef` 裸指针（所有权已转移，用毕必须调 `rc_apple_media_frame_release`）。
    pub ptr: u64,
    /// 帧宽（像素）。
    pub width: u32,
    /// 帧高（像素）。
    pub height: u32,
    /// 单调递增帧序号。
    pub seq: u64,
}

struct FrameSlot {
    /// 当前帧 CVPixelBuffer 指针(已 retain,槽位持有)。
    ptr: usize,
    width: u32,
    height: u32,
    /// 单调递增帧序号,客户端据此避免重复取帧。
    seq: u64,
    /// 写入该帧的 `FramePumpRenderer` 实例 ID（用于 Drop 时按所有权定向清理，避免误清后续新会话帧）。
    owner_id: u64,
}

static HAS_FRAME: AtomicBool = AtomicBool::new(false);
static NEXT_RENDERER_ID: AtomicU64 = AtomicU64::new(1);

fn frame_slot() -> &'static Mutex<FrameSlot> {
    static SLOT: OnceLock<Mutex<FrameSlot>> = OnceLock::new();
    SLOT.get_or_init(|| {
        Mutex::new(FrameSlot {
            ptr: 0,
            width: 0,
            height: 0,
            seq: 0,
            owner_id: 0,
        })
    })
}

fn take_frame_from_slot() -> Option<RcAppleFrame> {
    let mut slot = frame_slot().lock().unwrap_or_else(|e| e.into_inner());
    if slot.ptr == 0 {
        HAS_FRAME.store(false, Ordering::Release);
        return None;
    }
    FRAMES_TAKEN.fetch_add(1, Ordering::Relaxed);
    let f = RcAppleFrame {
        ptr: slot.ptr as u64,
        width: slot.width,
        height: slot.height,
        seq: slot.seq,
    };
    slot.ptr = 0;
    slot.owner_id = 0;
    HAS_FRAME.store(false, Ordering::Release);
    Some(f)
}

// ── 帧泵渲染器 ──

/// 帧泵渲染器:不直接上屏,把每帧 CVPixelBuffer retain 进全局槽,
/// 由客户端 UI 层(SwiftUI/CoreImage/Metal)取帧显示。
struct FramePumpRenderer {
    id: u64,
    #[allow(dead_code)]
    size: (u32, u32),
}

impl FramePumpRenderer {
    fn new(size: (u32, u32)) -> Self {
        Self {
            id: NEXT_RENDERER_ID.fetch_add(1, Ordering::Relaxed),
            size,
        }
    }
}

impl Drop for FramePumpRenderer {
    fn drop(&mut self) {
        let stale_ptr = {
            let mut slot = frame_slot().lock().unwrap_or_else(|e| e.into_inner());
            if slot.ptr != 0 && slot.owner_id == self.id {
                let ptr = slot.ptr;
                slot.ptr = 0;
                slot.owner_id = 0;
                HAS_FRAME.store(false, Ordering::Release);
                ptr
            } else {
                0
            }
        };
        // 锁外释放残留 CVPixelBuffer，防止 IOSurface 回收阻塞 UI 取帧。
        if stale_ptr != 0 {
            #[allow(unsafe_code)]
            unsafe {
                CFRelease(stale_ptr as CFTypeRef);
            }
        }
    }
}

impl Renderer for FramePumpRenderer {
    fn present(&mut self, frame: DecodedFrame) -> Result<Timestamp> {
        match frame.texture {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            FrameTexture::CVPixelBuffer(ptr) => {
                if ptr.is_null() {
                    return Err(Error::InvalidConfig("null pixel buffer".to_string()));
                }
                #[allow(unsafe_code)]
                unsafe {
                    // 跨帧持有必须自行 retain(解码器只保活到下一次 decode/recv_decoded)。
                    CFRetain(ptr as CFTypeRef);
                    let old_ptr = {
                        let mut slot = frame_slot().lock().unwrap_or_else(|e| e.into_inner());
                        let old = slot.ptr;
                        slot.ptr = ptr as usize;
                        slot.width = frame.width;
                        slot.height = frame.height;
                        slot.seq = slot.seq.wrapping_add(1);
                        slot.owner_id = self.id;
                        HAS_FRAME.store(true, Ordering::Release);
                        old
                    };
                    // 将旧帧 CFRelease 移出互斥锁临界区，避免 IOSurface 回收阻塞 UI 取帧。
                    if old_ptr != 0 {
                        CFRelease(old_ptr as CFTypeRef);
                    }
                    FRAMES_CVPB.fetch_add(1, Ordering::Relaxed);
                }
                Ok(frame.decode_done_ts)
            }
            // CPU 帧(软件路径)暂不上屏,静默吞掉保持管线存活。
            _ => {
                FRAMES_CPU.fetch_add(1, Ordering::Relaxed);
                Ok(frame.decode_done_ts)
            }
        }
    }

    fn resize(&mut self, size: (u32, u32)) -> Result<()> {
        if size.0 == 0 || size.1 == 0 {
            return Err(Error::InvalidConfig(
                "frame pump renderer: size must be non-zero".to_string(),
            ));
        }
        self.size = size;
        Ok(())
    }

    fn set_vsync(&mut self, _on: bool) {}

    fn set_cursor(&mut self, _pos: (i32, i32), _visible: bool) {}
}

// ── 平台注册 ──

struct AppleMediaProvider;

impl AppleMediaProvider {
    fn supports_av1_decode(&self) -> bool {
        if std::env::var_os("RC_DISABLE_AV1").is_some() {
            return false;
        }
        !cfg!(target_abi = "sim") && rc_decode_vt::supports_hardware_av1_decode()
    }

    fn supports_hevc_hardware_decode(&self) -> bool {
        if std::env::var_os("RC_DISABLE_HEVC").is_some() {
            return false;
        }
        !cfg!(target_abi = "sim") && rc_decode_vt::supports_hardware_decode(Codec::Hevc)
    }

    fn supports_h264_hardware_decode(&self) -> bool {
        !cfg!(target_abi = "sim") && rc_decode_vt::supports_hardware_decode(Codec::H264)
    }

    fn decode_acceleration(&self, codec: Codec) -> Result<CodecAccelerationEvidence> {
        match codec {
            Codec::Av1 => {
                if !self.supports_av1_decode() {
                    return Err(Error::Decoder(
                        "Apple VideoToolbox 不支持本机 AV1 硬件解码".to_string(),
                    ));
                }
                Ok(CodecAccelerationEvidence::VerifiedHardware)
            }
            Codec::Hevc => {
                if !self.supports_hevc() {
                    return Err(Error::Decoder(
                        "Apple VideoToolbox 当前未启用或不支持本机 HEVC 硬件解码".to_string(),
                    ));
                }
                Ok(if self.supports_hevc_hardware_decode() {
                    CodecAccelerationEvidence::DeclaredHardware
                } else {
                    CodecAccelerationEvidence::Software
                })
            }
            Codec::H264 => Ok(if self.supports_h264_hardware_decode() {
                CodecAccelerationEvidence::DeclaredHardware
            } else {
                CodecAccelerationEvidence::Software
            }),
        }
    }
}

impl PlatformMediaProvider for AppleMediaProvider {
    fn supports_hevc(&self) -> bool {
        // iOS 模拟器的 VideoToolbox 无 HEVC 硬解,默认回退 H.264;真机通过 VTIsHardwareDecodeSupported 动态核验。
        // `RC_FORCE_HEVC=1` / `RC_DISABLE_HEVC=1` 可双向覆盖,便于调试对照。
        if std::env::var_os("RC_FORCE_HEVC").is_some() {
            return true;
        }
        if std::env::var_os("RC_DISABLE_HEVC").is_some() {
            return false;
        }
        !cfg!(target_abi = "sim") && rc_decode_vt::supports_hardware_decode(Codec::Hevc)
    }

    fn supports_hevc_encode(&self) -> bool {
        false
    }

    fn supports_hevc_decode(&self) -> bool {
        self.supports_hevc()
    }

    fn hardware_cache_fingerprint(&self) -> Option<(String, String)> {
        Some(hw_fingerprint::apple_hardware_cache_fingerprint())
    }

    fn encode_capabilities(&self) -> Vec<CodecCapability> {
        // iOS / Apple 移动端媒体库当前仅作为纯主控端使用，未注册硬件编码后端，
        // 返回空编码能力清单（严禁虚报 AV1/HEVC/H.264 硬件编码能力）。
        Vec::new()
    }

    fn decode_capabilities(&self) -> Vec<CodecCapability> {
        let mut caps = Vec::with_capacity(3);
        if self.supports_av1_decode() {
            caps.push(CodecCapability {
                codec: Codec::Av1,
                hardware: true,
                max_width: 5120,
                max_height: 2880,
                max_pixel_rate: 500_000_000,
                screen_content_tools: true,
                chroma: ChromaSubsampling::Yuv420,
                latency_tier: LatencyTier::Low,
            });
        }
        if self.supports_hevc() {
            caps.push(CodecCapability {
                codec: Codec::Hevc,
                hardware: self.supports_hevc_hardware_decode(),
                max_width: 5120,
                max_height: 2880,
                max_pixel_rate: 600_000_000,
                screen_content_tools: false,
                chroma: ChromaSubsampling::Yuv420,
                latency_tier: LatencyTier::UltraLow,
            });
        }
        caps.push(CodecCapability {
            codec: Codec::H264,
            hardware: self.supports_h264_hardware_decode(),
            max_width: 4096,
            max_height: 2304,
            max_pixel_rate: 280_000_000,
            screen_content_tools: false,
            chroma: ChromaSubsampling::Yuv420,
            latency_tier: LatencyTier::UltraLow,
        });
        caps
    }

    fn codec_evidence_snapshot(&self) -> CodecEvidenceSnapshot {
        const SNAPSHOT_REV: u64 = 1;
        let encode = CodecEvidenceSnapshot::ALL_CODECS
            .into_iter()
            .map(|codec| {
                CodecEvidence::unsupported(
                    CodecDirection::Encode,
                    codec,
                    CodecRestrictionReason::NoImplementation,
                    SNAPSHOT_REV,
                )
            })
            .collect();

        let av1_decode = if self.supports_av1_decode() {
            CodecEvidence::supported(
                CodecDirection::Decode,
                Codec::Av1,
                CodecAccelerationEvidence::VerifiedHardware,
                SNAPSHOT_REV,
            )
        } else {
            let reason = if std::env::var_os("RC_DISABLE_AV1").is_some() {
                CodecRestrictionReason::HardwareDisabled
            } else {
                CodecRestrictionReason::NoImplementation
            };
            CodecEvidence::unsupported(CodecDirection::Decode, Codec::Av1, reason, SNAPSHOT_REV)
        };

        let hevc_decode = if self.supports_hevc() {
            let accel = if self.supports_hevc_hardware_decode() {
                CodecAccelerationEvidence::DeclaredHardware
            } else {
                CodecAccelerationEvidence::Software
            };
            CodecEvidence::supported(CodecDirection::Decode, Codec::Hevc, accel, SNAPSHOT_REV)
        } else {
            let reason = if std::env::var_os("RC_DISABLE_HEVC").is_some() {
                CodecRestrictionReason::HardwareDisabled
            } else {
                CodecRestrictionReason::NoImplementation
            };
            CodecEvidence::unsupported(CodecDirection::Decode, Codec::Hevc, reason, SNAPSHOT_REV)
        };

        let h264_accel = if self.supports_h264_hardware_decode() {
            CodecAccelerationEvidence::DeclaredHardware
        } else {
            CodecAccelerationEvidence::Software
        };
        let h264_decode = CodecEvidence::supported(
            CodecDirection::Decode,
            Codec::H264,
            h264_accel,
            SNAPSHOT_REV,
        );

        CodecEvidenceSnapshot {
            encode,
            decode: vec![av1_decode, hevc_decode, h264_decode],
            revision: SNAPSHOT_REV,
        }
    }

    fn codec_evidence_snapshot_with_caps(
        &self,
        _encode_caps: &[CodecCapability],
        _decode_caps: &[CodecCapability],
    ) -> CodecEvidenceSnapshot {
        self.codec_evidence_snapshot()
    }

    fn create_encoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        _policy: &CodecAttemptPolicy,
    ) -> Result<CreatedEncoder> {
        Err(Error::Encoder(format!(
            "Apple 移动端媒体库为纯主控端，不支持 {} 编码",
            cfg.codec.as_str()
        )))
    }

    fn create_decoder(
        &self,
        cfg: &PipelineConfig,
    ) -> Result<(Box<dyn rc_decode::Decoder>, &'static str)> {
        let created = self.create_decoder_for_attempt(cfg, &CodecAttemptPolicy::auto(false))?;
        Ok((created.decoder, created.label))
    }

    fn create_decoder_for_attempt(
        &self,
        cfg: &PipelineConfig,
        policy: &CodecAttemptPolicy,
    ) -> Result<CreatedDecoder> {
        let acceleration = self.decode_acceleration(cfg.codec)?;
        if policy.require_hardware && !acceleration.is_hardware() {
            return Err(Error::Decoder(format!(
                "当前尝试策略要求 {} 硬件解码，但本机 Apple VideoToolbox 无对应硬件解码支持",
                cfg.codec.as_str()
            )));
        }
        let bitstream_format = match cfg.codec {
            Codec::Av1 => BitstreamFormat::Obu,
            Codec::H264 | Codec::Hevc => BitstreamFormat::AnnexB,
        };
        let decoder = rc_decode_vt::new_decoder(rc_decode_vt::VtDecoderConfig {
            codec: cfg.codec,
            bitstream_format,
            max_resolution: rc_types::Resolution::new(
                cfg.resolution.width.max(5120),
                cfg.resolution.height.max(4096),
            ),
        })
        .map_err(|e| match e {
            Error::Decoder(msg) => Error::Decoder(msg),
            other => Error::Decoder(format!("vt decoder init: {other}")),
        })?;
        Ok(CreatedDecoder {
            decoder: Box::new(decoder),
            label: "videotoolbox",
            acceleration,
        })
    }

    fn supports_client_clock_wrap(&self) -> bool {
        true
    }
}

struct AppleMediaHooks;

impl rc_client_core::platform::ClientPlatformHooks for AppleMediaHooks {
    fn resolve_system_proxy(&self) -> Option<rc_client_core::proxy::ProxyConfig> {
        proxy::resolve_system_proxy()
    }

    fn create_hardware_renderer(
        &self,
        width: u32,
        height: u32,
        _session_start: std::time::Instant,
        _preallocated: Option<&rc_client_core::platform::PreallocatedRenderSurface>,
    ) -> std::result::Result<rc_client_core::platform::HardwareRendererOutput, String> {
        Ok(rc_client_core::platform::HardwareRendererOutput {
            renderer: Box::new(FramePumpRenderer::new((width, height))),
            layer_addr: 0,
            label: "frame-pump",
        })
    }
}

/// 进程级初始化结果缓存：
/// - 并发调用由 `OnceLock::get_or_init` 严格串行化，杜绝竞态提前返回 `1`；
/// - 首次注册失败时真实缓存 `false` 并恒返回 `0`，彻底消除「先置位后失败、重试假成功」。
static INIT_RESULT: OnceLock<bool> = OnceLock::new();
static FRAMES_CVPB: AtomicU64 = AtomicU64::new(0);
static FRAMES_CPU: AtomicU64 = AtomicU64::new(0);
static FRAMES_TAKEN: AtomicU64 = AtomicU64::new(0);

fn init_once_with(cell: &OnceLock<bool>, register_fn: impl FnOnce() -> bool) -> i32 {
    if *cell.get_or_init(register_fn) {
        1
    } else {
        0
    }
}

/// Signal a change to the iOS audio session. Replacement happens on the playback thread.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn rc_apple_audio_output_set_active(active: bool) {
    ffi_guard::catch_unwind_void(|| {
        playback::set_output_active(active);
    });
}

/// 帧链路诊断计数:`{"presented_cvpb":n,"presented_cpu":n,"taken":n}`（iOS 额外附带 `"audio"`）。
/// presented_cvpb=0 且 presented_cpu>0 → 解码走了软件兜底(CPU 帧被吞,黑屏根因);
/// 两者皆 0 → 网络/会话侧无帧到达。
#[no_mangle]
pub extern "C" fn rc_apple_media_stats() -> *mut c_char {
    ffi_guard::catch_unwind_c_str(|| {
        #[cfg(target_os = "ios")]
        {
            let stats = serde_json::json!({
                "presented_cvpb": FRAMES_CVPB.load(Ordering::Relaxed),
                "presented_cpu": FRAMES_CPU.load(Ordering::Relaxed),
                "taken": FRAMES_TAKEN.load(Ordering::Relaxed),
                "audio": playback::output_stats(),
            });
            to_c_string(stats.to_string())
        }
        #[cfg(not(target_os = "ios"))]
        {
            let mut buf = Vec::with_capacity(96);
            let _ = write!(
                &mut buf,
                r#"{{"presented_cvpb":{},"presented_cpu":{},"taken":{}}}"#,
                FRAMES_CVPB.load(Ordering::Relaxed),
                FRAMES_CPU.load(Ordering::Relaxed),
                FRAMES_TAKEN.load(Ordering::Relaxed),
            );
            buf.push(0);
            match std::ffi::CString::from_vec_with_nul(buf) {
                Ok(cs) => cs.into_raw(),
                Err(_) => empty_json_object_c_string(),
            }
        }
    })
}

/// 注册 Apple 媒体通路(幂等、线程安全),返回 1 成功、0 失败。打开会话前必须调用一次。
#[no_mangle]
pub extern "C" fn rc_apple_media_init() -> i32 {
    ffi_guard::catch_unwind_i32(|| {
        init_once_with(&INIT_RESULT, || {
            let provider_ok = rc_pipeline::register_platform_provider(Arc::new(AppleMediaProvider));
            #[cfg(target_os = "ios")]
            {
                let _ = rc_audio::register_audio_provider(Arc::new(PlaybackProvider));
                clipboard::register();
            }
            let _ = net_iface::register_apple_interface_discoverer();
            let hooks_ok =
                rc_client_core::platform::register_platform_hooks(Arc::new(AppleMediaHooks));
            #[cfg(not(test))]
            if provider_ok {
                let _ = rc_client_core::codec_selector::trigger_default_hardware_caps_probe();
            }
            provider_ok && hooks_ok
        })
    })
}

/// 零分配快速取走当前最新帧(所有权转移)。
///
/// 无新帧时直接通过原子标志快退并返回 `false`（零锁、零堆分配）；
/// 有新帧时写入 `*out` 并返回 `true`，用毕必须调 `rc_apple_media_frame_release(out.ptr)`。
///
/// # Safety
/// `out` 必须为空指针（此时恒返回 `false`）或指向合法可写的 `RcAppleFrame`。
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_apple_media_frame_take_raw(out: *mut RcAppleFrame) -> bool {
    ffi_guard::catch_unwind_bool(|| {
        if out.is_null() || !HAS_FRAME.load(Ordering::Acquire) {
            return false;
        }
        let Some(taken) = take_frame_from_slot() else {
            return false;
        };
        unsafe {
            out.write(taken);
        }
        true
    })
}

/// 取走当前最新帧(所有权转移)。返回:
/// `{"ptr": u64, "width": u32, "height": u32, "seq": u64}`,无帧时 `{}`。
///
/// `ptr` 即 `CVPixelBufferRef`,可直接构造 `CIImage(cvPixelBuffer:)`;
/// 用毕必须调 `rc_apple_media_frame_release`。take 后槽位清空,同帧不会被取两次。
/// 返回的字符串用毕调 `rc_apple_media_string_free`。
#[no_mangle]
pub extern "C" fn rc_apple_media_frame_take() -> *mut c_char {
    ffi_guard::catch_unwind_c_str(|| {
        if !HAS_FRAME.load(Ordering::Acquire) {
            return empty_json_object_c_string();
        }
        match take_frame_from_slot() {
            Some(frame) => format_frame_json_c_string(frame),
            None => empty_json_object_c_string(),
        }
    })
}

/// 释放一帧 CVPixelBuffer(`rc_apple_media_frame_take` / `rc_apple_media_frame_take_raw` 取走的帧用毕必须调用)。
///
/// # Safety
/// `ptr` 必须为零或此前 `rc_apple_media_frame_take` / `rc_apple_media_frame_take_raw` 返回且尚未释放的帧指针;
/// 重复释放或传入非帧指针属于未定义行为。
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_apple_media_frame_release(ptr: u64) {
    ffi_guard::catch_unwind_void(|| {
        if ptr != 0 {
            unsafe {
                CFRelease(ptr as CFTypeRef);
            }
        }
    });
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
