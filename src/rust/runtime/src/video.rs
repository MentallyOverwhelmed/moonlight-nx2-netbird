//! Stream video: decoder submission, loss recovery, presentation of decoded frames copied out
//! of the decoder and pacing statistics.

extern crate alloc;

use crate::{
    render::{self, Renderer},
    render_platform as platform,
    stream_stats::{self, Stage},
};
use alloc::{format, string::String};
use core::cell::Cell;
use moonlight_nx2_app::media::Pump;
use moonlight_nx2_core::{
    codec::{Capabilities, Codec, Depth},
    decoder::{self, Backend, Decoder, FrameInfo, Hosted, Placed, SURFACES},
    frame::{Frame, Layout, Matrix, Plane},
    media::Header,
    recovery::{self, Decision, Recovery},
    stats::{Backlog, DRAIN_FRAMES, DecoderQueue, Pacer, Pacing, Stages, Standing, StreamStats},
    timestamps::Timestamps,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Unverified,
    Closed,
    Decoder(decoder::Error),
    Renderer(render::Error),
}

#[derive(Clone, Copy)]
pub struct Config {
    pub decoder: decoder::Config,
    pub fps: u32,
    pub matrix: Matrix,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub accepted_units: u64,
    pub accepted_bytes: u64,
    pub decoded: u64,
    pub uploaded: u64,
    pub dropped: u64,
    /// Uploaded frames a newer one replaced before the display turned: a backlog worked off,
    /// not a loss.
    pub caught_up: u64,
    /// Turns that held a finished frame back for the next refresh, behind the one waiting to
    /// be shown, instead of replacing it.
    pub late: u64,
    /// Frames shown from the renderer's second slot, kept there to make room in the decoder.
    pub kept: u64,
    /// Units the decoder had no room for, offered again later.
    pub refused: u64,
    /// Units over the decoder's `input_max`, dropped until the next keyframe.
    pub oversize: u64,
    pub presented: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Presentation {
    pub received_us: Option<u64>,
    pub presented_us: u64,
}

#[derive(Clone, Copy)]
struct Arrival {
    pts_us: u64,
    received_us: Option<u64>,
    submitted_ns: u64,
    /// Sunshine gave a processing time: a captured frame, not a repeat of the last one.
    processed: bool,
}

/// A frame copied into the renderer's second slot while another waits for its present.
#[derive(Clone, Copy)]
struct Kept {
    slot: usize,
    layout: Layout,
    arrival: Option<u64>,
    timing: DecoderTiming,
    pts_us: u64,
    repeat: bool,
}

/// What became of a frame taken from the decoder.
enum Taken {
    Dropped,
    Shown,
    Kept(usize, Layout),
}

/// When a frame's unit went to the decoder, when the decoder took it up, when its frame was
/// first seen finished and when it was taken.
#[derive(Clone, Copy)]
struct DecoderTiming {
    submitted: u64,
    started: u64,
    ready: u64,
    decoded: u64,
    /// The frame finished in an earlier turn than the one that took it.
    left: bool,
}

impl DecoderTiming {
    /// How long the frame was in the decoder before it was taken.
    fn waited_ns(&self) -> u64 {
        self.decoded.saturating_sub(self.submitted)
    }
}

#[derive(Default)]
struct Timing {
    window_ns: u64,
    frames: u64,
    decode_us: u64,
    decode_max_us: u64,
    latency_us: u64,
    latency_max_us: u64,
    stages: Stages,
    pacing: Pacing,
    dropped_start: u64,
    presented_start: u64,
}

impl Timing {
    fn record(&mut self, received_us: Option<u64>, decoder: DecoderTiming, returned: u64) {
        let DecoderTiming {
            submitted,
            started,
            ready,
            decoded,
            left,
        } = decoder;
        let received = received_us.map(|received_us| received_us.saturating_mul(1000));
        self.stages
            .record(received, submitted, started, decoded, returned);
        self.pacing.parked(decoded.saturating_sub(ready), left);
        let decode_us = decoded.saturating_sub(submitted) / 1000;
        let latency_us = returned.saturating_sub(submitted) / 1000;
        self.frames += 1;
        self.decode_us += decode_us;
        self.decode_max_us = self.decode_max_us.max(decode_us);
        self.latency_us += latency_us;
        self.latency_max_us = self.latency_max_us.max(latency_us);
    }

    fn summarize(&mut self, now: u64, stats: &Stats, recovery: recovery::Counters) {
        if self.window_ns == 0 {
            self.restart(now, stats);
            return;
        }
        let elapsed = now.saturating_sub(self.window_ns);
        if elapsed < 1_000_000_000 {
            return;
        }
        let frames = self.frames.max(1);
        let (input_mean_us, input_max_us) = crate::stream_stats::take_input();
        let clamp = |value: u64| u32::try_from(value).unwrap_or(u32::MAX);
        crate::stream_stats::publish(StreamStats {
            window_ms: clamp(elapsed / 1_000_000),
            fps_x10: clamp(
                stats.presented.saturating_sub(self.presented_start) * 10_000_000_000 / elapsed,
            ),
            decode_mean_us: crate::stream_stats::take_readback_mean_us()
                .unwrap_or_else(|| clamp(self.decode_us / frames)),
            decode_max_us: clamp(self.decode_max_us),
            latency_mean_us: clamp(self.latency_us / frames),
            latency_max_us: clamp(self.latency_max_us),
            input_mean_us,
            input_max_us,
            presented: clamp(self.frames),
            dropped: clamp(stats.dropped.saturating_sub(self.dropped_start)),
            idr_requests: clamp(recovery.idr_requests),
            frames_skipped: clamp(recovery.frames_skipped),
            host_mean_us: crate::stream_stats::take_host_mean_us(),
            received: self.stages.received,
            receive_mean_us: self.stages.receive_mean_us().unwrap_or(0),
            decoder_wait_mean_us: self.stages.wait_mean_us().unwrap_or(0),
            decoder_mean_us: self.stages.decode_mean_us().unwrap_or(0),
            display_mean_us: self.stages.display_mean_us().unwrap_or(0),
            parked_mean_us: self.pacing.parked_mean_us().unwrap_or(0),
            parked_max_us: self.pacing.parked_max_us,
            parked_frames: self.pacing.parked_frames,
            gap_sd_us: self.pacing.gap_sd_us().unwrap_or(0),
            gap_max_us: self.pacing.gap_max_us,
            gaps_over: self.pacing.gaps_over,
        });
        self.restart(now, stats);
    }

