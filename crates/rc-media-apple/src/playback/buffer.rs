//! One session supplies interleaved PCM; one AudioQueue callback consumes it on the device clock.
use std::sync::atomic::{AtomicI16, AtomicUsize, Ordering};

const CAPACITY_BLOCKS: usize = 24;
const START_BLOCKS: usize = 3;
const RESTART_BLOCKS: usize = 6;

pub(super) struct PcmBuffer {
    samples: Box<[AtomicI16]>,
    read: AtomicUsize,
    written: AtomicUsize,
    required_blocks: AtomicUsize,
    block: usize,
}

impl PcmBuffer {
    pub(super) fn new(block: usize) -> Self {
        Self {
            // Two delayed 160 ms packet batches can arrive between output callbacks.
            samples: (0..block * CAPACITY_BLOCKS)
                .map(|_| AtomicI16::new(0))
                .collect(),
            read: AtomicUsize::new(0),
            written: AtomicUsize::new(0),
            required_blocks: AtomicUsize::new(START_BLOCKS),
            block,
        }
    }

    pub(super) fn available(&self) -> usize {
        self.written
            .load(Ordering::Acquire)
            .wrapping_sub(self.read.load(Ordering::Acquire))
    }

    pub(super) fn push(&self, pcm: &[i16]) -> bool {
        let start = self.written.load(Ordering::Relaxed);
        let used = start.wrapping_sub(self.read.load(Ordering::Acquire));
        if pcm.len() > self.samples.len().saturating_sub(used) {
            return false;
        }
        let offset = start % self.samples.len();
        let (head, tail) = self.samples.split_at(offset);
        for (slot, &value) in tail.iter().chain(head).zip(pcm) {
            slot.store(value, Ordering::Relaxed);
        }
        self.written
            .store(start.wrapping_add(pcm.len()), Ordering::Release);
        true
    }

    /// The caller always supplies one 20 ms block. Gaps produce silence while packets accumulate.
    /// Return true once on entry to an underrun; source silence and network starvation both qualify.
    pub(super) fn render(&self, out: &mut [i16]) -> bool {
        let read = self.read.load(Ordering::Relaxed);
        let available = self.written.load(Ordering::Acquire).wrapping_sub(read);
        let required = self.required_blocks.load(Ordering::Relaxed);
        if available < required * self.block {
            out.fill(0);
            if required == 1 {
                // An actual underrun warrants more headroom when the next batch arrives.
                self.required_blocks
                    .store(RESTART_BLOCKS, Ordering::Relaxed);
                return true;
            }
            return false;
        }
        self.required_blocks.store(1, Ordering::Relaxed);
        let (head, tail) = self.samples.split_at(read % self.samples.len());
        for (sample, slot) in out.iter_mut().zip(tail.iter().chain(head)) {
            *sample = slot.load(Ordering::Relaxed);
        }
        self.read
            .store(read.wrapping_add(out.len()), Ordering::Release);
        false
    }
}

#[cfg(test)]
mod tests {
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
}
