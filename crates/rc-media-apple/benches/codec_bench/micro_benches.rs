use std::ffi::{c_char, c_void, CStr};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetPixelFormatType};
use rc_capture::FrameTexture;
use rc_decode::{DecodeOutput, Decoder};
use rc_decode_vt::{VtDecoder, VtDecoderConfig};
use rc_encode::Codec;
use rc_types::{Resolution, Timestamp};

use super::raw_vt::{raw, round2, LatencySummary, PixelPool};
use super::stream_gen::GeneratedStream;

// ─────────────────────────────────────────────────────────────────────────
// Part 1: `rc_decode_vt::VtDecoder` 全矩阵基准
// ─────────────────────────────────────────────────────────────────────────

pub(super) struct MatrixRow {
    pub(super) label: String,
    pub(super) codec: &'static str,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: u32,
    pub(super) bitrate_mbps: f64,
    pub(super) idr_kb: f64,
    pub(super) p_avg_kb: f64,
    pub(super) avg_nals: f64,
    pub(super) enc_init_ms: f64,
    pub(super) enc_summary: LatencySummary,
    pub(super) enc_max_fps: f64,
    pub(super) dec_cold_idr_ms: f64,
    pub(super) dec_summary: LatencySummary,
    pub(super) dec_max_fps: f64,
    pub(super) dec_out_has_iosurface: bool,
    pub(super) dec_out_pixfmt: u32,
}

pub(super) fn bench_vt_decoder(
    stream: &GeneratedStream,
) -> Result<(f64, LatencySummary, f64, bool, u32), String> {
    let mut dec = VtDecoder::new(VtDecoderConfig {
        codec: stream.codec,
        max_resolution: Resolution::new(4096, 4096),
        ..VtDecoderConfig::default()
    })
    .map_err(|e| format!("VtDecoder::new 失败: {e}"))?;

    let mut cold_idr_ms = 0.0;
    let mut p_latencies_us = Vec::with_capacity(stream.frames.len());
    let mut has_iosurface = false;
    let mut pixfmt = 0u32;

    // 跑两轮：首帧测冷启动建会话，后续全部 P 帧测稳态解码耗时与吞吐。
    let mut p_wall_start: Option<Instant> = None;
    for (idx, f) in stream.frames.iter().enumerate() {
        let t0 = Instant::now();
        let out = dec
            .decode(&f.annexb, f.kind, Timestamp(u32::MAX))
            .map_err(|e| format!("VtDecoder::decode 第 {idx} 帧失败: {e}"))?;
        let dt_us = t0.elapsed().as_secs_f64() * 1e6;
        match out {
            DecodeOutput::Frame(df) => {
                if idx == 0 {
                    cold_idr_ms = dt_us / 1000.0;
                    if let FrameTexture::CVPixelBuffer(ptr) = df.texture {
                        // SAFETY: ptr 在下一次 decode 前由 VtDecoder::last_output 保活。
                        let surf = unsafe { raw::CVPixelBufferGetIOSurface(ptr.cast_const()) };
                        has_iosurface = !surf.is_null();
                        // SAFETY: 同上，读取像素格式。
                        let pb = unsafe { &*(ptr as *const CVPixelBuffer) };
                        pixfmt = CVPixelBufferGetPixelFormatType(pb);
                    }
                    p_wall_start = Some(Instant::now());
                } else {
                    p_latencies_us.push(dt_us);
                }
            }
            other => return Err(format!("第 {idx} 帧返回非 Frame: {other:?}")),
        }
    }
    let p_wall_s = p_wall_start
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(1e-6)
        .max(1e-9);
    let max_fps = p_latencies_us.len() as f64 / p_wall_s;
    Ok((
        cold_idr_ms,
        LatencySummary::from_us(p_latencies_us),
        max_fps,
        has_iosurface,
        pixfmt,
    ))
}

// ─────────────────────────────────────────────────────────────────────────
// Part 2A: Bitstream Annex-B → AVCC/HVCC 转换微基准
// ─────────────────────────────────────────────────────────────────────────

#[inline]
fn start_code_len_at(buf: &[u8], pos: usize) -> Option<usize> {
    let rest = buf.get(pos..)?;
    if rest.len() >= 4 && rest[0] == 0 && rest[1] == 0 && rest[2] == 0 && rest[3] == 1 {
        Some(4)
    } else if rest.len() >= 3 && rest[0] == 0 && rest[1] == 0 && rest[2] == 1 {
        Some(3)
    } else {
        None
    }
}

