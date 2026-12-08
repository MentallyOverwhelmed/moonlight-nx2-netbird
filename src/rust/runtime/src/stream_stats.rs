//! Latest `StreamStats`, input age, per-stage times and the pending IDR request, published by
//! the video path for the frontend to read each frame.

extern crate alloc;

use alloc::{format, string::String};
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use moonlight_nx2_core::stats::StreamStats;

const FIELDS: usize = 24;

static VALID: AtomicBool = AtomicBool::new(false);
static IDR_WANTED: AtomicBool = AtomicBool::new(false);
static LATEST: [AtomicU32; FIELDS] = [const { AtomicU32::new(0) }; FIELDS];
static SAMPLED_NS: AtomicU64 = AtomicU64::new(0);
static INPUT_SUM_US: AtomicU64 = AtomicU64::new(0);
static INPUT_COUNT: AtomicU32 = AtomicU32::new(0);
static INPUT_MAX_US: AtomicU32 = AtomicU32::new(0);

pub fn latest() -> Option<StreamStats> {
    if !VALID.load(Ordering::Acquire) {
        return None;
    }
    let field = |index: usize| LATEST[index].load(Ordering::Relaxed);
    Some(StreamStats {
        window_ms: field(0),
        fps_x10: field(1),
        decode_mean_us: field(2),
        decode_max_us: field(3),
        latency_mean_us: field(4),
        latency_max_us: field(5),
        input_mean_us: field(6),
        input_max_us: field(7),
        presented: field(8),
        dropped: field(9),
        idr_requests: field(10),
        frames_skipped: field(11),
        host_mean_us: field(12),
        received: field(13),
        receive_mean_us: field(14),
        decoder_wait_mean_us: field(15),
        decoder_mean_us: field(16),
        display_mean_us: field(17),
        parked_mean_us: field(18),
        parked_max_us: field(19),
        parked_frames: field(20),
        gap_sd_us: field(21),
        gap_max_us: field(22),
        gaps_over: field(23),
    })
}

pub fn publish(stats: StreamStats) {
    let fields = [
        stats.window_ms,
        stats.fps_x10,
        stats.decode_mean_us,
        stats.decode_max_us,
        stats.latency_mean_us,
        stats.latency_max_us,
        stats.input_mean_us,
        stats.input_max_us,
        stats.presented,
        stats.dropped,
        stats.idr_requests,
        stats.frames_skipped,
        stats.host_mean_us,
        stats.received,
        stats.receive_mean_us,
        stats.decoder_wait_mean_us,
        stats.decoder_mean_us,
        stats.display_mean_us,
        stats.parked_mean_us,
        stats.parked_max_us,
        stats.parked_frames,
        stats.gap_sd_us,
        stats.gap_max_us,
        stats.gaps_over,
    ];
    for (slot, value) in LATEST.iter().zip(fields) {
        slot.store(value, Ordering::Relaxed);
    }
    VALID.store(true, Ordering::Release);
}

pub fn clear() {
    VALID.store(false, Ordering::Release);
    IDR_WANTED.store(false, Ordering::Release);
    take_input();
    SAMPLE_GAP.take();
    SENT_AGE.take();
    SEND_GAP.take();
    SENT_WAITING.store(0, Ordering::Relaxed);
    take_poll_text();
    LAST_SENT_NS.store(0, Ordering::Relaxed);
    take_host_mean_us();
    take_stages();
    LAST_LATE_NS.store(0, Ordering::Relaxed);
}

pub fn input_sampled(now_ns: u64) {
    let previous = SAMPLED_NS.swap(now_ns, Ordering::Relaxed);
    if previous != 0 {
        SAMPLE_GAP.add(now_ns.saturating_sub(previous));
    }
}

/// `waiting` when the send came from a wait slice rather than the turn.
pub fn input_sent(now_ns: u64, waiting: bool) {
    if waiting {
        SENT_WAITING.fetch_add(1, Ordering::Relaxed);
    }
    let sampled = SAMPLED_NS.load(Ordering::Relaxed);
    if sampled == 0 {
        return;
    }
    let age_us = u32::try_from(now_ns.saturating_sub(sampled) / 1000).unwrap_or(u32::MAX);
    SENT_AGE.add(now_ns.saturating_sub(sampled));
    let previous = LAST_SENT_NS.swap(now_ns, Ordering::Relaxed);
    if previous != 0 {
        SEND_GAP.add(now_ns.saturating_sub(previous));
    }
    INPUT_SUM_US.fetch_add(u64::from(age_us), Ordering::Relaxed);
    INPUT_COUNT.fetch_add(1, Ordering::Relaxed);
    INPUT_MAX_US.fetch_max(age_us, Ordering::Relaxed);
}

