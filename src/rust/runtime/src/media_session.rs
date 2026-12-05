extern crate alloc;

use crate::{
    render::Renderer,
    render_platform as platform,
    video::{self, Presentation, Video},
};
use moonlight_nx2_app::{
    media::{
        self, Decoder, InputSource, Media, PcmChannel, Poll, Progress, Pump, Submit, SubmitUnit,
        VideoChannel,
    },
    policy::Observation,
    service::RuntimeEvent,
};
use moonlight_nx2_core::{
    decoder::{Backend, SURFACES},
    media::Header,
};
use moonlight_nx2_io::{
    audio::{self, Device},
    media::Channel,
    socket::Socket,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Closed,
    Media(media::Failure),
}

pub struct Step {
    pub progress: Progress,
    pub presentation: Option<Presentation>,
    pub accepted_bytes: Option<u32>,
    pub skipped_frames: u64,
}

pub struct Closed<D> {
    pub media: media::Closed<D>,
    pub decoder: Result<(), video::Error>,
}

pub struct Session<
    'a,
    B: Backend<N>,
    S: Socket,
    D: Device,
    V: VideoChannel,
    const N: usize = SURFACES,
    P: PcmChannel = Channel<'a, S>,
> {
    video: Video<'a, B, N>,
    media: Option<Media<'a, S, D, V, P>>,
    closing: bool,
    ended: bool,
    failure: Option<Error>,
}

