use super::VtDecoder;

impl VtDecoder {
    pub(crate) fn invalid_frame_drops(&self) -> u64 {
        self.warn_limiter.total
    }

    pub(crate) fn test_apply_idr_completion_epoch(&mut self, submit_id: u64) -> bool {
        if submit_id > self.chain_break_epoch {
            self.gate.mark_idr_decoded();
            true
        } else {
            false
        }
    }

    pub(crate) fn test_advance_frame_id(&mut self, id: u64) {
        self.frame_id = id;
    }
}
