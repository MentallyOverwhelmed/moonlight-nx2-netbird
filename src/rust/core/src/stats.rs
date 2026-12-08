//! Per-second stream pacing shared between the runtime and the in-stream overlay.

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StreamStats {
    pub window_ms: u32,
    pub fps_x10: u32,
    pub decode_mean_us: u32,
    pub decode_max_us: u32,
    pub latency_mean_us: u32,
    pub latency_max_us: u32,
    pub input_mean_us: u32,
    pub input_max_us: u32,
    pub presented: u32,
    pub dropped: u32,
    pub idr_requests: u32,
    pub frames_skipped: u32,
    /// Mean host processing the PC reported with its frames, 0 when it reported none.
    pub host_mean_us: u32,
    /// Presented frames whose last packet's arrival is known.
    pub received: u32,
    /// Mean from a frame's last packet being read until its unit went to the decoder.
    pub receive_mean_us: u32,
    /// Mean a unit waited in the decoder behind the frame ahead of it.
    pub decoder_wait_mean_us: u32,
    /// Mean from the decoder taking a unit up until it handed its frame back.
    pub decoder_mean_us: u32,
    /// Mean from a decoded frame until its present returned.
    pub display_mean_us: u32,
    /// Mean and longest a presented frame sat finished in the decoder before it was taken.
    pub parked_mean_us: u32,
    pub parked_max_us: u32,
    /// Presented frames that finished in an earlier turn than the one that took them.
    pub parked_frames: u32,
    /// Spread and longest of the intervals between presented frames.
    pub gap_sd_us: u32,
    pub gap_max_us: u32,
    /// Intervals between presented frames over one and a half stream frames.
    pub gaps_over: u32,
}

/// The time the presented frames of a window spent in each stage, summed on one ns clock.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stages {
    pub frames: u32,
    pub received: u32,
    receive_ns: u64,
    wait_ns: u64,
    decode_ns: u64,
    display_ns: u64,
}

impl Stages {
    /// One presented frame, taken up by the decoder at `started_ns` (see `DecoderQueue`).
    /// `received_ns` is None when its arrival is unknown; an arrival after the submission is
    /// left out rather than counted as no wait.
    pub fn record(
        &mut self,
        received_ns: Option<u64>,
        submitted_ns: u64,
        started_ns: u64,
        decoded_ns: u64,
        presented_ns: u64,
    ) {
        self.frames = self.frames.saturating_add(1);
        self.wait_ns += started_ns.saturating_sub(submitted_ns);
        self.decode_ns += decoded_ns.saturating_sub(started_ns);
        self.display_ns += presented_ns.saturating_sub(decoded_ns);
        if let Some(waited_ns) = received_ns.and_then(|received| submitted_ns.checked_sub(received))
        {
            self.received = self.received.saturating_add(1);
            self.receive_ns += waited_ns;
        }
    }

    pub fn receive_mean_us(&self) -> Option<u32> {
        mean_us(self.receive_ns, self.received)
    }

    pub fn wait_mean_us(&self) -> Option<u32> {
        mean_us(self.wait_ns, self.frames)
    }

    pub fn decode_mean_us(&self) -> Option<u32> {
        mean_us(self.decode_ns, self.frames)
    }

    pub fn display_mean_us(&self) -> Option<u32> {
        mean_us(self.display_ns, self.frames)
    }
}

/// How evenly a window's frames were presented, and how long their frames sat finished in the
/// decoder before they were taken.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pacing {
    pub gaps: u32,
    gap_sum_us: u64,
    gap_squares: u64,
    pub gap_max_us: u32,
    /// Gaps over one and a half stream frames: a frame shown late, or not at all.
    pub gaps_over: u32,
    pub frames: u32,
    parked_sum_us: u64,
    pub parked_max_us: u32,
    /// Frames that finished in an earlier turn than the one that took them.
    pub parked_frames: u32,
}

impl Pacing {
    /// The time between two presented frames of a stream sending one every `frame_ns`.
    pub fn gap(&mut self, gap_ns: u64, frame_ns: u64) {
        let gap_us = u32::try_from(gap_ns / 1000).unwrap_or(u32::MAX);
        self.gaps = self.gaps.saturating_add(1);
        self.gap_sum_us += u64::from(gap_us);
        self.gap_squares = self
            .gap_squares
            .saturating_add(u64::from(gap_us) * u64::from(gap_us));
        self.gap_max_us = self.gap_max_us.max(gap_us);
        if gap_ns.saturating_mul(2) > frame_ns.saturating_mul(3) {
            self.gaps_over = self.gaps_over.saturating_add(1);
        }
    }

    /// A presented frame that sat `parked_ns` finished before it was taken, `left` when it
    /// finished in an earlier turn.
    pub fn parked(&mut self, parked_ns: u64, left: bool) {
        let parked_us = u32::try_from(parked_ns / 1000).unwrap_or(u32::MAX);
        self.frames = self.frames.saturating_add(1);
        self.parked_sum_us += u64::from(parked_us);
        self.parked_max_us = self.parked_max_us.max(parked_us);
        self.parked_frames = self.parked_frames.saturating_add(u32::from(left));
    }

