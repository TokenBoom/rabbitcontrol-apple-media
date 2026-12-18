//! VideoToolbox 硬件解码器核心实现（macOS / iOS）。

use crate::{ffi, params, RefChainGate, VtDecoderConfig, ESTIMATED_DECODE_COST_US};
use params::{resolve_h264_params_action, resolve_hevc_params_action, ParamAction};
use rc_capture::FrameTexture;
use rc_decode::{DecodeOutput, DecodeSubmitStatus, DecodedFrame, Decoder};
use rc_encode::Codec;
use rc_types::{Error, FrameKind, Result, Timestamp};
use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

/// `prepare_frame` 结果：校验与 Annex-B→AVCC/HVCC 准备完成，或需要请求关键帧。
enum PrepareOutcome {
    Ready { content_is_idr: bool },
    NeedKeyframe,
}

/// 活跃会话已生效的参数集（与 `DecompressionSession` 同生共死，杜绝状态漂移）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionParams {
    H264 {
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Hevc {
        vps: Vec<u8>,
        sps: Vec<u8>,
        pps: Vec<u8>,
    },
    Av1 {
        av1c: Vec<u8>,
        reduced_still_picture_header: bool,
    },
}

/// 绑定的活跃 VideoToolbox 解码会话与其参数集。
struct ActiveSession {
    inner: ffi::DecompressionSession,
    params: SessionParams,
}

/// 限频诊断日志器：前 5 次必打，之后每 5 秒或每 100 次聚合输出，防止持续坏流刷爆 stderr。
struct RateLimitedWarn {
    total: u64,
    suppressed: u64,
    last_logged: Option<Instant>,
}

impl RateLimitedWarn {
    const fn new() -> Self {
        Self {
            total: 0,
            suppressed: 0,
            last_logged: None,
        }
    }

    fn warn(&mut self, codec: Codec, reason: &str) {
        self.total = self.total.saturating_add(1);
        let now = Instant::now();
        let should_emit = self.total <= 5
            || self.suppressed >= 100
            || self
                .last_logged
                .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(5));
        if should_emit {
            let sup = std::mem::take(&mut self.suppressed);
            self.last_logged = Some(now);
            if sup > 0 {
                eprintln!(
                    "[rc-decode-vt] dropping recoverable bad frame ({codec:?}, suppressed={sup}): {reason}; requesting keyframe"
                );
            } else {
                eprintln!(
                    "[rc-decode-vt] dropping recoverable bad frame ({codec:?}): {reason}; requesting keyframe"
                );
            }
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
        }
    }
}

/// 跨回绕后过渡宽限窗上限（微秒）：覆盖紧随回绕后交错到达的 IDR(50-150ms) / P(6-25ms) 截止时间。
const WRAP_GRACE_WINDOW_US: u32 = 200_000;

/// VideoToolbox 硬件 H.264/HEVC/AV1 解码器（实现 [`Decoder`](rc_decode::Decoder)）。
///
/// - 构造不碰 FFI：会话惰性建立（首个带完整参数集的 IDR），
///   [`VtDecoderConfig::validate`] 的失败在构造期暴露；
/// - 单帧码流损坏/非法参数集/超限尺寸不升级为致命错误，而是丢帧断链、限频记录日志并
///   返回 `NeedKeyframe` 驱动对端发关键帧自愈；
/// - 输出 [`FrameTexture::CVPixelBuffer`] 零拷贝句柄（D1），存活期与
///   采集侧句柄语义对称：**下一次 `decode` / `recv_decoded` / 解码器销毁之前有效**；
/// - 支持 2-deep 异步流水线解码（严格遵守铁律 1 `in_flight ≤ 2`）。
pub struct VtDecoder {
    cfg: VtDecoderConfig,
    gate: RefChainGate,
    /// 惰性建立的活跃解码会话及其生效参数集；参数集变化时先构造新会话成功后再有界排空替换。
    session: Option<ActiveSession>,
    /// 会话重建期间从旧会话排空保留的已完成输出（FIFO，容量 ≤ 2），附带该帧在旧会话上的
    /// 参考链健康态 `old_chain_ok`。
    drained_outputs: VecDeque<(ffi::PipelinedDecodeOutput, bool)>,
    /// 上一帧交付给调用方的输出缓冲保活引用（下一次 `decode` / `recv_decoded` / 销毁前有效）。
    last_output: Option<ffi::OwnedDecodeOutput>,
    /// 会话内单调帧号（邮箱匹配 + PTS 单调；提交前递增永不复用）。
    frame_id: u64,
    /// 最近一次断链时的 `frame_id` 水位：仅 `submit_id > chain_break_epoch` 的在途 IDR
    /// 才允许重建参考链，避免早于坏帧提交的旧 IDR 回调误覆写断链状态。
    chain_break_epoch: u64,
    /// 逻辑时钟（微秒，与 `Timestamp` 同为 u32 域）：按非重叠墙钟解码区间推进。
    clock_us: u32,
    /// 上一次推进逻辑时钟的墙钟完成点，用于消除 2-deep 并行重叠双算与渲染等待污染。
    last_clock_advance: Option<Instant>,
    /// 上一次通过预检的非哨兵调用方截止时刻与墙钟点，用于检测 71.58 分钟 `u32` 回绕（含长静屏跨整圈）。
    last_deadline: Option<(u32, Instant)>,
    /// 是否处于刚跨 `u32::MAX → 0` 回绕后的 `[0, WRAP_GRACE_WINDOW_US)` 过渡宽限窗内。
    in_wrap_grace: bool,
    /// 可复用的 NAL 范围暂存区（避免每帧分配 `Vec<(u8, &[u8])>`）。
    nals_scratch: Vec<(u8, Range<usize>)>,
    /// 可复用的 AV1 OBU 范围暂存区（零拷贝切分 OBU 序列，不动 H.264/HEVC 热路径）。
    obu_scratch: Vec<crate::av1_obu::ObuRange>,
    /// 可复用的 AVCC/HVCC/AV1 sample 拼装池化外壳（稳态零堆分配移交 `CMBlockBuffer`）。
    avcc_scratch: Box<ffi::block_buf::OwnedBlock>,
    /// 由 `CMBlockBufferCustomBlockSource::FreeBlock` 自动归还的 sample 缓冲池。
    avcc_pool: ffi::block_buf::AvccBufferPool,
    /// 连续 IDR 非丢帧错误计数（覆盖回调错误、提交失败与瞬态建会话失败）：
    /// 前 N-1 次通过有界重置会话 + `NeedKeyframe` 恢复，仅连续达到上限后才上抛致命 `Error::Decoder`。
    consecutive_idr_failures: u32,
    /// 单帧可恢复异常限频日志器。
    warn_limiter: RateLimitedWarn,
}

