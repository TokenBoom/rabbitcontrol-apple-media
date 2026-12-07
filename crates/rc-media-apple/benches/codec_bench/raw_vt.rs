use std::ffi::c_void;
use std::ptr::NonNull;

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
    CFNumber, CFRetained, CFString,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
    kCVReturnSuccess, CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};

pub(super) type OSStatus = i32;

pub(super) const K_CM_VIDEO_CODEC_TYPE_H264: u32 = 0x61766331;
pub(super) const K_CM_VIDEO_CODEC_TYPE_HEVC: u32 = 0x68766331;
pub(super) const K_VT_PROPERTY_NOT_SUPPORTED_ERR: OSStatus = -12900;
pub(super) const K_VT_DECODE_FRAME_ENABLE_ASYNC: u32 = 1 << 0;
pub(super) const K_VT_DECODE_INFO_ASYNCHRONOUS: u32 = 1 << 0;
pub(super) const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

pub(super) const CMTIME_INVALID: CMTime = CMTime {
    epoch: 0,
    value: 0,
    timescale: 0,
    flags: CMTimeFlags::empty(),
};

pub(super) type VtEncodeCallbackFn = unsafe extern "C" fn(
    output_callback_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    sample_buffer: *mut CMSampleBuffer,
);

pub(super) type VtDecodeCallbackFn = unsafe extern "C" fn(
    decompression_output_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    presentation_time_stamp: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
pub(super) struct VtDecompressionOutputCallbackRecord {
    pub(super) callback: VtDecodeCallbackFn,
    pub(super) refcon: *mut c_void,
}

pub(super) mod raw {
    use super::{
        c_void, CFString, CMTime, OSStatus, VtDecompressionOutputCallbackRecord, VtEncodeCallbackFn,
    };

    #[link(name = "VideoToolbox", kind = "framework")]
    extern "C" {
        pub static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder:
            Option<&'static CFString>;
        pub static kVTVideoEncoderSpecification_EnableLowLatencyRateControl:
            Option<&'static CFString>;
        pub static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder:
            Option<&'static CFString>;
        pub static kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder:
            Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_RealTime: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_AllowFrameReordering: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_MaxKeyFrameInterval: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_AverageBitRate: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_ExpectedFrameRate: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_ProfileLevel: Option<&'static CFString>;
        pub static kVTCompressionPropertyKey_MaximizePowerEfficiency: Option<&'static CFString>;
        pub static kVTProfileLevel_H264_Baseline_AutoLevel: Option<&'static CFString>;
        pub static kVTProfileLevel_H264_High_AutoLevel: Option<&'static CFString>;
        pub static kVTProfileLevel_HEVC_Main_AutoLevel: Option<&'static CFString>;
        pub static kVTEncodeFrameOptionKey_ForceKeyFrame: Option<&'static CFString>;
        pub static kVTDecompressionPropertyKey_RealTime: Option<&'static CFString>;

        pub fn VTCompressionSessionCreate(
            allocator: *const c_void,
            width: i32,
            height: i32,
            codec_type: u32,
            encoder_specification: *const c_void,
            source_image_buffer_attributes: *const c_void,
            compressed_data_allocator: *const c_void,
            output_callback: Option<VtEncodeCallbackFn>,
            output_callback_refcon: *mut c_void,
            compression_session_out: *mut *mut c_void,
        ) -> OSStatus;
        pub fn VTSessionSetProperty(
            session: *mut c_void,
            property_key: *const CFString,
            property_value: *const c_void,
        ) -> OSStatus;
        pub fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> OSStatus;
        pub fn VTCompressionSessionEncodeFrame(
            session: *mut c_void,
            image_buffer: *mut c_void,
            presentation_time_stamp: CMTime,
            duration: CMTime,
            frame_properties: *const c_void,
            source_frame_refcon: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        pub fn VTCompressionSessionCompleteFrames(
            session: *mut c_void,
            complete_until_presentation_time_stamp: CMTime,
        ) -> OSStatus;
        pub fn VTCompressionSessionInvalidate(session: *mut c_void);

        pub fn VTDecompressionSessionCreate(
            allocator: *const c_void,
            video_format_description: *const c_void,
            decoder_specification: *const c_void,
            image_buffer_attributes: *const c_void,
            output_callback: *const VtDecompressionOutputCallbackRecord,
            session_out: *mut *mut c_void,
        ) -> OSStatus;
        pub fn VTDecompressionSessionDecodeFrame(
            session: *mut c_void,
            sample_buffer: *mut c_void,
            decode_flags: u32,
            source_frame_refcon: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        pub fn VTDecompressionSessionWaitForAsynchronousFrames(session: *mut c_void) -> OSStatus;
        pub fn VTDecompressionSessionInvalidate(session: *mut c_void);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        pub fn CFRetain(cf: *const c_void) -> *const c_void;
        pub fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        pub fn CVPixelBufferGetIOSurface(pixel_buffer: *const c_void) -> *mut c_void;
    }
}

// ─────────────────────────────────────────────────────────────────────────
// 统计工具
// ─────────────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub(super) struct LatencySummary {
    pub(super) count: usize,
    pub(super) min_us: f64,
    pub(super) mean_us: f64,
    pub(super) p50_us: f64,
    pub(super) p95_us: f64,
    pub(super) p99_us: f64,
    pub(super) max_us: f64,
}

impl LatencySummary {
    pub(super) fn from_us(mut samples: Vec<f64>) -> Self {
        if samples.is_empty() {
            return Self {
                count: 0,
                min_us: 0.0,
                mean_us: 0.0,
                p50_us: 0.0,
                p95_us: 0.0,
                p99_us: 0.0,
                max_us: 0.0,
            };
        }
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = samples.len();
        let mean_us = samples.iter().sum::<f64>() / n as f64;
        let pct = |p: f64| -> f64 {
            let rank = ((p / 100.0) * n as f64).ceil() as usize;
            let idx = rank.saturating_sub(1).min(n - 1);
            samples[idx]
        };
        Self {
            count: n,
            min_us: samples[0],
            mean_us,
            p50_us: pct(50.0),
            p95_us: pct(95.0),
            p99_us: pct(99.0),
            max_us: samples[n - 1],
        }
    }

    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "count": self.count,
            "min_us": round2(self.min_us),
            "mean_us": round2(self.mean_us),
            "p50_us": round2(self.p50_us),
            "p95_us": round2(self.p95_us),
            "p99_us": round2(self.p99_us),
            "max_us": round2(self.max_us),
        })
    }
}