/// 复刻现网 `rc-decode-vt` 的实现（每帧分配 `Vec<(u8, &[u8])>` + 标量 3 字节步进扫描 + 两遍写入 `avcc_scratch`）。
fn current_annexb_to_avcc(input: &[u8], is_hevc: bool, out: &mut Vec<u8>) -> Option<usize> {
    if input.is_empty() {
        return None;
    }
    let mut nals = Vec::with_capacity(if is_hevc { 6 } else { 4 });
    let mut pos = 0;
    while pos < input.len() {
        let code_len = start_code_len_at(input, pos)?;
        let payload_start = pos + code_len;
        if payload_start >= input.len() {
            return None;
        }
        let mut next = payload_start;
        while next < input.len() {
            if next + 2 < input.len() && input[next + 2] > 1 {
                next += 3;
                continue;
            }
            if start_code_len_at(input, next).is_some() {
                break;
            }
            next += 1;
        }
        let payload = input.get(payload_start..next)?;
        if payload.is_empty() {
            return None;
        }
        let nt = if is_hevc {
            (payload[0] >> 1) & 0x3f
        } else {
            payload[0] & 0x1f
        };
        nals.push((nt, payload));
        pos = next;
    }
    out.clear();
    let mut total = 0usize;
    for &(nt, p) in &nals {
        if (is_hevc && matches!(nt, 32..=34)) || (!is_hevc && (nt == 7 || nt == 8)) {
            continue;
        }
        total += 4 + p.len();
    }
    out.reserve(total);
    for &(nt, p) in &nals {
        if (is_hevc && matches!(nt, 32..=34)) || (!is_hevc && (nt == 7 || nt == 8)) {
            continue;
        }
        out.extend_from_slice(&(p.len() as u32).to_be_bytes());
        out.extend_from_slice(p);
    }
    Some(out.len())
}

/// 候选优化：零 `Vec` 分配 + 8 字节 SWAR 零字节探测快速定位 `0x00 0x00 0x01` + 单遍直接写入 `out`。
#[inline]
fn find_next_start_code_swar(buf: &[u8], mut pos: usize) -> usize {
    let len = buf.len();
    while pos + 3 <= len {
        // 8 字节 SWAR：若 8 字节块里没有任何 0x00，则前 6 字节不可能包含起始码首字节。
        while pos + 8 <= len {
            let word = u64::from_ne_bytes([
                buf[pos],
                buf[pos + 1],
                buf[pos + 2],
                buf[pos + 3],
                buf[pos + 4],
                buf[pos + 5],
                buf[pos + 6],
                buf[pos + 7],
            ]);
            let has_zero =
                (word.wrapping_sub(0x0101_0101_0101_0101)) & !word & 0x8080_8080_8080_8080;
            if has_zero == 0 {
                pos += 8;
            } else {
                break;
            }
        }
        if pos + 3 > len {
            return len;
        }
        if buf[pos] == 0 && buf[pos + 1] == 0 {
            if buf[pos + 2] == 1 {
                return pos;
            }
            if pos + 3 < len && buf[pos + 2] == 0 && buf[pos + 3] == 1 {
                return pos;
            }
        }
        pos += 1;
    }
    len
}

fn fast_swar_annexb_to_avcc(input: &[u8], is_hevc: bool, out: &mut Vec<u8>) -> Option<usize> {
    if input.is_empty() {
        return None;
    }
    out.clear();
    out.reserve(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let code_len = start_code_len_at(input, pos)?;
        let payload_start = pos + code_len;
        if payload_start >= input.len() {
            return None;
        }
        let next = find_next_start_code_swar(input, payload_start);
        let payload = &input[payload_start..next];
        if payload.is_empty() {
            return None;
        }
        let nt = if is_hevc {
            (payload[0] >> 1) & 0x3f
        } else {
            payload[0] & 0x1f
        };
        let is_ps = if is_hevc {
            matches!(nt, 32..=34)
        } else {
            nt == 7 || nt == 8
        };
        if !is_ps {
            out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            out.extend_from_slice(payload);
        }
        pos = next;
    }
    Some(out.len())
}

