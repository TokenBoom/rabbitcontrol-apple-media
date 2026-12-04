//! iOS PCM16 流式输出。网络线程投递到有界缓冲，AudioQueue 按硬件时钟持续取样。
//! 输出在短暂缺帧时填零，积累足够的数据后原地恢复，播放回调不分配内存或等待锁。

#![allow(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![deny(missing_docs)]

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rc_audio::codec::FRAME_DURATION_MS;
use rc_audio::{AudioPlayer, PcmFrame};

mod buffer;
use buffer::PcmBuffer;

/// CoreAudio 持有三个 20ms 硬件缓冲。
const BUFFER_COUNT: usize = 3;

/// 允许的最低音频采样率（8 kHz）。
const MIN_AUDIO_SAMPLE_RATE: u32 = 8_000;

/// 允许的最高音频采样率（192 kHz）。
const MAX_AUDIO_SAMPLE_RATE: u32 = 192_000;

/// CoreAudio `kAudioFormatLinearPCM` (`'lpcm'`)。
const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");

/// CoreAudio `kLinearPCMFormatFlagIsSignedInteger`。
const K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER: u32 = 1 << 2;

/// CoreAudio `kLinearPCMFormatFlagIsPacked`。
const K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;

/// AudioQueue `kAudioQueueParam_Volume`。
const K_AUDIO_QUEUE_PARAM_VOLUME: u32 = 1;

mod raw {
    use std::ffi::c_void;

    pub type OSStatus = i32;
    pub type AudioQueueRef = *mut c_void;
    pub type AudioQueueBufferRef = *mut AudioQueueBuffer;
    pub type AudioQueueParameterID = u32;
    pub type AudioQueueParameterValue = f32;

    pub type AudioQueueOutputCallback = unsafe extern "C" fn(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buffer: AudioQueueBufferRef,
    );

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub struct AudioStreamBasicDescription {
        pub m_sample_rate: f64,
        pub m_format_id: u32,
        pub m_format_flags: u32,
        pub m_bytes_per_packet: u32,
        pub m_frames_per_packet: u32,
        pub m_bytes_per_frame: u32,
        pub m_channels_per_frame: u32,
        pub m_bits_per_channel: u32,
        pub m_reserved: u32,
    }

