use std::collections::VecDeque;
use std::ffi::c_void;
use std::hint::black_box;
use std::ptr::NonNull;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use objc2_core_foundation::{
    kCFAllocatorNull, kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean,
    CFDictionary, CFRetained, CFString,
};
use objc2_core_media::{
    kCMBlockBufferAlwaysCopyDataFlag, CMBlockBuffer, CMFormatDescription, CMSampleBuffer,
    CMSampleTimingInfo, CMTime, CMTimeFlags, CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets,
};
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};
use rc_encode::Codec;

use super::raw_vt::{
    make_iosurface_metal_attrs, raw, round2, LatencySummary, OSStatus,
    VtDecompressionOutputCallbackRecord, CMTIME_INVALID, K_VT_DECODE_FRAME_ENABLE_ASYNC,
    K_VT_DECODE_INFO_ASYNCHRONOUS, K_VT_PROPERTY_NOT_SUPPORTED_ERR,
};
use super::stream_gen::{set_vt_prop, GeneratedStream};

// ─────────────────────────────────────────────────────────────────────────
// Part 2B & 2C & 2D: Raw VTDecompressionSession A/B 对比实验
// ─────────────────────────────────────────────────────────────────────────

fn create_format_desc(
    codec: Codec,
    ps: &[Vec<u8>],
) -> Result<CFRetained<CMFormatDescription>, String> {
    let mut desc_out: *const CMFormatDescription = std::ptr::null();
    let ptrs: Vec<NonNull<u8>> = ps
        .iter()
        .map(|p| NonNull::from(p.as_slice()).cast())
        .collect();
    let sizes: Vec<usize> = ps.iter().map(|p| p.len()).collect();
    // SAFETY: ptrs/sizes 在调用期间有效，desc_out 为合法栈出参。
    let st = unsafe {
        if codec == Codec::Hevc {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                ptrs.len(),
                NonNull::from(ptrs.as_slice()).cast(),
                NonNull::from(sizes.as_slice()).cast(),
                4,
                None,
                NonNull::from(&mut desc_out),
            )
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                ptrs.len(),
                NonNull::from(ptrs.as_slice()).cast(),
                NonNull::from(sizes.as_slice()).cast(),
                4,
                NonNull::from(&mut desc_out),
            )
        }
    };
    if st != 0 || desc_out.is_null() {
        return Err(format!("创建 CMFormatDescription 失败: {st}"));
    }
    // SAFETY: Create 成功返回 +1 所有权引用。
    Ok(unsafe { CFRetained::from_raw(NonNull::new_unchecked(desc_out.cast_mut())) })
}