impl<'a, B: Backend<N>, S: Socket, D: Device, V: VideoChannel, const N: usize, P: PcmChannel>
    Session<'a, B, S, D, V, N, P>
{
    pub fn new(video: Video<'a, B, N>, media: Media<'a, S, D, V, P>) -> Self {
        Self {
            video,
            media: Some(media),
            closing: false,
            ended: false,
            failure: None,
        }
    }

    pub fn video_stats(&self) -> video::Stats {
        self.video.stats()
    }

    pub fn video_recovery(&self) -> moonlight_nx2_core::recovery::Counters {
        self.video.recovery()
    }

    pub fn audio_stats(&self) -> Option<audio::Stats> {
        self.media.as_ref().and_then(Media::audio_stats)
    }

    pub fn link_stats(&self) -> Option<moonlight_nx2_app::sunshine::video::Stats> {
        self.media.as_ref().and_then(Media::link_stats)
    }

    pub fn take_arrivals(&mut self) -> Option<moonlight_nx2_app::direct_media::ArrivalWindow> {
        self.media.as_mut().and_then(Media::take_arrivals)
    }

    /// The open media's video channel.
    pub fn video_channel(&mut self) -> Option<&mut V> {
        self.media.as_mut().map(Media::video_mut)
    }

    pub fn begin_drain(&mut self, now_ms: u64) {
        if let Some(media) = self.media.as_mut() {
            self.closing = true;
            media.begin_drain(now_ms);
        }
    }

    pub fn pump_network(
        &mut self,
        now_ms: u64,
        report: &mut impl FnMut(RuntimeEvent),
    ) -> Result<(), Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let media = self.media.as_mut().ok_or(Error::Closed)?;
        match media.pump_network(now_ms) {
            Ok(()) => Ok(()),
            Err(failure) => {
                platform::log(&alloc::format!("media: failed {failure:?}"));
                let error = Error::Media(failure);
                self.failure = Some(error);
                report(RuntimeEvent::MediaFailed);
                Err(error)
            }
        }
    }

    pub fn pump_network_observed(
        &mut self,
        now_ms: u64,
        report: &mut impl FnMut(Observation),
    ) -> Result<(), Error> {
        self.pump_network(now_ms, &mut |event| {
            if event == RuntimeEvent::MediaFailed {
                report(Observation::Failed);
            }
        })
    }

    /// See `Video::settle`.
    /// Waits for the renderer before the turn, reading the video socket meanwhile so packets
    /// are stamped when they come.
    pub fn settle(&mut self, renderer: &mut Renderer) {
        self.settle_with(renderer, &mut || {});
    }

    /// `settle`, calling `waits` between the slices of its waits.
    pub fn settle_with(&mut self, renderer: &mut Renderer, waits: &mut dyn FnMut()) {
        match self.media.as_mut() {
            Some(media) => self.video.settle(renderer, &mut Listen(media, waits)),
            None => self.video.settle(renderer, &mut ()),
        }
    }

    pub fn step(
        &mut self,
        renderer: &mut Renderer,
        input: &mut impl InputSource,
        now_ms: u64,
        interactive: bool,
        report: &mut impl FnMut(RuntimeEvent),
    ) -> Result<Step, Error> {
        self.step_with(renderer, input, now_ms, interactive, report, &mut || {})
    }

    /// `step`, calling `waits` between the slices of the decoder's and renderer's waits.
    pub fn step_with(
        &mut self,
        renderer: &mut Renderer,
        input: &mut impl InputSource,
        now_ms: u64,
        interactive: bool,
        report: &mut impl FnMut(RuntimeEvent),
        waits: &mut dyn FnMut(),
    ) -> Result<Step, Error> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let media = self.media.as_mut().ok_or(Error::Closed)?;
        let before = self.video.stats();
        let mut decoder = Waits {
            decoder: self.video.tick(renderer, interactive),
            waits,
        };
        let progress = match media.step(&mut decoder, input, now_ms) {
            Ok(progress) => progress,
            Err(failure) => {
                platform::log(&alloc::format!("media: failed {failure:?}"));
                let error = Error::Media(failure);
                self.failure = Some(error);
                report(RuntimeEvent::MediaFailed);
                return Err(error);
            }
        };
        let presentation = self.video.take_presentation();
        if progress.presented {
            report(RuntimeEvent::FramePresented);
        }
        if progress.drained && !self.closing && !self.ended {
            self.ended = true;
            report(RuntimeEvent::MediaEnded);
        }
        Ok(Step {
            progress,
            presentation,
            accepted_bytes: (self.video.stats().accepted_units != before.accepted_units)
                .then_some((self.video.stats().accepted_bytes - before.accepted_bytes) as u32),
            skipped_frames: self.video.stats().dropped - before.dropped,
        })
    }

    pub fn step_observed(
        &mut self,
        renderer: &mut Renderer,
        input: &mut impl InputSource,
        now_ms: u64,
        interactive: bool,
        report: &mut impl FnMut(Observation),
    ) -> Result<Step, Error> {
        self.step_observed_with(renderer, input, now_ms, interactive, report, &mut || {})
    }

    /// `step_observed`, calling `waits` as `step_with` does.
    pub fn step_observed_with(
        &mut self,
        renderer: &mut Renderer,
        input: &mut impl InputSource,
        now_ms: u64,
        interactive: bool,
        report: &mut impl FnMut(Observation),
        waits: &mut dyn FnMut(),
    ) -> Result<Step, Error> {
        let (mut ended, mut failed) = (false, false);
        let result = self.step_with(
            renderer,
            input,
            now_ms,
            interactive,
            &mut |event| {
                ended |= event == RuntimeEvent::MediaEnded;
                failed |= event == RuntimeEvent::MediaFailed;
            },
            waits,
        );
        if let Ok(step) = &result {
            if let Some(bytes) = step.accepted_bytes {
                report(Observation::Received { bytes });
            }
            for _ in 0..step.skipped_frames {
                report(Observation::Skipped);
            }
            if let Some(presentation) = step.presentation {
                report(Observation::Presented {
                    received_us: presentation.received_us,
                    presented_us: presentation.presented_us,
                });
            }
            if ended {
                report(Observation::Ended);
            }
        }
        if failed {
            report(Observation::Failed);
        }
        result
    }

    pub fn close(&mut self, report: &mut impl FnMut(RuntimeEvent)) -> Option<Closed<D>> {
        let mut media = self.media.take()?.close();
        let decoder = self.video.close();
        media.retained |= decoder.is_err() || platform::process_retired();
        if media.retained {
            platform::retire_process();
        }
        report(RuntimeEvent::MediaClosed {
            retained: media.retained,
        });
        Some(Closed { media, decoder })
    }

    pub fn close_observed(&mut self, report: &mut impl FnMut(Observation)) -> Option<Closed<D>> {
        self.close(&mut |event| {
            if let RuntimeEvent::MediaClosed { retained } = event {
                report(Observation::Closed { retained });
            }
        })
    }
}

