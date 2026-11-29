use std::ffi::{c_int, c_void};
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
    CFNumber, CFRetained, CFString,
};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMTimeFlags, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex,
};
use rc_encode::Codec;
use rc_types::FrameKind;

use super::raw_vt::{
    raw, OSStatus, PixelPool, ANNEXB_START_CODE, CMTIME_INVALID, K_CM_VIDEO_CODEC_TYPE_H264,
    K_CM_VIDEO_CODEC_TYPE_HEVC,
};

// ─────────────────────────────────────────────────────────────────────────
// 独立 VideoToolbox 硬件编码生成器（产出与 rc-encode-vt 同规格的真实 Annex-B + AVCC/HVCC 帧）
// ─────────────────────────────────────────────────────────────────────────

pub(super) struct EncodedSample {
    pub(super) annexb: Vec<u8>,
    pub(super) avcc: Vec<u8>,
    pub(super) kind: FrameKind,
    pub(super) nal_count: usize,
}

pub(super) struct GeneratedStream {
    pub(super) codec: Codec,
    pub(super) param_sets: Vec<Vec<u8>>,
    pub(super) frames: Vec<EncodedSample>,
    pub(super) enc_init_us: f64,
    pub(super) enc_latencies_us: Vec<f64>,
    pub(super) enc_wall_s: f64,
}

struct EncShared {
    state: Mutex<Option<Result<CFRetained<CMSampleBuffer>, OSStatus>>>,
    cond: Condvar,
}

// SAFETY: 内部仅在 Mutex 内访问，CFRetained 引用计数线程安全。
unsafe impl Send for EncShared {}
// SAFETY: 同上。
unsafe impl Sync for EncShared {}

unsafe extern "C" fn bench_enc_cb(
    refcon: *mut c_void,
    _source_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: refcon 指向存活的 Arc<EncShared>，生命周期由会话 Drop 前的 CompleteFrames + Invalidate 保证。
    let shared = unsafe { &*(refcon as *const EncShared) };
    let res = if status == 0 {
        match NonNull::new(sample) {
            // SAFETY: 回调契约保证 sample 在回调期间有效，retain +1。
            Some(s) => Ok(unsafe { CFRetained::retain(s) }),
            None => Err(-1),
        }
    } else {
        Err(status)
    };
    let mut g = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(res);
    drop(g);
    shared.cond.notify_one();
}

pub(super) fn set_vt_prop<T: ?Sized>(
    session: *mut c_void,
    key: Option<&'static CFString>,
    val: &T,
) -> Result<OSStatus, String> {
    let k = key.ok_or("缺少 VT SDK 属性键常量")?;
    // SAFETY: session 有效，key 为静态常量，val 指向当前栈有效 CF 对象。
    Ok(unsafe { raw::VTSessionSetProperty(session, k, val as *const T as *const c_void) })
}