pub(super) fn bench_cmblockbuffer_copy(
    stream: &GeneratedStream,
) -> Result<serde_json::Value, String> {
    let p_frames: Vec<&[u8]> = stream
        .frames
        .iter()
        .skip(1)
        .map(|f| f.avcc.as_slice())
        .collect();
    // SAFETY: 读取全局静态常量。
    let null_alloc = unsafe { kCFAllocatorNull }.ok_or("kCFAllocatorNull 缺失")?;
    let iters = 20usize;

    // A: kCMBlockBufferAlwaysCopyDataFlag（现网行为）
    let t0 = Instant::now();
    for _ in 0..iters {
        for avcc in &p_frames {
            let mut block_out: *mut CMBlockBuffer = std::ptr::null_mut();
            // SAFETY: avcc 在同步调用期间有效，AlwaysCopyDataFlag 拷入 CM 内存。
            let st = unsafe {
                CMBlockBuffer::create_with_memory_block(
                    None,
                    avcc.as_ptr().cast_mut().cast(),
                    avcc.len(),
                    Some(null_alloc),
                    std::ptr::null(),
                    0,
                    avcc.len(),
                    kCMBlockBufferAlwaysCopyDataFlag,
                    NonNull::from(&mut block_out),
                )
            };
            if st != 0 || block_out.is_null() {
                return Err(format!("AlwaysCopy CMBlockBuffer 失败: {st}"));
            }
            // SAFETY: 释放 +1 引用。
            let blk = unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_out)) };
            black_box(&blk);
        }
    }
    let copy_us = t0.elapsed().as_secs_f64() * 1e6 / (iters * p_frames.len()) as f64;

    // B: flags = 0（零拷贝，kCFAllocatorNull 承诺不释放，依赖调用方保活 avcc）
    let t1 = Instant::now();
    for _ in 0..iters {
        for avcc in &p_frames {
            let mut block_out: *mut CMBlockBuffer = std::ptr::null_mut();
            // SAFETY: avcc 存活至 blk drop 之后，kCFAllocatorNull 保证不释放 avcc。
            let st = unsafe {
                CMBlockBuffer::create_with_memory_block(
                    None,
                    avcc.as_ptr().cast_mut().cast(),
                    avcc.len(),
                    Some(null_alloc),
                    std::ptr::null(),
                    0,
                    avcc.len(),
                    0,
                    NonNull::from(&mut block_out),
                )
            };
            if st != 0 || block_out.is_null() {
                return Err(format!("ZeroCopy CMBlockBuffer 失败: {st}"));
            }
            // SAFETY: 释放 +1 引用。
            let blk = unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_out)) };
            black_box(&blk);
        }
    }
    let nocopy_us = t1.elapsed().as_secs_f64() * 1e6 / (iters * p_frames.len()) as f64;

    Ok(serde_json::json!({
        "always_copy_us": round2(copy_us),
        "zero_copy_us": round2(nocopy_us),
        "saved_us": round2(copy_us - nocopy_us),
        "speedup": round2(copy_us / nocopy_us.max(0.001)),
    }))
}

struct VtDecSessionGuard<T> {
    session: *mut c_void,
    _refcon_owner: T,
}

impl<T> Drop for VtDecSessionGuard<T> {
    fn drop(&mut self) {
        if !self.session.is_null() {
            // SAFETY: WaitForAsynchronousFrames → Invalidate → CFRelease，先于 _refcon_owner 析构。
            unsafe {
                raw::VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                raw::VTDecompressionSessionInvalidate(self.session);
                raw::CFRelease(self.session.cast_const());
            }
        }
    }
}

// 同步内联解码（Mutex 保护，确保即使驱动意外异步回调也不存在 !Sync 数据竞争）
struct InlineSlotState {
    called_inline: bool,
    status: OSStatus,
    width: u32,
    height: u32,
    last_buf: Option<CFRetained<CVPixelBuffer>>,
}

struct InlineSlot {
    inner: Mutex<InlineSlotState>,
}

// SAFETY: 内部全由 Mutex 保护，CFRetained 引用计数线程安全。
unsafe impl Send for InlineSlot {}
// SAFETY: 同上。
unsafe impl Sync for InlineSlot {}

unsafe extern "C" fn inline_decode_cb(
    refcon: *mut c_void,
    _src_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    _pts: CMTime,
    _dur: CMTime,
) {
    // SAFETY: refcon 指向由 VtDecSessionGuard 保活的 Arc<InlineSlot>。
    let slot = unsafe { &*(refcon as *const InlineSlot) };
    let retained = NonNull::new(image_buffer).map(|pb| {
        // SAFETY: 回调期间 image_buffer 有效，retain +1。
        unsafe { CFRetained::retain(pb) }
    });
    let mut g = slot.inner.lock().unwrap_or_else(|e| e.into_inner());
    g.called_inline = true;
    g.status = status;
    if let Some(buf) = retained {
        g.width = CVPixelBufferGetWidth(&buf) as u32;
        g.height = CVPixelBufferGetHeight(&buf) as u32;
        g.last_buf = Some(buf);
    }
}

type AsyncDecItem = (u64, OSStatus, Option<CFRetained<CVPixelBuffer>>);

struct AsyncDecQueue {
    done: Mutex<VecDeque<AsyncDecItem>>,
    cond: Condvar,
}