impl fmt::Debug for VtDecoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VtDecoder")
            .field("cfg", &self.cfg)
            .field("chain_ok", &self.gate.is_ok())
            .field("has_session", &self.session.is_some())
            .field("frame_id", &self.frame_id)
            .finish_non_exhaustive()
    }
}

impl VtDecoder {
    /// 创建解码器：仅校验配置（不碰 FFI，任何平台/无 GPU 会话可构造）。
    ///
    /// 真正的 VideoToolbox 会话在首个带完整参数集的 IDR 到达时建立；
    /// 若本机硬件明确不支持该编解码器（如旧芯片无 AV1 硬解），在建会话时返回 [`Error::Decoder`]。
    pub fn new(cfg: VtDecoderConfig) -> Result<Self> {
        cfg.validate()?;
        Ok(VtDecoder {
            cfg,
            gate: RefChainGate::new(),
            session: None,
            drained_outputs: VecDeque::with_capacity(ffi::PIPELINED_MAX_IN_FLIGHT),
            last_output: None,
            frame_id: 0,
            chain_break_epoch: 0,
            clock_us: 0,
            last_clock_advance: None,
            last_deadline: None,
            in_wrap_grace: false,
            nals_scratch: Vec::with_capacity(8),
            obu_scratch: Vec::new(),
            avcc_scratch: ffi::block_buf::new_scratch_block(),
            avcc_pool: ffi::block_buf::new_buffer_pool(),
            consecutive_idr_failures: 0,
            warn_limiter: RateLimitedWarn::new(),
        })
    }

    /// 连续 IDR 回调/提交/建会话错误上升为致命错误的阈值。
    const MAX_CONSECUTIVE_IDR_FAILURES: u32 = 5;

    /// 标记当前参考链断裂并抬升断链水位，确保早于本次断链提交的旧在途 IDR 不会误标链路恢复。
    fn mark_chain_broken(&mut self) {
        self.gate.break_chain();
        self.chain_break_epoch = self.frame_id;
    }

    /// 单帧内容/解析/参数集异常统一出口：断链、抬升水位、限频日志、请求关键帧（绝不升级为 fatal）。
    fn drop_invalid_frame(&mut self, reason: &str) -> PrepareOutcome {
        self.mark_chain_broken();
        self.warn_limiter.warn(self.cfg.codec, reason);
        PrepareOutcome::NeedKeyframe
    }

    /// 统一处理会话创建错误：仅硬件不支持或连续 IDR 建会话达阈值才返回致命 `Error::Decoder`，
    /// 参数集/尺寸非法走可恢复丢帧（且保留原有健康会话不动）。
    fn handle_session_create_error(
        &mut self,
        err: ffi::SessionCreateError,
    ) -> Result<PrepareOutcome> {
        match err {
            ffi::SessionCreateError::UnsupportedHardware(msg) => {
                self.mark_chain_broken();
                Err(Error::Decoder(msg))
            }
            ffi::SessionCreateError::InvalidParameters(msg) => Ok(self.drop_invalid_frame(&msg)),
            ffi::SessionCreateError::SessionFailed(msg) => {
                self.mark_chain_broken();
                self.consecutive_idr_failures = self.consecutive_idr_failures.saturating_add(1);
                if self.consecutive_idr_failures < Self::MAX_CONSECUTIVE_IDR_FAILURES {
                    self.warn_limiter.warn(self.cfg.codec, &msg);
                    Ok(PrepareOutcome::NeedKeyframe)
                } else {
                    Err(Error::Decoder(msg))
                }
            }
        }
    }

