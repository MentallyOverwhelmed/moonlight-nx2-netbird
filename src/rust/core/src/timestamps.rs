//! Capture gaps from the host's timestamps. A host that sends only new frames, stamped at the
//! flip that showed them, leaves a gap of two or more refreshes wherever the game had no new
//! frame; Smooth motion's cadence clock (`stats::Pacer`) passes over such a gap instead of
//! taking the frame after it for a late one. A regular stream has no gaps and paces as before.
//! The host's repeats of the last frame carry their send time and must not come here.

/// A capture timestamp this far from the last, either way, is a new start and has no gap. A
/// smaller step back is a frame out of order: no gap, and the last timestamp stays.
pub const JUMP_US: u64 = 1_000_000;

#[derive(Clone, Debug)]
pub struct Timestamps {
    period_ns: u64,
    last_capture_us: Option<u64>,
}

impl Timestamps {
    /// A stream sending a frame every `period_ns`.
    pub fn new(period_ns: u64) -> Self {
        Self {
            period_ns: period_ns.max(1),
            last_capture_us: None,
        }
    }

    /// The gap from `from_us` to `to_us` in stream periods, rounded.
    pub fn periods(&self, from_us: u64, to_us: u64) -> u32 {
        let gap_ns = to_us.saturating_sub(from_us).saturating_mul(1000);
        u32::try_from((gap_ns + self.period_ns / 2) / self.period_ns).unwrap_or(u32::MAX)
    }

    /// The gap in stream periods from the frame before to one captured at `capture_us`; none
    /// for the first frame, after a jump or for a frame out of order.
    pub fn captured(&mut self, capture_us: u64) -> Option<u32> {
        let last_us = self.last_capture_us.replace(capture_us)?;
        if capture_us < last_us && last_us - capture_us <= JUMP_US {
            self.last_capture_us = Some(last_us);
            return None;
        }
        if capture_us < last_us || capture_us - last_us > JUMP_US {
            return None;
        }
        Some(self.periods(last_us, capture_us))
    }
}
