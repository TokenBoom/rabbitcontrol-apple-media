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

    /// Atomically pushes an entire PCM slice into the ring, or drops it whole if free space is insufficient.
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

    /// The caller supplies one 20 ms block. Gaps produce silence while packets accumulate.
    /// Returns true once on entry to an underrun; source silence and network starvation both qualify.
    pub(super) fn render(&self, out: &mut [i16]) -> bool {
        if out.is_empty() {
            return false;
        }
        let read = self.read.load(Ordering::Relaxed);
        let available = self.written.load(Ordering::Acquire).wrapping_sub(read);
        let required = self.required_blocks.load(Ordering::Relaxed);
        let needed = required.saturating_mul(self.block).max(out.len());
        if available < needed {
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
#[path = "buffer_tests.rs"]
mod tests;
