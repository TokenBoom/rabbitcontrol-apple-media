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
fn multi_chunk_frame_drops_atomically_without_partial_enqueue_when_pool_insufficient() {
    let Ok(mut player) = AppleAudioPlayer::new(DEFAULT_SAMPLE_RATE, DEFAULT_CHANNELS) else {
        return;
    };
    // 占满 3 个槽位，只留 1 个空闲槽（20ms 容量）。
    let _b0 = player.pop_free_buffer().unwrap();
    let _b1 = player.pop_free_buffer().unwrap();
    let _b2 = player.pop_free_buffer().unwrap();
    assert_eq!(player.shared.free_count(), 1);

    // 推一帧 40ms（需 2 个缓冲块）：必须整帧原子丢弃，绝不消耗掉剩余的 1 个空闲槽造成半帧截断。
    let frame_40ms = PcmFrame {
        sample_rate: DEFAULT_SAMPLE_RATE,
        channels: DEFAULT_CHANNELS,
        timestamp_us: 0,
        samples: vec![0i16; 2 * SAMPLES_PER_CHANNEL_20MS * usize::from(DEFAULT_CHANNELS)],
    };
    assert!(player.push_frame(&frame_40ms).is_ok());
    assert_eq!(
        player.shared.free_count(),
        1,
        "40ms frame with only 1 free buffer must drop atomically without consuming the last slot"
    );

    // 推一帧 100ms（5 个缓冲块 > BUFFER_COUNT=4）：即使 4 槽全空也整帧原子丢弃。
    player.return_free_buffer(_b0);
    player.return_free_buffer(_b1);
    player.return_free_buffer(_b2);
    assert_eq!(player.shared.free_count(), BUFFER_COUNT);
    let frame_100ms = PcmFrame {
        sample_rate: DEFAULT_SAMPLE_RATE,
        channels: DEFAULT_CHANNELS,
        timestamp_us: 40_000,
        samples: vec![0i16; 5 * SAMPLES_PER_CHANNEL_20MS * usize::from(DEFAULT_CHANNELS)],
    };
    assert!(player.push_frame(&frame_100ms).is_ok());
    assert_eq!(
        player.shared.free_count(),
        BUFFER_COUNT,
        "oversized >80ms frame must drop atomically without partial enqueue"
    );
    player.stop();
}

#[test]
fn playback_shared_lock_free_mask_tracks_free_and_disposed_slots() {
    let shared = PlaybackShared::new();
    assert_eq!(shared.free_count(), BUFFER_COUNT);
    let mut taken = Vec::new();
    while let Some(idx) = shared.pop_free_buffer() {
        taken.push(idx);
    }
    assert_eq!(taken, vec![0, 1, 2, 3]);
    assert_eq!(shared.free_count(), 0);
    assert!(shared.pop_free_buffer().is_none());

    shared.return_free_buffer(2);
    assert_eq!(shared.free_count(), 1);
    assert_eq!(shared.pop_free_buffer(), Some(2));
    assert!(shared.pop_free_buffer().is_none());

    shared.disposed.store(true, Ordering::Release);
    shared.return_free_buffer(1);
    assert_eq!(shared.free_count(), 0);
    assert!(shared.pop_free_buffer().is_none());
}
