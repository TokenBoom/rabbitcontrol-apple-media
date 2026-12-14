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

/// 参数集变更与单边/非关键帧参数集判定（纯函数，跨平台可测）。
#[cfg_attr(not(any(target_os = "macos", target_os = "ios")), allow(dead_code))]
pub(crate) mod params;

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

/// 动态探测当前 Apple 设备是否支持指定编解码器的硬件解码（`VTIsHardwareDecodeSupported`）。
///
/// - 覆盖 H.264（`'avc1'`）、HEVC（`'hvc1'`）与 AV1（`'av01'`）；
/// - 非 macOS/iOS 平台恒返回 `false`。
pub fn supports_hardware_decode(codec: Codec) -> bool {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        ffi::is_hardware_decode_supported(codec)
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        let _ = codec;
        false
    }
}

/// 动态探测当前 Apple 设备是否支持 AV1 硬件解码（`VTIsHardwareDecodeSupported('av01')`）。
///
/// - Apple Silicon M1/M2 及旧款设备返回 `false`；
/// - Apple Silicon M3/M4、iPhone 15 Pro (A17 Pro) 及更新支持 AV1 硬解的设备返回 `true`；
/// - 非 macOS/iOS 平台恒返回 `false`。
pub fn supports_hardware_av1_decode() -> bool {
    supports_hardware_decode(Codec::Av1)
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
mod decoder;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub use decoder::VtDecoder;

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
