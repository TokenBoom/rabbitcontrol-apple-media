//! H.265 (HEVC) Annex-B 解析、Annex-B → HVCC 转换与参数集提取。
//!
//! 纯函数、无 unsafe、无平台依赖 —— 在任何目标上都可以单元测试。

use std::ops::Range;

/// HEVC NAL 单元类型：VPS / SPS / PPS（ISO/IEC 23008-2 表 7-1）。
pub(crate) const NAL_VPS: u8 = 32;
/// HEVC SPS NAL 类型。
pub(crate) const NAL_SPS: u8 = 33;
/// HEVC PPS NAL 类型。
pub(crate) const NAL_PPS: u8 = 34;

/// HEVC IRAP 随机接入帧 NAL 类型判定（BLA 16..=18 / IDR 19..=20 / CRA 21）。
#[inline]
pub(crate) const fn is_irap_nal(nal_type: u8) -> bool {
    nal_type >= 16 && nal_type <= 21
}

/// HEVC VCL slice NAL 类型判定（ISO/IEC 23008-2 表 7-1：0..=31 为 VCL）。
#[inline]
const fn is_vcl_nal(nal_type: u8) -> bool {
    nal_type <= 31
}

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

/// HEVC NAL 头首字节提取 6 位 `nal_unit_type`（bits 1..=6）。
#[inline]
const fn nal_unit_type(header_first_byte: u8) -> u8 {
    (header_first_byte >> 1) & 0x3f
}

/// 零堆分配严格切分 HEVC Annex-B 流，写入可复用 `out` 范围表。
///
/// HEVC NAL 头固定 2 字节，载荷长度小于 2 字节、`forbidden_zero_bit != 0`
/// 或结构不以起始码开头时拒绝（返回 `None`）。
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
        let next = crate::h264::find_next_start_code_swar(input, payload_start);
        if next.saturating_sub(payload_start) < 2 {
            // HEVC NAL 头必须至少 2 字节。
            return None;
        }
        if (input[payload_start] & 0x80) != 0 {
            // forbidden_zero_bit 必须为 0。
            return None;
        }
        out.push((nal_unit_type(input[payload_start]), payload_start..next));
        pos = next;
    }
    Some(())
}

/// 严格切分 HEVC Annex-B 流：返回 `(nal_unit_type, 载荷)` 序列（主要供单测使用）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn split_nals(input: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut ranges = Vec::with_capacity(6);
    split_nals_into(input, &mut ranges)?;
    Some(ranges.into_iter().map(|(t, r)| (t, &input[r])).collect())
}

/// HEVC 参数集切片集合 `(VPS, SPS, PPS)`。
pub(crate) struct HevcParamSets<'a> {
    pub(crate) vps: Option<&'a [u8]>,
    pub(crate) sps: Option<&'a [u8]>,
    pub(crate) pps: Option<&'a [u8]>,
}

/// 从范围表中提取首组 HEVC 参数集 `(VPS, SPS, PPS)`。
pub(crate) fn parameter_sets_from_ranges<'a>(
    input: &'a [u8],
    nals: &[(u8, Range<usize>)],
) -> HevcParamSets<'a> {
    let vps = nals
        .iter()
        .find(|(t, _)| *t == NAL_VPS)
        .map(|(_, r)| &input[r.clone()]);
    let sps = nals
        .iter()
        .find(|(t, _)| *t == NAL_SPS)
        .map(|(_, r)| &input[r.clone()]);
    let pps = nals
        .iter()
        .find(|(t, _)| *t == NAL_PPS)
        .map(|(_, r)| &input[r.clone()]);
    HevcParamSets { vps, sps, pps }
}

/// 零分配校验已缓存参数集键 `[vps_len:be16][vps][sps_len:be16][sps][pps_len:be16][pps]`
/// 是否与当前 IDR 的 `(vps, sps, pps)` 完全一致（单测验证用）。
#[cfg_attr(not(test), allow(dead_code))]
#[inline]
pub(crate) fn params_key_matches(cur: &[u8], vps: &[u8], sps: &[u8], pps: &[u8]) -> bool {
    let Some(expected) = 6usize
        .checked_add(vps.len())
        .and_then(|n| n.checked_add(sps.len()))
        .and_then(|n| n.checked_add(pps.len()))
    else {
        return false;
    };
    if cur.len() != expected {
        return false;
    }
    let Ok(vl) = u16::try_from(vps.len()) else {
        return false;
    };
    let Ok(sl) = u16::try_from(sps.len()) else {
        return false;
    };
    let Ok(pl) = u16::try_from(pps.len()) else {
        return false;
    };
    let mut off = 0;
    if cur[off..off + 2] != vl.to_be_bytes() {
        return false;
    }
    off += 2;
    if &cur[off..off + vps.len()] != vps {
        return false;
    }
    off += vps.len();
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

/// 从 HEVC NAL 序列中提取首组参数集 `(VPS, SPS, PPS)`。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parameter_sets<'a>(nals: &'a [(u8, &'a [u8])]) -> HevcParamSets<'a> {
    let vps = nals
        .iter()
        .find(|(t, _)| *t == NAL_VPS)
        .map(|(_, payload)| *payload);
    let sps = nals
        .iter()
        .find(|(t, _)| *t == NAL_SPS)
        .map(|(_, payload)| *payload);
    let pps = nals
        .iter()
        .find(|(t, _)| *t == NAL_PPS)
        .map(|(_, payload)| *payload);
    HevcParamSets { vps, sps, pps }
}

/// 将范围表中的 HEVC NAL 转为 4 字节大端长度前缀 HVCC，剥离 VPS/SPS/PPS，写入可复用缓冲 `out`。
pub(crate) fn nals_ranges_to_hvcc_into(
    input: &[u8],
    nals: &[(u8, Range<usize>)],
    out: &mut Vec<u8>,
) -> Option<()> {
    out.clear();
    let mut total_bytes = 0usize;
    let mut vcl_count = 0usize;
    for (nal_type, range) in nals {
        if *nal_type == NAL_VPS || *nal_type == NAL_SPS || *nal_type == NAL_PPS {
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
        if *nal_type == NAL_VPS || *nal_type == NAL_SPS || *nal_type == NAL_PPS {
            continue;
        }
        let payload = &input[range.clone()];
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
    }
    Some(())
}

/// 将 HEVC NAL 序列转为 4 字节大端长度前缀 HVCC，剥离 VPS/SPS/PPS，写入可复用缓冲 `out`。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn nals_to_hvcc_into(nals: &[(u8, &[u8])], out: &mut Vec<u8>) -> Option<()> {
    out.clear();
    let mut total_bytes = 0usize;
    let mut vcl_count = 0usize;
    for &(nal_type, payload) in nals {
        if nal_type == NAL_VPS || nal_type == NAL_SPS || nal_type == NAL_PPS {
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
        if nal_type == NAL_VPS || nal_type == NAL_SPS || nal_type == NAL_PPS {
            continue;
        }
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
    }
    Some(())
}

#[cfg(test)]
#[path = "h265_tests.rs"]
mod tests;
