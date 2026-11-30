//! RabbitControl 的 VideoToolbox 硬件解码后端（任务卡 T05，D1–D5 解码侧）。
//!
//! # 职责
//! 用 `VTDecompressionSession` 实现 [`rc_decode::Decoder`]（H.264），消费
//! `rc-encode-vt` 产出的 **Annex-B** 码流，交出零拷贝的
//! [`FrameTexture::CVPixelBuffer`](rc_capture::FrameTexture::CVPixelBuffer)。
//!
//! # Annex-B → AVCC（坑 #7）
//! VideoToolbox 的解码输入是 AVCC 风格（4 字节长度前缀 NAL + 参数集经
//! `CMVideoFormatDescription` 传递），而本项目管线统一消费 Annex-B
//!（编码侧在输出侧重排并在 `EncoderCaps::bitstream_format` 里声明）。
//! 解码端因此在入口做一次 Annex-B → AVCC 转换（纯逻辑在 [`h264`]，
//! 任何畸形输入在进 FFI 之前被拒绝）；[`VtDecoderConfig::bitstream_format`]
//! 必须与编码端声明一致，不匹配在构造期报错——两种封装不能混用。
//!
//! # 延迟红线（契约 D1–D5 的落点）
//! | 契约 | 落点 |
//! |---|---|
//! | D1（零拷贝） | 输出 `CVPixelBuffer` 句柄直通（回调里 retain，会话保活到下一次 decode）；生产路径不 LockBaseAddress、无 CPU 回读 |
//! | D3（低延迟） | `kVTDecompressionPropertyKey_RealTime = true` + 严格单帧在途（无解码器内部缓冲可观感） |
//! | D4（缺参考不 panic） | [`RefChainGate`] 纯状态机：首个 IDR 前 / 断链 → `DecodeOutput::NeedKeyframe`；任何解码错误后断链（低延迟优先于完整，恢复靠下一个 IDR） |
//! | D5（进一出一） | VT 回调异步 → 帧号邮箱（[`mailbox`]）同步收集：提交带帧号、等到**该帧**回调才返回，顺序由结构保证 |
//!
//! # 会话生命周期
//! 会话**惰性**建立：解码器构造不碰 FFI，首个携带 SPS/PPS 的 IDR 到达才
//! 从参数集构建格式描述并创建会话；之后 SPS 变化（分辨率切换）自动重建。
//!
//! # 时间注入
//! 与 [`rc_decode`] 的契约一致：内部维护逻辑时钟（上次被接受调用的完成
//! 时刻），预计完成时刻（时钟 + 估算耗时）超过 `deadline_ts` 时直接返回
//! [`Error::Timeout`](rc_types::Error::Timeout)（不阻塞、不改变内部状态）；
//! 实际等待的墙钟预算 = `deadline_ts − 逻辑时钟`，到点回调未到达同样超时
//!（迟到输出在下一次调用开头丢弃，且因跳帧而断链——恢复靠 IDR）。
//!
//! 非 macOS 目标上本 crate 编译为空壳（仅保留纯逻辑模块），保证 workspace
//! 在任何平台都能构建与测试。

#![deny(missing_docs)]
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
// 每个 unsafe 块必须有 // SAFETY: 注释 —— 只对 ffi 模块有实际约束。
#![deny(clippy::undocumented_unsafe_blocks)]

/// Annex-B 解析 / Annex-B → AVCC 转换 / SPS 尺寸解析（纯函数，跨平台可测）。
///
/// 调用方只有 macOS 的 `VtDecoder` / ffi 模块；非 macOS 空壳构建里它没有
/// 调用者但仍然编译 + 跑单测（保持纯逻辑在任何目标上可验证）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) mod h264;

/// HEVC Annex-B 解析 / Annex-B → HVCC 转换与参数集提取（纯函数，跨平台可测）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) mod h265;

/// AV1 OBU 解析 / Sequence Header 提取与 ISO BMFF `av1C` 构造（纯函数，跨平台可测）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) mod av1_obu;

/// 帧序邮箱：解码回调 → 等待线程的单帧结果收集（D5 顺序核心，纯 Rust）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) mod mailbox;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub(crate) mod ffi;

use rc_encode::{BitstreamFormat, Codec};
use rc_types::Resolution;

/// 预估单帧解码耗时（微秒）：deadline 预检用（与 rc-decode 假解码器的
/// 默认 3ms 一致，即任务卡的解码延迟预算）。
pub const ESTIMATED_DECODE_COST_US: u32 = 3_000;