    /// 统一处理异步/同步路径的解码失败结果（单源真值，避免两套分支语义漂移）：
    /// - `FrameDropped`：无论 IDR 还是 P 帧均属可恢复瞬态丢帧 → `mark_chain_broken()` + `Ok(NeedKeyframe)`；
    /// - `Callback` / `Failed`：P 帧或排空帧返 `NeedKeyframe`（`session_invalid` 时有界重置会话）；
    ///   IDR 前 N-1 次有界重置会话并 `NeedKeyframe`，连续失败达上限才上抛致命 `Error::Decoder`；
    /// - `Timeout`：硬件看门狗/同步等待真超时 → `mark_chain_broken()` + 有界销毁旧会话 + `Err(Error::Timeout)`。
    pub(crate) fn handle_decode_failure(
        &mut self,
        failure: ffi::DecodeFailure,
        content_is_idr: bool,
        from_drained: bool,
        started: Instant,
        completed_at: Instant,
    ) -> Result<DecodeOutput> {
        let elapsed = completed_at.saturating_duration_since(started);
        match failure {
            ffi::DecodeFailure::Timeout => {
                if !from_drained {
                    self.mark_chain_broken();
                    // 250ms 硬件看门狗超时：通过有界异步 Drop 销毁卡死会话（≤200ms），等待下一张带参 IDR 重建。
                    self.session = None;
                }
                self.advance_clock_span(started, completed_at);
                Err(Error::Timeout(elapsed))
            }
            ffi::DecodeFailure::FrameDropped(_) => {
                if !from_drained {
                    self.mark_chain_broken();
                }
                self.advance_clock_span(started, completed_at);
                Ok(DecodeOutput::NeedKeyframe)
            }
            ffi::DecodeFailure::Callback(msg) => {
                if !from_drained {
                    self.mark_chain_broken();
                }
                self.advance_clock_span(started, completed_at);
                if !content_is_idr || from_drained {
                    self.warn_limiter.warn(self.cfg.codec, &msg);
                    return Ok(DecodeOutput::NeedKeyframe);
                }
                self.consecutive_idr_failures = self.consecutive_idr_failures.saturating_add(1);
                // 无论瞬态重试还是达到连续失败阈值，都绝不保留可能已失效/休眠报废的 VTDecompressionSession，
                // 避免后续同参数集 IDR 命中 ParamAction::Reuse 反复喂给死会话陷入 4Hz 黑屏风暴。
                self.session = None;
                if self.consecutive_idr_failures < Self::MAX_CONSECUTIVE_IDR_FAILURES {
                    self.warn_limiter.warn(self.cfg.codec, &msg);
                    Ok(DecodeOutput::NeedKeyframe)
                } else {
                    Err(Error::Decoder(msg))
                }
            }
            ffi::DecodeFailure::Failed {
                msg,
                session_invalid,
            } => {
                if !from_drained {
                    self.mark_chain_broken();
                    if session_invalid {
                        self.session = None;
                    }
                }
                if !content_is_idr || from_drained {
                    self.warn_limiter.warn(self.cfg.codec, &msg);
                    return Ok(DecodeOutput::NeedKeyframe);
                }
                self.consecutive_idr_failures = self.consecutive_idr_failures.saturating_add(1);
                self.session = None;
                if self.consecutive_idr_failures < Self::MAX_CONSECUTIVE_IDR_FAILURES {
                    self.warn_limiter.warn(self.cfg.codec, &msg);
                    Ok(DecodeOutput::NeedKeyframe)
                } else {
                    Err(Error::Decoder(msg))
                }
            }
        }
    }

    /// 判断异步回调成功但已超预算的帧是否应跳过呈现（DPB 已由硬件正常更新，绝不断链）。
    ///
    /// 安全红线：
    /// - 绝不跳过**恢复 IDR**（`content_is_idr == true`），避免首帧/断链恢复后用户长时间黑屏；
    /// - 绝不跳过**末帧**（`has_newer_in_flight == false`），仅当解码队列中已有更新帧等待呈现时才跳过过期 P 帧。
    pub(crate) fn should_skip_late_async_present(
        elapsed: Duration,
        budget: Duration,
        content_is_idr: bool,
        has_newer_in_flight: bool,
    ) -> bool {
        !content_is_idr && has_newer_in_flight && !budget.is_zero() && elapsed > budget
    }

    /// 已提交给 VideoToolbox 的帧数（测试断言「进一出一」用）。
    pub fn submitted_frames(&self) -> u64 {
        self.frame_id
    }

    /// 当前活跃会话中是否存在晚于最近断链水位、尚未回调的 IDR。
    fn has_idr_in_flight(&self) -> bool {
        let epoch = self.chain_break_epoch;
        self.session
            .as_ref()
            .is_some_and(|s| s.inner.has_idr_in_flight_after(epoch))
    }

    /// 推进逻辑时钟（按实测墙钟耗时，模 `2^32` 连续回绕）并返回完成时刻。
    fn advance_clock(&mut self, elapsed: Duration) -> Timestamp {
        let us = elapsed.as_micros() as u32;
        self.clock_us = self.clock_us.wrapping_add(us);
        Timestamp(self.clock_us)
    }

    /// 检查 `deadline_ts` 预检并同步 32-bit 回绕状态（超时路径不改变内部状态）。
    pub(crate) fn check_deadline_and_sync_clock(&mut self, deadline_ts: Timestamp) -> Result<()> {
        self.check_deadline_and_sync_clock_at(deadline_ts, Instant::now())
    }