    fn restart(&mut self, now: u64, stats: &Stats) {
        *self = Self {
            window_ns: now,
            dropped_start: stats.dropped,
            presented_start: stats.presented,
            ..Self::default()
        };
    }
}

/// How long a finished frame waits for an upload slot. The slot of the frame before last is
/// still read by the GPU for a moment after its present.
const STAGING_WAIT_NS: u64 = 2_000_000;
/// The frame whose picture is measured once a stream, a second in at 120 frames a second.
#[cfg(feature = "frame-detail")]
const DETAIL_FRAME: u64 = 120;
/// The share of a turn, in percent, a turn may spend waiting for its unit's frame. The rest
/// is left for the upload, the present and input.
const WAKE_SHARE: u64 = 55;
const TURN_MIN_NS: u64 = 4_000_000;
const TURN_MAX_NS: u64 = 34_000_000;
/// The longest a wait for the decoder goes without pumping audio.
const SLICE_NS: u64 = 1_000_000;
/// How often a wait with nothing in the decoder reads the video socket.
const SOCKET_SLICE_NS: u64 = 250_000;
/// Refreshes in a row a full decoder may hold a frame back before one is replaced: a burst
/// of two frames costs a refresh of latency, a backlog that stays is worked off.
const CATCH_UP_TURNS: u32 = 2;
/// With VRR, how long a turn without a finished frame waits for one before the loop goes
/// round again.
const ARRIVAL_WAIT_NS: u64 = 2_000_000;
/// With VRR, the longest the picture goes without a present while no frame comes.
const HOLD_NS: u64 = 34_000_000;

/// Copies a frame into a free slot: shown on the next present, or held there when `keep`.
fn copy_in(renderer: &mut Renderer, frame: &Frame<'_>, keep: bool) -> Result<Taken, render::Error> {
    match keep {
        true => renderer
            .stage(frame)
            .map(|(slot, layout)| Taken::Kept(slot, layout)),
        false => renderer.upload(frame).map(|_| Taken::Shown),
    }
}

fn pump(audio: &mut dyn Pump) {
    let now_ms = platform::now_ns() / 1_000_000;
    audio.pump(now_ms);
    audio.listen(now_ms);
}

/// Checks without waiting whether the oldest unit's frame has finished, noting when it was
/// first seen so.
fn glance<B: Backend<N>, const N: usize>(
    decoder: &mut Decoder<'_, B, N>,
    ready_ns: &mut Option<u64>,
) -> Result<(), decoder::Error> {
    if ready_ns.is_none() && decoder.pending_units() != 0 && decoder.wait(0)? {
        *ready_ns = Some(platform::now_ns());
    }
    Ok(())
}

/// Pumps audio while a present waits and glances at the decoder, so a frame that finishes
/// meanwhile is seen finished then rather than when it is taken.
struct Watch<'w, 'a, B: Backend<N>, const N: usize> {
    decoder: &'w mut Decoder<'a, B, N>,
    ready_ns: &'w mut Option<u64>,
    audio: &'w mut dyn Pump,
    error: Option<decoder::Error>,
}

impl<B: Backend<N>, const N: usize> Pump for Watch<'_, '_, B, N> {
    fn pump(&mut self, now_ms: u64) {
        self.audio.pump(now_ms);
        self.audio.listen(now_ms);
        if self.error.is_none()
            && let Err(error) = glance(self.decoder, self.ready_ns)
        {
            self.error = Some(error);
        }
    }
}

/// When the current turn started and how long turns last, for the wait in `wake`.
#[derive(Default)]
struct Turns {
    started_ns: u64,
    period_ns: u64,
    waited: bool,
}

impl Turns {
    fn start(&mut self, now_ns: u64) {
        let elapsed = now_ns.saturating_sub(self.started_ns);
        if self.started_ns != 0 && (TURN_MIN_NS..=TURN_MAX_NS).contains(&elapsed) {
            self.period_ns = match self.period_ns {
                0 => elapsed,
                period => (period * 7 + elapsed) / 8,
            };
        }
        self.started_ns = now_ns;
        self.waited = false;
    }

    /// Lets the turn wait again, up to what is left of its share.
    fn resume(&mut self) {
        self.waited = false;
    }

    /// What is left of this turn's wait, None when the turn already waited or its length is
    /// not known yet.
    fn budget_ns(&mut self, now_ns: u64) -> Option<u64> {
        if self.waited || self.period_ns == 0 {
            return None;
        }
        self.waited = true;
        let deadline = self.started_ns + self.period_ns * WAKE_SHARE / 100;
        Some(deadline.saturating_sub(now_ns)).filter(|budget| *budget != 0)
    }
}

pub struct Video<'a, B: Backend<N>, const N: usize = SURFACES> {
    decoder: Decoder<'a, B, N>,
    codec: Codec,
    recovery: Recovery,
    matrix: Matrix,
    failure: Option<Error>,
    pending: bool,
    closed: bool,
    stats: Stats,
    arrivals: [Option<Arrival>; decoder::UNITS],
    pending_arrival: Option<u64>,
    pending_timing: Option<DecoderTiming>,
    kept: Option<Kept>,
    queue: DecoderQueue,
    /// Presents in a row that found a frame waiting and the decoder full.
    late_turns: u32,
    backlog: Backlog,
    /// Units put in the decoder since the last present, without VRR.
    units_read: u32,
    standing: Standing,
    pacer: Pacer,
    timestamps: Timestamps,
    /// The capture time of the frame waiting to be shown, and whether it is the host's repeat
    /// of the last frame, stamped with its send time.
    pending_pts_us: u64,
    pending_repeat: bool,
    /// Captures the host skipped before the frame waiting to be shown.
    pending_missed: u32,
    /// The last new frame shown: its capture time and when it was presented.
    last_shown: Option<(u64, u64)>,
    /// The last accepted unit's timestamp, and whether Sunshine sends processing times.
    last_pts_us: Option<u64>,
    processing_seen: bool,
    last_present_ns: u64,
    /// When the oldest unit's frame was first seen finished, until it is taken.
    ready_ns: Option<u64>,
    /// One frame of the stream, and when the last frame was presented.
    frame_ns: u64,
    last_frame_ns: u64,
    timing: Timing,
    presentation: Option<Presentation>,
    turns: Turns,
    /// The renderer's import each surface held in the backend's memory is copied from.
    imports: [Option<usize>; N],
    /// Whether frames in the backend's memory are imported, once the first one shows it.
    host_import: Option<bool>,
}