    pub fn parked_mean_us(&self) -> Option<u32> {
        self.parked_sum_us
            .checked_div(u64::from(self.frames))
            .map(|mean| u32::try_from(mean).unwrap_or(u32::MAX))
    }

    pub fn gap_sd_us(&self) -> Option<u32> {
        let gaps = u64::from(self.gaps);
        let mean = self.gap_sum_us.checked_div(gaps)?;
        let variance = (self.gap_squares / gaps).saturating_sub(mean * mean);
        Some(u32::try_from(variance.isqrt()).unwrap_or(u32::MAX))
    }
}

/// When a decoder that finishes frames in submission order took each one up: at its
/// submission, or when the frame ahead came out if that was later. Before that the unit
/// waited in the decoder's queue; after it the decoder was working on it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DecoderQueue {
    last_output_ns: u64,
}

impl DecoderQueue {
    /// The start of the frame that came out at `output_ns`, never past its output.
    pub fn start(&mut self, submitted_ns: u64, output_ns: u64) -> u64 {
        let started_ns = submitted_ns.max(self.last_output_ns).min(output_ns);
        self.last_output_ns = self.last_output_ns.max(output_ns);
        started_ns
    }
}

/// Refreshes in a row that may show a frame held back behind finished ones before those are
/// dropped: longer than a burst takes to clear while the stream leaves refreshes spare.
pub const BACKLOG_TURNS: u32 = 8;
/// Frames a drain drops at most. Skipping a burst's frames all at once shows as a jump.
pub const DRAIN_FRAMES: usize = 1;
/// Refreshes after a drain before the next may come, so a deeper backlog is caught up on
/// gently, one frame at a time, instead of in a cluster of skips.
pub const BACKLOG_REST: u32 = 30;
/// Refreshes a one-frame backlog is kept after the last split read. On the edge reads split
/// every few seconds and the frame stays; a few refreshes off it they split once in tens of
/// seconds, and holding the frame between those costs a refresh of latency for nothing.
pub const EDGE_TURNS: u32 = 600;

/// Whether finished frames queue up in the decoder. With the stream at the display's rate one
/// unit goes in and one frame comes out each refresh, so the units a burst queued are never
/// worked off: every frame is shown as many refreshes late as the burst was deep.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Backlog {
    turns: u32,
    rest: u32,
    edge: u32,
    reads: [u32; 2],
}

impl Backlog {
    /// The units the refresh's socket read put in the decoder. Units that come on the edge of
    /// the read split around it: one comes just after its read and goes in with the next, the
    /// refresh between them has nothing new and the next reads two. The frame they leave
    /// behind is what covers the next split, so dropping it brings a repeat. True on a split:
    /// two units right after a read of none, itself after a read of some. A stall of the host
    /// reads none for longer or brings more at once, and drains as a burst.
    pub fn read(&mut self, units: u32) -> bool {
        let split = units == 2 && self.reads[1] == 0 && self.reads[0] != 0;
        self.reads = [self.reads[1], units];
        if split {
            self.edge = EDGE_TURNS;
        }
        split
    }

    /// Whether a read split within the last `EDGE_TURNS` refreshes.
    pub fn on_edge(&self) -> bool {
        self.edge > 0
    }

    /// One refresh, showing a frame that waited `waited_ns` in the decoder with `behind`
    /// units after it. True on the `BACKLOG_TURNS`th such refresh in a row whose frame waited
    /// over `refresh_ns`, when up to `DRAIN_FRAMES` behind should be dropped, and never within
    /// `BACKLOG_REST` refreshes of the last time. On the edge one frame behind is kept.
    pub fn turn(&mut self, waited_ns: u64, refresh_ns: u64, behind: usize) -> bool {
        if self.rest > 0 {
            self.rest -= 1;
        }
        let keep = self.edge > 0 && behind < 2;
        self.edge = self.edge.saturating_sub(1);
        if behind == 0 || waited_ns <= refresh_ns || keep {
            self.turns = 0;
            return false;
        }
        self.turns += 1;
        if self.turns < BACKLOG_TURNS || self.rest > 0 {
            return false;
        }
        self.turns = 0;
        self.rest = BACKLOG_REST;
        true
    }
}

/// The newest unit's weight in `Standing`'s share: one in this many, about the last 16 units.
pub const STANDING_WEIGHT: u32 = 16;
/// Presents after a drain before the next may come: time for the share to show whether the
/// queue came back, and far enough apart that two drops never read as one jump.
pub const STANDING_REST: u32 = 12;
const SHARE_ONE: u32 = 1 << 10;
/// The share of recent units that went in behind another before a drain: five in eight.
const STANDING_SHARE: u32 = SHARE_ONE * 5 / 8;

/// With VRR, whether a second unit stands in the decoder: the share of recent units that went
/// in while the one before was still there, finished or not. The display takes frames no
/// faster than its refresh, so with the stream at that rate the queue does not go by itself
/// once it stands, and a host a little faster than the display builds it again every few
/// seconds. A slow decode puts a few units behind another and the share falls back; a
/// standing queue puts in nearly every one.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Standing {
    share: u32,
    rest: u32,
}