    /// 带显式墙钟注入的 `deadline_ts` 预检与回绕同步（便于确定性测试长静屏跨整圈）。
    ///
    /// 解决低占空比 `clock_us`（仅累加实际解码耗时 ~10-35%）与 100% 墙钟推进的 `deadline_ts`
    /// 在 71.58 分钟回绕后出现的长期假超时：
    /// 1) `Timestamp(u32::MAX)` 无限哨兵直接放行且不污染 `last_deadline`；
    /// 2) 依据「前半高半圈 `> u32::MAX/2` 落回低半圈 `< u32::MAX/2`」或「墙钟流逝已跨整圈 `2^32 µs`」
    ///    精准识别真实 71.58 分钟回绕（同时绝不误吞常规短时紧截止超时测试）；
    /// 3) 回绕后 `[0, 200ms)` 过渡窗内兼容 IDR→P 预算交错与窄窗连帧。
    pub(crate) fn check_deadline_and_sync_clock_at(
        &mut self,
        deadline_ts: Timestamp,
        now_inst: Instant,
    ) -> Result<()> {
        if deadline_ts == Timestamp(u32::MAX) {
            return Ok(());
        }
        let caller_wrapped = self.last_deadline.is_some_and(|(prev_dl, prev_at)| {
            let wall_elapsed_us = now_inst.saturating_duration_since(prev_at).as_micros();
            let projected = u128::from(prev_dl) + wall_elapsed_us;
            (prev_dl > (u32::MAX / 2) && deadline_ts.0 < (u32::MAX / 2))
                || projected >= (1u128 << 32)
                || (deadline_ts.0 < WRAP_GRACE_WINDOW_US
                    && projected + u128::from(WRAP_GRACE_WINDOW_US) >= (1u128 << 32))
        });
        if (caller_wrapped || self.in_wrap_grace) && deadline_ts.0 < WRAP_GRACE_WINDOW_US {
            self.clock_us = 0;
            self.last_clock_advance = None;
            self.in_wrap_grace = true;
            self.last_deadline = Some((deadline_ts.0, now_inst));
            return Ok(());
        }
        let base_clock = if caller_wrapped { 0 } else { self.clock_us };
        let (est_done_u32, wrapped_add) = base_clock.overflowing_add(ESTIMATED_DECODE_COST_US);
        let timed_out_us = if wrapped_add {
            if deadline_ts.0 < base_clock {
                (est_done_u32 > deadline_ts.0).then(|| est_done_u32 - deadline_ts.0)
            } else {
                Some(
                    (u32::MAX - deadline_ts.0)
                        .saturating_add(1)
                        .saturating_add(est_done_u32),
                )
            }
        } else if est_done_u32 > deadline_ts.0 {
            Some(est_done_u32 - deadline_ts.0)
        } else {
            None
        };
        if let Some(over_us) = timed_out_us {
            return Err(Error::Timeout(Duration::from_micros(u64::from(over_us))));
        }
        if caller_wrapped {
            self.clock_us = 0;
            self.last_clock_advance = None;
        }
        self.in_wrap_grace = false;
        self.last_deadline = Some((deadline_ts.0, now_inst));
        Ok(())
    }

    /// 换算本次送入 VideoToolbox 的墙钟等待/看门狗预算（兼容 `Timestamp(u32::MAX)` 哨兵与回绕过渡窗）。
    pub(crate) fn compute_decode_budget(
        &self,
        deadline_ts: Timestamp,
        max_budget_us: u32,
    ) -> Duration {
        if deadline_ts == Timestamp(u32::MAX) || self.in_wrap_grace {
            return Duration::from_micros(u64::from(max_budget_us));
        }
        let raw_us = if deadline_ts.0 >= self.clock_us {
            deadline_ts.0 - self.clock_us
        } else if self.clock_us.overflowing_add(ESTIMATED_DECODE_COST_US).1 {
            deadline_ts.0.wrapping_sub(self.clock_us)
        } else {
            0
        }
        .max(1);
        Duration::from_micros(u64::from(raw_us.min(max_budget_us)))
    }

    /// 按非重叠硬件解码区间推进逻辑时钟：在 2-deep 并行重叠或调用方 VSync 阻塞场景下，
    /// 仅计入 `[max(started, last_clock_advance), completed_at]` 增量，防止双算导致假超时。
    pub(crate) fn advance_clock_span(
        &mut self,
        started: Instant,
        completed_at: Instant,
    ) -> Timestamp {
        let start_bound = match self.last_clock_advance {
            Some(prev) if prev > started => prev,
            _ => started,
        };
        let delta = completed_at.saturating_duration_since(start_bound);
        let should_update = match self.last_clock_advance {
            None => true,
            Some(prev) => completed_at > prev,
        };
        if should_update {
            self.last_clock_advance = Some(completed_at);
        }
        self.advance_clock(delta)
    }
}

impl Decoder for VtDecoder {
    fn decode(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        match self.prepare_frame(data, kind, deadline_ts, false)? {
            PrepareOutcome::NeedKeyframe => Ok(DecodeOutput::NeedKeyframe),
            PrepareOutcome::Ready { content_is_idr } => {
                self.finish_sync_decode(content_is_idr, deadline_ts)
            }
        }
    }

    fn needs_keyframe(&self) -> bool {
        // 参考链断裂（且无晚于断链水位的在途 IDR 即将重建链）即需要关键帧。
        !self.gate.is_ok() && !self.has_idr_in_flight()
    }