pub fn take_input() -> (u32, u32) {
    let sum = INPUT_SUM_US.swap(0, Ordering::Relaxed);
    let count = INPUT_COUNT.swap(0, Ordering::Relaxed);
    let max = INPUT_MAX_US.swap(0, Ordering::Relaxed);
    let mean = sum.checked_div(u64::from(count)).unwrap_or(0);
    (u32::try_from(mean).unwrap_or(u32::MAX), max)
}

static SAMPLE_GAP: StageTotal = StageTotal::new();
static SENT_AGE: StageTotal = StageTotal::new();
static SEND_GAP: StageTotal = StageTotal::new();
static LAST_SENT_NS: AtomicU64 = AtomicU64::new(0);
static SENT_WAITING: AtomicU32 = AtomicU32::new(0);
static CHECK_SUM_NS: AtomicU64 = AtomicU64::new(0);
static CHECK_MAX_NS: AtomicU64 = AtomicU64::new(0);
static CHECKS: AtomicU32 = AtomicU32::new(0);
static WAIT_READ: StageTotal = StageTotal::new();
static WAIT_RECORD: StageTotal = StageTotal::new();

/// One input poll from a wait slice: `read_ns` checking HID and, when it was fresh, reading
/// it; `record_ns` recording and sending that read, None when HID had nothing new.
pub fn wait_poll(read_ns: u64, record_ns: Option<u64>) {
    match record_ns {
        None => {
            CHECK_SUM_NS.fetch_add(read_ns, Ordering::Relaxed);
            CHECK_MAX_NS.fetch_max(read_ns, Ordering::Relaxed);
            CHECKS.fetch_add(1, Ordering::Relaxed);
        }
        Some(record_ns) => {
            WAIT_READ.add(read_ns);
            WAIT_RECORD.add(record_ns);
        }
    }
}

/// The wait polls' cost since the last call, for the input line.
fn take_poll_text() -> String {
    let checks = CHECKS.swap(0, Ordering::Relaxed);
    let check_sum = CHECK_SUM_NS.swap(0, Ordering::Relaxed);
    let check_max = CHECK_MAX_NS.swap(0, Ordering::Relaxed);
    let check_mean = check_sum.checked_div(u64::from(checks)).unwrap_or(0);
    let (reads, read_mean, read_max) = WAIT_READ.take();
    let (records, record_mean, record_max) = WAIT_RECORD.take();
    let total_us =
        check_sum / 1000 + u64::from(reads) * read_mean + u64::from(records) * record_mean;
    format!(
        "poll_us={total_us} checks={checks} check_ns mean/max={check_mean}/{check_max} reads={reads}x{read_mean}/{read_max} records={records}x{record_mean}/{record_max}"
    )
}

/// The `stream: input` figures since the last call: how far apart the loop sampled input,
/// how old a sample was when sent, how far apart sends were, and what HID wrote on the
/// busiest pad (`hid_updates`) with the pad changes no sample saw (`unseen`).
pub fn take_input_text(hid_updates: u32, unseen: u32) -> String {
    let (samples, gap_mean, gap_max) = SAMPLE_GAP.take();
    let (sent, age_mean, age_max) = SENT_AGE.take();
    let (_, send_mean, send_max) = SEND_GAP.take();
    let waiting = SENT_WAITING.swap(0, Ordering::Relaxed);
    format!(
        "input samples={samples} sample_gap mean/max us={gap_mean}/{gap_max} sent={sent} from_waits={waiting} age mean/max us={age_mean}/{age_max} send_gap mean/max us={send_mean}/{send_max} hid_updates={hid_updates} unseen={unseen} {}",
        take_poll_text()
    )
}

static HOST_SUM_US: AtomicU64 = AtomicU64::new(0);
static HOST_COUNT: AtomicU32 = AtomicU32::new(0);

