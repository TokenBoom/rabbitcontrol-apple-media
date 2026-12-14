//! VideoToolbox / CoreFoundation / pthread QoS 裸 C ABI 声明。

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::time::Duration;

use objc2_core_foundation::CFString;
use objc2_core_media::{CMTime, CMTimeFlags};
use objc2_core_video::CVPixelBuffer;

/// `OSStatus`（CFBase.h：`typedef int32_t OSStatus`）。
pub(crate) type OSStatus = i32;

/// `kCMVideoCodecType_H264 = 'avc1'`（CoreMedia/CMFormatDescription.h）。
pub(super) const K_CM_VIDEO_CODEC_TYPE_H264: u32 = u32::from_be_bytes(*b"avc1");
/// `kCMVideoCodecType_HEVC = 'hvc1'`（CoreMedia/CMFormatDescription.h）。
pub(super) const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
/// `kCMVideoCodecType_AV1 = 'av01'`（CoreMedia/CMFormatDescription.h）。
pub(super) const K_CM_VIDEO_CODEC_TYPE_AV1: u32 = u32::from_be_bytes(*b"av01");

/// `kVTPropertyNotSupportedErr`（VTErrors.h）：属性被当前解码器拒绝。
pub(super) const K_VT_PROPERTY_NOT_SUPPORTED_ERR: OSStatus = -12900;
/// `kVTInvalidSessionErr`（VTErrors.h）：会话已失效（常见于系统睡眠/GPU 重置）。
pub(super) const K_VT_INVALID_SESSION_ERR: OSStatus = -12903;
/// `kVTCouldNotFindVideoDecoderErr`（VTErrors.h）：系统无可用解码器（硬件/编解码器不支持）。
pub(super) const K_VT_COULD_NOT_FIND_VIDEO_DECODER_ERR: OSStatus = -12906;
/// `kVTVideoDecoderMalfunctionErr`（VTErrors.h）：解码器进程异常/XPC 故障。
pub(super) const K_VT_VIDEO_DECODER_MALFUNCTION_ERR: OSStatus = -12911;
/// `kVTDecodeFrame_EnableAsynchronousDecompression`（VTErrors.h：`1 << 0`）。
pub(super) const K_VT_DECODE_FRAME_ENABLE_ASYNC: u32 = 1 << 0;
/// `kVTDecodeInfo_Asynchronous`（VTErrors.h：`1 << 0`）。
pub(super) const K_VT_DECODE_INFO_ASYNCHRONOUS: u32 = 1 << 0;
/// `kVTDecodeInfo_FrameDropped`（VTErrors.h：`1 << 1`）：VT 主动丢弃本帧未解码输出。
pub(crate) const K_VT_DECODE_INFO_FRAME_DROPPED: u32 = 1 << 1;
/// 异步流水线解码最大在途帧数（严格遵守铁律 1：≤ 2）。
pub(crate) const MAX_PIPELINED_IN_FLIGHT: usize = 2;
/// 异步流水线已提交帧防硬件/XPC 挂死的看门狗超时下限（250 ms）。
pub(crate) const PIPELINED_DECODE_WATCHDOG: Duration = Duration::from_millis(250);

/// `kCMTimeInvalid`：flags 为空（不含 Valid）即非数值时间。
pub(super) const CMTIME_INVALID: CMTime = CMTime {
    epoch: 0,
    value: 0,
    timescale: 0,
    flags: CMTimeFlags::empty(),
};

/// `QOS_CLASS_USER_INTERACTIVE`（pthread/qos.h：`0x21`）。
const QOS_CLASS_USER_INTERACTIVE: i32 = 0x21;
/// `QOS_CLASS_UNSPECIFIED`（pthread/qos.h：`0x00`）——只由 getter 返回。
const QOS_CLASS_UNSPECIFIED: i32 = 0x00;

/// pthread QoS C API 声明（pthread/qos.h）。
mod qos_raw {
    type PthreadT = *mut super::c_void;
    // SAFETY: 声明与 pthread/qos.h 逐字对应；链接 libSystem（macOS 10.10+ 全系统可用）。
    extern "C" {
        pub fn pthread_self() -> PthreadT;
        pub fn pthread_get_qos_class_np(
            thread: PthreadT,
            qos_class: *mut i32,
            relative_priority: *mut i32,
        ) -> i32;
        pub fn pthread_set_qos_class_self_np(qos_class: i32, relative_priority: i32) -> i32;
    }
}

/// 每个解码线程仅抬升一次 QoS 到 `USER_INTERACTIVE`（避免每帧重复 3 次 pthread 系统调用）。
pub(super) fn promote_thread_qos_once() {
    use std::cell::Cell;
    thread_local! {
        static PROMOTED: Cell<bool> = const { Cell::new(false) };
    }
    PROMOTED.with(|flag| {
        if flag.get() {
            return;
        }
        flag.set(true);
        let mut class: i32 = QOS_CLASS_UNSPECIFIED;
        let mut priority: i32 = 0;
        // SAFETY: 两个出参指向本栈帧合法内存；pthread_self 返回当前线程句柄。
        let ok = unsafe {
            qos_raw::pthread_get_qos_class_np(qos_raw::pthread_self(), &mut class, &mut priority)
        };
        if ok == 0 && class >= QOS_CLASS_USER_INTERACTIVE {
            return;
        }
        // SAFETY: 只作用于当前线程；USER_INTERACTIVE 与 priority 0 是合法入参。
        unsafe {
            qos_raw::pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    });
}

/// 解码输出回调签名（VTDecompressionSession.h：`typedef void (*VTDecompressionOutputCallback)`）。
pub(super) type VtDecodeCallbackFn = unsafe extern "C" fn(
    decompression_output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

/// `VTDecompressionOutputCallbackRecord`（按值传给 `VTDecompressionSessionCreate`）。
#[repr(C)]
pub(super) struct VtDecompressionOutputCallbackRecord {
    pub(super) callback: VtDecodeCallbackFn,
    pub(super) refcon: *mut c_void,
}

// SAFETY: 声明与 VideoToolbox 头文件逐字对应；链接 VideoToolbox 框架。
#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    /// 属性键（CFStringRef 常量，永不指向无效内存但按 C 头文件是可空指针类型）。
    pub(super) static kVTDecompressionPropertyKey_RealTime: Option<&'static CFString>;

    pub(super) fn VTDecompressionSessionCreate(
        allocator: *const c_void,
        video_format_description: *const c_void,
        decoder_specification: *const c_void,
        image_buffer_attributes: *const c_void,
        output_callback: *const VtDecompressionOutputCallbackRecord,
        session_out: *mut *mut c_void,
    ) -> OSStatus;

    /// 在 VTSession.h；`VTDecompressionSessionRef` 可安全重解释为 `VTSessionRef`。
    pub(super) fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: *const CFString,
        property_value: *const c_void,
    ) -> OSStatus;

    pub(super) fn VTDecompressionSessionDecodeFrame(
        session: *mut c_void,
        sample_buffer: *mut c_void,
        decode_flags: u32,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    pub(super) fn VTDecompressionSessionInvalidate(session: *mut c_void);

    /// `Boolean VTIsHardwareDecodeSupported(CMVideoCodecType codecType)`
    /// （VTDecompressionSession.h，API_AVAILABLE(macos(10.13), ios(11.0))）。
    pub(super) fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
}

// SAFETY: CoreFoundation 的 CFRelease，同样按 C 头文件声明（CFBase.h）。
#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    pub(super) fn CFRelease(cf: *const c_void);
}