    fn flush(&mut self) -> Result<()> {
        self.drained_outputs.clear();
        let timed_out = self
            .session
            .as_mut()
            .is_some_and(|session| !session.inner.wait_and_clear());
        if timed_out {
            self.session = None;
            self.mark_chain_broken();
        }
        // 显式 flush 表示调用方执行恢复/切流，重置连续 IDR 失败计数避免从休眠或错误中恢复后
        // 陷入“首次重试立即 >= MAX_CONSECUTIVE_IDR_FAILURES”的永久 4Hz 黑屏循环。
        self.consecutive_idr_failures = 0;
        Ok(())
    }

    fn supports_pipelined_decode(&self) -> bool {
        true
    }

    fn submit_decode(
        &mut self,
        token: u64,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
    ) -> Result<DecodeSubmitStatus> {
        if self.in_flight_count() >= ffi::PIPELINED_MAX_IN_FLIGHT {
            return Err(Error::Decoder(format!(
                "pipelined decode in_flight limit ({}) reached",
                ffi::PIPELINED_MAX_IN_FLIGHT
            )));
        }
        match self.prepare_frame(data, kind, deadline_ts, true)? {
            PrepareOutcome::NeedKeyframe => Ok(DecodeSubmitStatus::NeedKeyframe),
            PrepareOutcome::Ready { content_is_idr } => {
                let submit_id = self
                    .frame_id
                    .checked_add(1)
                    .ok_or_else(|| Error::Decoder("会话帧号耗尽 u64".to_string()))?;
                let max_budget_us = if content_is_idr { 100_000 } else { 25_000 };
                let budget = self.compute_decode_budget(deadline_ts, max_budget_us);
                let Some(active) = self.session.as_mut() else {
                    return Ok(DecodeSubmitStatus::NeedKeyframe);
                };
                // 提交前即推进 frame_id，即使 VT 返回非零错误也绝不复用 submit_id（防邮箱碰撞）。
                self.frame_id = submit_id;
                let owned_avcc = std::mem::replace(
                    &mut self.avcc_scratch,
                    ffi::block_buf::take_scratch_block(&self.avcc_pool),
                );
                let submit_res = active.inner.submit_decode_frame(
                    owned_avcc,
                    &self.avcc_pool,
                    submit_id,
                    token,
                    content_is_idr,
                    budget,
                );
                if let Err(failure) = submit_res {
                    let now = Instant::now();
                    return match self.handle_decode_failure(
                        failure,
                        content_is_idr,
                        false,
                        now,
                        now,
                    )? {
                        DecodeOutput::NeedKeyframe | DecodeOutput::Nothing => {
                            Ok(DecodeSubmitStatus::NeedKeyframe)
                        }
                        DecodeOutput::Frame(_) => Ok(DecodeSubmitStatus::Submitted),
                    };
                }
                Ok(DecodeSubmitStatus::Submitted)
            }
        }
    }

    fn recv_decoded(&mut self, timeout: Duration) -> Result<Option<(u64, Result<DecodeOutput>)>> {
        let (item, drained_chain_ok) =
            if let Some((drained, old_chain_ok)) = self.drained_outputs.pop_front() {
                (drained, Some(old_chain_ok))
            } else {
                let Some(active) = self.session.as_mut() else {
                    return Ok(None);
                };
                let Some(item) = active.inner.recv_decoded_frame(timeout) else {
                    return Ok(None);
                };
                (item, None)
            };
        let from_drained = drained_chain_ok.is_some();
        let elapsed = item.completed_at.saturating_duration_since(item.started);
        match item.result {
            Ok(out) => {
                let done_ts = self.advance_clock_span(item.started, item.completed_at);
                if let Some(old_chain_ok) = drained_chain_ok {
                    // 旧会话排空帧不修改新会话门控；若旧会话在该帧处参考链已断（D4），仍丢弃旧 P 帧防花屏。
                    if !item.content_is_idr && !old_chain_ok {
                        return Ok(Some((item.token, Ok(DecodeOutput::NeedKeyframe))));
                    }
                } else if item.content_is_idr {
                    self.consecutive_idr_failures = 0;
                    // 仅当本 IDR 晚于最近一次断链水位才恢复参考链（早于坏帧的旧 IDR 可正常上屏，但不误清断链）。
                    if item.submit_id > self.chain_break_epoch {
                        self.gate.mark_idr_decoded();
                    }
                } else if !self.gate.is_ok() {
                    // D4：当前会话前序在途帧或后续坏帧已打断参考链，丢弃本在途 P 帧防花屏。
                    return Ok(Some((item.token, Ok(DecodeOutput::NeedKeyframe))));
                }
                // 异步预算生效：硬件已完成解码并健康更新 DPB；仅在非 IDR 且后方已有更新在途帧时
                // 跳过过期呈现（绝不跳过恢复 IDR 或静止前最后一帧），不伤参考链、不触发多余 IDR。
                let has_newer_in_flight = self.in_flight_count() > 0;
                if !from_drained
                    && Self::should_skip_late_async_present(
                        elapsed,
                        item.budget,
                        item.content_is_idr,
                        has_newer_in_flight,
                    )
                {
                    drop(out);
                    return Ok(Some((item.token, Ok(DecodeOutput::Nothing))));
                }
                let ptr = out.as_ptr();
                let width = out.width;
                let height = out.height;
                self.last_output = Some(out);
                Ok(Some((
                    item.token,
                    Ok(DecodeOutput::Frame(DecodedFrame {
                        texture: FrameTexture::CVPixelBuffer(ptr),
                        decode_done_ts: done_ts,
                        width,
                        height,
                    })),
                )))
            }
            Err(failure) => {
                let res = self.handle_decode_failure(
                    failure,
                    item.content_is_idr,
                    from_drained,
                    item.started,
                    item.completed_at,
                );
                Ok(Some((item.token, res)))
            }
        }
    }