    #[repr(C)]
    pub struct AudioQueueBuffer {
        pub m_audio_data_bytes_capacity: u32,
        pub m_audio_data: *mut c_void,
        pub m_audio_data_byte_size: u32,
        pub m_user_data: *mut c_void,
        pub m_packet_description_capacity: u32,
        pub m_packet_descriptions: *mut c_void,
        pub m_packet_description_count: u32,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    extern "C" {
        pub fn AudioQueueNewOutput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueOutputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: *mut c_void,
            in_callback_run_loop_mode: *const c_void,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;

        pub fn AudioQueueAllocateBuffer(
            in_aq: AudioQueueRef,
            in_buffer_byte_size: u32,
            out_buffer: *mut AudioQueueBufferRef,
        ) -> OSStatus;

        pub fn AudioQueueEnqueueBuffer(
            in_aq: AudioQueueRef,
            in_buffer: AudioQueueBufferRef,
            in_num_packet_descs: u32,
            in_packet_descs: *const c_void,
        ) -> OSStatus;

        pub fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;

        #[cfg(test)]
        pub fn AudioQueuePause(in_aq: AudioQueueRef) -> OSStatus;

        pub fn AudioQueueSetProperty(
            in_aq: AudioQueueRef,
            id: u32,
            data: *const c_void,
            size: u32,
        ) -> OSStatus;
        pub fn AudioQueueGetProperty(
            in_aq: AudioQueueRef,
            id: u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> OSStatus;

        pub fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;

        pub fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;

        pub fn AudioQueueSetParameter(
            in_aq: AudioQueueRef,
            in_param_id: AudioQueueParameterID,
            in_value: AudioQueueParameterValue,
        ) -> OSStatus;
    }
}

struct PlaybackShared {
    pcm: PcmBuffer,
    completions: AtomicU64,
    disposed: AtomicBool,
    enqueue_failed: AtomicBool,
    strong_blocks: AtomicU64,
    generation: u64,
}

/// Fill and resubmit a queue-owned buffer. Only the initial priming and then the
/// serial output callback consume PCM. No callback can run before AudioQueueStart.
unsafe fn refill(
    shared: &PlaybackShared,
    queue: raw::AudioQueueRef,
    buf: raw::AudioQueueBufferRef,
) -> i32 {
    // SAFETY: the caller owns this allocated buffer until it is enqueued.
    let buf_ref = unsafe { &mut *buf };
    let samples = buf_ref.m_audio_data_bytes_capacity as usize / std::mem::size_of::<i16>();
    // SAFETY: AudioQueueAllocateBuffer allocated this aligned PCM16 storage with the reported capacity.
    let dest =
        unsafe { std::slice::from_raw_parts_mut(buf_ref.m_audio_data.cast::<i16>(), samples) };
    if shared.pcm.render(dest) {
        UNDERRUNS.fetch_add(1, Ordering::Relaxed);
    }
    let peak = dest.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    if peak > 512 {
        shared.strong_blocks.fetch_add(1, Ordering::Relaxed);
    }
    if peak > 16 {
        OUTPUT_WITH_SIGNAL.fetch_add(1, Ordering::Relaxed);
    }
    buf_ref.m_audio_data_byte_size = buf_ref.m_audio_data_bytes_capacity;
    // SAFETY: this buffer belongs to the live queue and linear PCM uses no packet descriptions.
    unsafe { raw::AudioQueueEnqueueBuffer(queue, buf, 0, ptr::null()) }
}

unsafe extern "C" fn audio_queue_output_callback(
    user: *mut c_void,
    queue: raw::AudioQueueRef,
    buf: raw::AudioQueueBufferRef,
) {
    if user.is_null() || buf.is_null() {
        return;
    }
    // SAFETY: the Arc is retained until AudioQueueDispose completes synchronously.
    let shared = unsafe { &*user.cast::<PlaybackShared>() };
    if shared.disposed.load(Ordering::Acquire)
        || shared.generation != OUTPUT_GENERATION.load(Ordering::Acquire)
    {
        return;
    }
    shared.completions.fetch_add(1, Ordering::Relaxed);
    OUTPUT_RETURNS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: AudioQueue returned this buffer for another cycle.
    if unsafe { refill(shared, queue, buf) } != 0 {
        shared.enqueue_failed.store(true, Ordering::Release);
    }
}

/// The digital meter must have reported live output before a flat reading can indicate a stall.
#[derive(Default)]
struct MeterHealth {
    seen_signal: bool,
    flat_since: Option<Instant>,
}

impl MeterHealth {
    fn stalled(&mut self, now: Instant, output_peak: f32, strong_blocks: u64) -> bool {
        if output_peak > 0.001 {
            self.seen_signal = true;
            self.flat_since = None;
        } else if self.seen_signal && strong_blocks >= 2 {
            let since = self.flat_since.get_or_insert(now);
            return now.duration_since(*since) > Duration::from_millis(1400);
        } else {
            self.flat_since = None;
        }
        false
    }
}

/// 基于 Apple `AudioQueue` 的实时 PCM16 音频播放器。
pub(crate) struct AppleAudioPlayer {
    queue: raw::AudioQueueRef,
    buffers: [raw::AudioQueueBufferRef; BUFFER_COUNT],
    block_samples: usize,
    next_meter: Instant,
    last_strong_blocks: u64,
    meter_health: MeterHealth,
    sample_rate: u32,
    channels: u8,
    muted: bool,
    started: bool,
    disposed: bool,
    shared: Arc<PlaybackShared>,
    /// 传给 `AudioQueueNewOutput` 的裸 `Arc` 指针，必须在 `AudioQueueDispose` 返回后释放。
    user_data_ptr: *const PlaybackShared,
}

// SAFETY: `AppleAudioPlayer` 拥有唯一的 `AudioQueueRef` 与缓冲指针所有权；
// 所有外部操作均经由 `&mut self` 串行调用，回调线程仅通过无锁 `Arc<PlaybackShared>`
// 同步空闲位掩码，`Drop` 在最终持有线程同步停止并销毁队列。
unsafe impl Send for AppleAudioPlayer {}

impl AppleAudioPlayer {
    /// 创建并初始化 Apple `AudioQueue` 输出队列与 3 × 20ms 缓冲池。
    pub(crate) fn new(sample_rate: u32, channels: u8) -> Result<Self, String> {
        if !(MIN_AUDIO_SAMPLE_RATE..=MAX_AUDIO_SAMPLE_RATE).contains(&sample_rate) {
            return Err(format!(
                "invalid audio sample_rate: {sample_rate} (expected {MIN_AUDIO_SAMPLE_RATE}..={MAX_AUDIO_SAMPLE_RATE})"
            ));
        }
        if channels != 1 && channels != 2 {
            return Err(format!(
                "unsupported audio channels: {channels} (expected 1 or 2)"
            ));
        }

        let bytes_per_sample = std::mem::size_of::<i16>() as u32;
        let bytes_per_frame = bytes_per_sample * u32::from(channels);
        let asbd = raw::AudioStreamBasicDescription {
            m_sample_rate: f64::from(sample_rate),
            m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            m_format_flags: K_LINEAR_PCM_FORMAT_FLAG_IS_SIGNED_INTEGER
                | K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED,
            m_bytes_per_packet: bytes_per_frame,
            m_frames_per_packet: 1,
            m_bytes_per_frame: bytes_per_frame,
            m_channels_per_frame: u32::from(channels),
            m_bits_per_channel: 16,
            m_reserved: 0,
        };

        let frames_20ms =
            ((u64::from(sample_rate) * u64::from(FRAME_DURATION_MS)) / 1000).max(1) as usize;
        let buffer_capacity_bytes = frames_20ms * bytes_per_frame as usize;
        let buffer_capacity_u32 = u32::try_from(buffer_capacity_bytes)
            .map_err(|_| "audio buffer capacity exceeds u32".to_string())?;

        let block_samples = frames_20ms * usize::from(channels);
        let shared = Arc::new(PlaybackShared {
            pcm: PcmBuffer::new(block_samples),
            completions: AtomicU64::new(0),
            disposed: AtomicBool::new(false),
            enqueue_failed: AtomicBool::new(false),
            strong_blocks: AtomicU64::new(0),
            generation: OUTPUT_GENERATION.load(Ordering::Acquire),
        });
        let user_data_ptr = Arc::into_raw(Arc::clone(&shared));

        let mut queue: raw::AudioQueueRef = ptr::null_mut();
        // SAFETY: `asbd` 指向有效的 `AudioStreamBasicDescription`；`user_data_ptr` 是有效
        // 存活的 `Arc` 裸指针；`in_callback_run_loop` 传 null 使 AudioQueue 使用内部回调线程；
        // `out_aq` 指向有效的栈输出变量。
        let status = unsafe {
            raw::AudioQueueNewOutput(
                &asbd,
                audio_queue_output_callback,
                user_data_ptr as *mut c_void,
                ptr::null_mut(),
                ptr::null(),
                0,
                &mut queue,
            )
        };
        if status != 0 || queue.is_null() {
            // SAFETY: `AudioQueueNewOutput` 失败，不会有回调触发，立刻回收 `Arc` 裸指针。
            unsafe {
                drop(Arc::from_raw(user_data_ptr));
            }
            return Err(format!("AudioQueueNewOutput failed: OSStatus={status}"));
        }

        let mut buffers: [raw::AudioQueueBufferRef; BUFFER_COUNT] = [ptr::null_mut(); BUFFER_COUNT];
        for slot in &mut buffers {
            let mut buf: raw::AudioQueueBufferRef = ptr::null_mut();
            // SAFETY: `queue` 是刚创建的有效 AudioQueueRef，`out_buffer` 指向栈变量。
            let alloc_status =
                unsafe { raw::AudioQueueAllocateBuffer(queue, buffer_capacity_u32, &mut buf) };
            if alloc_status != 0 || buf.is_null() {
                // SAFETY: 销毁队列并释放其名下所有已分配缓冲；`in_immediate = 1` 同步完成，
                // 随后安全回收 `user_data_ptr`。
                unsafe {
                    let _ = raw::AudioQueueDispose(queue, 1);
                    drop(Arc::from_raw(user_data_ptr));
                }
                return Err(format!(
                    "AudioQueueAllocateBuffer failed: OSStatus={alloc_status}"
                ));
            }
            *slot = buf;
        }

        let meter_enabled = 1u32;
        // SAFETY: the property accepts one UInt32. Unsupported meters do not affect playback.
        unsafe {
            raw::AudioQueueSetProperty(
                queue,
                u32::from_be_bytes(*b"aqme"),
                ptr::from_ref(&meter_enabled).cast(),
                4,
            );
        }

        Ok(Self {
            queue,
            buffers,
            block_samples,
            next_meter: Instant::now(),
            last_strong_blocks: 0,
            meter_health: MeterHealth::default(),
            sample_rate,
            channels,
            muted: false,
            started: false,
            disposed: false,
            shared,
            user_data_ptr,
        })
    }