impl<'a, B: Backend<N>, const N: usize> Video<'a, B, N> {
    pub fn open(
        backend: B,
        config: Config,
        capabilities: &Capabilities,
        retired: &'a Cell<bool>,
        frames: [&'a mut [u8]; decoder::FRAMES],
    ) -> Result<Self, Error> {
        if !capabilities.supports(
            config.decoder.codec,
            Depth::Eight,
            config.decoder.display,
            config.fps,
        ) {
            return Err(Error::Unverified);
        }
        if platform::process_retired() {
            retired.set(true);
            return Err(Error::Decoder(decoder::Error::Retired));
        }
        let decoder = match Decoder::open(backend, config.decoder, retired, frames) {
            Ok(decoder) => decoder,
            Err(error) => {
                if retired.get() {
                    platform::retire_process();
                }
                return Err(Error::Decoder(error));
            }
        };
        Ok(Self {
            decoder,
            codec: config.decoder.codec,
            recovery: Recovery::default(),
            matrix: config.matrix,
            failure: None,
            pending: false,
            closed: false,
            stats: Stats::default(),
            arrivals: [None; decoder::UNITS],
            pending_arrival: None,
            pending_timing: None,
            kept: None,
            queue: DecoderQueue::default(),
            late_turns: 0,
            backlog: Backlog::default(),
            units_read: 0,
            standing: Standing::default(),
            pacer: Pacer::new(1_000_000_000 / u64::from(config.fps.max(1))),
            timestamps: Timestamps::new(1_000_000_000 / u64::from(config.fps.max(1))),
            pending_pts_us: 0,
            pending_repeat: false,
            pending_missed: 0,
            last_shown: None,
            last_pts_us: None,
            processing_seen: false,
            last_present_ns: 0,
            ready_ns: None,
            frame_ns: 1_000_000_000 / u64::from(config.fps.max(1)),
            last_frame_ns: 0,
            timing: Timing::default(),
            presentation: None,
            turns: Turns::default(),
            imports: [None; N],
            host_import: None,
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }
    pub fn failure(&self) -> Option<Error> {
        self.failure
    }

    pub fn take_presentation(&mut self) -> Option<Presentation> {
        self.presentation.take()
    }

    pub fn pending(&self) -> bool {
        !self.closed && (self.pending || self.kept.is_some() || self.decoder.pending_units() != 0)
    }

    fn fail(&mut self, error: Error) -> Error {
        if self.failure.is_none() {
            match self.decoder.rejected() {
                Some(rejected) => platform::log(&format!(
                    "video: failed {error:?} on {} of {:?}",
                    rejected.reason, rejected.output
                )),
                None => match (error, self.decoder.invalid_reason()) {
                    (Error::Decoder(decoder::Error::Invalid), Some(reason)) => {
                        platform::log(&format!("video: failed {error:?}, {reason}"))
                    }
                    _ => platform::log(&format!("video: failed {error:?}")),
                },
            }
        }
        if matches!(
            error,
            Error::Decoder(decoder::Error::Uncertain | decoder::Error::Retired)
                | Error::Renderer(render::Error::Retained)
        ) {
            self.decoder.retire();
            platform::retire_process();
        }
        self.failure = Some(error);
        error
    }

    fn active(&mut self) -> Result<(), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if platform::process_retired() {
            return Err(self.fail(Error::Renderer(render::Error::Retained)));
        }
        self.failure.map_or(Ok(()), Err)
    }

    pub fn submit(&mut self, header: &Header, bytes: &[u8]) -> Result<(), Error> {
        self.submit_timed(header, bytes, None)
    }

    pub fn submit_timed(
        &mut self,
        header: &Header,
        bytes: &[u8],
        received_us: Option<u64>,
    ) -> Result<(), Error> {
        self.active()?;
        if header.payload_bytes as usize != bytes.len() {
            platform::log(&format!(
                "video: unit {} declares {} bytes and carries {}",
                header.sequence,
                header.payload_bytes,
                bytes.len()
            ));
            return Err(self.fail(Error::Decoder(decoder::Error::Invalid)));
        }
        let submitted_ns = platform::now_ns();
        let keyframe = recovery::keyframe(self.codec, bytes);
        let decision = self.recovery.unit(
            header.sequence,
            keyframe,
            header.pts_us,
            submitted_ns / 1_000_000,
        );
        self.forward_idr_request();
        if decision == Decision::Skip {
            return Ok(());
        }
        let input_max = self.decoder.input_max();
        if bytes.len() > input_max {
            self.stats.oversize += 1;
            platform::log(&format!(
                "video: dropped unit {} of {} bytes over the decoder's {}",
                header.sequence,
                bytes.len(),
                input_max
            ));
            if self.recovery.oversized(submitted_ns / 1_000_000) {
                platform::log(&format!(
                    "video: oversize units in a row, idr requests every {} ms or more",
                    self.recovery.retry_ms()
                ));
                stream_stats::warn_oversize();
            }
            self.forward_idr_request();
            return Ok(());
        }
        let submitted = self.decoder.submit(bytes, header.pts_us);
        stream_stats::stage(Stage::Submit, submitted_ns, platform::now_ns());
        match submitted {
            Ok(()) => {
                self.recovery.fitted();
                let Some(index) = self.arrivals.iter().position(Option::is_none) else {
                    return Err(self.fail(Error::Decoder(decoder::Error::Uncertain)));
                };
                self.arrivals[index] = Some(Arrival {
                    pts_us: header.pts_us,
                    received_us,
                    submitted_ns,
                    processed: false,
                });
                self.last_pts_us = Some(header.pts_us);
                self.stats.accepted_units += 1;
                self.stats.accepted_bytes += bytes.len() as u64;
                if stream_stats::vrr() {
                    self.standing.unit(self.decoder.pending_units() >= 2);
                } else {
                    self.units_read += 1;
                }
                stream_stats::in_flight(self.decoder.pending_units());
                Ok(())
            }
            Err(decoder::Error::Again) => {
                self.stats.refused += 1;
                Err(Error::Decoder(decoder::Error::Again))
            }
            Err(error) => {
                platform::log(&format!(
                    "video: submit failed {error:?} sequence={} pts_us={} bytes={}",
                    header.sequence,
                    header.pts_us,
                    bytes.len()
                ));
                Err(self.fail(Error::Decoder(error)))
            }
        }
    }

    fn forward_idr_request(&mut self) {
        if self.recovery.take_request() {
            crate::stream_stats::request_idr();
            platform::log(&format!(
                "video-recovery: idr request {:?}",
                self.recovery.counters()
            ));
        }
    }

    pub fn recovery(&self) -> recovery::Counters {
        self.recovery.counters()
    }

    fn upload(
        &mut self,
        renderer: &mut Renderer,
        info: &FrameInfo,
        keep: bool,
    ) -> Result<Taken, Error> {
        let bytes = match self.decoder.frame(info.token) {
            Ok(bytes) => bytes,
            Err(error) => return Err(self.fail(Error::Decoder(error))),
        };
        let luma_bytes = info.coded.width() as usize * info.coded.height() as usize;
        let (luma, chroma) = bytes.split_at(luma_bytes);
        let frame = Frame {
            luma: Plane {
                bytes: luma,
                stride: info.coded.width(),
            },
            chroma: Plane {
                bytes: chroma,
                stride: info.coded.width(),
            },
            coded_width: info.coded.width(),
            coded_height: info.coded.height(),
            crop_left: 0,
            crop_top: 0,
            display_width: info.display.width(),
            display_height: info.display.height(),
            matrix: self.matrix,
            full_range: false,
            timestamp_ns: info.timestamp_ns,
        };
        let uploaded = copy_in(renderer, &frame, keep);
        self.decoder
            .release(info.token)
            .map_err(|error| self.fail(Error::Decoder(error)))?;
        self.taken(uploaded)
    }

    /// Shows a frame the decoder read straight into the renderer's upload slot, or holds the
    /// slot when `keep`.
    fn publish_staged(
        &mut self,
        renderer: &mut Renderer,
        slot: usize,
        info: &FrameInfo,
        keep: bool,
    ) -> Result<Taken, Error> {
        let published = Layout::coded(
            info.coded.width(),
            info.coded.height(),
            info.display.width(),
            info.display.height(),
            self.matrix,
        )
        .map_err(render::Error::from)
        .and_then(|layout| match keep {
            true => renderer.hold(slot).map(|()| Taken::Kept(slot, layout)),
            false => renderer.publish(slot, layout).map(|_| Taken::Shown),
        });
        self.decoder
            .release(info.token)
            .map_err(|error| self.fail(Error::Decoder(error)))?;
        self.taken(published)
    }

    fn taken(&mut self, result: Result<Taken, render::Error>) -> Result<Taken, Error> {
        match result {
            Ok(taken) => Ok(taken),
            Err(render::Error::Busy) => Ok(Taken::Dropped),
            Err(error) => Err(self.fail(Error::Renderer(error))),
        }
    }

    /// Shows a frame the decoder wrote into the renderer's slot of its surface. The surface
    /// goes back to the decoder once the slot is no longer read, in `reclaim`.
    fn publish_placed(
        &mut self,
        renderer: &mut Renderer,
        info: &FrameInfo,
        placed: Placed,
    ) -> Result<Taken, Error> {
        let published = Layout::coded(
            placed.placement.stride,
            placed.placement.slice_height,
            info.display.width(),
            info.display.height(),
            self.matrix,
        )
        .map_err(render::Error::from)
        .and_then(|layout| renderer.publish(placed.surface, layout));
        match published {
            Ok(_) => Ok(Taken::Shown),
            Err(render::Error::Busy) => {
                self.drop_frame(info)?;
                Ok(Taken::Dropped)
            }
            Err(error) => Err(self.fail(Error::Renderer(error))),
        }
    }

    /// Shows a frame left in the backend's memory: copied by the GPU from its import, or by
    /// the CPU into a slot when the renderer cannot import it. Only a copied frame is kept.
    fn publish_hosted(
        &mut self,
        renderer: &mut Renderer,
        info: &FrameInfo,
        hosted: Hosted,
        keep: bool,
    ) -> Result<Taken, Error> {
        let image = hosted.image;
        if self.stats.decoded == 1 {
            platform::log(&format!(
                "video: host frame pitch={} rows={} luma_offset={} chroma_offset={} bytes={}",
                image.pitch, image.rows, image.luma_offset, image.chroma_offset, image.bytes
            ));
        }
        let layout = Layout::coded(
            image.pitch,
            image.rows,
            info.display.width(),
            info.display.height(),
            self.matrix,
        )
        .map_err(render::Error::from);
        if self.host_import.is_none() && !renderer.host_import() {
            platform::log("sdk-decoder: output=readback, no VK_EXT_external_memory_host");
            self.host_import = Some(false);
        }
        if self.host_import != Some(false) {
            let imported = layout.and_then(|layout| {
                let import = renderer.import_host(image.base, image.bytes)?;
                let host = render::HostFrame {
                    luma_offset: image.luma_offset,
                    chroma_offset: image.chroma_offset,
                    pitch: image.pitch,
                    rows: image.rows,
                };
                renderer
                    .publish_import(import, host, layout)
                    .map(|_| import)
            });
            match imported {
                Ok(import) => {
                    if self.host_import.is_none() {
                        platform::log("sdk-decoder: output=host-import");
                    }
                    self.host_import = Some(true);
                    self.imports[hosted.surface] = Some(import);
                    return Ok(Taken::Shown);
                }
                Err(render::Error::Busy) => {
                    self.drop_frame(info)?;
                    return Ok(Taken::Dropped);
                }
                Err(error) => {
                    platform::log(&format!("sdk-decoder: output=readback import {error:?}"));
                    self.host_import = Some(false);
                }
            }
        }
        let luma_bytes = image.pitch as usize * image.rows as usize;
        let (luma, chroma) = unsafe {
            (
                core::slice::from_raw_parts(image.base.add(image.luma_offset), luma_bytes),
                core::slice::from_raw_parts(image.base.add(image.chroma_offset), luma_bytes / 2),
            )
        };
        let frame = Frame {
            luma: Plane {
                bytes: luma,
                stride: image.pitch,
            },
            chroma: Plane {
                bytes: chroma,
                stride: image.pitch,
            },
            coded_width: info.display.width(),
            coded_height: image.rows,
            crop_left: 0,
            crop_top: 0,
            display_width: info.display.width(),
            display_height: info.display.height(),
            matrix: self.matrix,
            full_range: false,
            timestamp_ns: info.timestamp_ns,
        };
        let read_start_ns = platform::now_ns();
        let uploaded = copy_in(renderer, &frame, keep);
        stream_stats::stage(Stage::Readback, read_start_ns, platform::now_ns());
        self.decoder
            .release_surface(hosted.surface)
            .map_err(|error| self.fail(Error::Decoder(error)))?;
        self.taken(uploaded)
    }

    fn drop_frame(&mut self, info: &FrameInfo) -> Result<(), Error> {
        let released = match (info.placed, info.hosted) {
            (Some(Placed { surface, .. }), _) | (None, Some(Hosted { surface, .. })) => {
                self.decoder.release_surface(surface)
            }
            (None, None) => self.decoder.release(info.token),
        };
        released.map_err(|error| self.fail(Error::Decoder(error)))
    }

    /// Hands surfaces back to the decoder once nothing reads them: a surface decoded in place
    /// when its slot is neither shown nor read, one in the backend's memory when the GPU copy
    /// from it has run.
    fn reclaim(&mut self, renderer: &mut Renderer) -> Result<(), Error> {
        for surface in 0..N {
            if !self.decoder.holds_surface(surface) {
                continue;
            }
            let free = match self.imports[surface] {
                Some(import) => renderer.import_busy(import).map(|busy| !busy),
                None => renderer.slot_free(surface),
            };
            match free {
                Ok(true) => {
                    self.imports[surface] = None;
                    self.decoder
                        .release_surface(surface)
                        .map_err(|error| self.fail(Error::Decoder(error)))?
                }
                Ok(false) => {}
                Err(error) => return Err(self.fail(Error::Renderer(error))),
            }
        }
        Ok(())
    }

    /// Waits up to `timeout_ns` for the oldest unit's frame without taking it, noting when it
    /// was first seen finished.
    fn look(&mut self, timeout_ns: u64) -> Result<bool, Error> {
        let ready = self
            .decoder
            .wait(timeout_ns)
            .map_err(|error| self.fail(Error::Decoder(error)))?;
        if ready && self.ready_ns.is_none() {
            self.ready_ns = Some(platform::now_ns());
        }
        Ok(ready)
    }

    /// Waits up to the turn's share for the oldest unit's frame, so it is shown on this turn
    /// rather than the next. Audio is pumped between slices of the wait.
    fn wake(&mut self, audio: &mut dyn Pump) -> Result<(), Error> {
        if stream_stats::vrr() || self.decoder.pending_units() == 0 {
            return Ok(());
        }
        let start_ns = platform::now_ns();
        let Some(budget_ns) = self.turns.budget_ns(start_ns) else {
            return Ok(());
        };
        let deadline_ns = start_ns + budget_ns;
        let ready = loop {
            let left_ns = deadline_ns.saturating_sub(platform::now_ns());
            let ready = self.look(left_ns.clamp(1, SLICE_NS))?;
            if ready || left_ns <= SLICE_NS {
                break ready;
            }
            pump(audio);
        };
        stream_stats::wake(platform::now_ns() - start_ns, budget_ns, ready);
        Ok(())
    }

    /// Submits a unit. When the decoder has no room for it, a finished frame is taken first and
    /// the unit is offered once more, so it goes in on the turn it arrived. Left waiting, it
    /// would go in next turn together with that turn's unit, their two frames would finish
    /// together, fill the decoder again and keep every later turn in the same step of two.
    /// With a frame already waiting, the finished one is kept in the renderer's second slot
    /// instead, when the frames are copied into slots, so it is still shown on the next
    /// refresh. Only when both wait, or frames cannot be kept, does a frame taken here replace
    /// one not shown yet: that is the catch-up when units arrive faster than the display turns.
    pub fn submit_draining(
        &mut self,
        renderer: &mut Renderer,
        header: &Header,
        bytes: &[u8],
        received_us: Option<u64>,
        audio: &mut dyn Pump,
    ) -> Result<(), Error> {
        if self.decoder.holds_frames() {
            self.active()?;
            self.reclaim(renderer)?;
        }
        match self.submit_timed(header, bytes, received_us) {
            Err(Error::Decoder(decoder::Error::Again)) if self.pending && self.can_keep() => {
                self.take(renderer, audio, true)?;
                self.submit_timed(header, bytes, received_us)
            }
            Err(Error::Decoder(decoder::Error::Again)) if self.pending && !self.catching_up() => {
                Err(Error::Decoder(decoder::Error::Again))
            }
            Err(Error::Decoder(decoder::Error::Again)) => {
                self.replace(renderer, audio)?;
                self.submit_timed(header, bytes, received_us)
            }
            result => result,
        }
    }

    fn catching_up(&self) -> bool {
        self.late_turns >= CATCH_UP_TURNS
    }

    /// Whether a second finished frame can wait, in the renderer's other slot: frames are
    /// copied into slots, and none is kept yet.
    fn can_keep(&self) -> bool {
        self.kept.is_none()
            && !self.decoder.in_place()
            && (!self.decoder.holds_frames() || self.host_import == Some(false))
    }

    /// Replaces the frame waiting to be shown with the next one, keeping the one after it
    /// when the next one was kept.
    fn replace(&mut self, renderer: &mut Renderer, audio: &mut dyn Pump) -> Result<(), Error> {
        let kept = self.kept.is_some();
        self.take(renderer, audio, false)?;
        if kept && self.can_keep() {
            self.take(renderer, audio, true)?;
        }
        Ok(())
    }

    pub fn poll_upload(&mut self, renderer: &mut Renderer) -> Result<bool, Error> {
        self.poll_upload_pumping(renderer, &mut ())
    }

    fn poll_upload_pumping(
        &mut self,
        renderer: &mut Renderer,
        audio: &mut dyn Pump,
    ) -> Result<bool, Error> {
        self.take(renderer, audio, false)
    }

    /// Shows the kept frame, replacing one still waiting.
    fn show_kept(&mut self, renderer: &mut Renderer) -> Result<bool, Error> {
        let Some(kept) = self.kept.take() else {
            return Ok(false);
        };
        match renderer.publish(kept.slot, kept.layout) {
            Ok(_) => {}
            Err(render::Error::Busy) => {
                renderer.release_held();
                self.stats.dropped += 1;
                return Ok(false);
            }
            Err(error) => return Err(self.fail(Error::Renderer(error))),
        }
        self.stats.kept += 1;
        self.waiting(kept.arrival, kept.timing, kept.pts_us, kept.repeat);
        Ok(true)
    }

    fn waiting(&mut self, arrival: Option<u64>, timing: DecoderTiming, pts_us: u64, repeat: bool) {
        if self.pending {
            self.stats.caught_up += 1;
            stream_stats::discarded();
        }
        self.pending = true;
        self.pending_arrival = arrival;
        self.pending_timing = Some(timing);
        self.pending_pts_us = pts_us;
        self.pending_repeat = repeat;
        self.pending_missed = 0;
        if !repeat {
            self.captured(pts_us);
        }
    }

    /// How far the present gap from the last new frame was from their capture gap, for frames
    /// one or two periods apart: what the panel can show as it came.
    fn spacing(&mut self) {
        if self.pending_repeat {
            return;
        }
        let shown = (self.pending_pts_us, self.last_present_ns);
        if let Some((capture_us, present_ns)) = self.last_shown.replace(shown)
            && shown.0 > capture_us
            && (1..=2).contains(&self.timestamps.periods(capture_us, shown.0))
        {
            let present_gap = (shown.1 - present_ns) as i64;
            let capture_gap = ((shown.0 - capture_us) * 1000) as i64;
            stream_stats::spacing(present_gap - capture_gap);
        }
    }

    /// Sunshine's processing time for the unit just accepted: it holds a captured frame. Its
    /// repeats of the last frame come with none and carry their send time as timestamp.
    fn processed(&mut self, host_us: u32) {
        stream_stats::host_processing(host_us);
        self.processing_seen = true;
        let last = self.last_pts_us;
        if let Some(arrival) = self
            .arrivals
            .iter_mut()
            .flatten()
            .find(|arrival| Some(arrival.pts_us) == last)
        {
            arrival.processed = true;
        }
    }

    /// Counts the frame's capture gap. One skipped capture, a game under the stream's rate on
    /// a host that sends only new frames, is passed over by Smooth motion's clock; a longer gap
    /// is beyond what the panel shows as it came, and the frame goes at once as before.
    fn captured(&mut self, pts_us: u64) {
        let Some(periods) = self.timestamps.captured(pts_us) else {
            return;
        };
        stream_stats::capture_gap(periods);
        if periods == 2 {
            self.pending_missed = 1;
        }
    }

    /// Takes the oldest frame not shown yet so the next present shows it: the kept one, or a
    /// finished one from the decoder. With `keep`, a frame the decoder already finished is
    /// held in the renderer's other slot instead, behind the one waiting.
    fn take(
        &mut self,
        renderer: &mut Renderer,
        audio: &mut dyn Pump,
        keep: bool,
    ) -> Result<bool, Error> {
        self.active()?;
        if !keep && self.kept.is_some() {
            return self.show_kept(renderer);
        }
        self.recovery.tick(platform::now_ns() / 1_000_000);
        self.forward_idr_request();
        let (slot, frame, poll_start_ns) = if self.decoder.holds_frames() {
            self.reclaim(renderer)?;
            if !keep {
                self.wake(audio)?;
            }
            let poll_start_ns = platform::now_ns();
            (None, self.decoder.poll_into(None), poll_start_ns)
        } else {
            match renderer.staging(STAGING_WAIT_NS) {
                Ok(Some((slot, staging))) => {
                    if !keep {
                        self.wake(audio)?;
                    }
                    let poll_start_ns = platform::now_ns();
                    (
                        Some(slot),
                        self.decoder.poll_into(Some(staging)),
                        poll_start_ns,
                    )
                }
                // A frame with no slot to go to would be read back and thrown away.
                Ok(None) => return Ok(false),
                Err(error) => return Err(self.fail(Error::Renderer(error))),
            }
        };
        stream_stats::stage(Stage::Poll, poll_start_ns, platform::now_ns());
        let frame = frame.map_err(|error| self.fail(Error::Decoder(error)))?;
        let Some(info) = frame else {
            return Ok(false);
        };

        self.stats.decoded += 1;
        stream_stats::frame_ready(platform::now_ns());
        let Some(index) = self
            .arrivals
            .iter()
            .position(|entry| entry.is_some_and(|arrival| arrival.pts_us == info.pts_us))
        else {
            platform::log(&format!(
                "video: frame pts_us={} has no arrival",
                info.pts_us
            ));
            return Err(self.fail(Error::Decoder(decoder::Error::Invalid)));
        };
        let arrival = self.arrivals[index].unwrap().received_us;
        let repeat = self.processing_seen && !self.arrivals[index].unwrap().processed;
        let submitted_ns = self.arrivals[index].unwrap().submitted_ns;
        let decoded_ns = platform::now_ns();
        let ready_ns = self.ready_ns.take().unwrap_or(decoded_ns);
        let started_ns = self.queue.start(submitted_ns, decoded_ns);
        stream_stats::stage(Stage::Output, submitted_ns, poll_start_ns);
        self.stats.dropped += index as u64;
        if index != 0 {
            self.recovery.lose(decoded_ns / 1_000_000);
            self.forward_idr_request();
        }
        self.arrivals.rotate_left(index + 1);
        for entry in self.arrivals.iter_mut().skip(decoder::UNITS - index - 1) {
            *entry = None;
        }

        if !self.recovery.presentable(info.pts_us) {
            self.drop_frame(&info)?;
            return Ok(false);
        }
        #[cfg(feature = "frame-detail")]
        let source = match (info.placed, info.hosted, slot) {
            (Some(_), _, _) => "placed",
            (None, Some(_), _) => "hosted",
            (None, None, Some(_)) if info.staged => "staged",
            _ => "copied",
        };
        let taken = match (info.placed, info.hosted, slot) {
            (Some(placed), _, _) => self.publish_placed(renderer, &info, placed),
            (None, Some(hosted), _) => self.publish_hosted(renderer, &info, hosted, keep),
            (None, None, Some(slot)) if info.staged => {
                self.publish_staged(renderer, slot, &info, keep)
            }
            _ => self.upload(renderer, &info, keep),
        };
        stream_stats::stage(Stage::Upload, decoded_ns, platform::now_ns());
        pump(audio);
        let timing = DecoderTiming {
            submitted: submitted_ns,
            started: started_ns,
            ready: ready_ns,
            decoded: decoded_ns,
            left: ready_ns <= self.turns.started_ns,
        };
        match taken? {
            Taken::Dropped => {
                self.stats.dropped += 1;
                return Ok(false);
            }
            Taken::Kept(slot, layout) => {
                self.stats.uploaded += 1;
                self.kept = Some(Kept {
                    slot,
                    layout,
                    arrival,
                    timing,
                    pts_us: info.pts_us,
                    repeat,
                });
                return Ok(true);
            }
            Taken::Shown => {}
        }
        self.stats.uploaded += 1;
        #[cfg(feature = "frame-detail")]
        if self.stats.uploaded == DETAIL_FRAME
            && self.host_import != Some(true)
            && let Some((layout, detail)) = renderer.shown_detail()
        {
            platform::log(&format!("video: shown {source} {layout:?} {detail:?}"));
        }
        self.waiting(arrival, timing, info.pts_us, repeat);
        Ok(true)
    }

    pub fn present_pending(
        &mut self,
        renderer: &mut Renderer,
        interactive: bool,
    ) -> Result<bool, Error> {
        self.present_pumping(renderer, interactive, &mut ())
    }

    /// Presents what is pending, pumping audio before the present and while it waits.
    fn present_pumping(
        &mut self,
        renderer: &mut Renderer,
        interactive: bool,
        audio: &mut dyn Pump,
    ) -> Result<bool, Error> {
        self.active()?;
        pump(audio);
        let present_start_ns = platform::now_ns();
        let mut watch = Watch {
            decoder: &mut self.decoder,
            ready_ns: &mut self.ready_ns,
            audio,
            error: None,
        };
        let shown = renderer.present_pumping(interactive, &mut watch);
        let glanced = watch.error;
        stream_stats::stage(Stage::Present, present_start_ns, platform::now_ns());
        if let Some(error) = glanced {
            return Err(self.fail(Error::Decoder(error)));
        }
        match shown {
            Ok(()) => {
                self.last_present_ns = platform::now_ns();
                let presented = self.pending;
                self.pending = false;
                self.stats.presented += u64::from(presented);
                if presented {
                    if self.last_frame_ns != 0 {
                        let gap_ns = self.last_present_ns - self.last_frame_ns;
                        self.timing.pacing.gap(gap_ns, self.frame_ns);
                    }
                    self.last_frame_ns = self.last_present_ns;
                    self.spacing();
                    let received_us = self.pending_arrival.take();
                    if let Some(decoder) = self.pending_timing.take() {
                        self.timing.record(received_us, decoder, platform::now_ns());
                    }
                    self.presentation = Some(Presentation {
                        received_us,
                        presented_us: platform::now_ns() / 1000,
                    });
                }
                self.timing
                    .summarize(platform::now_ns(), &self.stats, self.recovery.counters());
                Ok(presented)
            }
            Err(render::Error::Busy) => Ok(false),
            Err(error) => Err(self.fail(Error::Renderer(error))),
        }
    }

    /// Takes one frame, unless the step already took one to make room for a unit, and
    /// presents once, so a turn lasts one display refresh and frames are shown in order.
    /// Every frame is shown: one waiting with the decoder full holds the next a refresh late,
    /// kept in the renderer's second slot when frames are copied into slots, which makes room
    /// in the decoder for the unit after it, or else in the decoder, holding that unit in the
    /// network. Only when the decoder stays full for `CATCH_UP_TURNS` refreshes has latency
    /// built up: `submit_draining` then replaces the waiting frame, and so does one taken here.
    /// A decoder that stays full at the display's rate never turns up empty for that, so once
    /// finished frames queue behind the shown one for `BACKLOG_TURNS` refreshes, one of them is
    /// skipped.
    /// With VRR the display refreshes on a present, so a frame is presented once it is ready
    /// and a turn without one presents nothing, up to `HOLD_NS`: a late frame then delays one
    /// refresh instead of repeating the previous picture for a whole one. Units that keep
    /// finding a finished frame waiting in the decoder are the backlog there.
    pub fn present(
        &mut self,
        renderer: &mut Renderer,
        interactive: bool,
        audio: &mut dyn Pump,
    ) -> Result<bool, Error> {
        let vrr = stream_stats::vrr();
        let full = self.decoder.pending_units() >= self.decoder.units();
        let waiting = self.pending;
        if !self.pending {
            if vrr && self.kept.is_none() {
                self.await_frame(audio, ARRIVAL_WAIT_NS)?;
            }
            self.take(renderer, audio, false)?;
        }
        if waiting && full {
            self.late_turns += 1;
        } else {
            self.late_turns = 0;
        }
        if waiting && full {
            if self.catching_up() {
                self.replace(renderer, audio)?;
            } else {
                self.stats.late += 1;
                stream_stats::shown_late(platform::now_ns());
                if self.can_keep() {
                    self.take(renderer, audio, true)?;
                }
            }
        }
        let backed_up = self.backed_up(vrr);
        if backed_up {
            self.drain(renderer, audio, vrr)?;
        }
        if vrr && !self.pending && !self.hold_ended(interactive) {
            return Ok(false);
        }
        if vrr && self.pending && stream_stats::pacer() {
            self.pace(renderer, audio, backed_up || self.kept.is_some());
        }
        self.present_pumping(renderer, interactive, audio)
    }

    /// Smooth motion: holds the frame about to be shown to the stream's cadence, pumping audio
    /// and reading the socket meanwhile. A frame a drain brought forward, or one with another
    /// kept behind it, is part of a queue and shown at once. A unit that comes while the
    /// decoder is empty goes in at once, so its decode runs under the hold rather than after
    /// the turn; it goes in behind nothing, so `Standing` does not count it. After a skipped
    /// capture the clock moves on a tick, so the frame keeps the host's gap.
    fn pace(&mut self, renderer: &mut Renderer, audio: &mut dyn Pump, queued: bool) {
        let now_ns = platform::now_ns();
        let hold_ns = match queued {
            true => {
                self.pacer.restart(now_ns);
                0
            }
            false => {
                let missed = core::mem::take(&mut self.pending_missed);
                if missed != 0 {
                    self.pacer.skip(missed);
                    stream_stats::skipped_tick();
                }
                let error_ns = self.pacer.error_ns(now_ns);
                if error_ns.unsigned_abs() > self.pacer.period_ns() / 2 {
                    stream_stats::off_tick(error_ns < 0);
                }
                let refresh_ns = stream_stats::frame_ns().unwrap_or(self.frame_ns);
                self.pacer.hold(now_ns, refresh_ns)
            }
        };
        stream_stats::held(hold_ns);
        let until_ns = now_ns + hold_ns;
        loop {
            let left_ns = until_ns.saturating_sub(platform::now_ns());
            if left_ns == 0 {
                break;
            }
            platform::sleep_ns(left_ns.min(SLICE_NS));
            pump(audio);
            if self.decoder.pending_units() == 0 {
                let now_ms = platform::now_ns() / 1_000_000;
                audio.submit_unit(now_ms, &mut |header, bytes, received_us, host_us| {
                    self.submit_held(renderer, header, bytes, received_us, host_us)
                });
            }
        }
        if hold_ns != 0 {
            stream_stats::oversleep(platform::now_ns() - until_ns);
        }
    }

    /// Submits a unit from inside the hold, with the frame about to be shown taken already.
    fn submit_held(
        &mut self,
        renderer: &mut Renderer,
        header: &Header,
        bytes: &[u8],
        received_us: Option<u64>,
        host_us: Option<u32>,
    ) -> moonlight_nx2_app::media::Submit {
        if self.decoder.holds_frames() && self.reclaim(renderer).is_err() {
            return moonlight_nx2_app::media::Submit::Failed;
        }
        match self.submit_timed(header, bytes, received_us) {
            Ok(()) => {
                if let Some(host_us) = host_us {
                    self.processed(host_us);
                }
                moonlight_nx2_app::media::Submit::Accepted
            }
            Err(Error::Decoder(decoder::Error::Again)) => moonlight_nx2_app::media::Submit::Busy,
            Err(_) => moonlight_nx2_app::media::Submit::Failed,
        }
    }

    /// Whether the frame about to be shown is part of a backlog `Backlog` says to drain: it
    /// waited over a refresh and another unit waits behind it. That unit need not have
    /// finished: the drain waits for it within the turn's share, so the last refresh of lag a
    /// burst leaves is worked off too. While units come on the edge of the turn's socket read,
    /// a backlog of one frame is what covers the next late one and is kept.
    /// With VRR a turn waits for its frame instead of for the refresh, so a frame that waited
    /// a refresh is the normal case at the display's rate. There `Standing` says when units
    /// keep going into a decoder that still holds the one before.
    fn backed_up(&mut self, vrr: bool) -> bool {
        if vrr {
            let behind = self.kept.is_some() || self.decoder.pending_units() != 0;
            return self.pending && self.standing.presented(behind);
        }
        let Some(refresh_ns) = stream_stats::frame_ns() else {
            return false;
        };
        let waited_ns = match (self.pending, self.pending_timing) {
            (true, Some(timing)) => timing.waited_ns(),
            _ => 0,
        };
        if self.backlog.read(core::mem::take(&mut self.units_read)) {
            stream_stats::edge_split();
        }
        let behind = usize::from(self.kept.is_some()) + self.decoder.pending_units();
        let drain = self.backlog.turn(waited_ns, refresh_ns, behind);
        if self.backlog.on_edge() {
            stream_stats::edge_refresh();
        }
        drain
    }

    /// Shows the next finished frame in place of the one queued before it, up to
    /// `DRAIN_FRAMES`, waiting for it up to what is left of the turn's share. A deeper backlog
    /// takes further drains, `BACKLOG_REST` refreshes apart. With VRR, where a turn has no
    /// share to wait in, it waits up to the same share of a refresh.
    fn drain(
        &mut self,
        renderer: &mut Renderer,
        audio: &mut dyn Pump,
        vrr: bool,
    ) -> Result<(), Error> {
        let waited_ns = self.pending_timing.map_or(0, |timing| timing.waited_ns());
        let behind = self.behind_text();
        let share_ns = stream_stats::frame_ns().unwrap_or(HOLD_NS) * WAKE_SHARE / 100;
        let mut frames = 0;
        while frames < DRAIN_FRAMES && (self.kept.is_some() || self.decoder.pending_units() != 0) {
            self.turns.resume();
            if vrr && self.kept.is_none() {
                self.await_frame(audio, share_ns)?;
            }
            if !self.take(renderer, audio, false)? {
                break;
            }
            frames += 1;
        }
        self.late_turns = 0;
        if frames != 0 {
            self.standing.drained();
            platform::log(&format!(
                "video: drained queue frames={frames} wait_ms={}.{} behind={behind} vrr={vrr}",
                waited_ns / 1_000_000,
                waited_ns / 100_000 % 10
            ));
        }
        Ok(())
    }

    /// What waits behind the frame about to be shown, for the drain's log line: how many units
    /// are in the decoder, and how long the oldest one's frame has been finished, or `decoding`.
    fn behind_text(&self) -> String {
        let units = self.decoder.pending_units();
        match self.ready_ns {
            Some(ready_ns) => format!(
                "{units}/finished_us={}",
                platform::now_ns().saturating_sub(ready_ns) / 1000
            ),
            None if self.kept.is_some() => format!("{units}/kept"),
            None => format!("{units}/decoding"),
        }
    }

    /// Whether a present without a new frame is due: the UI redraws at most once a refresh,
    /// the picture at least every `HOLD_NS`.
    fn hold_ended(&self, interactive: bool) -> bool {
        let since = platform::now_ns().saturating_sub(self.last_present_ns);
        let refresh = stream_stats::frame_ns().unwrap_or(HOLD_NS);
        since >= HOLD_NS || (interactive && since >= refresh)
    }

    /// Waits up to `wait_ns` for the decoder to finish a frame, pumping audio. While it holds
    /// no unit, the wait reads the video socket instead and ends once a whole unit came, so
    /// the next turn hands it over.
    fn await_frame(&mut self, audio: &mut dyn Pump, wait_ns: u64) -> Result<(), Error> {
        let deadline_ns = platform::now_ns() + wait_ns;
        loop {
            let now_ns = platform::now_ns();
            let left_ns = deadline_ns.saturating_sub(now_ns);
            let (ready, slice_ns) = if self.decoder.pending_units() == 0 {
                let slice_ns = left_ns.clamp(1, SOCKET_SLICE_NS);
                if audio.unit_ready(now_ns / 1_000_000) {
                    return Ok(());
                }
                platform::sleep_ns(slice_ns);
                (false, slice_ns)
            } else {
                let slice_ns = left_ns.clamp(1, SLICE_NS);
                (self.look(slice_ns)?, slice_ns)
            };
            if ready || left_ns <= slice_ns {
                return Ok(());
            }
            pump(audio);
        }
    }

    pub fn close(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        if platform::process_retired() {
            self.decoder.retire();
        }
        if let Err(error) = self.decoder.close() {
            self.decoder.retire();
            platform::retire_process();
            return Err(self.fail(Error::Decoder(error)));
        }
        self.closed = true;
        self.arrivals.fill(None);
        self.kept = None;
        self.pending_arrival = None;
        self.pending_timing = None;
        self.ready_ns = None;
        crate::stream_stats::clear();
        Ok(())
    }

    pub fn tick<'t>(
        &'t mut self,
        renderer: &'t mut Renderer,
        interactive: bool,
    ) -> Tick<'t, 'a, B, N> {
        if !self.closed
            && self.failure.is_none()
            && let Err(error) = glance(&mut self.decoder, &mut self.ready_ns)
        {
            self.fail(Error::Decoder(error));
        }
        self.turns.start(platform::now_ns());
        Tick {
            video: self,
            renderer,
            interactive,
            present: true,
        }
    }

    /// Waits for the renderer before the loop's own wait for it does, which lasts until the
    /// display takes the last frame, glancing at the decoder meanwhile so a frame that
    /// finishes then is seen finished then.
    pub fn settle(&mut self, renderer: &mut Renderer, audio: &mut dyn Pump) {
        if self.closed || self.failure.is_some() {
            return;
        }
        let start_ns = platform::now_ns();
        let mut watch = Watch {
            decoder: &mut self.decoder,
            ready_ns: &mut self.ready_ns,
            audio,
            error: None,
        };
        let _ = renderer.settle_pumping(&mut watch);
        if let Some(error) = watch.error {
            self.fail(Error::Decoder(error));
        }
        stream_stats::stage(Stage::Settle, start_ns, platform::now_ns());
    }

    pub fn consume_tick<'t>(&'t mut self, renderer: &'t mut Renderer) -> Tick<'t, 'a, B, N> {
        Tick {
            video: self,
            renderer,
            interactive: false,
            present: false,
        }
    }
}