/// The host processing time the PC sent with a unit that went to the decoder.
pub fn host_processing(host_us: u32) {
    HOST_SUM_US.fetch_add(u64::from(host_us), Ordering::Relaxed);
    HOST_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// The mean host processing time since the last call, 0 when the PC sent none.
pub fn take_host_mean_us() -> u32 {
    let sum = HOST_SUM_US.swap(0, Ordering::Relaxed);
    let count = HOST_COUNT.swap(0, Ordering::Relaxed);
    let mean = sum.checked_div(u64::from(count)).unwrap_or(0);
    u32::try_from(mean).unwrap_or(u32::MAX)
}

/// Where a frame's time goes between its unit arriving and its present returning.
#[derive(Clone, Copy)]
pub enum Stage {
    /// Handing one unit to the decoder.
    Submit,
    /// One decoder poll, with or without a frame.
    Poll,
    /// From a unit's submission until its frame is taken; a multiple of the loop period.
    Output,
    /// Copying a decoded frame out of the decoder's image.
    Readback,
    /// Putting a frame in the renderer's upload slot.
    Upload,
    /// One present call.
    Present,
    /// The loop's wait for the GPU and the display before a turn.
    Settle,
}

const STAGES: usize = 7;

#[derive(Clone, Copy, Default)]
pub struct StageTime {
    pub count: u32,
    pub mean_us: u32,
    pub max_us: u32,
}

struct StageTotal {
    sum_us: AtomicU64,
    count: AtomicU32,
    max_us: AtomicU32,
}

impl StageTotal {
    const fn new() -> Self {
        Self {
            sum_us: AtomicU64::new(0),
            count: AtomicU32::new(0),
            max_us: AtomicU32::new(0),
        }
    }

    fn add(&self, elapsed_ns: u64) {
        let elapsed_us = u32::try_from(elapsed_ns / 1000).unwrap_or(u32::MAX);
        self.sum_us
            .fetch_add(u64::from(elapsed_us), Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.max_us.fetch_max(elapsed_us, Ordering::Relaxed);
    }

    /// Count, mean and max since the last call.
    fn take(&self) -> (u32, u64, u32) {
        let sum = self.sum_us.swap(0, Ordering::Relaxed);
        let count = self.count.swap(0, Ordering::Relaxed);
        let mean = sum.checked_div(u64::from(count)).unwrap_or(0);
        (count, mean, self.max_us.swap(0, Ordering::Relaxed))
    }
}

static READBACK_SUM_US: AtomicU64 = AtomicU64::new(0);
static READBACK_COUNT: AtomicU32 = AtomicU32::new(0);

static STAGE_TOTALS: [StageTotal; STAGES] = [const {
    StageTotal {
        sum_us: AtomicU64::new(0),
        count: AtomicU32::new(0),
        max_us: AtomicU32::new(0),
    }
}; STAGES];

pub fn stage(stage: Stage, started_ns: u64, ended_ns: u64) {
    let elapsed_ns = ended_ns.saturating_sub(started_ns);
    let site = match stage {
        Stage::Submit => Some(Site::Submit),
        Stage::Poll => Some(Site::Poll),
        Stage::Readback => Some(Site::Readback),
        Stage::Upload => Some(Site::Upload),
        Stage::Output | Stage::Present | Stage::Settle => None,
    };
    if let Some(site) = site
        && elapsed_ns > frame_ns().unwrap_or(FRAME_DEFAULT_NS)
    {
        overrun(site, elapsed_ns);
    }
    let elapsed_us = u32::try_from(elapsed_ns / 1000).unwrap_or(u32::MAX);
    let total = &STAGE_TOTALS[stage as usize];
    total
        .sum_us
        .fetch_add(u64::from(elapsed_us), Ordering::Relaxed);
    total.count.fetch_add(1, Ordering::Relaxed);
    total.max_us.fetch_max(elapsed_us, Ordering::Relaxed);
    if matches!(stage, Stage::Readback) {
        READBACK_SUM_US.fetch_add(u64::from(elapsed_us), Ordering::Relaxed);
        READBACK_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// The mean readback time since the last call, kept apart from the session totals the stream
/// report takes. None when no frame was read back.
pub fn take_readback_mean_us() -> Option<u32> {
    let sum = READBACK_SUM_US.swap(0, Ordering::Relaxed);
    let count = READBACK_COUNT.swap(0, Ordering::Relaxed);
    sum.checked_div(u64::from(count))
        .map(|mean| u32::try_from(mean).unwrap_or(u32::MAX))
}

/// The stage times since the last call, in `Stage` order.
pub fn take_stages() -> [StageTime; STAGES] {
    core::array::from_fn(|index| {
        let total = &STAGE_TOTALS[index];
        let sum_us = total.sum_us.swap(0, Ordering::Relaxed);
        let count = total.count.swap(0, Ordering::Relaxed);
        let mean_us = sum_us.checked_div(u64::from(count)).unwrap_or(0);
        StageTime {
            count,
            mean_us: u32::try_from(mean_us).unwrap_or(u32::MAX),
            max_us: total.max_us.swap(0, Ordering::Relaxed),
        }
    })
}

/// The stage times since the last call, as the text of a log line.
pub fn take_stages_text() -> String {
    let [submit, poll, output, readback, upload, present, settle] =
        take_stages().map(|stage| format!("{}x{}/{}", stage.count, stage.mean_us, stage.max_us));
    format!(
        "stages count x mean/max us submit={submit} poll={poll} output={output} readback={readback} upload={upload} present={present} settle={settle}"
    )
}

static WAKE_SUM_US: AtomicU64 = AtomicU64::new(0);
static WAKE_MAX_US: AtomicU32 = AtomicU32::new(0);
static WAKE_HITS: AtomicU32 = AtomicU32::new(0);
static WAKE_MISSES: AtomicU32 = AtomicU32::new(0);
static WAKE_MISSES_TOTAL: AtomicU64 = AtomicU64::new(0);
static WAKE_BUDGET_SUM_US: AtomicU64 = AtomicU64::new(0);

/// One wait of a turn for its unit's frame: how long, out of what budget, and whether the
/// frame came.
pub fn wake(waited_ns: u64, budget_ns: u64, hit: bool) {
    let waited_us = u32::try_from(waited_ns / 1000).unwrap_or(u32::MAX);
    WAKE_SUM_US.fetch_add(u64::from(waited_us), Ordering::Relaxed);
    WAKE_MAX_US.fetch_max(waited_us, Ordering::Relaxed);
    WAKE_BUDGET_SUM_US.fetch_add(budget_ns / 1000, Ordering::Relaxed);
    if hit {
        WAKE_HITS.fetch_add(1, Ordering::Relaxed);
    } else {
        WAKE_MISSES.fetch_add(1, Ordering::Relaxed);
        WAKE_MISSES_TOTAL.fetch_add(1, Ordering::Relaxed);
    }
}

/// Every wake that found nothing ready, since the app started.
pub fn wake_misses_total() -> u64 {
    WAKE_MISSES_TOTAL.load(Ordering::Relaxed)
}

/// The waits since the last call as a log line, None when the turns did not wait.
pub fn take_wake_text() -> Option<String> {
    let hits = WAKE_HITS.swap(0, Ordering::Relaxed);
    let misses = WAKE_MISSES.swap(0, Ordering::Relaxed);
    let sum = WAKE_SUM_US.swap(0, Ordering::Relaxed);
    let max = WAKE_MAX_US.swap(0, Ordering::Relaxed);
    let budget = WAKE_BUDGET_SUM_US.swap(0, Ordering::Relaxed);
    let count = u64::from(hits + misses);
    (count != 0).then(|| {
        format!(
            "wake count x mean/max us waited={count}x{}/{max} budget_mean={} hits={hits} misses={misses}",
            sum / count,
            budget / count
        )
    })
}

pub fn request_idr() {
    IDR_WANTED.store(true, Ordering::Release);
}

pub fn take_idr_request() -> bool {
    IDR_WANTED.swap(false, Ordering::AcqRel)
}

static OVERSIZE_WARNING: AtomicBool = AtomicBool::new(false);

/// Keyframes keep arriving too big for the decoder; the user is asked to lower the bitrate.
pub fn warn_oversize() {
    OVERSIZE_WARNING.store(true, Ordering::Release);
}

pub fn take_oversize_warning() -> bool {
    OVERSIZE_WARNING.swap(false, Ordering::AcqRel)
}

static DECODER_SDK: AtomicBool = AtomicBool::new(false);
static DECODER_SUBMITS: AtomicU32 = AtomicU32::new(0);
static DECODER_BUSY: AtomicU32 = AtomicU32::new(0);
static DECODER_FRAMES: AtomicU32 = AtomicU32::new(0);
static DECODER_ERRORS: AtomicU32 = AtomicU32::new(0);
static DECODE_SUM_US: AtomicU64 = AtomicU64::new(0);
static DECODE_MAX_US: AtomicU32 = AtomicU32::new(0);
static WAIT_SUM_US: AtomicU64 = AtomicU64::new(0);
static WAIT_MAX_US: AtomicU32 = AtomicU32::new(0);
static SERVICE_SUM_US: AtomicU64 = AtomicU64::new(0);
static SERVICE_MAX_US: AtomicU32 = AtomicU32::new(0);
static IN_FLIGHT_SUM: AtomicU32 = AtomicU32::new(0);
static IN_FLIGHT_COUNT: AtomicU32 = AtomicU32::new(0);
static IN_FLIGHT_MAX: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
pub enum DecoderEvent {
    Submit,
    Busy,
    Error,
}

/// Whether the counters below belong to the SDK decoder object or to our low-level session,
/// set when a decoder opens.
pub fn decoder_path(sdk_object: bool) {
    DECODER_SDK.store(sdk_object, Ordering::Relaxed);
}

pub fn decoder(event: DecoderEvent) {
    let counter = match event {
        DecoderEvent::Submit => &DECODER_SUBMITS,
        DecoderEvent::Busy => &DECODER_BUSY,
        DecoderEvent::Error => &DECODER_ERRORS,
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// A frame first seen finished at `decoded_ns`, its unit submitted at `submitted_ns` and taken
/// up by the decoder at `started_ns` (see `DecoderQueue`).
pub fn decoded(submitted_ns: u64, started_ns: u64, decoded_ns: u64) {
    let add = |sum: &AtomicU64, max: &AtomicU32, from_ns: u64, to_ns: u64| {
        let us = u32::try_from(to_ns.saturating_sub(from_ns) / 1000).unwrap_or(u32::MAX);
        sum.fetch_add(u64::from(us), Ordering::Relaxed);
        max.fetch_max(us, Ordering::Relaxed);
    };
    DECODER_FRAMES.fetch_add(1, Ordering::Relaxed);
    add(&DECODE_SUM_US, &DECODE_MAX_US, submitted_ns, decoded_ns);
    add(&WAIT_SUM_US, &WAIT_MAX_US, submitted_ns, started_ns);
    add(&SERVICE_SUM_US, &SERVICE_MAX_US, started_ns, decoded_ns);
}

static UNIT_BYTES_SUM: AtomicU64 = AtomicU64::new(0);
static UNIT_BYTES_MAX: AtomicU32 = AtomicU32::new(0);
static LARGEST_SERVICE_US: AtomicU32 = AtomicU32::new(0);
static SMALL_SERVICE_SUM_US: AtomicU64 = AtomicU64::new(0);
static SMALL_UNITS: AtomicU32 = AtomicU32::new(0);
static LARGE_SERVICE_SUM_US: AtomicU64 = AtomicU64::new(0);
static LARGE_UNITS: AtomicU32 = AtomicU32::new(0);
/// Units from this size count as large for `service_large`: Quality averages about 48 KB a
/// unit, Balanced 16 KB.
const LARGE_UNIT_BYTES: usize = 32 << 10;

/// A decoded unit's size and how long the decoder spent on it, to tell whether its time
/// grows with the bits.
pub fn decoded_unit(bytes: usize, service_ns: u64) {
    let bytes32 = u32::try_from(bytes).unwrap_or(u32::MAX);
    let service_us = u32::try_from(service_ns / 1000).unwrap_or(u32::MAX);
    UNIT_BYTES_SUM.fetch_add(u64::from(bytes32), Ordering::Relaxed);
    if bytes32 >= UNIT_BYTES_MAX.load(Ordering::Relaxed) {
        UNIT_BYTES_MAX.store(bytes32, Ordering::Relaxed);
        LARGEST_SERVICE_US.store(service_us, Ordering::Relaxed);
    }
    let (sum, count) = if bytes >= LARGE_UNIT_BYTES {
        (&LARGE_SERVICE_SUM_US, &LARGE_UNITS)
    } else {
        (&SMALL_SERVICE_SUM_US, &SMALL_UNITS)
    };
    sum.fetch_add(u64::from(service_us), Ordering::Relaxed);
    count.fetch_add(1, Ordering::Relaxed);
}

/// How many units the decoder holds right after one went in, the new one included.
pub fn in_flight(units: usize) {
    let units = u32::try_from(units).unwrap_or(u32::MAX);
    IN_FLIGHT_SUM.fetch_add(units, Ordering::Relaxed);
    IN_FLIGHT_COUNT.fetch_add(1, Ordering::Relaxed);
    IN_FLIGHT_MAX.fetch_max(units, Ordering::Relaxed);
}

/// The decoder counters since the last call as a log line, None when nothing was submitted.
pub fn take_decoder_text() -> Option<String> {
    let submits = DECODER_SUBMITS.swap(0, Ordering::Relaxed);
    let busy = DECODER_BUSY.swap(0, Ordering::Relaxed);
    let frames = DECODER_FRAMES.swap(0, Ordering::Relaxed);
    let errors = DECODER_ERRORS.swap(0, Ordering::Relaxed);
    let mean_max = |sum: &AtomicU64, max: &AtomicU32| {
        let sum = sum.swap(0, Ordering::Relaxed);
        let max = max.swap(0, Ordering::Relaxed);
        format!("{}/{max}", sum.checked_div(u64::from(frames)).unwrap_or(0))
    };
    let decode = mean_max(&DECODE_SUM_US, &DECODE_MAX_US);
    let wait = mean_max(&WAIT_SUM_US, &WAIT_MAX_US);
    let service = mean_max(&SERVICE_SUM_US, &SERVICE_MAX_US);
    let depth_sum = IN_FLIGHT_SUM.swap(0, Ordering::Relaxed);
    let depth_count = IN_FLIGHT_COUNT.swap(0, Ordering::Relaxed);
    let depth_max = IN_FLIGHT_MAX.swap(0, Ordering::Relaxed);
    let depth_x10 = (depth_sum * 10).checked_div(depth_count).unwrap_or(0);
    let unit_mean = UNIT_BYTES_SUM
        .swap(0, Ordering::Relaxed)
        .checked_div(u64::from(frames))
        .unwrap_or(0);
    let unit_max = UNIT_BYTES_MAX.swap(0, Ordering::Relaxed);
    let largest_us = LARGEST_SERVICE_US.swap(0, Ordering::Relaxed);
    let by_size = |sum: &AtomicU64, count: &AtomicU32| {
        let count = count.swap(0, Ordering::Relaxed);
        let mean = sum
            .swap(0, Ordering::Relaxed)
            .checked_div(u64::from(count))
            .unwrap_or(0);
        format!("{count}x{mean}")
    };
    let small = by_size(&SMALL_SERVICE_SUM_US, &SMALL_UNITS);
    let large = by_size(&LARGE_SERVICE_SUM_US, &LARGE_UNITS);
    let path = if DECODER_SDK.load(Ordering::Relaxed) {
        "Sdk"
    } else {
        "Copy"
    };
    (submits + busy + frames + errors != 0).then(|| {
        format!(
            "decoder path={path} submits={submits} busy={busy} frames={frames} errors={errors} decode mean/max us={decode} wait mean/max us={wait} service mean/max us={service} in_flight mean/max={}.{}/{depth_max} unit_bytes mean/max={unit_mean}/{unit_max} largest_service_us={largest_us} service_small={small} service_large={large}",
            depth_x10 / 10,
            depth_x10 % 10
        )
    })
}

static SHOWN_LATE: AtomicU32 = AtomicU32::new(0);
static DISCARDED: AtomicU32 = AtomicU32::new(0);
static DISCARDED_TOTAL: AtomicU64 = AtomicU64::new(0);
static LAST_LATE_NS: AtomicU64 = AtomicU64::new(0);
static LATE_GAP_SUM_MS: AtomicU64 = AtomicU64::new(0);
static LATE_GAPS: AtomicU32 = AtomicU32::new(0);
static LATE_GAP_MIN_MS: AtomicU64 = AtomicU64::new(u64::MAX);
static LATE_GAP_MAX_MS: AtomicU64 = AtomicU64::new(0);
static VBLANK_NS: AtomicU64 = AtomicU64::new(0);
static READY_PHASES: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static VRR: AtomicBool = AtomicBool::new(false);
static PACER: AtomicBool = AtomicBool::new(false);
static HOLDS: AtomicU32 = AtomicU32::new(0);
static HOLD_SUM_US: AtomicU64 = AtomicU64::new(0);
static HOLD_MAX_US: AtomicU32 = AtomicU32::new(0);
static PACER_EARLY: AtomicU32 = AtomicU32::new(0);
static PACER_LATE: AtomicU32 = AtomicU32::new(0);
static EDGE_SPLITS: AtomicU32 = AtomicU32::new(0);
static EDGE_REFRESHES: AtomicU32 = AtomicU32::new(0);

/// An acquire that had to wait returns at a refresh: the reference for frame phases.
const VBLANK_WAIT_NS: u64 = 500_000;

/// Whether the display refreshes when a frame is presented, set on every display poll.
pub fn set_vrr(vrr: bool) {
    VRR.store(vrr, Ordering::Relaxed);
}

pub fn vrr() -> bool {
    VRR.load(Ordering::Relaxed)
}

/// Whether Smooth motion is on, set on every display poll. It acts only with VRR.
pub fn set_pacer(pacer: bool) {
    PACER.store(pacer, Ordering::Relaxed);
}

pub fn pacer() -> bool {
    PACER.load(Ordering::Relaxed)
}

/// A frame Smooth motion found over half a period from its tick, early or late.
pub fn off_tick(early: bool) {
    match early {
        true => PACER_EARLY.fetch_add(1, Ordering::Relaxed),
        false => PACER_LATE.fetch_add(1, Ordering::Relaxed),
    };
}

/// A socket read that split around the edge, see `Backlog::read`.
pub fn edge_split() {
    EDGE_SPLITS.fetch_add(1, Ordering::Relaxed);
}

/// A refresh on which `Backlog` keeps a one-frame backlog after a split read.
pub fn edge_refresh() {
    EDGE_REFRESHES.fetch_add(1, Ordering::Relaxed);
}

/// A frame Smooth motion held before its present, 0 when shown at once.
pub fn held(hold_ns: u64) {
    let hold_us = u32::try_from(hold_ns / 1000).unwrap_or(u32::MAX);
    HOLDS.fetch_add(1, Ordering::Relaxed);
    HOLD_SUM_US.fetch_add(u64::from(hold_us), Ordering::Relaxed);
    HOLD_MAX_US.fetch_max(hold_us, Ordering::Relaxed);
}

static CAPTURE_GAPS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
static SKIPPED_TICKS: AtomicU32 = AtomicU32::new(0);
static OVERSLEEPS: AtomicU32 = AtomicU32::new(0);
static OVERSLEEP_SUM_US: AtomicU64 = AtomicU64::new(0);
static OVERSLEEP_MAX_US: AtomicU32 = AtomicU32::new(0);
static SPACINGS: AtomicU32 = AtomicU32::new(0);
static SPACING_SUM_US: AtomicI64 = AtomicI64::new(0);
static SPACING_SQUARES: AtomicU64 = AtomicU64::new(0);
static SPACING_MAX_US: AtomicU32 = AtomicU32::new(0);

/// A delivered frame's capture gap from the one before, in stream periods.
pub fn capture_gap(periods: u32) {
    CAPTURE_GAPS[(periods.max(1) - 1).min(3) as usize].fetch_add(1, Ordering::Relaxed);
}

/// Smooth motion's clock passed over a capture the host skipped.
pub fn skipped_tick() {
    SKIPPED_TICKS.fetch_add(1, Ordering::Relaxed);
}

/// A new frame's present gap from the last one minus their capture gap.
pub fn spacing(error_ns: i64) {
    let error_us = error_ns / 1000;
    SPACINGS.fetch_add(1, Ordering::Relaxed);
    SPACING_SUM_US.fetch_add(error_us, Ordering::Relaxed);
    SPACING_SQUARES.fetch_add(error_us.unsigned_abs().pow(2), Ordering::Relaxed);
    SPACING_MAX_US.fetch_max(
        u32::try_from(error_us.unsigned_abs()).unwrap_or(u32::MAX),
        Ordering::Relaxed,
    );
}

/// How far a hold's sleep went past its end.
pub fn oversleep(over_ns: u64) {
    let over_us = u32::try_from(over_ns / 1000).unwrap_or(u32::MAX);
    OVERSLEEPS.fetch_add(1, Ordering::Relaxed);
    OVERSLEEP_SUM_US.fetch_add(u64::from(over_us), Ordering::Relaxed);
    OVERSLEEP_MAX_US.fetch_max(over_us, Ordering::Relaxed);
}

/// The capture side of pacing a second: gaps by 1, 2, 3 and 4 or more periods, ticks Smooth
/// motion passed over, present gap minus capture gap for new frames one or two periods
/// apart, and how far holds overslept.
pub fn take_timestamps_text() -> String {
    let gaps = CAPTURE_GAPS
        .each_ref()
        .map(|count| count.swap(0, Ordering::Relaxed));
    let spacings = i64::from(SPACINGS.swap(0, Ordering::Relaxed));
    let spacing_mean = SPACING_SUM_US
        .swap(0, Ordering::Relaxed)
        .checked_div(spacings)
        .unwrap_or(0);
    let spacing_sd = SPACING_SQUARES
        .swap(0, Ordering::Relaxed)
        .checked_div(spacings as u64)
        .map_or(0, |square| {
            square
                .saturating_sub(spacing_mean.unsigned_abs().pow(2))
                .isqrt()
        });
    let oversleeps = u64::from(OVERSLEEPS.swap(0, Ordering::Relaxed));
    format!(
        "timestamps capture_gaps 1/2/3/4+={}/{}/{}/{} skipped_ticks={} \
         spacing_error sd/max us={spacing_sd}/{} oversleep mean/max us={}/{}",
        gaps[0],
        gaps[1],
        gaps[2],
        gaps[3],
        SKIPPED_TICKS.swap(0, Ordering::Relaxed),
        SPACING_MAX_US.swap(0, Ordering::Relaxed),
        OVERSLEEP_SUM_US
            .swap(0, Ordering::Relaxed)
            .checked_div(oversleeps)
            .unwrap_or(0),
        OVERSLEEP_MAX_US.swap(0, Ordering::Relaxed)
    )
}

/// A finished frame left in the decoder for the next refresh, behind one waiting to be shown.
/// The time since the last one tells a clock drift, evenly spaced, from arrival jitter.
pub fn shown_late(now_ns: u64) {
    SHOWN_LATE.fetch_add(1, Ordering::Relaxed);
    let last = LAST_LATE_NS.swap(now_ns, Ordering::Relaxed);
    if last == 0 {
        return;
    }
    let gap_ms = now_ns.saturating_sub(last) / 1_000_000;
    LATE_GAP_SUM_MS.fetch_add(gap_ms, Ordering::Relaxed);
    LATE_GAPS.fetch_add(1, Ordering::Relaxed);
    LATE_GAP_MIN_MS.fetch_min(gap_ms, Ordering::Relaxed);
    LATE_GAP_MAX_MS.fetch_max(gap_ms, Ordering::Relaxed);
}

/// A frame replaced by a newer one before it was shown.
pub fn discarded() {
    DISCARDED.fetch_add(1, Ordering::Relaxed);
    DISCARDED_TOTAL.fetch_add(1, Ordering::Relaxed);
}

/// Every frame replaced before it was shown, since the app started.
pub fn discarded_total() -> u64 {
    DISCARDED_TOTAL.load(Ordering::Relaxed)
}

/// An acquire returned after `waited_ns`.
pub fn acquired(now_ns: u64, waited_ns: u64) {
    if waited_ns >= VBLANK_WAIT_NS {
        VBLANK_NS.store(now_ns, Ordering::Relaxed);
    }
}

/// A frame came out of the decoder: counts the quarter of the refresh it finished in.
pub fn frame_ready(now_ns: u64) {
    let vblank = VBLANK_NS.load(Ordering::Relaxed);
    let Some(frame_ns) = frame_ns() else {
        return;
    };
    let since = now_ns.saturating_sub(vblank);
    if vblank == 0 || since > 1_000_000_000 {
        return;
    }
    let quarter = (since % frame_ns * 4 / frame_ns) as usize;
    READY_PHASES[quarter.min(3)].fetch_add(1, Ordering::Relaxed);
}

/// Frames held back and replaced since the last call, the spacing of the held ones and the
/// quarter of the refresh frames finished in, counted from the last refresh an acquire saw.
/// Then, from the last window, how long shown frames sat finished in the decoder and how
/// evenly they were presented.
pub fn take_pacing_text() -> String {
    let gaps = LATE_GAPS.swap(0, Ordering::Relaxed);
    let sum = LATE_GAP_SUM_MS.swap(0, Ordering::Relaxed);
    let min = LATE_GAP_MIN_MS.swap(u64::MAX, Ordering::Relaxed);
    let max = LATE_GAP_MAX_MS.swap(0, Ordering::Relaxed);
    let phase = |quarter: usize| READY_PHASES[quarter].swap(0, Ordering::Relaxed);
    let window = latest().unwrap_or_default();
    let holds = HOLDS.swap(0, Ordering::Relaxed);
    let hold_sum_us = HOLD_SUM_US.swap(0, Ordering::Relaxed);
    format!(
        "pacing vrr={} pacer={} late={} discarded={} late_gap_ms mean/min/max={}/{}/{} ready_quarter={}/{}/{}/{} parked mean/max us={}/{} parked_frames={} present_gap sd/max us={}/{} gaps_over={} hold mean/max us={}/{} off_tick early/late={}/{} edge splits/refreshes={}/{}",
        vrr(),
        pacer(),
        SHOWN_LATE.swap(0, Ordering::Relaxed),
        DISCARDED.swap(0, Ordering::Relaxed),
        sum.checked_div(u64::from(gaps)).unwrap_or(0),
        if gaps == 0 { 0 } else { min },
        max,
        phase(0),
        phase(1),
        phase(2),
        phase(3),
        window.parked_mean_us,
        window.parked_max_us,
        window.parked_frames,
        window.gap_sd_us,
        window.gap_max_us,
        window.gaps_over,
        hold_sum_us.checked_div(u64::from(holds)).unwrap_or(0),
        HOLD_MAX_US.swap(0, Ordering::Relaxed),
        PACER_EARLY.swap(0, Ordering::Relaxed),
        PACER_LATE.swap(0, Ordering::Relaxed),
        EDGE_SPLITS.swap(0, Ordering::Relaxed),
        EDGE_REFRESHES.swap(0, Ordering::Relaxed)
    )
}

/// A blocking call of the stream that took longer than a frame.
#[derive(Clone, Copy, Debug)]
pub enum Site {
    Submit,
    Poll,
    Readback,
    Upload,
    /// The present's wait for a flight of the GPU.
    Flight,
    /// The present's wait for a swapchain image.
    Acquire,
}

const SITES: usize = 6;
const SITE_NAMES: [&str; SITES] = ["submit", "poll", "readback", "upload", "flight", "acquire"];
/// The frame overruns are measured against before the display's rate is known.
const FRAME_DEFAULT_NS: u64 = 16_666_667;

static FRAME_NS: AtomicU64 = AtomicU64::new(0);
static REFRESH_HZ: AtomicU32 = AtomicU32::new(0);
static OVERRUNS: [AtomicU32; SITES] = [const { AtomicU32::new(0) }; SITES];
static OVERRUN_MAX_US: [AtomicU32; SITES] = [const { AtomicU32::new(0) }; SITES];

/// The display's refresh, which bounds the stream's waits. 0 leaves it unknown.
pub fn set_refresh_hz(hz: u32) {
    let frame_ns = 1_000_000_000u64.checked_div(u64::from(hz)).unwrap_or(0);
    FRAME_NS.store(frame_ns, Ordering::Relaxed);
    REFRESH_HZ.store(hz, Ordering::Relaxed);
}

/// The display's nominal refresh, None until the display reported it.
pub fn refresh_hz() -> Option<u32> {
    Some(REFRESH_HZ.load(Ordering::Relaxed)).filter(|hz| *hz != 0)
}

/// One refresh of the display, None until the display reported its rate.
pub fn frame_ns() -> Option<u64> {
    Some(FRAME_NS.load(Ordering::Relaxed)).filter(|frame_ns| *frame_ns != 0)
}

pub fn overrun(site: Site, took_ns: u64) {
    let took_us = u32::try_from(took_ns / 1000).unwrap_or(u32::MAX);
    OVERRUNS[site as usize].fetch_add(1, Ordering::Relaxed);
    OVERRUN_MAX_US[site as usize].fetch_max(took_us, Ordering::Relaxed);
}

/// The overruns since the last call by site, as count/longest ms, None when there were none.
pub fn take_overruns_text() -> Option<String> {
    let mut text = String::new();
    for (site, name) in SITE_NAMES.iter().enumerate() {
        let count = OVERRUNS[site].swap(0, Ordering::Relaxed);
        let max_us = OVERRUN_MAX_US[site].swap(0, Ordering::Relaxed);
        if count != 0 {
            text.push_str(&format!(" {name}={count}/{}", max_us.div_ceil(1000)));
        }
    }
    (!text.is_empty()).then(|| format!("overruns count/max_ms{text}"))
}