pub(super) fn generate_real_stream(
    codec: Codec,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_bps: u32,
    frame_count: usize,
    pool: &PixelPool,
) -> Result<GeneratedStream, String> {
    let is_hevc = codec == Codec::Hevc;
    let init_start = Instant::now();
    let shared = Arc::new(EncShared {
        state: Mutex::new(None),
        cond: Condvar::new(),
    });

    // SAFETY: 只读访问 SDK 全局常量。
    let (req_hw_k, llrc_k) = unsafe {
        (
            raw::kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            raw::kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
        )
    };
    let req_hw_k = req_hw_k.ok_or("缺少 RequireHardwareAcceleratedVideoEncoder")?;
    let llrc_k = llrc_k.ok_or("缺少 EnableLowLatencyRateControl")?;
    let hw_true = CFBoolean::new(true);
    let llrc_val = CFBoolean::new(fps < 90);
    let spec_keys = [
        req_hw_k as *const CFString as *const c_void,
        llrc_k as *const CFString as *const c_void,
    ];
    let spec_vals = [
        hw_true as *const CFBoolean as *const c_void,
        llrc_val as *const CFBoolean as *const c_void,
    ];
    // SAFETY: 栈上 2 个有效 CF 键值对指针构造不可变字典。
    let spec_dict = unsafe {
        CFDictionary::new(
            None,
            spec_keys.as_ptr() as *mut *const c_void,
            spec_vals.as_ptr() as *mut *const c_void,
            2,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    }
    .ok_or("创建 encoder_spec 字典失败")?;

    let mut session_out: *mut c_void = std::ptr::null_mut();
    let codec_type = if is_hevc {
        K_CM_VIDEO_CODEC_TYPE_HEVC
    } else {
        K_CM_VIDEO_CODEC_TYPE_H264
    };
    // SAFETY: spec_dict 与 shared 在调用期间存活，session_out 为栈出参。
    let st = unsafe {
        raw::VTCompressionSessionCreate(
            std::ptr::null(),
            width as i32,
            height as i32,
            codec_type,
            &*spec_dict as *const CFDictionary as *const c_void,
            std::ptr::null(),
            std::ptr::null(),
            Some(bench_enc_cb),
            Arc::as_ptr(&shared) as *mut c_void,
            std::ptr::addr_of_mut!(session_out),
        )
    };
    if st != 0 || session_out.is_null() {
        return Err(format!("VTCompressionSessionCreate 失败: {st}"));
    }
    let enc_guard = VtEncSessionGuard {
        session: session_out,
        shared: Arc::clone(&shared),
    };

    // SAFETY: 读取全局 SDK 常量并设置与 rc-encode-vt 完全一致的属性。
    unsafe {
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_RealTime,
            CFBoolean::new(true),
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_AllowFrameReordering,
            CFBoolean::new(false),
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_MaxKeyFrameInterval,
            &*CFNumber::new_i32(i32::MAX),
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
            &*CFNumber::new_f64(0.0),
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_AverageBitRate,
            &*CFNumber::new_i64(i64::from(bitrate_bps)),
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_ExpectedFrameRate,
            &*CFNumber::new_i32(fps as i32),
        )?;
        let profile = if is_hevc {
            raw::kVTProfileLevel_HEVC_Main_AutoLevel
        } else if u64::from(width) * u64::from(height) > 2_073_600 || fps > 60 {
            raw::kVTProfileLevel_H264_High_AutoLevel
        } else {
            raw::kVTProfileLevel_H264_Baseline_AutoLevel
        }
        .ok_or("缺少 ProfileLevel 常量")?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_ProfileLevel,
            profile,
        )?;
        let _ = set_vt_prop(
            enc_guard.session,
            raw::kVTCompressionPropertyKey_MaximizePowerEfficiency,
            CFBoolean::new(false),
        );
        let prep = raw::VTCompressionSessionPrepareToEncodeFrames(enc_guard.session);
        if prep != 0 {
            return Err(format!("PrepareToEncodeFrames 失败: {prep}"));
        }
    }
    let enc_init_us = init_start.elapsed().as_secs_f64() * 1e6;

    // 构造 ForceKeyFrame 字典（供首帧 IDR 使用）。
    // SAFETY: 读取全局 SDK 常量构造单键值对字典。
    let force_dict = unsafe {
        let k = raw::kVTEncodeFrameOptionKey_ForceKeyFrame.ok_or("缺少 ForceKeyFrame 常量")?;
        let v = CFBoolean::new(true);
        let ks = [k as *const CFString as *const c_void];
        let vs = [v as *const CFBoolean as *const c_void];
        CFDictionary::new(
            None,
            ks.as_ptr() as *mut *const c_void,
            vs.as_ptr() as *mut *const c_void,
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
        .ok_or("创建 ForceKeyFrame 字典失败")?
    };

    let timescale = (fps * 1000) as i32;
    let mut frames = Vec::with_capacity(frame_count);
    let mut param_sets: Vec<Vec<u8>> = Vec::new();
    let mut enc_latencies_us = Vec::with_capacity(frame_count);

    for i in 0..frame_count {
        let force_idr = i == 0;
        let pts = CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: (i as i64) * 1000,
            timescale,
        };
        let props_ptr = if force_idr {
            &*force_dict as *const CFDictionary as *const c_void
        } else {
            std::ptr::null()
        };
        let mut info_flags = 0u32;
        let t0 = Instant::now();
        // SAFETY: enc_guard.session 有效，pixel buffer 来自存活的 pool，props_ptr 有效或 null。
        let st = unsafe {
            raw::VTCompressionSessionEncodeFrame(
                enc_guard.session,
                pool.ptr_at(i),
                pts,
                CMTIME_INVALID,
                props_ptr,
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(info_flags),
            )
        };
        if st != 0 {
            return Err(format!("EncodeFrame 失败: {st}"));
        }

        let sample = {
            let mut g = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(res) = g.take() {
                    break res.map_err(|s| format!("编码回调错误: {s}"))?;
                }
                g = shared.cond.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        let enc_us = t0.elapsed().as_secs_f64() * 1e6;
        if i > 0 {
            enc_latencies_us.push(enc_us);
        }

        // 提取原始 AVCC/HVCC 字节与参数集，并拼装 Annex-B。
        // SAFETY: sample 为 +1 自有引用，同步读取 data_buffer / format_description。
        let block = unsafe { sample.data_buffer() }.ok_or("无 data_buffer")?;
        // SAFETY: block 有效。
        let len = unsafe { block.data_length() };
        let mut avcc = vec![0u8; len];
        // SAFETY: avcc 可写且长度为 len。
        let cpy =
            unsafe { block.copy_data_bytes(0, len, NonNull::from(avcc.as_mut_slice()).cast()) };
        if cpy != 0 {
            return Err(format!("copy_data_bytes 失败: {cpy}"));
        }

        if param_sets.is_empty() {
            // SAFETY: sample 有效。
            if let Some(desc) = unsafe { sample.format_description() } {
                let mut total = 0usize;
                for idx in 0..8usize {
                    let mut ptr: *const u8 = std::ptr::null();
                    let mut size = 0usize;
                    let mut count_out = 0usize;
                    let mut nal_len: c_int = 0;
                    // SAFETY: desc 存活，出参指向本栈帧。
                    let pst = unsafe {
                        if is_hevc {
                            CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                                &desc,
                                idx,
                                std::ptr::addr_of_mut!(ptr),
                                std::ptr::addr_of_mut!(size),
                                std::ptr::addr_of_mut!(count_out),
                                std::ptr::addr_of_mut!(nal_len),
                            )
                        } else {
                            CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                                &desc,
                                idx,
                                std::ptr::addr_of_mut!(ptr),
                                std::ptr::addr_of_mut!(size),
                                std::ptr::addr_of_mut!(count_out),
                                std::ptr::addr_of_mut!(nal_len),
                            )
                        }
                    };
                    if pst != 0 {
                        break;
                    }
                    if idx == 0 {
                        total = count_out;
                    }
                    if size > 0 && !ptr.is_null() {
                        // SAFETY: desc 存活期内参数集切片有效。
                        let slice = unsafe { std::slice::from_raw_parts(ptr, size) };
                        param_sets.push(slice.to_vec());
                    }
                    if total != 0 && idx + 1 >= total {
                        break;
                    }
                }
            }
        }

        // 转换 AVCC/HVCC → Annex-B（IDR 前置参数集），并统计 NAL 数。
        let mut pos = 0usize;
        let mut is_idr = false;
        let mut nal_count = 0usize;
        while pos + 4 <= avcc.len() {
            let nlen = u32::from_be_bytes([avcc[pos], avcc[pos + 1], avcc[pos + 2], avcc[pos + 3]])
                as usize;
            let pstart = pos + 4;
            let pend = pstart + nlen;
            if pend > avcc.len() || nlen == 0 {
                break;
            }
            let hdr = avcc[pstart];
            let ntype = if is_hevc {
                (hdr >> 1) & 0x3f
            } else {
                hdr & 0x1f
            };
            if (is_hevc && (16..=21).contains(&ntype)) || (!is_hevc && ntype == 5) {
                is_idr = true;
            }
            nal_count += 1;
            pos = pend;
        }

        let ps_bytes: usize = if is_idr {
            param_sets.iter().map(|p| 4 + p.len()).sum()
        } else {
            0
        };
        let mut annexb = Vec::with_capacity(ps_bytes + avcc.len());
        if is_idr {
            for ps in &param_sets {
                annexb.extend_from_slice(&ANNEXB_START_CODE);
                annexb.extend_from_slice(ps);
            }
        }
        pos = 0;
        while pos + 4 <= avcc.len() {
            let nlen = u32::from_be_bytes([avcc[pos], avcc[pos + 1], avcc[pos + 2], avcc[pos + 3]])
                as usize;
            let pstart = pos + 4;
            let pend = pstart + nlen;
            if pend > avcc.len() || nlen == 0 {
                break;
            }
            annexb.extend_from_slice(&ANNEXB_START_CODE);
            annexb.extend_from_slice(&avcc[pstart..pend]);
            pos = pend;
        }

        frames.push(EncodedSample {
            annexb,
            avcc,
            kind: if is_idr { FrameKind::Idr } else { FrameKind::P },
            nal_count,
        });
    }
    // 仅汇总稳态 P 帧编码耗时（剔除首帧冷 IDR 及后处理 Annex-B 拼装，与 dec_max_fps 口径一致）。
    let enc_wall_s = enc_latencies_us.iter().sum::<f64>() / 1e6;
    drop(enc_guard);

    Ok(GeneratedStream {
        codec,
        param_sets,
        frames,
        enc_init_us,
        enc_latencies_us,
        enc_wall_s,
    })
}

struct VtEncSessionGuard {
    session: *mut c_void,
    shared: Arc<EncShared>,
}

impl Drop for VtEncSessionGuard {
    fn drop(&mut self) {
        if !self.session.is_null() {
            // SAFETY: CompleteFrames → Invalidate → 锁屏障 → CFRelease，保证先于 shared 释放。
            unsafe {
                raw::VTCompressionSessionCompleteFrames(self.session, CMTIME_INVALID);
                raw::VTCompressionSessionInvalidate(self.session);
                drop(self.shared.state.lock().unwrap_or_else(|e| e.into_inner()));
                raw::CFRelease(self.session.cast_const());
            }
        }
    }
}