impl<B: Backend<N>, const N: usize> Drop for Video<'_, B, N> {
    fn drop(&mut self) {
        if !self.closed && self.close().is_err() {
            platform::log("video: teardown retained; exit process");
        }
    }
}

pub struct Tick<'t, 'a, B: Backend<N>, const N: usize = SURFACES> {
    video: &'t mut Video<'a, B, N>,
    renderer: &'t mut Renderer,
    interactive: bool,
    present: bool,
}

impl<B: Backend<N>, const N: usize> Tick<'_, '_, B, N> {
    pub fn submit(&mut self, header: &Header, bytes: &[u8]) -> moonlight_nx2_app::media::Submit {
        self.submit_timed(header, bytes, None)
    }

    pub fn submit_timed(
        &mut self,
        header: &Header,
        bytes: &[u8],
        received_us: Option<u64>,
    ) -> moonlight_nx2_app::media::Submit {
        self.submit_pumping(header, bytes, received_us, &mut ())
    }

    fn submit_pumping(
        &mut self,
        header: &Header,
        bytes: &[u8],
        received_us: Option<u64>,
        audio: &mut dyn Pump,
    ) -> moonlight_nx2_app::media::Submit {
        match self
            .video
            .submit_draining(self.renderer, header, bytes, received_us, audio)
        {
            Ok(()) => moonlight_nx2_app::media::Submit::Accepted,
            Err(Error::Decoder(decoder::Error::Again)) => moonlight_nx2_app::media::Submit::Busy,
            Err(_) => moonlight_nx2_app::media::Submit::Failed,
        }
    }

