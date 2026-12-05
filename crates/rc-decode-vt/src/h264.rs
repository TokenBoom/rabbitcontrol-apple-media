//! H.264 Annex-B 解析、Annex-B → AVCC 转换与 SPS 尺寸解析。
//!
//! 纯函数、无 unsafe、无平台依赖 —— 在任何目标上都可以单元测试。
//!
//! # 为什么需要它（任务卡 T05 坑 #7）
//! 管线统一消费 Annex-B（`rc-encode-vt` 在输出侧重排为 Annex-B 并在
//! `EncoderCaps::bitstream_format` 里声明）。而 `VTDecompressionSession`
//! 的输入是 **AVCC 风格**：NAL 之间用 4 字节大端长度前缀分隔、参数集
//! （SPS/PPS）经 `CMVideoFormatDescription` 传递。解码端必须在喂给
//! VideoToolbox 之前做一次 Annex-B → AVCC 的转换，两种封装不能混用。
//!
//! # 防御式解析
//! 解码端收到的码流来自网络（可能丢包、损坏、被恶意构造），这里的每个
//! 入口都是严格解析：任何畸形输入返回 `None`，由调用方映射为
//! [`Error::InvalidFrame`](rc_types::Error::InvalidFrame)，
//! **绝不把可疑字节送进 VideoToolbox**。
//!
//! 编码侧的对照实现在 `rc-encode-vt/src/annexb.rs`（方向相反：
//! AVCC → Annex-B）；两个模块刻意不共享代码，各自保持独立可测。

use std::ops::Range;

/// Annex-B 起始码（4 字节形式）。生产路径按字节逐位判定
/// （[`start_code_len_at`]），本常量只被单测用于拼流。
#[cfg_attr(not(test), allow(dead_code))]
const ANNEXB_START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// `pos` 处是否是 Annex-B 起始码；是则返回其长度（4 或 3 字节形式）。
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

/// 8 字节 SWAR 零字节探测快速定位下一个 Annex-B 起始码（`00 00 01` 或 `00 00 00 01`）。
#[inline]
pub(crate) fn find_next_start_code_swar(buf: &[u8], mut pos: usize) -> usize {
    let len = buf.len();
    while pos + 3 <= len {
        // 只要 8 字节内不含任何 0x00，则整块 8 字节都不可能是起始码起点。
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

/// NAL 头字节的低 5 位 = nal_unit_type（H.264 Annex 表 7-1）。
#[inline]
const fn nal_unit_type(header: u8) -> u8 {
    header & 0x1f
}

/// 是否为 H.264 VCL slice NAL（1..=5：非 IDR slice / 分片 / IDR slice）。
#[inline]
const fn is_vcl_nal(nal_type: u8) -> bool {
    nal_type >= 1 && nal_type <= 5
}

/// 零堆分配严格切分 Annex-B 流，把 `(nal_unit_type, 载荷范围)` 写入可复用的 `out` 缓冲。
///
/// 守门语义与 [`split_nals`] 完全一致：空输入、不以起始码开头、空 NAL、
/// `forbidden_zero_bit != 0` 一律返回 `None`。
pub(crate) fn split_nals_into(input: &[u8], out: &mut Vec<(u8, Range<usize>)>) -> Option<()> {
    out.clear();
    if input.is_empty() {
        return None;
    }
    let mut pos = 0;
    while pos < input.len() {
        let code_len = start_code_len_at(input, pos)?;
        let payload_start = pos + code_len;
        if payload_start >= input.len() {
            return None;
        }
        let next = find_next_start_code_swar(input, payload_start);
        if next <= payload_start {
            return None;
        }
        if (input[payload_start] & 0x80) != 0 {
            // ITU-T H.264 §7.3.1: forbidden_zero_bit 必须为 0。
            return None;
        }
        out.push((nal_unit_type(input[payload_start]), payload_start..next));
        pos = next;
    }
    Some(())
}

/// 严格切分 Annex-B 流：返回 `(nal_unit_type, 载荷)` 序列（主要供单测使用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn split_nals(input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut ranges = Vec::with_capacity(4);
    split_nals_into(input, &mut ranges)?;
    Some(ranges.into_iter().map(|(t, r)| (t, &input[r])).collect())
}

/// 从零拷贝范围表里取第一组参数集：`(SPS, PPS)`（载荷含 NAL 头字节）。
pub(crate) fn parameter_sets_from_ranges<'a>(
    input: &'a [u8],
    nals: &[(u8, Range<usize>)],
) -> (Option<&'a [u8]>, Option<&'a [u8]>) {
    let sps = nals
        .iter()
        .find(|(t, _)| *t == 7)
        .map(|(_, r)| &input[r.clone()]);
    let pps = nals
        .iter()
        .find(|(t, _)| *t == 8)
        .map(|(_, r)| &input[r.clone()]);
    (sps, pps)
}

