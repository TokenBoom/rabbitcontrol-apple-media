use super::*;

#[test]
fn render_clock_preserves_pcm_through_bursts_and_reprimes_after_starvation() {
    let ring = PcmBuffer::new(8);
    let mut output = [0; 8];
    // 160 ms worth of interleaved samples may arrive in one burst on relay.
    let expected: Vec<i16> = (1..=64).collect();
    assert!(ring.push(&expected));
    let mut heard = Vec::new();
    for _ in 0..8 {
        assert!(!ring.render(&mut output));
        heard.extend(output);
    }
    assert_eq!(heard, expected);
    assert!(ring.render(&mut output));
    assert_eq!(output, [0; 8]);
    assert!(ring.push(&[41; 8]));
    assert!(!ring.render(&mut output));
    assert_eq!(output, [0; 8]);
    assert!(ring.push(&[52; 40]));
    assert!(!ring.render(&mut output));
    assert_eq!(output, [41; 8]);
    assert!(!ring.push(&[1; 193]));
}

#[test]
fn consecutive_relay_batches_fit_alongside_queued_audio_across_wrap() {
    let ring = PcmBuffer::new(8);
    let mut out = [0; 8];
    for _ in 0..2 {
        assert!(ring.push(&[11; 64]));
        for _ in 0..8 {
            assert!(!ring.render(&mut out));
            assert_eq!(out, [11; 8]);
        }
    }
    assert!(ring.push(&[12; 32]));
    assert!(ring.push(&[13; 64]));
    assert!(ring.push(&[14; 64]));
    for expected in [12; 4].into_iter().chain([13; 8]).chain([14; 8]) {
        assert!(!ring.render(&mut out));
        assert_eq!(out, [expected; 8]);
    }
}

#[test]
fn render_guards_against_out_larger_than_available_and_push_is_atomic() {
    let ring = PcmBuffer::new(8);
    // Capacity is 24 * 8 = 192; fill 184 samples leaving 8 free.
    assert!(ring.push(&[7; 184]));
    // Pushing 16 samples must fail atomically without consuming the remaining 8 slots.
    assert!(!ring.push(&[9; 16]));
    assert_eq!(ring.available(), 184);

    // Drain down to 8 samples, then request 16 samples: must fill silence rather than reading stale slots.
    let mut out8 = [0; 8];
    for _ in 0..22 {
        assert!(!ring.render(&mut out8));
        assert_eq!(out8, [7; 8]);
    }
    assert_eq!(ring.available(), 8);
    let mut out16 = [99; 16];
    assert!(ring.render(&mut out16));
    assert_eq!(out16, [0; 16]);
    assert_eq!(ring.available(), 8);
}
