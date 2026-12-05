use std::sync::Mutex;

use super::*;
use rc_audio::codec::{DEFAULT_CHANNELS, DEFAULT_SAMPLE_RATE, SAMPLES_PER_CHANNEL_20MS};

static AUDIO_TEST_LOCK: Mutex<()> = Mutex::new(());

struct OutputActiveGuard;

impl OutputActiveGuard {
    fn acquire() -> Self {
        set_output_active(true);
        Self
    }
}

impl Drop for OutputActiveGuard {
    fn drop(&mut self) {
        set_output_active(true);
    }
}

#[test]
fn rejects_invalid_player_parameters() {
    assert!(AppleAudioPlayer::new(0, 2).is_err());
    assert!(AppleAudioPlayer::new(4_000, 2).is_err());
    assert!(AppleAudioPlayer::new(MIN_AUDIO_SAMPLE_RATE - 1, 2).is_err());
    assert!(AppleAudioPlayer::new(MAX_AUDIO_SAMPLE_RATE + 1, 2).is_err());
    assert!(AppleAudioPlayer::new(u32::MAX, 2).is_err());
    assert!(AppleAudioPlayer::new(48_000, 0).is_err());
    assert!(AppleAudioPlayer::new(48_000, 3).is_err());
    assert!(SessionAudioOutput::new(0, 2).is_err());
    assert!(SessionAudioOutput::new(48_000, 3).is_err());

    let mut out = SessionAudioOutput::new(48_000, 2).unwrap();
    let unaligned = PcmFrame {
        sample_rate: 48_000,
        channels: 2,
        timestamp_us: 0,
        samples: vec![1, 2, 3],
    };
    assert!(out.push_frame(&unaligned).is_err());
    assert!(
        out.queue.is_none(),
        "unaligned frame must fail before allocating AudioQueue"
    );
}

#[test]
fn audio_queue_player_push_silence_mute_and_clean_drop() {
    let _lock = AUDIO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _active = OutputActiveGuard::acquire();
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
    let _lock = AUDIO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _active = OutputActiveGuard::acquire();
    let mut player = SessionAudioOutput::new(48000, 2).unwrap();
    let frame = PcmFrame {
        sample_rate: 48000,
        channels: 2,
        timestamp_us: 0,
        samples: vec![0; 1920],
    };
    for _ in 0..6 {
        if let Err(err) = player.push_frame(&frame) {
            if err.contains("AudioQueue") {
                // Headless CI runner without audio output hardware.
                return;
            }
            panic!("unexpected start output error: {err}");
        }
    }
    let Some(initial_q) = player.queue.as_ref() else {
        return;
    };
    let initial = Arc::clone(&initial_q.shared);
    let queue = initial_q.queue;
    std::thread::sleep(Duration::from_millis(180));
    // SAFETY: the test owns this live queue; pausing reproduces an interrupted output device.
    assert_eq!(unsafe { raw::AudioQueuePause(queue) }, 0);
    for _ in 0..100 {
        let _ = player.push_frame(&frame);
        std::thread::sleep(Duration::from_millis(20));
    }
    let recovered = &player.queue.as_ref().unwrap().shared;
    assert!(!Arc::ptr_eq(&initial, recovered));
    assert!(recovered.completions.load(Ordering::Acquire) > 4);

    let recoveries_before_mute = output_stats()["recoveries"].as_u64().unwrap();
    player.set_muted(true);
    assert_eq!(
        output_stats()["recoveries"].as_u64().unwrap(),
        recoveries_before_mute,
        "explicit mute must not pollute error recovery counter"
    );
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