/// 参考链状态机（D4）：是否持有可用的前序参考。
///
/// 语义与 `rc-decode` 假解码器一致：
/// - 初始即断裂（「入会后从未解出过 IDR」）——[`needs_keyframe`](rc_decode::Decoder::needs_keyframe)
///   起始为 `true`；
/// - 成功解出 IDR 重建链；断链后 P 帧一律 `NeedKeyframe`，直到下一个 IDR；
/// - 解码失败 / 超时跳帧都会断链（错误恢复统一走「请求关键帧」路径）。
///
/// 纯逻辑、无 FFI——D4 契约因此可以在无 GPU 的 CI 上直接断言。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct RefChainGate {
    chain_ok: bool,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
impl RefChainGate {
    /// 新建：链断裂（首个 IDR 之前）。
    pub(crate) fn new() -> Self {
        Self { chain_ok: false }
    }

    /// 链是否完整。
    pub(crate) fn is_ok(&self) -> bool {
        self.chain_ok
    }

    /// 成功解出一个 IDR：链重建。
    pub(crate) fn mark_idr_decoded(&mut self) {
        self.chain_ok = true;
    }

    /// 断链（丢帧 / 解码失败 / 超时跳帧）。
    pub(crate) fn break_chain(&mut self) {
        self.chain_ok = false;
    }
}

/// 动态探测当前 Apple 设备是否支持 AV1 硬件解码（`VTIsHardwareDecodeSupported('av01')`）。
///
/// - Apple Silicon M1/M2 及旧款设备返回 `false`；
/// - Apple Silicon M3/M4、iPhone 15 Pro (A17 Pro) 及更新支持 AV1 硬解的设备返回 `true`；
/// - 非 macOS/iOS 平台恒返回 `false`。
pub fn supports_hardware_av1_decode() -> bool {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        ffi::is_hardware_av1_decode_supported()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        false
    }
}

/// 解码器配置。
///
/// `bitstream_format` 必须与发送端 `EncoderCaps::bitstream_format` 的声明
/// 一致（H.264/HEVC 必须为 `AnnexB`，AV1 必须为 `Obu`，坑 #7）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VtDecoderConfig {
    /// 目标编解码器（支持 H.264、HEVC/H.265 与 AV1）。
    pub codec: Codec,
    /// 输入码流封装格式：
    /// - H.264 / HEVC **必须为 [`BitstreamFormat::AnnexB`]**（内部转 AVCC/HVCC 喂 VT）；
    /// - AV1 **必须为 [`BitstreamFormat::Obu`]**（内部解析 `OBU_SEQUENCE_HEADER` 构造 `av1C`）。
    ///
    /// 不匹配在构造期报错而不是运行期花屏。
    pub bitstream_format: BitstreamFormat,
    /// 接受的最大帧尺寸（SPS / Sequence Header 声明超限的码流在进 FFI 前被拒绝，恶意/损坏
    /// 码流防御）。默认 4096×4096，与编码侧 caps 的保守上限一致。
    pub max_resolution: Resolution,
}

impl Default for VtDecoderConfig {
    /// Annex-B 输入、H.264 默认编解码器、4096×4096 上限——与 rc-encode-vt 的 caps 声明对齐。
    fn default() -> Self {
        VtDecoderConfig {
            codec: Codec::H264,
            bitstream_format: BitstreamFormat::AnnexB,
            max_resolution: Resolution::new(4096, 4096),
        }
    }
}