/// 构造 H.264 参数集缓存键 `[sps_len:be16][sps][pps_len:be16][pps]`（单测验证用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn build_params_key(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let sps_len = u16::try_from(sps.len()).ok()?;
    let pps_len = u16::try_from(pps.len()).ok()?;
    let mut key = Vec::with_capacity(4 + sps.len() + pps.len());
    key.extend_from_slice(&sps_len.to_be_bytes());
    key.extend_from_slice(sps);
    key.extend_from_slice(&pps_len.to_be_bytes());
    key.extend_from_slice(pps);
    Some(key)
}

/// 零分配校验已缓存参数集键 `[sps_len:be16][sps][pps_len:be16][pps]`
/// 是否与当前 IDR 的 `(sps, pps)` 完全一致（单测验证用）。
#[cfg_attr(not(test), allow(dead_code))]
#[inline]
pub(crate) fn params_key_matches(cur: &[u8], sps: &[u8], pps: &[u8]) -> bool {
    let Some(expected) = 4usize
        .checked_add(sps.len())
        .and_then(|n| n.checked_add(pps.len()))
    else {
        return false;
    };
    if cur.len() != expected {
        return false;
    }
    let Ok(sl) = u16::try_from(sps.len()) else {
        return false;
    };
    let Ok(pl) = u16::try_from(pps.len()) else {
        return false;
    };
    let mut off = 0;
    if cur[off..off + 2] != sl.to_be_bytes() {
        return false;
    }
    off += 2;
    if &cur[off..off + sps.len()] != sps {
        return false;
    }
    off += sps.len();
    if cur[off..off + 2] != pl.to_be_bytes() {
        return false;
    }
    off += 2;
    &cur[off..off + pps.len()] == pps
}

/// 从 NAL 序列里取第一组参数集：`(SPS, PPS)`（载荷含 NAL 头字节）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parameter_sets<'a>(
    nals: &'a [(u8, &'a [u8])],
) -> (Option<&'a [u8]>, Option<&'a [u8]>) {
    let sps = nals
        .iter()
        .find(|(t, _)| *t == 7)
        .map(|(_, payload)| *payload);
    let pps = nals
        .iter()
        .find(|(t, _)| *t == 8)
        .map(|(_, payload)| *payload);
    (sps, pps)
}

/// 将范围表中的 NAL 转为 4 字节大端长度前缀 AVCC，并**剥离参数集**（SPS=7 / PPS=8），
/// 直接写入调用方提供的可复用缓冲 `out`（零中间 Vec 分配）。
pub(crate) fn nals_ranges_to_avcc_into(
    input: &[u8],
    nals: &[(u8, Range<usize>)],
    out: &mut Vec<u8>,
) -> Option<()> {
    out.clear();
    let mut total_bytes = 0usize;
    let mut vcl_count = 0usize;
    for (nal_type, range) in nals {
        if *nal_type == 7 || *nal_type == 8 {
            continue;
        }
        let len = range.len();
        if len > u32::MAX as usize {
            return None;
        }
        if is_vcl_nal(*nal_type) {
            vcl_count += 1;
        }
        total_bytes = total_bytes.checked_add(4)?.checked_add(len)?;
    }
    if vcl_count == 0 {
        return None;
    }
    out.reserve(total_bytes);
    for (nal_type, range) in nals {
        if *nal_type == 7 || *nal_type == 8 {
            continue;
        }
        let payload = &input[range.clone()];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
    }
    Some(())
}

/// 将已切分的 NAL 序列转为 4 字节大端长度前缀 AVCC，并**剥离参数集**（SPS=7 / PPS=8）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn nals_to_avcc_into(nals: &[(u8, &[u8])], out: &mut Vec<u8>) -> Option<()> {
    out.clear();
    let mut total_bytes = 0usize;
    let mut vcl_count = 0usize;
    for &(nal_type, payload) in nals {
        if nal_type == 7 || nal_type == 8 {
            continue;
        }
        if payload.len() > u32::MAX as usize {
            return None;
        }
        if is_vcl_nal(nal_type) {
            vcl_count += 1;
        }
        total_bytes = total_bytes.checked_add(4)?.checked_add(payload.len())?;
    }
    if vcl_count == 0 {
        return None;
    }
    out.reserve(total_bytes);
    for &(nal_type, payload) in nals {
        if nal_type == 7 || nal_type == 8 {
            continue;
        }
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
    }
    Some(())
}