    fn in_flight_count(&self) -> usize {
        self.drained_outputs.len()
            + self
                .session
                .as_ref()
                .map_or(0, |s| s.inner.in_flight_count())
    }
}

impl VtDecoder {
    fn finish_sync_decode(
        &mut self,
        content_is_idr: bool,
        deadline_ts: Timestamp,
    ) -> Result<DecodeOutput> {
        self.drained_outputs.clear();
        let frame_id = self
            .frame_id
            .checked_add(1)
            .ok_or_else(|| Error::Decoder("会话帧号耗尽 u64".to_string()))?;
        let max_wait_us = if content_is_idr { 100_000 } else { 25_000 };
        let wait = self.compute_decode_budget(deadline_ts, max_wait_us);
        let Some(active) = self.session.as_mut() else {
            return Ok(DecodeOutput::NeedKeyframe);
        };
        self.frame_id = frame_id;
        let started = Instant::now();
        let owned_avcc = std::mem::replace(
            &mut self.avcc_scratch,
            ffi::block_buf::take_scratch_block(&self.avcc_pool),
        );
        match active
            .inner
            .decode_frame(owned_avcc, &self.avcc_pool, frame_id, wait)
        {
            Ok(out) => {
                let done_ts = self.advance_clock_span(started, Instant::now());
                if content_is_idr {
                    self.gate.mark_idr_decoded();
                    self.consecutive_idr_failures = 0;
                }
                let ptr = out.as_ptr();
                let width = out.width;
                let height = out.height;
                self.last_output = Some(out);
                Ok(DecodeOutput::Frame(DecodedFrame {
                    texture: FrameTexture::CVPixelBuffer(ptr),
                    decode_done_ts: done_ts,
                    width,
                    height,
                }))
            }
            Err(failure) => {
                self.handle_decode_failure(failure, content_is_idr, false, started, Instant::now())
            }
        }
    }

    fn prepare_frame(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
        pipelined: bool,
    ) -> Result<PrepareOutcome> {
        match self.cfg.codec {
            Codec::H264 => self.prepare_h264(data, kind, deadline_ts, pipelined),
            Codec::Hevc => self.prepare_hevc(data, kind, deadline_ts, pipelined),
            Codec::Av1 => self.prepare_av1(data, kind, deadline_ts, pipelined),
        }
    }

    fn replace_session(
        &mut self,
        new_session: ffi::DecompressionSession,
        new_params: SessionParams,
        pipelined: bool,
    ) {
        if let Some(mut old) = self.session.take() {
            if pipelined {
                let mut old_chain_ok = self.gate.is_ok();
                for out in old.inner.drain_all_in_flight() {
                    match &out.result {
                        Ok(_) if out.content_is_idr => old_chain_ok = true,
                        Err(_) => old_chain_ok = false,
                        Ok(_) => {}
                    }
                    self.drained_outputs.push_back((out, old_chain_ok));
                }
            } else {
                let _ = old.inner.wait_and_clear();
                self.drained_outputs.clear();
            }
        }
        // 新会话 DPB 为空，须在其自身解出首张 IDR 后再恢复参考链门控。
        self.mark_chain_broken();
        self.session = Some(ActiveSession {
            inner: new_session,
            params: new_params,
        });
    }