pub(super) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

// ─────────────────────────────────────────────────────────────────────────
// 高熵动态桌面 IOSurface '420v' 像素池
// ─────────────────────────────────────────────────────────────────────────

pub(super) struct PixelPool {
    buffers: Vec<CFRetained<CVPixelBuffer>>,
}

pub(super) fn make_iosurface_metal_attrs(
    include_420v: bool,
) -> Result<CFRetained<CFDictionary>, String> {
    // SAFETY: 读取 CoreVideo SDK 全局只读 CFString 常量。
    let (io_key, metal_key, fmt_key) = unsafe {
        (
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
            kCVPixelBufferPixelFormatTypeKey,
        )
    };
    // SAFETY: 创建空 CFDictionary 表示使用默认 IOSurface 属性。
    let empty_dict = unsafe {
        CFDictionary::new(
            None,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .ok_or("创建空 IOSurface 属性字典失败")?;
    let metal_true = CFBoolean::new(true);
    let fmt_num = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);

    let mut keys: Vec<*const c_void> = vec![
        io_key as *const CFString as *const c_void,
        metal_key as *const CFString as *const c_void,
    ];
    let mut values: Vec<*const c_void> = vec![
        CFRetained::as_ptr(&empty_dict)
            .as_ptr()
            .cast_const()
            .cast::<c_void>(),
        metal_true as *const CFBoolean as *const c_void,
    ];
    if include_420v {
        keys.push(fmt_key as *const CFString as *const c_void);
        values.push(CFRetained::as_ptr(&fmt_num).as_ptr().cast_const().cast());
    }
    // SAFETY: keys/values 长度一致，全部指针指向本栈帧存活的 CF 对象。
    let dict = unsafe {
        CFDictionary::new(
            None,
            keys.as_ptr() as *mut *const c_void,
            values.as_ptr() as *mut *const c_void,
            keys.len() as isize,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .ok_or("创建 PixelBuffer 属性字典失败")?;
    Ok(dict)
}

impl PixelPool {
    pub(super) fn new(width: u32, height: u32, count: usize) -> Result<Self, String> {
        let attrs = make_iosurface_metal_attrs(false)?;
        let mut buffers = Vec::with_capacity(count);
        for frame_idx in 0..count {
            let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
            // SAFETY: out 为本栈帧合法出参，attrs 在调用期存活。
            let rv = unsafe {
                CVPixelBufferCreate(
                    None,
                    width as usize,
                    height as usize,
                    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                    Some(&attrs),
                    NonNull::from(&mut out),
                )
            };
            if rv != kCVReturnSuccess {
                return Err(format!("CVPixelBufferCreate 失败: {rv}"));
            }
            let ptr = NonNull::new(out).ok_or("CVPixelBufferCreate 返回空指针")?;
            // SAFETY: Create 成功返回 +1 引用。
            let buf = unsafe { CFRetained::from_raw(ptr) };
            // SAFETY: Lock/Unlock 成对执行，初始化后缓冲只读。
            let lock_rv =
                unsafe { CVPixelBufferLockBaseAddress(&buf, CVPixelBufferLockFlags::empty()) };
            if lock_rv != kCVReturnSuccess {
                return Err(format!("CVPixelBufferLockBaseAddress 失败: {lock_rv}"));
            }
            // SAFETY: 已持锁，plane 0/1 指针在各自 rows * stride 范围内可写。
            unsafe {
                let y_base = CVPixelBufferGetBaseAddressOfPlane(&buf, 0).cast::<u8>();
                let y_stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, 0);
                let y_rows = CVPixelBufferGetHeightOfPlane(&buf, 0);
                let shift_x = frame_idx * 12;
                let shift_y = frame_idx * 8;
                let cursor_x = ((frame_idx * 73) % (width as usize).saturating_sub(160).max(1))
                    .min((width as usize).saturating_sub(160));
                let cursor_y = ((frame_idx * 47) % y_rows.saturating_sub(120).max(1))
                    .min(y_rows.saturating_sub(120));
                for y in 0..y_rows {
                    let row =
                        std::slice::from_raw_parts_mut(y_base.add(y * y_stride), width as usize);
                    let sy = y + shift_y;
                    let text_band = ((sy / 24) & 3) == 1 && (sy % 24) >= 6 && (sy % 24) <= 14;
                    let in_cursor_y = y >= cursor_y && y < cursor_y + 120;
                    for (x, px) in row.iter_mut().enumerate() {
                        let sx = x + shift_x;
                        let in_cursor = in_cursor_y && x >= cursor_x && x < cursor_x + 160;
                        let grid_line = (sx & 127) < 2 || (sy & 127) < 2;
                        let text_glyph = text_band && ((sx / 10) % 7 != 0) && ((sx & 1) == 0);
                        let grad = (((sx >> 3) + (sy >> 3)) & 0x5f) as u8;
                        *px = if in_cursor {
                            if (x + y) & 16 == 0 {
                                224
                            } else {
                                36
                            }
                        } else if grid_line {
                            200
                        } else if text_glyph {
                            215
                        } else {
                            44 + grad
                        };
                    }
                }

                let uv_base = CVPixelBufferGetBaseAddressOfPlane(&buf, 1).cast::<u8>();
                let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(&buf, 1);
                let uv_rows = CVPixelBufferGetHeightOfPlane(&buf, 1);
                let u_shift = frame_idx * 6;
                for y in 0..uv_rows {
                    let row = std::slice::from_raw_parts_mut(
                        uv_base.add(y * uv_stride),
                        (width as usize) & !1,
                    );
                    let band = ((y + u_shift) >> 6) & 3;
                    let (cb, cr) = match band {
                        0 => (110u8, 146u8),
                        1 => (142u8, 118u8),
                        2 => (96u8, 162u8),
                        _ => (128u8, 128u8),
                    };
                    for pair in row.as_chunks_mut::<2>().0 {
                        pair[0] = cb;
                        pair[1] = cr;
                    }
                }
                CVPixelBufferUnlockBaseAddress(&buf, CVPixelBufferLockFlags::empty());
            }
            buffers.push(buf);
        }
        Ok(Self { buffers })
    }

    pub(super) fn ptr_at(&self, i: usize) -> *mut c_void {
        let b = &self.buffers[i % self.buffers.len()];
        CFRetained::as_ptr(b).as_ptr().cast()
    }
}