/// Annex-B → AVCC：每个 NAL 的起始码替换为 4 字节大端长度前缀，并
/// **剥离参数集**（SPS=7 / PPS=8）。
///
/// 参数集剥离的原因：VTDecompressionSession 的参数集经
/// `CMVideoFormatDescription`（由 [`parameter_sets`] 提取构建）传递，
/// 附着在 `CMSampleBuffer` 上；样体里只留 slice（及其他非参数集 NAL，
/// 如 SEI）。
///
/// 返回 `None`（畸形拒绝）的情形：[`split_nals`] 拒绝的一切、单 NAL
/// 载荷超过 4 字节前缀可表示的范围、剥离参数集后没有任何 NAL 剩余
/// （「帧」只有参数集、没有 slice——解不出画面）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn to_avcc_without_parameter_sets(input: &[u8]) -> Option<Vec<u8>> {
    let nals = split_nals(input)?;
    let mut out = Vec::with_capacity(input.len());
    nals_to_avcc_into(&nals, &mut out)?;
    Some(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// SPS 尺寸解析（pic_width/height_in_mbs + frame_cropping → 像素尺寸）
// ─────────────────────────────────────────────────────────────────────────────

/// 去除 SPS 载荷里的 emulation prevention 字节（`00 00 03` → `00 00`，
/// ITU-T H.264 §7.4.1）。
///
/// 载荷里的 `00 00 03` 是编码器为防止起始码误匹配插入的转义，解析语法
/// 元素前必须去掉。返回新分配的 Vec（输入通常不含转义字节，此时原样拷贝）。
fn strip_emulation_prevention(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut i = 0;
    while i < payload.len() {
        if i + 2 < payload.len() && payload[i] == 0 && payload[i + 1] == 0 && payload[i + 2] == 3 {
            out.extend_from_slice(&[0, 0]);
            i += 3;
        } else {
            out.push(payload[i]);
            i += 1;
        }
    }
    out
}

/// 位读取器（MSB 优先）。任何越界读取返回 `None`。
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // 位偏移
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// 读 `n` 位（n ≤ 32）为 u32。
    fn bits(&mut self, n: u32) -> Option<u32> {
        if n > 32 || (self.pos + n as usize) > self.data.len() * 8 {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..n {
            let byte = self.data[self.pos / 8];
            let bit = (byte >> (7 - self.pos % 8)) & 1;
            value = (value << 1) | u32::from(bit);
            self.pos += 1;
        }
        Some(value)
    }

    /// 读 1 位为 bool。
    fn flag(&mut self) -> Option<bool> {
        self.bits(1).map(|v| v != 0)
    }

    /// 无符号 Exp-Golomb 码 ue(v)（H.264 §9.1）。前导零超过 31 位按畸形拒绝。
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let suffix = if zeros == 0 { 0 } else { self.bits(zeros)? };
        Some((1u64 << zeros) as u32 - 1 + suffix)
    }

    /// 有符号 Exp-Golomb 码 se(v)：ue(v) 的低 32 位映射（值域足够，溢出按 None 拒绝）。
    fn se(&mut self) -> Option<i32> {
        let k = self.ue()?;
        if k == u32::MAX {
            return None; // 2^31-1+2^31 溢出 i32：畸形。
        }
        let k = k as i64;
        Some(if k % 2 == 1 {
            ((k + 1) / 2) as i32
        } else {
            -((k / 2) as i32)
        })
    }
}

/// 需要 chroma_format_idc / scaling matrix 的 profile（H.264 表 A-1 高档族）。
const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