    fn prepare_h264(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
        pipelined: bool,
    ) -> Result<PrepareOutcome> {
        if crate::h264::split_nals_into(data, &mut self.nals_scratch).is_none() {
            let reason = format!(
                "码流不是合法 Annex-B（配置声明 bitstream_format={}，{} 字节输入）",
                self.cfg.bitstream_format.as_str(),
                data.len()
            );
            return Ok(self.drop_invalid_frame(&reason));
        }

        let content_is_idr = self.nals_scratch.iter().any(|(t, _)| *t == 5);
        match (kind, content_is_idr) {
            (FrameKind::Idr, false) => {
                return Ok(
                    self.drop_invalid_frame("声明为 IDR 但码流不含 IDR slice（nal_unit_type 5）")
                );
            }
            (FrameKind::P, true) => {
                return Ok(
                    self.drop_invalid_frame("声明为 P 但码流含 IDR slice（nal_unit_type 5）")
                );
            }
            _ => {}
        }

        self.check_deadline_and_sync_clock(deadline_ts)?;

        let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
        if !chain_available && !content_is_idr {
            return Ok(PrepareOutcome::NeedKeyframe);
        }

        let (sps, pps) = crate::h264::parameter_sets_from_ranges(data, &self.nals_scratch);
        let cur = match self.session.as_ref().map(|s| &s.params) {
            Some(SessionParams::H264 { sps, pps }) => Some((sps.as_slice(), pps.as_slice())),
            _ => None,
        };
        let pending_rebuild: Option<(Vec<u8>, Vec<u8>)> =
            match resolve_h264_params_action(cur, sps, pps, content_is_idr) {
                ParamAction::Reuse => None,
                ParamAction::NeedInitialParams => return Ok(PrepareOutcome::NeedKeyframe),
                ParamAction::Reject(msg) => return Ok(self.drop_invalid_frame(msg)),
                ParamAction::Rebuild((new_sps, new_pps)) => {
                    if let Some((w, h)) = crate::h264::sps_dimensions(new_sps) {
                        if w > self.cfg.max_resolution.width || h > self.cfg.max_resolution.height {
                            let reason = format!(
                                "H.264 SPS 声明 {w}x{h} 超过解码上限 {}x{}",
                                self.cfg.max_resolution.width, self.cfg.max_resolution.height
                            );
                            return Ok(self.drop_invalid_frame(&reason));
                        }
                    }
                    if new_sps.len() > u16::MAX as usize || new_pps.len() > u16::MAX as usize {
                        return Ok(self.drop_invalid_frame("H.264 SPS/PPS 长度超过 u16::MAX"));
                    }
                    Some((new_sps.to_vec(), new_pps.to_vec()))
                }
            };

        // 先完成 Annex-B → AVCC 转换校验，确保全部可能失败步骤都在 replace_session 之前完成。
        if crate::h264::nals_ranges_to_avcc_into(
            data,
            &self.nals_scratch,
            &mut self.avcc_scratch.buf,
        )
        .is_none()
        {
            return Ok(self.drop_invalid_frame("H.264 帧不含任何 VCL slice NAL（无法解码出画面）"));
        }

        if let Some((sps_buf, pps_buf)) = pending_rebuild {
            let new_session = match ffi::DecompressionSession::new(
                &sps_buf,
                &pps_buf,
                self.cfg.max_resolution.width,
                self.cfg.max_resolution.height,
            ) {
                Ok(s) => s,
                Err(e) => return self.handle_session_create_error(e),
            };
            self.replace_session(
                new_session,
                SessionParams::H264 {
                    sps: sps_buf,
                    pps: pps_buf,
                },
                pipelined,
            );
        }

        Ok(PrepareOutcome::Ready { content_is_idr })
    }

    fn prepare_hevc(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
        pipelined: bool,
    ) -> Result<PrepareOutcome> {
        if crate::h265::split_nals_into(data, &mut self.nals_scratch).is_none() {
            let reason = format!(
                "HEVC 码流不是合法 Annex-B（配置声明 bitstream_format={}，{} 字节输入）",
                self.cfg.bitstream_format.as_str(),
                data.len()
            );
            return Ok(self.drop_invalid_frame(&reason));
        }

        let content_is_idr = self
            .nals_scratch
            .iter()
            .any(|(t, _)| crate::h265::is_irap_nal(*t));
        match (kind, content_is_idr) {
            (FrameKind::Idr, false) => {
                return Ok(self.drop_invalid_frame("声明为 IDR 但 HEVC 码流不含 IRAP/IDR slice"));
            }
            (FrameKind::P, true) => {
                return Ok(self.drop_invalid_frame("声明为 P 但 HEVC 码流含 IRAP/IDR slice"));
            }
            _ => {}
        }

        self.check_deadline_and_sync_clock(deadline_ts)?;

        let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
        if !chain_available && !content_is_idr {
            return Ok(PrepareOutcome::NeedKeyframe);
        }

        let params = crate::h265::parameter_sets_from_ranges(data, &self.nals_scratch);
        let cur = match self.session.as_ref().map(|s| &s.params) {
            Some(SessionParams::Hevc { vps, sps, pps }) => {
                Some((vps.as_slice(), sps.as_slice(), pps.as_slice()))
            }
            _ => None,
        };
        let pending_rebuild: Option<(Vec<u8>, Vec<u8>, Vec<u8>)> = match resolve_hevc_params_action(
            cur,
            params.vps,
            params.sps,
            params.pps,
            content_is_idr,
        ) {
            ParamAction::Reuse => None,
            ParamAction::NeedInitialParams => return Ok(PrepareOutcome::NeedKeyframe),
            ParamAction::Reject(msg) => return Ok(self.drop_invalid_frame(msg)),
            ParamAction::Rebuild((new_vps, new_sps, new_pps)) => {
                if new_vps.len() > u16::MAX as usize
                    || new_sps.len() > u16::MAX as usize
                    || new_pps.len() > u16::MAX as usize
                {
                    return Ok(self.drop_invalid_frame("HEVC VPS/SPS/PPS 长度超过 u16::MAX"));
                }
                Some((new_vps.to_vec(), new_sps.to_vec(), new_pps.to_vec()))
            }
        };

        // 先完成 Annex-B → HVCC 转换校验，确保 replace_session 为最终不可逆步骤。
        if crate::h265::nals_ranges_to_hvcc_into(
            data,
            &self.nals_scratch,
            &mut self.avcc_scratch.buf,
        )
        .is_none()
        {
            return Ok(self.drop_invalid_frame("HEVC 帧不含任何 VCL slice NAL（无法解码出画面）"));
        }

        if let Some((vps_buf, sps_buf, pps_buf)) = pending_rebuild {
            let new_session = match ffi::DecompressionSession::new_hevc(
                &vps_buf,
                &sps_buf,
                &pps_buf,
                self.cfg.max_resolution.width,
                self.cfg.max_resolution.height,
            ) {
                Ok(s) => s,
                Err(e) => return self.handle_session_create_error(e),
            };
            self.replace_session(
                new_session,
                SessionParams::Hevc {
                    vps: vps_buf,
                    sps: sps_buf,
                    pps: pps_buf,
                },
                pipelined,
            );
        }

        Ok(PrepareOutcome::Ready { content_is_idr })
    }

