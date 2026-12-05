//! 参数集变更与单边/非关键帧参数集判定（纯函数、无 unsafe、跨平台可测）。
//!
//! 职责：为 H.264（SPS/PPS）与 HEVC（VPS/SPS/PPS）提供单源真值的参数集处置决策，
//! 彻底杜绝单边参数集或 P 帧夹带变更参数集被静默剥离忽略的问题。

/// 参数集比对决策。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ParamAction<T> {
    /// 无需重建，沿用当前活跃会话。
    Reuse,
    /// 使用这组完整参数集重建解码会话。
    Rebuild(T),
    /// 尚无活跃会话且本帧未携带初始参数集（冷启动等待首个带参 IDR）。
    NeedInitialParams,
    /// 携带不完整变更或非关键帧变更参数集，须丢帧断链并请求完整 IDR。
    Reject(&'static str),
}

/// 判定 H.264 帧的参数集处置动作（覆盖双边、单边 PPS/SPS 与 P 帧夹带参数集）。
pub(crate) fn resolve_h264_params_action<'a>(
    cur: Option<(&'a [u8], &'a [u8])>,
    sps: Option<&'a [u8]>,
    pps: Option<&'a [u8]>,
    content_is_idr: bool,
) -> ParamAction<(&'a [u8], &'a [u8])> {
    if !content_is_idr {
        return match (sps, pps) {
            (None, None) => {
                if cur.is_some() {
                    ParamAction::Reuse
                } else {
                    ParamAction::NeedInitialParams
                }
            }
            (Some(s), Some(p)) if cur == Some((s, p)) => ParamAction::Reuse,
            (Some(s), None) if cur.is_some_and(|(cs, _)| cs == s) => ParamAction::Reuse,
            (None, Some(p)) if cur.is_some_and(|(_, cp)| cp == p) => ParamAction::Reuse,
            _ => ParamAction::Reject("P 帧携带变更后的 H.264 参数集"),
        };
    }
    match (sps, pps) {
        (Some(s), Some(p)) => {
            if cur == Some((s, p)) {
                ParamAction::Reuse
            } else {
                ParamAction::Rebuild((s, p))
            }
        }
        (None, None) => {
            if cur.is_some() {
                ParamAction::Reuse
            } else {
                ParamAction::NeedInitialParams
            }
        }
        (None, Some(p)) => match cur {
            Some((_, cp)) if cp == p => ParamAction::Reuse,
            Some((cs, _)) => ParamAction::Rebuild((cs, p)),
            None => ParamAction::Reject("H.264 首个 IDR 仅含 PPS 缺少 SPS"),
        },
        (Some(s), None) => match cur {
            Some((cs, _)) if cs == s => ParamAction::Reuse,
            Some(_) => ParamAction::Reject("H.264 IDR 仅含变更后的 SPS 缺少配套 PPS"),
            None => ParamAction::Reject("H.264 首个 IDR 仅含 SPS 缺少 PPS"),
        },
    }
}

/// 判定 HEVC 帧的参数集处置动作（覆盖全套、仅 PPS 变更、省略不变 VPS、其余不完整与 P 帧夹带）。
pub(crate) fn resolve_hevc_params_action<'a>(
    cur: Option<(&'a [u8], &'a [u8], &'a [u8])>,
    vps: Option<&'a [u8]>,
    sps: Option<&'a [u8]>,
    pps: Option<&'a [u8]>,
    content_is_idr: bool,
) -> ParamAction<(&'a [u8], &'a [u8], &'a [u8])> {
    let all_present_match = |cv: &[u8], cs: &[u8], cp: &[u8]| {
        vps.map_or(true, |v| v == cv)
            && sps.map_or(true, |s| s == cs)
            && pps.map_or(true, |p| p == cp)
    };
    if !content_is_idr {
        if vps.is_none() && sps.is_none() && pps.is_none() {
            return if cur.is_some() {
                ParamAction::Reuse
            } else {
                ParamAction::NeedInitialParams
            };
        }
        return match cur {
            Some((cv, cs, cp)) if all_present_match(cv, cs, cp) => ParamAction::Reuse,
            _ => ParamAction::Reject("P 帧携带变更后的 HEVC 参数集"),
        };
    }
    match (vps, sps, pps) {
        (Some(v), Some(s), Some(p)) => {
            if cur == Some((v, s, p)) {
                ParamAction::Reuse
            } else {
                ParamAction::Rebuild((v, s, p))
            }
        }
        (None, None, None) => {
            if cur.is_some() {
                ParamAction::Reuse
            } else {
                ParamAction::NeedInitialParams
            }
        }
        _ => match cur {
            None => ParamAction::Reject("HEVC 首个 IDR 仅含不完整参数集"),
            Some((cv, cs, cp)) => {
                if all_present_match(cv, cs, cp) {
                    ParamAction::Reuse
                } else if vps.map_or(true, |v| v == cv) && sps.map_or(true, |s| s == cs) {
                    if let Some(p) = pps {
                        ParamAction::Rebuild((cv, cs, p))
                    } else {
                        ParamAction::Reject("HEVC IDR 携带不完整的变更参数集")
                    }
                } else if vps.is_none() {
                    if let (Some(s), Some(p)) = (sps, pps) {
                        ParamAction::Rebuild((cv, s, p))
                    } else {
                        ParamAction::Reject("HEVC IDR 仅含变更后的 SPS 缺少配套 PPS")
                    }
                } else {
                    ParamAction::Reject("HEVC IDR 携带不完整的变更参数集")
                }
            }
        },
    }
}

#[cfg(test)]
#[path = "params_tests.rs"]
mod tests;