pub(super) fn bench_bitstream_conversion(stream: &GeneratedStream) -> serde_json::Value {
    let is_hevc = stream.codec == Codec::Hevc;
    let p_frames: Vec<&[u8]> = stream
        .frames
        .iter()
        .skip(1)
        .map(|f| f.annexb.as_slice())
        .collect();
    let total_bytes: usize = p_frames.iter().map(|f| f.len()).sum();
    let iters = 20usize;
    let mut scratch = Vec::with_capacity(1024 * 1024);

    let t0 = Instant::now();
    let mut acc1 = 0usize;
    for _ in 0..iters {
        for f in &p_frames {
            acc1 = acc1.wrapping_add(
                current_annexb_to_avcc(black_box(f), is_hevc, &mut scratch).unwrap_or(0),
            );
        }
    }
    let cur_us = t0.elapsed().as_secs_f64() * 1e6 / (iters * p_frames.len()) as f64;
    black_box(acc1);

    let t1 = Instant::now();
    let mut acc2 = 0usize;
    for _ in 0..iters {
        for f in &p_frames {
            acc2 = acc2.wrapping_add(
                fast_swar_annexb_to_avcc(black_box(f), is_hevc, &mut scratch).unwrap_or(0),
            );
        }
    }
    let swar_us = t1.elapsed().as_secs_f64() * 1e6 / (iters * p_frames.len()) as f64;
    black_box(acc2);

    let avg_kb = (total_bytes as f64 / p_frames.len().max(1) as f64) / 1024.0;
    let cur_gbs =
        (total_bytes as f64 * iters as f64) / (cur_us * (iters * p_frames.len()) as f64 * 1e3);
    let swar_gbs =
        (total_bytes as f64 * iters as f64) / (swar_us * (iters * p_frames.len()) as f64 * 1e3);

    serde_json::json!({
        "avg_frame_kb": round2(avg_kb),
        "current_scalar_us": round2(cur_us),
        "current_gb_s": round2(cur_gbs),
        "swar_single_pass_us": round2(swar_us),
        "swar_gb_s": round2(swar_gbs),
        "speedup": round2(cur_us / swar_us.max(0.001)),
    })
}

// ─────────────────────────────────────────────────────────────────────────
// Part 3: `rc-media-apple` FramePumpRenderer & C ABI FFI 开销基准
// ─────────────────────────────────────────────────────────────────────────

#[repr(C)]
#[derive(Default)]
struct FastFrameOut {
    ptr: u64,
    width: u32,
    height: u32,
    seq: u64,
}

struct FastSlot {
    ptr: usize,
    width: u32,
    height: u32,
    seq: u64,
}