// SAFETY: 仅在 Mutex 内访问，CFRetained 线程安全。
unsafe impl Send for AsyncDecQueue {}
// SAFETY: 同上。
unsafe impl Sync for AsyncDecQueue {}

unsafe extern "C" fn async_decode_cb(
    refcon: *mut c_void,
    src_refcon: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    _pts: CMTime,
    _dur: CMTime,
) {
    // SAFETY: refcon 指向存活的 Arc<AsyncDecQueue>。
    let q = unsafe { &*(refcon as *const AsyncDecQueue) };
    let id = src_refcon as usize as u64;
    // SAFETY: 回调契约保证 image_buffer 有效，retain +1。
    let buf = NonNull::new(image_buffer).map(|p| unsafe { CFRetained::retain(p) });
    let mut g = q.done.lock().unwrap_or_else(|e| e.into_inner());
    g.push_back((id, status, buf));
    drop(g);
    q.cond.notify_one();
}

fn make_sample_buffer(
    avcc: &[u8],
    desc: &CFRetained<CMFormatDescription>,
    frame_id: u64,
    always_copy: bool,
) -> Result<CFRetained<CMSampleBuffer>, String> {
    // SAFETY: 读取静态常量。
    let null_alloc = unsafe { kCFAllocatorNull }.ok_or("kCFAllocatorNull 缺失")?;
    let flags = if always_copy {
        kCMBlockBufferAlwaysCopyDataFlag
    } else {
        0
    };
    let mut block_out: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: 若 always_copy=false，调用方保证 avcc 存活至 sample 消费完成。
    let st = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            avcc.as_ptr().cast_mut().cast(),
            avcc.len(),
            Some(null_alloc),
            std::ptr::null(),
            0,
            avcc.len(),
            flags,
            NonNull::from(&mut block_out),
        )
    };
    if st != 0 || block_out.is_null() {
        return Err(format!("CMBlockBuffer 失败: {st}"));
    }
    // SAFETY: Create 成功返回 +1 引用。
    let block = unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_out)) };

    let timing = [CMSampleTimingInfo {
        duration: CMTIME_INVALID,
        presentationTimeStamp: CMTime {
            epoch: 0,
            flags: CMTimeFlags::Valid,
            value: (frame_id as i64).saturating_mul(10),
            timescale: 600,
        },
        decodeTimeStamp: CMTIME_INVALID,
    }];
    let mut sample_out: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: block/desc 为有效引用，timing 指向栈数组，sample_out 为栈出参。
    let st = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(desc),
            1,
            1,
            timing.as_ptr(),
            0,
            std::ptr::null(),
            NonNull::from(&mut sample_out),
        )
    };
    if st != 0 || sample_out.is_null() {
        return Err(format!("CMSampleBuffer 失败: {st}"));
    }
    // SAFETY: Create 成功返回 +1 引用。
    Ok(unsafe { CFRetained::from_raw(NonNull::new_unchecked(sample_out)) })
}