impl Standing {
    /// One unit into the decoder, `behind` when another was still in it.
    pub fn unit(&mut self, behind: bool) {
        self.share -= self.share / STANDING_WEIGHT;
        if behind {
            self.share += SHARE_ONE / STANDING_WEIGHT;
        }
    }

    /// One frame about to be presented, `behind` when another unit waits after it. True when
    /// most recent units went in behind another, never within `STANDING_REST` presents of the
    /// last time.
    pub fn presented(&mut self, behind: bool) -> bool {
        self.rest = self.rest.saturating_sub(1);
        if self.rest > 0 || !behind || self.share < STANDING_SHARE {
            return false;
        }
        self.rest = STANDING_REST;
        true
    }

    /// A frame was dropped: the queue is one shorter, so the count starts again.
    pub fn drained(&mut self) {
        self.share = 0;
    }
}

fn mean_us(sum_ns: u64, count: u32) -> Option<u32> {
    sum_ns
        .checked_div(u64::from(count))
        .map(|mean_ns| u32::try_from(mean_ns / 1000).unwrap_or(u32::MAX))
}

/// How long Smooth motion holds a frame that comes on time, past the stream's cadence: enough
/// to absorb the arrival spread of a clean network, about 1.5 ms either way.
pub const PACER_HOLD_NS: u64 = 1_500_000;
/// The longest a frame is held, so a held frame never waits into the next refresh.
pub const PACER_HOLD_MAX_NS: u64 = 3_000_000;
/// The clock moves by an eighth of each frame's error, and its period by a 256th.
const PACER_PHASE_SHIFT: u32 = 3;
const PACER_RATE_SHIFT: u32 = 8;
/// How far the period may follow the host from the stream's nominal rate, in 1/1024ths.
const PACER_RATE_SPAN: u64 = 20;

/// With VRR and Smooth motion, when to present each frame: a clock that ticks at the stream's
/// cadence and follows the host's real rate, with frames shown `PACER_HOLD_NS` after their
/// tick. A frame later than that is shown at once; one over half a frame late, after a gap,
/// or three quarters early, in a burst, sets the clock again. One early by less, as a unit the
/// hold submitted can be, is held its most and leaves the clock where it is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Pacer {
    /// When the next frame is expected, 0 before the first.
    tick_ns: u64,
    period_ns: u64,
    nominal_ns: u64,
}

impl Pacer {
    pub fn new(period_ns: u64) -> Self {
        Self {
            tick_ns: 0,
            period_ns,
            nominal_ns: period_ns,
        }
    }

    /// How long to hold a frame the loop has in hand at `now_ns`, at most half of
    /// `refresh_ns`. The clock moves on to the next frame.
    pub fn hold(&mut self, now_ns: u64, refresh_ns: u64) -> u64 {
        let error = now_ns as i64 - self.tick_ns as i64;
        let early = error < 0 && error.unsigned_abs() > self.period_ns / 2;
        if self.tick_ns == 0
            || error > (self.period_ns / 2) as i64
            || -error > (self.period_ns * 3 / 4) as i64
        {
            self.restart(now_ns);
            return 0;
        }
        if early {
            let due = self.tick_ns + PACER_HOLD_NS;
            self.tick_ns += self.period_ns;
            return due
                .saturating_sub(now_ns)
                .min(PACER_HOLD_MAX_NS)
                .min(refresh_ns / 2);
        }
        let tick = self.tick_ns as i64 + (error >> PACER_PHASE_SHIFT);
        let span = self.nominal_ns * PACER_RATE_SPAN / 1024;
        let period = self.period_ns as i64 + (error >> PACER_RATE_SHIFT);
        self.period_ns =
            (period.max(0) as u64).clamp(self.nominal_ns - span, self.nominal_ns + span);
        let due = tick as u64 + PACER_HOLD_NS;
        self.tick_ns = tick as u64 + self.period_ns;
        due.saturating_sub(now_ns)
            .min(PACER_HOLD_MAX_NS)
            .min(refresh_ns / 2)
    }

    /// Sets the clock on a frame shown at once at `now_ns`: the first, one after a gap, or
    /// one a drain brought forward.
    pub fn restart(&mut self, now_ns: u64) {
        self.tick_ns = now_ns + self.period_ns;
    }

    /// The host captured nothing for `missed` ticks before the frame in hand, as a game under
    /// the stream's rate leaves when the host sends only new frames: the clock passes over them,
    /// so that frame is held to its own tick instead of shown at once as a late one.
    pub fn skip(&mut self, missed: u32) {
        if self.tick_ns != 0 {
            self.tick_ns += self.period_ns * u64::from(missed);
        }
    }

    pub fn period_ns(&self) -> u64 {
        self.period_ns
    }

    /// How far a frame in hand at `now_ns` is from its tick, negative when early; 0 before the
    /// first.
    pub fn error_ns(&self, now_ns: u64) -> i64 {
        match self.tick_ns {
            0 => 0,
            tick_ns => now_ns as i64 - tick_ns as i64,
        }
    }
}