pub(super) fn bench_frame_pump_ffi(pool: &PixelPool) -> serde_json::Value {
    let iters = 50_000usize;
    let sample_ptr = pool.ptr_at(0);

    // 1) 现网 rc_apple_media_frame_take() 空轮询（每帧构造 serde_json::json!({}) + String + CString + free）
    let t0 = Instant::now();
    for _ in 0..iters {
        let p: *mut c_char = rc_media_apple::rc_apple_media_frame_take();
        // SAFETY: p 为 rc_apple_media_frame_take 返回的非空 CString。
        unsafe {
            let s = CStr::from_ptr(p).to_bytes();
            black_box(s.len());
            rc_media_apple::rc_apple_media_string_free(p);
        }
    }
    let empty_json_ns = t0.elapsed().as_secs_f64() * 1e9 / iters as f64;

    // 2) 对称有帧命中对照（JSON 路径也含完整 present+Mutex+CFRetain/CFRelease+take+JSON+parse+free）
    let json_slot = Mutex::new(FastSlot {
        ptr: 0,
        width: 0,
        height: 0,
        seq: 0,
    });
    let json_seq = AtomicU64::new(0);
    let t1 = Instant::now();
    for _ in 0..iters {
        // SAFETY: sample_ptr 来自存活 pool，retain/release 成对平衡。
        let old = unsafe {
            raw::CFRetain(sample_ptr.cast_const());
            let mut g = json_slot.lock().unwrap();
            let old = g.ptr;
            g.ptr = sample_ptr as usize;
            g.width = 1920;
            g.height = 1080;
            g.seq = json_seq.fetch_add(1, Ordering::Relaxed) + 1;
            old
        };
        if old != 0 {
            // SAFETY: 旧槽持有 +1 引用。
            unsafe { raw::CFRelease(old as *const c_void) };
        }
        let raw_p = {
            let mut g = json_slot.lock().unwrap();
            let s = serde_json::json!({
                "ptr": g.ptr as u64,
                "width": g.width,
                "height": g.height,
                "seq": g.seq,
            })
            .to_string();
            g.ptr = 0;
            std::ffi::CString::new(s).unwrap().into_raw()
        };
        // SAFETY: 刚由 CString::into_raw 构造，ptr 持有 +1 引用。
        unsafe {
            let parsed: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(raw_p).to_str().unwrap()).unwrap();
            let ptr_u64 = parsed["ptr"].as_u64().unwrap_or(0);
            black_box(ptr_u64);
            rc_media_apple::rc_apple_media_string_free(raw_p);
            if ptr_u64 != 0 {
                raw::CFRelease(ptr_u64 as *const c_void);
            }
        }
    }
    let hit_json_ns = t1.elapsed().as_secs_f64() * 1e9 / iters as f64;

    // 3) 真实生产 `rc_apple_media_frame_take_raw`（原子标志 + #[repr(C)] struct）
    let t_raw_empty = Instant::now();
    for _ in 0..iters {
        let mut out = rc_media_apple::RcAppleFrame::default();
        // SAFETY: out 指向当前栈合法可写内存。
        let hit = unsafe { rc_media_apple::rc_apple_media_frame_take_raw(&mut out) };
        black_box(hit);
    }
    let empty_raw_prod_ns = t_raw_empty.elapsed().as_secs_f64() * 1e9 / iters as f64;

    // 4) 模拟零分配 C struct + CFRetain/CFRelease 锁外释放
    let fast_slot = Mutex::new(FastSlot {
        ptr: 0,
        width: 0,
        height: 0,
        seq: 0,
    });
    let fast_seq = AtomicU64::new(0);
    let fast_empty_flag = AtomicBool::new(false);

    let t2 = Instant::now();
    for _ in 0..iters {
        let mut out = FastFrameOut::default();
        if fast_empty_flag.load(Ordering::Acquire) {
            let mut g = fast_slot.lock().unwrap();
            if g.ptr != 0 {
                out.ptr = g.ptr as u64;
                out.width = g.width;
                out.height = g.height;
                out.seq = g.seq;
                g.ptr = 0;
                fast_empty_flag.store(false, Ordering::Release);
            }
        }
        black_box(out.seq);
    }
    let empty_cstruct_ns = t2.elapsed().as_secs_f64() * 1e9 / iters as f64;

    let t3 = Instant::now();
    for _ in 0..iters {
        // present (CFRetain + swap + release outside lock) + take (struct out-param + CFRelease)
        // SAFETY: sample_ptr 来自存活 pool，retain/release 成对平衡。
        let old = unsafe {
            raw::CFRetain(sample_ptr.cast_const());
            let mut g = fast_slot.lock().unwrap();
            let old = g.ptr;
            g.ptr = sample_ptr as usize;
            g.width = 1920;
            g.height = 1080;
            g.seq = fast_seq.fetch_add(1, Ordering::Relaxed) + 1;
            fast_empty_flag.store(true, Ordering::Release);
            old
        };
        if old != 0 {
            // SAFETY: 旧槽持有 +1 引用。
            unsafe { raw::CFRelease(old as *const c_void) };
        }
        let taken = {
            let mut g = fast_slot.lock().unwrap();
            let out = FastFrameOut {
                ptr: g.ptr as u64,
                width: g.width,
                height: g.height,
                seq: g.seq,
            };
            g.ptr = 0;
            fast_empty_flag.store(false, Ordering::Release);
            out
        };
        black_box(taken.seq);
        if taken.ptr != 0 {
            // SAFETY: 释放 take 转移的所有权。
            unsafe { raw::CFRelease(taken.ptr as *const c_void) };
        }
    }
    let hit_cstruct_ns = t3.elapsed().as_secs_f64() * 1e9 / iters as f64;

    serde_json::json!({
        "empty_poll_current_json_ns": round2(empty_json_ns),
        "empty_poll_prod_take_raw_ns": round2(empty_raw_prod_ns),
        "empty_poll_c_struct_ns": round2(empty_cstruct_ns),
        "empty_poll_speedup": round2(empty_json_ns / empty_raw_prod_ns.max(0.1)),
        "hit_current_json_roundtrip_ns": round2(hit_json_ns),
        "hit_c_struct_with_cf_retain_release_ns": round2(hit_cstruct_ns),
        "hit_speedup": round2(hit_json_ns / hit_cstruct_ns.max(0.1)),
    })
}