/// 跳过一条 H.264 缩放矩阵列表（ITU-T H.264 §7.3.2.1.1.1 `scaling_list`）。
fn skip_scaling_list(r: &mut BitReader<'_>, size_of_scaling_list: usize) -> Option<()> {
    let mut last_scale: i32 = 8;
    let mut next_scale: i32 = 8;
    for _ in 0..size_of_scaling_list {
        if next_scale != 0 {
            let delta_scale = r.se()?;
            if !(-128..=127).contains(&delta_scale) {
                return None;
            }
            next_scale = (last_scale + delta_scale + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

/// 解析 SPS 的像素尺寸 `(width, height)`（含 frame_cropping 与 scaling matrix 跳过）。
///
/// 输入是 SPS 的 **NAL 载荷**（含 1 字节 NAL 头，调用方从 [`split_nals`] 拿到）。
/// 返回 `None` = 畸形 SPS；即使个别未知扩展返回 `None`，FFI 侧
/// `DecompressionSession::new` 仍会通过 `CMVideoFormatDescriptionGetDimensions` 做权威终检。
///
/// # 生产用途
/// - 构造期守门：IDR 的 SPS 声明尺寸超过 [`VtDecoderConfig::max_resolution`](crate::VtDecoderConfig::max_resolution)
///   时提前拒绝（恶意/损坏码流防御，不给 FFI 机会）；
/// - 错误诊断（带尺寸的报错信息）。
///
/// 输出帧的上报尺寸**不**取自这里——以解码输出 `CVPixelBuffer` 的实际
/// 尺寸为准（VideoToolbox 是权威）。
pub(crate) fn sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    // 跳过 NAL 头字节；去掉 emulation prevention 后按位解析。
    let body = strip_emulation_prevention(sps_nal.get(1..)?);
    let mut r = BitReader::new(&body);

    let profile_idc = r.bits(8)? as u8;
    let _constraint_flags = r.bits(8)?;
    let _level_idc = r.bits(8)?;
    let _sps_id = r.ue()?;

    // 高档族：额外的 chroma_format / bit_depth / scaling matrix 语法元素。
    // 区分语法字段 `raw_chroma_format_idc`（决定 scaling list 数量：!=3 为 8，==3 为 12）
    // 与 `chroma_array_type`（`separate_colour_plane_flag=1` 时为 0，决定裁剪单位）。
    let mut chroma_array_type = 1u32; // 未出现时按 4:2:0（H.264 §7.4.2.1.1）
    if HIGH_PROFILES.contains(&profile_idc) {
        let raw_chroma_format_idc = r.ue()?;
        if raw_chroma_format_idc > 3 {
            return None;
        }
        let mut separate_colour_planes = false;
        if raw_chroma_format_idc == 3 {
            separate_colour_planes = r.flag()?;
        }
        chroma_array_type = if separate_colour_planes {
            0
        } else {
            raw_chroma_format_idc
        };
        let _bit_depth_luma = r.ue()?;
        let _bit_depth_chroma = r.ue()?;
        let _qp_prime_bypass = r.flag()?;
        if r.flag()? {
            // H.264 §7.3.2.1.1: seq_scaling_matrix_present_flag == 1
            let list_count = if raw_chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..list_count {
                if r.flag()? {
                    let size = if i < 6 { 16 } else { 64 };
                    skip_scaling_list(&mut r, size)?;
                }
            }
        }
    }

    let _log2_max_frame_num = r.ue()?;
    let pic_order_cnt_type = r.ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc_lsb = r.ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order_always_zero = r.flag()?;
        let _offset_to_non_ref_pic = r.se()?;
        let _offset_to_top_bottom = r.se()?;
        let cycle = r.ue()?;
        // ITU-T H.264 §7.4.2.1.1: num_ref_frames_in_pic_order_cnt_cycle 范围 0..=255。
        if cycle > 255 {
            return None;
        }
        for _ in 0..cycle {
            let _offset_for_ref: i32 = r.se()?;
        }
    } else if pic_order_cnt_type > 2 {
        return None;
    } // poc_type == 2：无额外语法元素。

    let _max_num_ref_frames = r.ue()?;
    let _gaps_in_frame_num = r.flag()?;
    let pic_width_in_mbs_minus1 = r.ue()?;
    let pic_height_in_map_units_minus1 = r.ue()?;
    let frame_mbs_only_flag = r.flag()?;
    if !frame_mbs_only_flag {
        let _mb_adaptive = r.flag()?;
    }
    let _direct_8x8 = r.flag()?;
    let frame_cropping_flag = r.flag()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag {
        (r.ue()?, r.ue()?, r.ue()?, r.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    // 编码尺寸（宏块对齐）；frame_mbs_only=0（场宏块）时垂直方向 ×2。
    let frame_mbs_only = u32::from(frame_mbs_only_flag);
    let width_mbs = u64::from(pic_width_in_mbs_minus1) + 1;
    let height_map = u64::from(pic_height_in_map_units_minus1) + 1;
    let crop_unit_y_factor = 2 - frame_mbs_only;

    // 裁剪单位（H.264 §7.4.2.1.1，含 4:4:4 / monochrome 的 SubWidthC=1）。
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        1 => (2u64, 2 * u64::from(crop_unit_y_factor)), // 4:2:0
        2 => (2, u64::from(crop_unit_y_factor)),        // 4:2:2
        _ => (1, u64::from(crop_unit_y_factor)),        // 4:4:4 / monochrome
    };

    let width = width_mbs
        .checked_mul(16)?
        .checked_sub(u64::from(crop_left) * crop_unit_x)?
        .checked_sub(u64::from(crop_right) * crop_unit_x)?;
    let height = height_map
        .checked_mul(16 * u64::from(crop_unit_y_factor))?
        .checked_sub(u64::from(crop_top) * crop_unit_y)?
        .checked_sub(u64::from(crop_bottom) * crop_unit_y)?;

    // 溢出防护 + 非零校验（裁剪把整帧裁没 = 畸形 SPS）。
    let width = u32::try_from(width).ok()?;
    let height = u32::try_from(height).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

#[cfg(test)]
#[path = "h264_tests.rs"]
mod tests;