fn create_vt_dec_session(
    desc: &CFRetained<CMFormatDescription>,
    cb_rec: &VtDecompressionOutputCallbackRecord,
    explicit_hw_and_metal: bool,
) -> Result<*mut c_void, String> {
    let mut dec_spec_holder: Option<CFRetained<CFDictionary>> = None;
    let mut img_attrs_holder: Option<CFRetained<CFDictionary>> = None;
    if explicit_hw_and_metal {
        // SAFETY: 读取 SDK 常量构造解码规格字典。
        let (en_k, req_k) = unsafe {
            (
                raw::kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
                raw::kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
            )
        };
        let en_k = en_k.ok_or("缺少 EnableHardwareAcceleratedVideoDecoder")?;
        let req_k = req_k.ok_or("缺少 RequireHardwareAcceleratedVideoDecoder")?;
        let t = CFBoolean::new(true);
        let ks = [
            en_k as *const CFString as *const c_void,
            req_k as *const CFString as *const c_void,
        ];
        let vs = [
            t as *const CFBoolean as *const c_void,
            t as *const CFBoolean as *const c_void,
        ];
        // SAFETY: 栈上 2 个有效 CF 键值对指针。
        let spec = unsafe {
            CFDictionary::new(
                None,
                ks.as_ptr() as *mut *const c_void,
                vs.as_ptr() as *mut *const c_void,
                2,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
        .ok_or("创建 decoder_spec 失败")?;
        dec_spec_holder = Some(spec);
        img_attrs_holder = Some(make_iosurface_metal_attrs(true)?);
    }

    let spec_ptr = dec_spec_holder
        .as_ref()
        .map(|d| &**d as *const CFDictionary as *const c_void)
        .unwrap_or(std::ptr::null());
    let attr_ptr = img_attrs_holder
        .as_ref()
        .map(|d| &**d as *const CFDictionary as *const c_void)
        .unwrap_or(std::ptr::null());

    let mut session_out: *mut c_void = std::ptr::null_mut();
    // SAFETY: desc、spec_ptr、attr_ptr、cb_rec 在 Create 期间存活，session_out 为栈出参。
    let st = unsafe {
        raw::VTDecompressionSessionCreate(
            std::ptr::null(),
            CFRetained::as_ptr(desc)
                .as_ptr()
                .cast::<c_void>()
                .cast_const(),
            spec_ptr,
            attr_ptr,
            cb_rec as *const VtDecompressionOutputCallbackRecord,
            std::ptr::addr_of_mut!(session_out),
        )
    };
    if st != 0 || session_out.is_null() {
        return Err(format!("VTDecompressionSessionCreate 失败: {st}"));
    }
    // SAFETY: 设置 RealTime = true（D3）；失败路径统一释放 session_out 避免泄漏。
    let rt_res = unsafe {
        set_vt_prop(
            session_out,
            raw::kVTDecompressionPropertyKey_RealTime,
            CFBoolean::new(true),
        )
    };
    let rt_st = match rt_res {
        Ok(v) => v,
        Err(e) => {
            // SAFETY: 失败清理。
            unsafe {
                raw::VTDecompressionSessionInvalidate(session_out);
                raw::CFRelease(session_out.cast_const());
            }
            return Err(e);
        }
    };
    if rt_st != 0 && rt_st != K_VT_PROPERTY_NOT_SUPPORTED_ERR {
        // SAFETY: 失败清理。
        unsafe {
            raw::VTDecompressionSessionInvalidate(session_out);
            raw::CFRelease(session_out.cast_const());
        }
        return Err(format!("设置 RealTime 失败: {rt_st}"));
    }
    Ok(session_out)
}

pub(super) fn bench_decode_ab_experiments(
    stream: &GeneratedStream,
) -> Result<serde_json::Value, String> {
    let desc = create_format_desc(stream.codec, &stream.param_sets)?;

    // ── 1) Sync Inline（decodeFlags=0，Mutex 保护防异步数据竞争，直接 AVCC + zero-copy CMBlockBuffer）──
    let run_sync_inline = |always_copy: bool,
                           explicit_attrs: bool|
     -> Result<(LatencySummary, f64, bool, bool), String> {
        let slot = Arc::new(InlineSlot {
            inner: Mutex::new(InlineSlotState {
                called_inline: false,
                status: 0,
                width: 0,
                height: 0,
                last_buf: None,
            }),
        });
        let cb_rec = VtDecompressionOutputCallbackRecord {
            callback: inline_decode_cb,
            refcon: Arc::as_ptr(&slot) as *mut c_void,
        };
        let session_guard = VtDecSessionGuard {
            session: create_vt_dec_session(&desc, &cb_rec, explicit_attrs)?,
            _refcon_owner: Arc::clone(&slot),
        };

        let mut all_inline = true;
        let mut saw_async_flag = false;
        let mut p_us = Vec::with_capacity(stream.frames.len());
        let mut wall_start: Option<Instant> = None;

        for (i, f) in stream.frames.iter().enumerate() {
            slot.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .called_inline = false;
            let t0 = Instant::now();
            let sample = make_sample_buffer(&f.avcc, &desc, i as u64, always_copy)?;
            let mut info_flags = 0u32;
            // SAFETY: session_guard.session/sample 有效，decodeFlags=0 同步解码。
            let st = unsafe {
                raw::VTDecompressionSessionDecodeFrame(
                    session_guard.session,
                    CFRetained::as_ptr(&sample).as_ptr().cast(),
                    0,
                    i as *mut c_void,
                    std::ptr::addr_of_mut!(info_flags),
                )
            };
            let called_before_wait = slot
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .called_inline;
            if !called_before_wait {
                all_inline = false;
            }
            if info_flags & K_VT_DECODE_INFO_ASYNCHRONOUS != 0 {
                saw_async_flag = true;
                all_inline = false;
                // SAFETY: 若驱动意外异步执行，同步等待后再读取 slot。
                unsafe {
                    raw::VTDecompressionSessionWaitForAsynchronousFrames(session_guard.session);
                }
            }
            let dt_us = t0.elapsed().as_secs_f64() * 1e6;
            let cb_status = slot.inner.lock().unwrap_or_else(|e| e.into_inner()).status;
            if st != 0 || cb_status != 0 {
                return Err(format!("sync inline decode 失败: st={st} cb={cb_status}"));
            }
            if i == 0 {
                wall_start = Some(Instant::now());
            } else {
                p_us.push(dt_us);
            }
        }
        let wall_s = wall_start
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(1e-6)
            .max(1e-9);
        let fps = p_us.len() as f64 / wall_s;
        drop(session_guard);
        Ok((
            LatencySummary::from_us(p_us),
            fps,
            all_inline,
            saw_async_flag,
        ))
    };

    let (sync_copy_sum, sync_copy_fps, all_inline_a, saw_async_a) = run_sync_inline(true, false)?;
    let (sync_zcopy_sum, sync_zcopy_fps, all_inline_b, saw_async_b) =
        run_sync_inline(false, false)?;
    let (sync_explicit_sum, sync_explicit_fps, _, _) = run_sync_inline(false, true)?;

    // ── 2) Async Pipelined（kVTDecodeFrame_EnableAsynchronousDecompression，Depth = 1 / 2 / 4）──
    let run_async_depth = |depth: usize| -> Result<(LatencySummary, f64), String> {
        let queue = Arc::new(AsyncDecQueue {
            done: Mutex::new(VecDeque::with_capacity(depth + 2)),
            cond: Condvar::new(),
        });
        let cb_rec = VtDecompressionOutputCallbackRecord {
            callback: async_decode_cb,
            refcon: Arc::as_ptr(&queue) as *mut c_void,
        };
        let session_guard = VtDecSessionGuard {
            session: create_vt_dec_session(&desc, &cb_rec, false)?,
            _refcon_owner: Arc::clone(&queue),
        };

        let mut submit_times: VecDeque<(u64, Instant)> = VecDeque::with_capacity(depth + 1);
        let mut p_lat_us = Vec::with_capacity(stream.frames.len());
        let mut _last_out: Option<CFRetained<CVPixelBuffer>> = None;

        // 先同步解首帧 IDR 预热，避免冷启动拉偏稳态吞吐。
        let first = &stream.frames[0];
        let s0 = make_sample_buffer(&first.avcc, &desc, 0, true)?;
        let mut flags0 = 0u32;
        // SAFETY: session_guard.session/s0 有效。
        let st0 = unsafe {
            raw::VTDecompressionSessionDecodeFrame(
                session_guard.session,
                CFRetained::as_ptr(&s0).as_ptr().cast(),
                K_VT_DECODE_FRAME_ENABLE_ASYNC,
                std::ptr::null_mut(),
                std::ptr::addr_of_mut!(flags0),
            )
        };
        if st0 != 0 {
            return Err(format!("async IDR 失败: {st0}"));
        }
        {
            let mut g = queue.done.lock().unwrap_or_else(|e| e.into_inner());
            while g.is_empty() {
                g = queue.cond.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            let (_, st, buf) = g.pop_front().unwrap();
            if st != 0 {
                return Err(format!("async IDR cb 失败: {st}"));
            }
            _last_out = buf;
        }

        let wall_start = Instant::now();
        for (idx, f) in stream.frames.iter().enumerate().skip(1) {
            let id = idx as u64;
            let t_sub = Instant::now();
            // 异步解码时 session_guard.drop 先 WaitForAsynchronousFrames，故 stream.frames 始终晚于回调析构。
            let sample = make_sample_buffer(&f.avcc, &desc, id, false)?;
            let mut info_flags = 0u32;
            // SAFETY: session_guard.session/sample 有效，avcc 存活至 session_guard 析构之后。
            let st = unsafe {
                raw::VTDecompressionSessionDecodeFrame(
                    session_guard.session,
                    CFRetained::as_ptr(&sample).as_ptr().cast(),
                    K_VT_DECODE_FRAME_ENABLE_ASYNC,
                    id as usize as *mut c_void,
                    std::ptr::addr_of_mut!(info_flags),
                )
            };
            if st != 0 {
                return Err(format!("async decode 失败: {st}"));
            }
            submit_times.push_back((id, t_sub));

            while submit_times.len() >= depth {
                let mut g = queue.done.lock().unwrap_or_else(|e| e.into_inner());
                while g.is_empty() {
                    g = queue.cond.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                let (done_id, cb_st, buf) = g.pop_front().unwrap();
                drop(g);
                if cb_st != 0 {
                    return Err(format!("async cb 错误: {cb_st}"));
                }
                _last_out = buf;
                if let Some(pos) = submit_times.iter().position(|(sid, _)| *sid == done_id) {
                    let (_, st_t) = submit_times.remove(pos).unwrap();
                    p_lat_us.push(st_t.elapsed().as_secs_f64() * 1e6);
                }
            }
        }
        // 排空尾部在途帧。
        while !submit_times.is_empty() {
            let mut g = queue.done.lock().unwrap_or_else(|e| e.into_inner());
            while g.is_empty() {
                g = queue.cond.wait(g).unwrap_or_else(|e| e.into_inner());
            }
            let (done_id, cb_st, buf) = g.pop_front().unwrap();
            drop(g);
            if cb_st != 0 {
                return Err(format!("async tail cb 错误: {cb_st}"));
            }
            _last_out = buf;
            if let Some(pos) = submit_times.iter().position(|(sid, _)| *sid == done_id) {
                let (_, st_t) = submit_times.remove(pos).unwrap();
                p_lat_us.push(st_t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let wall_s = wall_start.elapsed().as_secs_f64().max(1e-9);
        let fps = p_lat_us.len() as f64 / wall_s;
        drop(session_guard);
        Ok((LatencySummary::from_us(p_lat_us), fps))
    };

    let (async_d1_sum, async_d1_fps) = run_async_depth(1)?;
    let (async_d2_sum, async_d2_fps) = run_async_depth(2)?;
    let (async_d4_sum, async_d4_fps) = run_async_depth(4)?;

    Ok(serde_json::json!({
        "sync_flags_0_called_inline": all_inline_a && all_inline_b,
        "sync_flags_0_saw_async_info_flag": saw_async_a || saw_async_b,
        "sync_inline_always_copy": { "fps": round2(sync_copy_fps), "latency": sync_copy_sum.to_json() },
        "sync_inline_zero_copy": { "fps": round2(sync_zcopy_fps), "latency": sync_zcopy_sum.to_json() },
        "sync_inline_zero_copy_explicit_metal": { "fps": round2(sync_explicit_fps), "latency": sync_explicit_sum.to_json() },
        "async_depth_1": { "fps": round2(async_d1_fps), "latency": async_d1_sum.to_json() },
        "async_depth_2": { "fps": round2(async_d2_fps), "latency": async_d2_sum.to_json() },
        "async_depth_4": { "fps": round2(async_d4_fps), "latency": async_d4_sum.to_json() },
    }))
}