impl VtDecoderConfig {
    /// 校验配置。非法项以 [`Error::InvalidConfig`](rc_types::Error::InvalidConfig)
    /// 返回，信息含字段与期望值。
    pub fn validate(&self) -> rc_types::Result<()> {
        match (self.codec, self.bitstream_format) {
            (Codec::H264 | Codec::Hevc, BitstreamFormat::AnnexB)
            | (Codec::Av1, BitstreamFormat::Obu) => {}
            (Codec::H264 | Codec::Hevc, other) => {
                return Err(rc_types::Error::InvalidConfig(format!(
                    "rc-decode-vt 只接受 Annex-B 输入（EncoderCaps::bitstream_format 必须为 annexb，当前 {}）；\
                     VideoToolbox 走 AVCC（长度前缀 + 格式描述），解码端在内部转换——两种封装不能混用（坑 #7）",
                    other.as_str()
                )));
            }
            (Codec::Av1, other) => {
                return Err(rc_types::Error::InvalidConfig(format!(
                    "rc-decode-vt AV1 解码只接受 OBU 输入（EncoderCaps::bitstream_format 必须为 obu，当前 {}）",
                    other.as_str()
                )));
            }
        }
        if self.max_resolution.width == 0 || self.max_resolution.height == 0 {
            return Err(rc_types::Error::InvalidConfig(
                "rc-decode-vt: max_resolution must be non-zero".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod platform {
    use super::{ffi, RefChainGate, VtDecoderConfig, ESTIMATED_DECODE_COST_US};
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

    /// VideoToolbox 硬件 H.264/HEVC 解码器（实现 [`Decoder`](rc_decode::Decoder)）。
    ///
    /// - 构造不碰 FFI：会话惰性建立（首个带 SPS/PPS 的 IDR），
    ///   [`VtDecoderConfig::validate`] 的失败在构造期暴露；
    /// - 输出 [`FrameTexture::CVPixelBuffer`] 零拷贝句柄（D1），存活期与
    ///   采集侧句柄语义对称：**下一次 `decode` / `recv_decoded` / 解码器销毁之前有效**，
    ///   渲染器要跨帧持有必须自行 retain；
    /// - 支持 2-deep 异步流水线解码（[`Decoder::submit_decode`] / [`Decoder::recv_decoded`]，
    ///   严格遵守铁律 1 `in_flight ≤ 2`）。
    pub struct VtDecoder {
        cfg: VtDecoderConfig,
        gate: RefChainGate,
        /// 惰性建立的解码会话；参数集变化时先构造新会话成功后再排空替换。
        session: Option<ffi::DecompressionSession>,
        /// 会话重建期间从旧会话排空保留的已完成输出（FIFO，容量 ≤ 2），附带该帧在旧会话上的
        /// 参考链健康态 `old_chain_ok`，确保每个已提交 token 均能由 `recv_decoded` 交付，
        /// 既不与上层失步，也不放行已断链的旧会话 P 帧（D4）。
        drained_outputs: VecDeque<(ffi::PipelinedDecodeOutput, bool)>,
        /// 上一帧交付给调用方的输出缓冲保活引用（下一次 `decode` / `recv_decoded` / 销毁前有效）。
        last_output: Option<ffi::OwnedDecodeOutput>,
        /// 当前会话对应的参数集键（H.264 为 SPS||PPS；HEVC 为 VPS||SPS||PPS；AV1 为 av1C，检测变化与分辨率切换）。
        session_params: Option<Vec<u8>>,
        /// 会话内单调帧号（邮箱匹配 + PTS 单调；提交前递增永不复用）。
        frame_id: u64,
        /// 逻辑时钟（微秒，与 `Timestamp` 同为 u32 域）：按非重叠墙钟解码区间推进。
        clock_us: u32,
        /// 上一次推进逻辑时钟的墙钟完成点，用于消除 2-deep 并行重叠双算与渲染等待污染。
        last_clock_advance: Option<Instant>,
        /// 可复用的 NAL 范围暂存区（避免每帧分配 `Vec<(u8, &[u8])>`）。
        nals_scratch: Vec<(u8, Range<usize>)>,
        /// 可复用的 AV1 OBU 范围暂存区（零拷贝切分 OBU 序列，不动 H.264/HEVC 热路径）。
        obu_scratch: Vec<crate::av1_obu::ObuRange>,
        /// 当前 AV1 会话 Sequence Header 的 `reduced_still_picture_header` 标志。
        av1_reduced_still_header: bool,
        /// 可复用的 AVCC/HVCC/AV1 sample 拼装暂存区（零拷贝移交 `CMBlockBuffer`）。
        avcc_scratch: Vec<u8>,
        /// 由 `CMBlockBufferCustomBlockSource::FreeBlock` 自动归还的 sample 缓冲池。
        avcc_pool: ffi::block_buf::AvccBufferPool,
        /// 连续 IDR 非丢帧回调错误计数：瞬态坏包/会话重置优先通过重建会话 + `NeedKeyframe` 恢复，
        /// 仅在连续达到上限后才上升为致命 `Error::Decoder`，避免单次瞬态异常杀死解码线程。
        consecutive_idr_callback_failures: u32,
    }

    impl fmt::Debug for VtDecoder {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            // session 是不透明 FFI 句柄，不展开（打印指针地址无诊断价值）。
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
        /// 真正的 VideoToolbox 会话在首个带 SPS/PPS 的 IDR 到达时建立；
        /// 建不了（如无可用解码器）在那一步报 [`Error::Decoder`]。
        pub fn new(cfg: VtDecoderConfig) -> Result<Self> {
            cfg.validate()?;
            Ok(VtDecoder {
                cfg,
                gate: RefChainGate::new(),
                session: None,
                drained_outputs: VecDeque::with_capacity(ffi::PIPELINED_MAX_IN_FLIGHT),
                last_output: None,
                session_params: None,
                frame_id: 0,
                clock_us: 0,
                last_clock_advance: None,
                nals_scratch: Vec::with_capacity(8),
                obu_scratch: Vec::new(),
                av1_reduced_still_header: false,
                avcc_scratch: Vec::new(),
                avcc_pool: ffi::block_buf::new_buffer_pool(),
                consecutive_idr_callback_failures: 0,
            })
        }

        /// 连续 IDR 回调错误上升为致命错误的阈值。
        const MAX_CONSECUTIVE_IDR_CALLBACK_FAILURES: u32 = 5;

        /// 统一处理异步/同步路径的解码失败结果（单源真值，避免两套分支语义漂移）：
        /// - `FrameDropped`：无论 IDR 还是 P 帧均属可恢复瞬态丢帧 → `break_chain()` + `Ok(NeedKeyframe)`；
        /// - `Callback`：P 帧直接 `NeedKeyframe`；IDR 前 N-1 次重置会话并 `NeedKeyframe`，连续失败达上限才上抛致命错；
        /// - `Timeout`：硬件看门狗/同步等待真超时 → `break_chain()` + `Err(Error::Timeout)`；
        /// - `Failed`：装帧/提交失败 → `break_chain()` + `Err(Error::Decoder)`。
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
                        self.gate.break_chain();
                        // 250ms 硬件看门狗超时：主动销毁可能卡死的解码会话，等待下一张带参数集 IDR 有界重建。
                        self.session = None;
                        self.session_params = None;
                    }
                    self.advance_clock_span(started, completed_at);
                    Err(Error::Timeout(elapsed))
                }
                ffi::DecodeFailure::FrameDropped(_) => {
                    if !from_drained {
                        self.gate.break_chain();
                    }
                    self.advance_clock_span(started, completed_at);
                    Ok(DecodeOutput::NeedKeyframe)
                }
                ffi::DecodeFailure::Callback(msg) => {
                    if !from_drained {
                        self.gate.break_chain();
                    }
                    self.advance_clock_span(started, completed_at);
                    if !content_is_idr || from_drained {
                        return Ok(DecodeOutput::NeedKeyframe);
                    }
                    self.consecutive_idr_callback_failures =
                        self.consecutive_idr_callback_failures.saturating_add(1);
                    if self.consecutive_idr_callback_failures
                        < Self::MAX_CONSECUTIVE_IDR_CALLBACK_FAILURES
                    {
                        // 瞬态 IDR 回调错误：主动丢弃可能卡死的会话，等待下一张带参数集的 IDR 原地重建。
                        self.session = None;
                        self.session_params = None;
                        Ok(DecodeOutput::NeedKeyframe)
                    } else {
                        Err(Error::Decoder(msg))
                    }
                }
                ffi::DecodeFailure::Failed(msg) => {
                    if !from_drained {
                        self.gate.break_chain();
                    }
                    Err(Error::Decoder(msg))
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

        #[cfg(test)]
        pub(crate) fn set_test_session_params(&mut self, key: Vec<u8>) {
            self.session_params = Some(key);
        }

        /// 当前活跃会话中是否存在尚未回调的 IDR（不计入旧销毁会话的 `drained_outputs`）。
        fn has_idr_in_flight(&self) -> bool {
            self.session
                .as_ref()
                .is_some_and(ffi::DecompressionSession::has_idr_in_flight)
        }

        /// 推进逻辑时钟（按实测墙钟耗时，饱和到 u32::MAX）并返回完成时刻。
        fn advance_clock(&mut self, elapsed: Duration) -> Timestamp {
            let us = u32::try_from(elapsed.as_micros()).unwrap_or(u32::MAX);
            self.clock_us = self.clock_us.saturating_add(us);
            Timestamp(self.clock_us)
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
            // 参考链断裂（且无在途 IDR 即将重建链）即需要关键帧。
            !self.gate.is_ok() && !self.has_idr_in_flight()
        }

        fn flush(&mut self) -> Result<()> {
            self.drained_outputs.clear();
            if let Some(session) = self.session.as_mut() {
                session.wait_and_clear();
            }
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
                    let Some(session) = self.session.as_mut() else {
                        return Ok(DecodeSubmitStatus::NeedKeyframe);
                    };
                    let submit_id = self
                        .frame_id
                        .checked_add(1)
                        .ok_or_else(|| Error::Decoder("会话帧号耗尽 u64".to_string()))?;
                    // 提交前即推进 frame_id，即使 VT 返回非零错误也绝不复用 submit_id（防邮箱碰撞）。
                    self.frame_id = submit_id;
                    let owned_avcc = std::mem::replace(
                        &mut self.avcc_scratch,
                        ffi::block_buf::take_scratch_buffer(&self.avcc_pool),
                    );
                    let max_budget_us = if content_is_idr { 100_000 } else { 25_000 };
                    let raw_budget_us = deadline_ts.0.saturating_sub(self.clock_us).max(1);
                    let budget = Duration::from_micros(u64::from(raw_budget_us.min(max_budget_us)));
                    if let Err(e) = session.submit_decode_frame(
                        owned_avcc,
                        &self.avcc_pool,
                        submit_id,
                        token,
                        content_is_idr,
                        budget,
                    ) {
                        // D4：提交失败导致该帧丢失，立即打断参考链并请求关键帧。
                        self.gate.break_chain();
                        return Err(Error::Decoder(e.to_string()));
                    }
                    Ok(DecodeSubmitStatus::Submitted)
                }
            }
        }

        fn recv_decoded(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<(u64, Result<DecodeOutput>)>> {
            let (item, drained_chain_ok) =
                if let Some((drained, old_chain_ok)) = self.drained_outputs.pop_front() {
                    (drained, Some(old_chain_ok))
                } else {
                    let Some(session) = self.session.as_mut() else {
                        return Ok(None);
                    };
                    let Some(item) = session.recv_decoded_frame(timeout) else {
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
                        self.gate.mark_idr_decoded();
                        self.consecutive_idr_callback_failures = 0;
                    } else if !self.gate.is_ok() {
                        // D4：当前会话前序在途帧已打断参考链，丢弃本在途 P 帧防花屏。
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
                    .map_or(0, ffi::DecompressionSession::in_flight_count)
        }
    }

    impl VtDecoder {
        fn finish_sync_decode(
            &mut self,
            content_is_idr: bool,
            deadline_ts: Timestamp,
        ) -> Result<DecodeOutput> {
            self.drained_outputs.clear();
            let Some(session) = self.session.as_mut() else {
                return Ok(DecodeOutput::NeedKeyframe);
            };
            let frame_id = self.frame_id;
            self.frame_id = frame_id
                .checked_add(1)
                .ok_or_else(|| Error::Decoder("会话帧号耗尽 u64".to_string()))?;
            let max_wait_us = if content_is_idr { 100_000 } else { 25_000 };
            let raw_wait_us = deadline_ts.0.saturating_sub(self.clock_us).max(1);
            let wait = Duration::from_micros(u64::from(raw_wait_us.min(max_wait_us)));
            let started = Instant::now();
            let owned_avcc = std::mem::replace(
                &mut self.avcc_scratch,
                ffi::block_buf::take_scratch_buffer(&self.avcc_pool),
            );
            match session.decode_frame(owned_avcc, &self.avcc_pool, frame_id, wait) {
                Ok(out) => {
                    let done_ts = self.advance_clock_span(started, Instant::now());
                    if content_is_idr {
                        self.gate.mark_idr_decoded();
                        self.consecutive_idr_callback_failures = 0;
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
                Err(failure) => self.handle_decode_failure(
                    failure,
                    content_is_idr,
                    false,
                    started,
                    Instant::now(),
                ),
            }
        }

        fn prepare_frame(
            &mut self,
            data: &[u8],
            kind: FrameKind,
            deadline_ts: Timestamp,
            pipelined: bool,
        ) -> Result<PrepareOutcome> {
            // 若调用方会话时间戳从高值回绕或被重置，归零逻辑时钟以防假超时。
            if deadline_ts.0 < self.clock_us
                && self.clock_us.wrapping_sub(deadline_ts.0) > u32::MAX / 2
            {
                self.clock_us = 0;
                self.last_clock_advance = None;
            }
            match self.cfg.codec {
                Codec::H264 => self.prepare_h264(data, kind, deadline_ts, pipelined),
                Codec::Hevc => self.prepare_hevc(data, kind, deadline_ts, pipelined),
                Codec::Av1 => self.prepare_av1(data, kind, deadline_ts, pipelined),
            }
        }

        fn replace_session(
            &mut self,
            new_session: ffi::DecompressionSession,
            new_params: Vec<u8>,
            pipelined: bool,
        ) {
            if let Some(mut old) = self.session.take() {
                if pipelined {
                    let mut old_chain_ok = self.gate.is_ok();
                    for out in old.drain_all_in_flight() {
                        match &out.result {
                            Ok(_) if out.content_is_idr => old_chain_ok = true,
                            Err(_) => old_chain_ok = false,
                            Ok(_) => {}
                        }
                        self.drained_outputs.push_back((out, old_chain_ok));
                    }
                } else {
                    old.wait_and_clear();
                    self.drained_outputs.clear();
                }
            }
            // 新会话 DPB 为空，须在其自身解出首张 IDR 后再恢复参考链门控。
            self.gate.break_chain();
            self.session = Some(new_session);
            self.session_params = Some(new_params);
        }

        fn prepare_h264(
            &mut self,
            data: &[u8],
            kind: FrameKind,
            deadline_ts: Timestamp,
            pipelined: bool,
        ) -> Result<PrepareOutcome> {
            crate::h264::split_nals_into(data, &mut self.nals_scratch).ok_or_else(|| {
                Error::InvalidFrame(format!(
                    "rc-decode-vt: 码流不是合法 Annex-B（配置声明 bitstream_format={}）：{} 字节输入",
                    self.cfg.bitstream_format.as_str(),
                    data.len()
                ))
            })?;

            let content_is_idr = self.nals_scratch.iter().any(|(t, _)| *t == 5);
            match (kind, content_is_idr) {
                (FrameKind::Idr, false) => {
                    return Err(Error::InvalidFrame(
                        "声明为 IDR 但码流不含 IDR slice（nal_unit_type 5）".to_string(),
                    ))
                }
                (FrameKind::P, true) => {
                    return Err(Error::InvalidFrame(
                        "声明为 P 但码流含 IDR slice（nal_unit_type 5）".to_string(),
                    ))
                }
                _ => {}
            }

            let est_done_us = self.clock_us.saturating_add(ESTIMATED_DECODE_COST_US);
            if est_done_us > deadline_ts.0 {
                return Err(Error::Timeout(Duration::from_micros(u64::from(
                    est_done_us - deadline_ts.0,
                ))));
            }

            let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
            if !chain_available && !content_is_idr {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            let pending_rebuild = if content_is_idr {
                let (sps, pps) = crate::h264::parameter_sets_from_ranges(data, &self.nals_scratch);
                match (sps, pps) {
                    (Some(sps), Some(pps)) => {
                        let needs_rebuild = match self.session_params.as_deref() {
                            Some(cur) => !crate::h264::params_key_matches(cur, sps, pps),
                            None => true,
                        };
                        if needs_rebuild {
                            if let Some((w, h)) = crate::h264::sps_dimensions(sps) {
                                if w > self.cfg.max_resolution.width
                                    || h > self.cfg.max_resolution.height
                                {
                                    return Err(Error::InvalidFrame(format!(
                                        "SPS 声明 {w}x{h} 超过解码上限 {}x{}",
                                        self.cfg.max_resolution.width,
                                        self.cfg.max_resolution.height
                                    )));
                                }
                            }
                            let key = crate::h264::build_params_key(sps, pps).ok_or_else(|| {
                                Error::InvalidFrame("H.264 SPS/PPS 长度超过 u16::MAX".to_string())
                            })?;
                            Some((sps, pps, key))
                        } else {
                            None
                        }
                    }
                    _ if self.session.is_none() => return Ok(PrepareOutcome::NeedKeyframe),
                    _ => None,
                }
            } else {
                None
            };

            if pending_rebuild.is_none() && self.session.is_none() {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            // 先完成 Annex-B → AVCC 转换校验，确保全部可能失败步骤都在 replace_session 之前完成。
            if crate::h264::nals_ranges_to_avcc_into(
                data,
                &self.nals_scratch,
                &mut self.avcc_scratch,
            )
            .is_none()
            {
                return Err(Error::InvalidFrame(
                    "帧不含任何 slice NAL（无法解码出画面）".to_string(),
                ));
            }

            if let Some((sps, pps, key)) = pending_rebuild {
                let new_session =
                    ffi::DecompressionSession::new(sps, pps).map_err(Error::Decoder)?;
                self.replace_session(new_session, key, pipelined);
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
            crate::h265::split_nals_into(data, &mut self.nals_scratch).ok_or_else(|| {
                Error::InvalidFrame(format!(
                    "rc-decode-vt: HEVC 码流不是合法 Annex-B（配置声明 bitstream_format={}）：{} 字节输入",
                    self.cfg.bitstream_format.as_str(),
                    data.len()
                ))
            })?;

            let content_is_idr = self
                .nals_scratch
                .iter()
                .any(|(t, _)| crate::h265::is_irap_nal(*t));
            match (kind, content_is_idr) {
                (FrameKind::Idr, false) => {
                    return Err(Error::InvalidFrame(
                        "声明为 IDR 但 HEVC 码流不含 IRAP/IDR slice".to_string(),
                    ))
                }
                (FrameKind::P, true) => {
                    return Err(Error::InvalidFrame(
                        "声明为 P 但 HEVC 码流含 IRAP/IDR slice".to_string(),
                    ))
                }
                _ => {}
            }

            let est_done_us = self.clock_us.saturating_add(ESTIMATED_DECODE_COST_US);
            if est_done_us > deadline_ts.0 {
                return Err(Error::Timeout(Duration::from_micros(u64::from(
                    est_done_us - deadline_ts.0,
                ))));
            }

            let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
            if !chain_available && !content_is_idr {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            let pending_rebuild = if content_is_idr {
                let params = crate::h265::parameter_sets_from_ranges(data, &self.nals_scratch);
                match (params.vps, params.sps, params.pps) {
                    (Some(vps), Some(sps), Some(pps)) => {
                        let needs_rebuild = match self.session_params.as_deref() {
                            Some(cur) => !crate::h265::params_key_matches(cur, vps, sps, pps),
                            None => true,
                        };
                        if needs_rebuild {
                            let vps_len = u16::try_from(vps.len()).map_err(|_| {
                                Error::InvalidFrame("HEVC VPS 长度超过 u16::MAX".to_string())
                            })?;
                            let sps_len = u16::try_from(sps.len()).map_err(|_| {
                                Error::InvalidFrame("HEVC SPS 长度超过 u16::MAX".to_string())
                            })?;
                            let pps_len = u16::try_from(pps.len()).map_err(|_| {
                                Error::InvalidFrame("HEVC PPS 长度超过 u16::MAX".to_string())
                            })?;
                            Some((vps, sps, pps, vps_len, sps_len, pps_len))
                        } else {
                            None
                        }
                    }
                    _ if self.session.is_none() => return Ok(PrepareOutcome::NeedKeyframe),
                    _ => None,
                }
            } else {
                None
            };

            if pending_rebuild.is_none() && self.session.is_none() {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            // 先完成 Annex-B → HVCC 转换校验，确保 replace_session 为最终不可逆步骤。
            if crate::h265::nals_ranges_to_hvcc_into(
                data,
                &self.nals_scratch,
                &mut self.avcc_scratch,
            )
            .is_none()
            {
                return Err(Error::InvalidFrame(
                    "HEVC 帧不含任何 slice NAL（无法解码出画面）".to_string(),
                ));
            }

            if let Some((vps, sps, pps, vps_len, sps_len, pps_len)) = pending_rebuild {
                let new_session = ffi::DecompressionSession::new_hevc(
                    vps,
                    sps,
                    pps,
                    self.cfg.max_resolution.width,
                    self.cfg.max_resolution.height,
                )
                .map_err(|e| match e {
                    Ok(dec_err) => Error::Decoder(dec_err),
                    Err(frame_err) => Error::InvalidFrame(frame_err),
                })?;
                let mut key = Vec::with_capacity(vps.len() + sps.len() + pps.len() + 6);
                key.extend_from_slice(&vps_len.to_be_bytes());
                key.extend_from_slice(vps);
                key.extend_from_slice(&sps_len.to_be_bytes());
                key.extend_from_slice(sps);
                key.extend_from_slice(&pps_len.to_be_bytes());
                key.extend_from_slice(pps);
                self.replace_session(new_session, key, pipelined);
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
            crate::av1_obu::parse_obus_into(data, &mut self.obu_scratch).map_err(|e| {
                Error::InvalidFrame(format!(
                    "rc-decode-vt: AV1 OBU 码流非法（配置声明 bitstream_format={}，{} 字节输入）: {e}",
                    self.cfg.bitstream_format.as_str(),
                    data.len()
                ))
            })?;

            // 若本帧携带 OBU_SEQUENCE_HEADER，先行解析校验（以便准确读取 reduced_still_picture_header）。
            let parsed_seq = if let Some(seq_idx) = self
                .obu_scratch
                .iter()
                .position(|o| o.obu_type == crate::av1_obu::OBU_SEQUENCE_HEADER)
            {
                let payload = &data[self.obu_scratch[seq_idx].payload_range.clone()];
                let seq = crate::av1_obu::parse_sequence_header(payload)
                    .map_err(|e| Error::InvalidFrame(e.to_string()))?;
                Some((seq, seq_idx))
            } else {
                None
            };

            let reduced_still = parsed_seq
                .as_ref()
                .map(|(s, _)| s.reduced_still_picture_header)
                .unwrap_or(self.av1_reduced_still_header);
            let content_is_idr =
                crate::av1_obu::classify_frame_is_keyframe(data, &self.obu_scratch, reduced_still)
                    .map_err(|e| Error::InvalidFrame(e.to_string()))?;

            match (kind, content_is_idr) {
                (FrameKind::Idr, false) => {
                    return Err(Error::InvalidFrame(
                        "声明为 IDR 但 AV1 码流不含 KEY_FRAME OBU".to_string(),
                    ))
                }
                (FrameKind::P, true) => {
                    return Err(Error::InvalidFrame(
                        "声明为 P 但 AV1 码流含 KEY_FRAME OBU".to_string(),
                    ))
                }
                _ => {}
            }

            let est_done_us = self.clock_us.saturating_add(ESTIMATED_DECODE_COST_US);
            if est_done_us > deadline_ts.0 {
                return Err(Error::Timeout(Duration::from_micros(u64::from(
                    est_done_us - deadline_ts.0,
                ))));
            }

            let chain_available = self.gate.is_ok() || (pipelined && self.has_idr_in_flight());
            if !chain_available && !content_is_idr {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            let pending_rebuild = if content_is_idr {
                match parsed_seq {
                    Some((seq, seq_idx)) => {
                        let av1c =
                            crate::av1_obu::build_av1c(&seq, data, &self.obu_scratch[seq_idx])
                                .map_err(|e| Error::InvalidFrame(e.to_string()))?;
                        let needs_rebuild = match self.session_params.as_deref() {
                            Some(cur) => cur != av1c.as_slice() || self.session.is_none(),
                            None => true,
                        };
                        if needs_rebuild {
                            if seq.max_frame_width > self.cfg.max_resolution.width
                                || seq.max_frame_height > self.cfg.max_resolution.height
                            {
                                return Err(Error::InvalidFrame(format!(
                                    "AV1 Sequence Header 声明 {}x{} 超过解码上限 {}x{}",
                                    seq.max_frame_width,
                                    seq.max_frame_height,
                                    self.cfg.max_resolution.width,
                                    self.cfg.max_resolution.height
                                )));
                            }
                            Some((av1c, seq))
                        } else {
                            None
                        }
                    }
                    None if self.session.is_none() => return Ok(PrepareOutcome::NeedKeyframe),
                    None => None,
                }
            } else {
                None
            };

            if pending_rebuild.is_none() && self.session.is_none() {
                return Ok(PrepareOutcome::NeedKeyframe);
            }

            // 先按 VideoToolbox AV1 sample 契约剥离 TD/Padding 并校验，确保 replace_session 为最终步骤。
            crate::av1_obu::build_vt_sample_into(data, &self.obu_scratch, &mut self.avcc_scratch)
                .map_err(|e| Error::InvalidFrame(e.to_string()))?;

            if let Some((av1c, seq)) = pending_rebuild {
                let new_session = ffi::DecompressionSession::new_av1(
                    &av1c,
                    seq.max_frame_width,
                    seq.max_frame_height,
                    self.cfg.max_resolution.width,
                    self.cfg.max_resolution.height,
                )
                .map_err(|e| match e {
                    Ok(dec_err) => Error::Decoder(dec_err),
                    Err(frame_err) => Error::InvalidFrame(frame_err),
                })?;
                self.av1_reduced_still_header = seq.reduced_still_picture_header;
                self.replace_session(new_session, av1c, pipelined);
            }

            Ok(PrepareOutcome::Ready { content_is_idr })
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use platform::VtDecoder;

/// 工厂：按配置创建 VideoToolbox 解码器（[`VtDecoder::new`] 的别名入口）。
///
/// ```no_run
/// # #[cfg(any(target_os = "macos", target_os = "ios"))]
/// # fn main() -> rc_types::Result<()> {
/// use rc_decode::Decoder as _;
/// let mut dec = rc_decode_vt::new_decoder(rc_decode_vt::VtDecoderConfig::default())?;
/// assert!(dec.needs_keyframe(), "首个 IDR 之前必然缺关键帧");
/// # Ok(())
/// # }
/// # #[cfg(not(any(target_os = "macos", target_os = "ios")))]
/// # fn main() {}
/// ```
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn new_decoder(config: VtDecoderConfig) -> rc_types::Result<VtDecoder> {
    VtDecoder::new(config)
}

#[cfg(test)]
mod tests;