    fn prepare_av1(
        &mut self,
        data: &[u8],
        kind: FrameKind,
        deadline_ts: Timestamp,
        pipelined: bool,
    ) -> Result<PrepareOutcome> {
        if let Err(e) = crate::av1_obu::parse_obus_into(data, &mut self.obu_scratch) {
            let reason = format!(
                "AV1 OBU 码流非法（配置声明 bitstream_format={}，{} 字节输入）: {e}",
                self.cfg.bitstream_format.as_str(),
                data.len()
            );
            return Ok(self.drop_invalid_frame(&reason));
        }

        // 若本帧携带 OBU_SEQUENCE_HEADER，先行解析校验（以便准确读取 reduced_still_picture_header）。
        let parsed_seq = if let Some(seq_idx) = self
            .obu_scratch
            .iter()
            .position(|o| o.obu_type == crate::av1_obu::OBU_SEQUENCE_HEADER)
        {
            let payload = &data[self.obu_scratch[seq_idx].payload_range.clone()];
            match crate::av1_obu::parse_sequence_header(payload) {
                Ok(seq) => Some((seq, seq_idx)),
                Err(e) => return Ok(self.drop_invalid_frame(&e.to_string())),
            }
        } else {
            None
        };

        let cur_reduced_still = matches!(
            self.session.as_ref().map(|s| &s.params),
            Some(SessionParams::Av1 {
                reduced_still_picture_header: true,
                ..
            })
        );
        let reduced_still = parsed_seq
            .as_ref()
            .map(|(s, _)| s.reduced_still_picture_header)
            .unwrap_or(cur_reduced_still);

        let content_is_idr = match crate::av1_obu::classify_frame_is_keyframe(
            data,
            &self.obu_scratch,
            reduced_still,
        ) {
            Ok(v) => v,
            Err(e) => return Ok(self.drop_invalid_frame(&e.to_string())),
        };

        match (kind, content_is_idr) {
            (FrameKind::Idr, false) => {
                return Ok(self.drop_invalid_frame("声明为 IDR 但 AV1 码流不含 KEY_FRAME OBU"));
            }
            (FrameKind::P, true) => {
                return Ok(self.drop_invalid_frame("声明为 P 但 AV1 码流含 KEY_FRAME OBU"));
            }
            _ => {}
        }

        self.check_deadline_and_sync_clock(deadline_ts)?;

        let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
        if !chain_available && !content_is_idr {
            return Ok(PrepareOutcome::NeedKeyframe);
        }

        let pending_rebuild = if let Some((seq, seq_idx)) = parsed_seq {
            let av1c = match crate::av1_obu::build_av1c(&seq, data, &self.obu_scratch[seq_idx]) {
                Ok(v) => v,
                Err(e) => return Ok(self.drop_invalid_frame(&e.to_string())),
            };
            let same_as_active = match self.session.as_ref().map(|s| &s.params) {
                Some(SessionParams::Av1 { av1c: cur, .. }) => cur.as_slice() == av1c.as_slice(),
                _ => false,
            };
            if !content_is_idr {
                if !same_as_active {
                    return Ok(
                        self.drop_invalid_frame("AV1 非关键帧携带变更后的 OBU_SEQUENCE_HEADER")
                    );
                }
                None
            } else if !same_as_active {
                if seq.max_frame_width > self.cfg.max_resolution.width
                    || seq.max_frame_height > self.cfg.max_resolution.height
                {
                    let reason = format!(
                        "AV1 Sequence Header 声明 {}x{} 超过解码上限 {}x{}",
                        seq.max_frame_width,
                        seq.max_frame_height,
                        self.cfg.max_resolution.width,
                        self.cfg.max_resolution.height
                    );
                    return Ok(self.drop_invalid_frame(&reason));
                }
                Some((av1c, seq))
            } else {
                None
            }
        } else if self.session.is_none() {
            return Ok(PrepareOutcome::NeedKeyframe);
        } else {
            None
        };

        // 先按 VideoToolbox AV1 sample 契约剥离 TD/Padding 并校验，确保 replace_session 为最终步骤。
        if let Err(e) = crate::av1_obu::build_vt_sample_into(
            data,
            &self.obu_scratch,
            &mut self.avcc_scratch.buf,
        ) {
            return Ok(self.drop_invalid_frame(&e.to_string()));
        }

        if let Some((av1c, seq)) = pending_rebuild {
            let new_session = match ffi::DecompressionSession::new_av1(
                &av1c,
                seq.max_frame_width,
                seq.max_frame_height,
                self.cfg.max_resolution.width,
                self.cfg.max_resolution.height,
            ) {
                Ok(s) => s,
                Err(e) => return self.handle_session_create_error(e),
            };
            self.replace_session(
                new_session,
                SessionParams::Av1 {
                    av1c,
                    reduced_still_picture_header: seq.reduced_still_picture_header,
                },
                pipelined,
            );
        }

        Ok(PrepareOutcome::Ready { content_is_idr })
    }
}

#[cfg(test)]
#[path = "decoder_test_hooks.rs"]
mod test_hooks;