    pub fn presented(&mut self) -> Result<bool, Error> {
        self.video.present(self.renderer, self.interactive, &mut ())
    }

    fn poll_pumping(&mut self, audio: &mut dyn Pump) -> moonlight_nx2_app::media::Poll {
        let polled = match self.present {
            false => self.video.poll_upload_pumping(self.renderer, audio),
            true => self.video.present(self.renderer, self.interactive, audio),
        };
        match (polled, self.present) {
            (Ok(true), true) => moonlight_nx2_app::media::Poll::Presented,
            (Ok(_), _) => moonlight_nx2_app::media::Poll::Idle,
            (Err(_), _) => moonlight_nx2_app::media::Poll::Failed,
        }
    }
}

impl<B: Backend<N>, const N: usize> moonlight_nx2_app::media::Decoder for Tick<'_, '_, B, N> {
    fn pending(&mut self) -> bool {
        self.video.pending()
    }

    fn submit(&mut self, header: &Header, payload: &[u8]) -> moonlight_nx2_app::media::Submit {
        Tick::submit(self, header, payload)
    }

    fn submit_timed(
        &mut self,
        header: &Header,
        payload: &[u8],
        received_us: Option<u64>,
    ) -> moonlight_nx2_app::media::Submit {
        Tick::submit_timed(self, header, payload, received_us)
    }

    fn submit_pumping(
        &mut self,
        header: &Header,
        payload: &[u8],
        received_us: Option<u64>,
        audio: &mut dyn Pump,
    ) -> moonlight_nx2_app::media::Submit {
        Tick::submit_pumping(self, header, payload, received_us, audio)
    }

    fn host_processing(&mut self, host_us: u32) {
        self.video.processed(host_us);
    }

    fn poll(&mut self) -> moonlight_nx2_app::media::Poll {
        Tick::poll_pumping(self, &mut ())
    }

    fn poll_pumping(&mut self, audio: &mut dyn Pump) -> moonlight_nx2_app::media::Poll {
        Tick::poll_pumping(self, audio)
    }
}