impl<B: Backend<N>, S: Socket, D: Device, V: VideoChannel, const N: usize, P: PcmChannel> Drop
    for Session<'_, B, S, D, V, N, P>
{
    fn drop(&mut self) {
        if self
            .close(&mut |_| {})
            .is_some_and(|closed| closed.media.retained)
        {
            platform::log("media session: teardown retained; exit process");
        }
    }
}

/// Reads the video socket between steps; no audio, since the step plays it. `waits` runs at
/// each slice's pump, which every listen follows.
struct Listen<'m, 'a, 'w, S: Socket, D: Device, V: VideoChannel, P: PcmChannel>(
    &'m mut Media<'a, S, D, V, P>,
    &'w mut dyn FnMut(),
);

impl<S: Socket, D: Device, V: VideoChannel, P: PcmChannel> Pump for Listen<'_, '_, '_, S, D, V, P> {
    fn pump(&mut self, _now_ms: u64) {
        (self.1)();
    }

    fn listen(&mut self, now_ms: u64) {
        self.0.listen_video(now_ms);
    }
}

/// The step's decoder, with `waits` run wherever its waits pump.
struct Waits<'w, D: Decoder> {
    decoder: D,
    waits: &'w mut dyn FnMut(),
}

impl<D: Decoder> Decoder for Waits<'_, D> {
    fn submit(&mut self, header: &Header, payload: &[u8]) -> Submit {
        self.decoder.submit(header, payload)
    }

    fn submit_timed(
        &mut self,
        header: &Header,
        payload: &[u8],
        received_us: Option<u64>,
    ) -> Submit {
        self.decoder.submit_timed(header, payload, received_us)
    }

    fn poll(&mut self) -> Poll {
        self.decoder.poll_pumping(&mut WaitPump {
            pump: &mut (),
            waits: self.waits,
        })
    }

    fn submit_pumping(
        &mut self,
        header: &Header,
        payload: &[u8],
        received_us: Option<u64>,
        audio: &mut dyn Pump,
    ) -> Submit {
        let mut pump = WaitPump {
            pump: audio,
            waits: self.waits,
        };
        self.decoder
            .submit_pumping(header, payload, received_us, &mut pump)
    }

    fn host_processing(&mut self, host_us: u32) {
        self.decoder.host_processing(host_us);
    }

    fn poll_pumping(&mut self, audio: &mut dyn Pump) -> Poll {
        let mut pump = WaitPump {
            pump: audio,
            waits: self.waits,
        };
        self.decoder.poll_pumping(&mut pump)
    }

    fn pending(&mut self) -> bool {
        self.decoder.pending()
    }
}

/// A pump that runs `waits` after each of its slices.
struct WaitPump<'p, 'w> {
    pump: &'p mut dyn Pump,
    waits: &'w mut dyn FnMut(),
}

impl Pump for WaitPump<'_, '_> {
    fn pump(&mut self, now_ms: u64) {
        self.pump.pump(now_ms);
        (self.waits)();
    }

    fn unit_ready(&mut self, now_ms: u64) -> bool {
        let ready = self.pump.unit_ready(now_ms);
        (self.waits)();
        ready
    }

    fn listen(&mut self, now_ms: u64) {
        self.pump.listen(now_ms);
    }

    fn submit_unit(&mut self, now_ms: u64, submit: &mut SubmitUnit<'_>) -> bool {
        self.pump.submit_unit(now_ms, submit)
    }
}