    /// 同步停止并释放底层 AudioQueue（幂等，可由 `stop()` 或 `Drop` 调用）。
    fn dispose_inner(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.shared.disposed.store(true, Ordering::Release);
        if !self.queue.is_null() {
            // SAFETY: `self.queue` 有效且只释放一次。`in_immediate = 1` 同步停止并销毁
            // 队列及其所有缓冲，AudioToolbox 保证 `AudioQueueDispose` 返回后不再调用任何回调。
            unsafe {
                let _ = raw::AudioQueueStop(self.queue, 1);
                let _ = raw::AudioQueueDispose(self.queue, 1);
            }
            self.queue = ptr::null_mut();
        }
        if !self.user_data_ptr.is_null() {
            // SAFETY: `AudioQueueDispose(q, 1)` 已同步返回，不会再有回调访问 `user_data_ptr`，
            // 因此可安全回收构造时 `Arc::into_raw` 产生的强引用。
            unsafe {
                drop(Arc::from_raw(self.user_data_ptr));
            }
            self.user_data_ptr = ptr::null();
        }
        self.buffers = [ptr::null_mut(); BUFFER_COUNT];
    }

    fn sample_meter(&mut self, now: Instant) -> Result<(), String> {
        if now < self.next_meter {
            return Ok(());
        }
        self.next_meter = now + Duration::from_millis(200);
        // CoreAudio supplies two floats (average, peak) per channel, up to stereo.
        let mut levels = [0f32; 4];
        let mut size = u32::from(self.channels) * 8;
        // SAFETY: levels has space for both channels; size is bounded by the validated format.
        let status = unsafe {
            raw::AudioQueueGetProperty(
                self.queue,
                u32::from_be_bytes(*b"aqmv"),
                levels.as_mut_ptr().cast(),
                &mut size,
            )
        };
        let strong = self.shared.strong_blocks.load(Ordering::Relaxed);
        let new_strong = strong.wrapping_sub(self.last_strong_blocks);
        self.last_strong_blocks = strong;
        if status == 0 {
            METER_READS.fetch_add(1, Ordering::Relaxed);
            let peak = levels[1].max(levels[3]);
            if peak > 0.001 {
                METER_WITH_SIGNAL.fetch_add(1, Ordering::Relaxed);
            }
            if self.meter_health.stalled(now, peak, new_strong) {
                return Err(
                    "sustained PCM reached the queue but its output meter went silent".into(),
                );
            }
        }
        Ok(())
    }
}

impl AudioPlayer for AppleAudioPlayer {
    fn push_frame(&mut self, frame: &PcmFrame) -> Result<(), String> {
        if self.disposed {
            return Err("audio player has been stopped".into());
        }
        if frame.sample_rate != self.sample_rate
            || frame.channels != self.channels
            || frame.samples.len() % usize::from(self.channels) != 0
        {
            return Err("audio frame format mismatch".into());
        }
        if self.shared.enqueue_failed.load(Ordering::Acquire) {
            return Err("audio output callback could not requeue buffer".into());
        }
        if self.muted || frame.samples.is_empty() {
            return Ok(());
        }
        for chunk in frame.samples.chunks(self.block_samples) {
            if !self.shared.pcm.push(chunk) {
                DROPPED_SAMPLES.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
        }
        if !self.started && self.shared.pcm.available() >= self.block_samples * (BUFFER_COUNT + 2) {
            for &buf in &self.buffers {
                // SAFETY: the queue has not started; all buffers are owned exclusively here.
                let status = unsafe { refill(&self.shared, self.queue, buf) };
                if status != 0 {
                    return Err(format!("AudioQueue priming failed: {status}"));
                }
            }
            // SAFETY: the queue owns primed buffers and is started only once.
            let status = unsafe { raw::AudioQueueStart(self.queue, ptr::null()) };
            if status != 0 {
                return Err(format!("AudioQueueStart failed: {status}"));
            }
            self.started = true;
        }
        if self.started {
            self.sample_meter(Instant::now())?;
        }
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if !self.disposed && !self.queue.is_null() {
            let volume = if muted { 0.0_f32 } else { 1.0_f32 };
            // SAFETY: `self.queue` 有效，`K_AUDIO_QUEUE_PARAM_VOLUME` 为标准音量参数（0.0..=1.0）。
            unsafe {
                let _ = raw::AudioQueueSetParameter(self.queue, K_AUDIO_QUEUE_PARAM_VOLUME, volume);
            }
        }
    }

    fn is_muted(&self) -> bool {
        self.muted
    }

    fn stop(&mut self) {
        self.dispose_inner();
    }
}

impl Drop for AppleAudioPlayer {
    fn drop(&mut self) {
        self.dispose_inner();
    }
}

// The iOS core keeps the AudioPlayer for the lifetime of a negotiated format.
// Preserve that handle while replacing only the system output when it stops draining.
const FULL_QUEUE_TIMEOUT: Duration = Duration::from_millis(650);
const OUTPUT_RETRY_DELAY: Duration = Duration::from_millis(300);
static OUTPUT_ENABLED: AtomicBool = AtomicBool::new(true);
static OUTPUT_GENERATION: AtomicU64 = AtomicU64::new(0);
static NONSILENT_FRAMES: AtomicU64 = AtomicU64::new(0);
static OUTPUT_RETURNS: AtomicU64 = AtomicU64::new(0);
static OUTPUT_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static OUTPUT_ERRORS: AtomicU64 = AtomicU64::new(0);
static UNDERRUNS: AtomicU64 = AtomicU64::new(0);
static DROPPED_SAMPLES: AtomicU64 = AtomicU64::new(0);
static OUTPUT_WITH_SIGNAL: AtomicU64 = AtomicU64::new(0);
static METER_READS: AtomicU64 = AtomicU64::new(0);
static METER_WITH_SIGNAL: AtomicU64 = AtomicU64::new(0);

/// Invalidate existing queues on an iOS audio-session or output-route transition.
pub(crate) fn set_output_active(active: bool) {
    OUTPUT_ENABLED.store(active, Ordering::Release);
    OUTPUT_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Process-lifetime counts. Buffer return measures queue progress, independent of system volume.
pub(crate) fn output_stats() -> serde_json::Value {
    serde_json::json!({
        "non_silent_frames": NONSILENT_FRAMES.load(Ordering::Relaxed),
        "returned_buffers": OUTPUT_RETURNS.load(Ordering::Relaxed),
        "recoveries": OUTPUT_RECOVERIES.load(Ordering::Relaxed),
        "errors": OUTPUT_ERRORS.load(Ordering::Relaxed),
        "reprimes": UNDERRUNS.load(Ordering::Relaxed),
        "dropped_samples": DROPPED_SAMPLES.load(Ordering::Relaxed),
        "signal_buffers": OUTPUT_WITH_SIGNAL.load(Ordering::Relaxed),
        "meter_reads": METER_READS.load(Ordering::Relaxed),
        "meter_signal": METER_WITH_SIGNAL.load(Ordering::Relaxed),
    })
}

pub(crate) struct SessionAudioOutput {
    format: (u32, u8),
    queue: Option<AppleAudioPlayer>,
    generation: u64,
    completions: u64,
    last_progress: Instant,
    retry_after: Option<Instant>,
    muted: bool,
    stopped: bool,
}

impl SessionAudioOutput {
    pub(crate) fn new(rate: u32, channels: u8) -> Result<Self, String> {
        if !(MIN_AUDIO_SAMPLE_RATE..=MAX_AUDIO_SAMPLE_RATE).contains(&rate)
            || !matches!(channels, 1 | 2)
        {
            return Err(format!(
                "unsupported output format: {rate}Hz, {channels} channels"
            ));
        }
        Ok(Self {
            format: (rate, channels),
            queue: None,
            generation: OUTPUT_GENERATION.load(Ordering::Acquire),
            completions: 0,
            last_progress: Instant::now(),
            retry_after: None,
            muted: false,
            stopped: false,
        })
    }

    fn discard_queue(&mut self, now: Instant) {
        if self.queue.take().is_some() {
            OUTPUT_RECOVERIES.fetch_add(1, Ordering::Relaxed);
        }
        self.completions = 0;
        self.last_progress = now;
        self.retry_after = None;
    }

    fn stalled(&mut self, now: Instant) -> bool {
        let Some(queue) = self.queue.as_ref() else {
            return false;
        };
        let completed = queue.shared.completions.load(Ordering::Acquire);
        if completed != self.completions || !queue.started {
            self.completions = completed;
            self.last_progress = now;
        }
        now.saturating_duration_since(self.last_progress) >= FULL_QUEUE_TIMEOUT
    }
}

impl AudioPlayer for SessionAudioOutput {
    fn push_frame(&mut self, frame: &PcmFrame) -> Result<(), String> {
        if self.stopped {
            return Err("audio output stopped".into());
        }
        if frame.samples.is_empty() {
            return Ok(());
        }
        if (frame.sample_rate, frame.channels) != self.format {
            return Err("audio frame format mismatch".into());
        }
        let now = Instant::now();
        let generation = OUTPUT_GENERATION.load(Ordering::Acquire);
        if generation != self.generation || self.stalled(now) {
            self.discard_queue(now);
            self.generation = generation;
        }
        if !OUTPUT_ENABLED.load(Ordering::Acquire) || self.muted {
            return Ok(());
        }
        if frame.samples.iter().any(|v| v.unsigned_abs() > 16) {
            NONSILENT_FRAMES.fetch_add(1, Ordering::Relaxed);
        }
        if self.retry_after.is_some_and(|deadline| now < deadline) {
            return Ok(());
        }
        let result = (|| {
            if self.queue.is_none() {
                self.queue = Some(AppleAudioPlayer::new(self.format.0, self.format.1)?);
                self.last_progress = now;
                self.retry_after = None;
            }
            if let Some(queue) = &mut self.queue {
                queue.push_frame(frame)?;
            }
            Ok(())
        })();
        if result.is_err() {
            OUTPUT_ERRORS.fetch_add(1, Ordering::Relaxed);
            self.discard_queue(now);
            self.retry_after = Some(now + OUTPUT_RETRY_DELAY);
        }
        result
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if muted {
            self.discard_queue(Instant::now());
        }
    }

    fn is_muted(&self) -> bool {
        self.muted
    }
    fn stop(&mut self) {
        self.stopped = true;
        self.queue = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_audio::codec::{DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE, SAMPLES_PER_CHANNEL_20MS};

    #[test]
    fn rejects_invalid_player_parameters() {
        assert!(AppleAudioPlayer::new(0, 2).is_err());
        assert!(AppleAudioPlayer::new(4_000, 2).is_err());
        assert!(AppleAudioPlayer::new(MIN_AUDIO_SAMPLE_RATE - 1, 2).is_err());
        assert!(AppleAudioPlayer::new(MAX_AUDIO_SAMPLE_RATE + 1, 2).is_err());
        assert!(AppleAudioPlayer::new(u32::MAX, 2).is_err());
        assert!(AppleAudioPlayer::new(48_000, 0).is_err());
        assert!(AppleAudioPlayer::new(48_000, 3).is_err());
    }

    #[test]
    fn audio_queue_player_push_silence_mute_and_clean_drop() {
        // 在无音频硬件的极简 CI 环境下，AudioQueueNewOutput / AudioQueueStart 可能返回错误；
        // 有音频输出设备的 macOS 主机上会完整验证建队、推送静音帧、静音切换、满池不阻塞与干净 Drop。
        let Ok(mut player) = AppleAudioPlayer::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS) else {
            return;
        };
        assert!(!player.is_muted());
        player.set_muted(true);
        assert!(player.is_muted());

        let silence = PcmFrame {
            sample_rate: DEFAULT_SAMPLE_RATE,
            channels: DEFAULT_CHANNELS,
            timestamp_us: 0,
            samples: vec![0i16; SAMPLES_PER_CHANNEL_20MS * usize::from(DEFAULT_CHANNELS)],
        };

        // 连续推送六帧，验证短突发输入不会阻塞。
        for i in 0..6u32 {
            let mut f = silence.clone();
            f.timestamp_us = i * 20_000;
            if let Err(err) = player.push_frame(&f) {
                // 无物理/虚拟音频设备的无头环境在 AudioQueueStart 时可能报错，跳过硬件启动断言。
                if err.contains("AudioQueueStart") {
                    return;
                }
                panic!("unexpected AudioQueue push_frame error: {err}");
            }
        }

        player.set_muted(false);
        assert!(!player.is_muted());
        player.stop();
        assert!(player.push_frame(&silence).is_err());
    }

    #[test]
    fn meter_recovery_requires_a_previously_working_meter_and_continuous_signal() {
        let mut health = MeterHealth::default();
        let start = Instant::now();
        assert!(!health.stalled(start, 0.0, 8));
        assert!(!health.stalled(start + Duration::from_secs(3), 0.0, 8));
        assert!(!health.stalled(start + Duration::from_secs(4), 0.2, 8));
        assert!(!health.stalled(start + Duration::from_secs(5), 0.0, 8));
        assert!(!health.stalled(start + Duration::from_secs(6), 0.0, 0));
        assert!(!health.stalled(start + Duration::from_secs(7), 0.0, 8));
        assert!(health.stalled(start + Duration::from_secs(9), 0.0, 8));
        assert!(!health.stalled(start + Duration::from_secs(10), 0.2, 8));
    }

    #[test]
    fn paused_queue_recovers_on_the_same_player_and_stays_muted_when_requested() {
        let mut player = SessionAudioOutput::new(48000, 2).unwrap();
        let frame = PcmFrame {
            sample_rate: 48000,
            channels: 2,
            timestamp_us: 0,
            samples: vec![0; 1920],
        };
        for _ in 0..6 {
            player.push_frame(&frame).expect("start output");
        }
        let initial = Arc::clone(&player.queue.as_ref().unwrap().shared);
        let queue = player.queue.as_ref().unwrap().queue;
        std::thread::sleep(Duration::from_millis(180));
        // SAFETY: the test owns this live queue; pausing reproduces an interrupted output device.
        assert_eq!(unsafe { raw::AudioQueuePause(queue) }, 0);
        for _ in 0..100 {
            player.push_frame(&frame).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let recovered = &player.queue.as_ref().unwrap().shared;
        assert!(!Arc::ptr_eq(&initial, recovered));
        assert!(recovered.completions.load(Ordering::Acquire) > 4);
        player.set_muted(true);
        set_output_active(false);
        player.push_frame(&frame).unwrap();
        assert!(player.queue.is_none());
        set_output_active(true);
        player.push_frame(&frame).unwrap();
        assert!(player.queue.is_none());
        player.set_muted(false);
        player.push_frame(&frame).unwrap();
        assert!(player.queue.is_some());
        assert!(output_stats()["recoveries"].as_u64().unwrap() >= 1);
    }
}
