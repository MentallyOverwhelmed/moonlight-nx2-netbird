//! Direct Sunshine media behind the helper's media boundaries: `DirectVideo` is a
//! `VideoChannel` over `sunshine::video`, `DirectAudio` a `PcmChannel` that decodes
//! `sunshine::audio`'s Opus packets on the console into the same PCM chunks the helper sends.
//! Both ride connected UDP sockets and keep Sunshine's ping going. Buffers are allocated once.

extern crate alloc;

use alloc::{format, string::String, vec, vec::Vec};

use moonlight_nx2_core::media::{HEADER_BYTES, Header, Record};
use moonlight_nx2_io::audio::{Device, Slots};
use moonlight_nx2_io::socket::{IoError, Socket};
use moonlight_nx2_io::udp::{self, Datagram};
use moonlight_nx2_sunshine::{
    audio,
    control::{ControlSender, Delivery, channel, kind},
    media::{self as session, Ping},
    stream::Negotiated,
    video,
};

use crate::media::{Closed, Failure, Media, PcmChannel, Stream, UdpConnector, VideoChannel};
use crate::stream::AUDIO_CHUNK_BYTES;

pub const VIDEO_DATAGRAMS_PER_PUMP: usize = 512;
pub const AUDIO_DATAGRAMS_PER_PUMP: usize = 64;
/// Ring for complete access units; a frame larger than this is dropped.
pub const FRAME_BYTES: usize = 8 << 20;
/// Sunshine starts video right after the first ping; nothing by then fails the stream.
pub const FIRST_VIDEO_TIMEOUT_MS: u64 = 10_000;

/// When the video socket was last found empty and the last unit came, with what a second of
/// pumps saw: an upper bound on how long a frame's first and last packets sat in the socket
/// before a pump read them, and how evenly units came.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Arrivals {
    empty_us: Option<u64>,
    unit_us: Option<u64>,
    window: ArrivalWindow,
}

impl Arrivals {
    /// A pump at `now_us` that began `begun` frames and completed `completed` units.
    pub fn pumped(&mut self, now_us: u64, begun: u64, completed: u64) {
        let waited_us = self.empty_us.map(|empty| now_us.saturating_sub(empty));
        if let Some(waited_us) = waited_us {
            if begun != 0 {
                self.window.start.add(waited_us);
            }
            if completed != 0 {
                self.window.done.add(waited_us);
            }
        }
        for _ in 0..completed {
            if let Some(last) = self.unit_us {
                self.window.gap(now_us.saturating_sub(last));
            }
            self.unit_us = Some(now_us);
        }
        self.window.units = self
            .window
            .units
            .saturating_add(u32::try_from(completed).unwrap_or(u32::MAX));
    }

    /// A pump's time on the main loop: `recv_us` in the socket's receive calls, `commit_us`
    /// decrypting and reassembling the `packets` they gave, `pump_us` in all.
    pub fn received(
        &mut self,
        pump_us: u64,
        recv_us: u64,
        commit_us: u64,
        calls: u32,
        packets: u32,
    ) {
        let window = &mut self.window;
        if packets != 0 {
            window.receive.add(pump_us);
        }
        window.recv_us += recv_us;
        window.commit_us += commit_us;
        window.recv_calls = window.recv_calls.saturating_add(calls);
        window.burst_max = window.burst_max.max(packets);
    }

    /// The socket was read empty at `now_us`.
    pub fn drained(&mut self, now_us: u64) {
        self.empty_us = Some(now_us);
    }

    pub fn take(&mut self) -> ArrivalWindow {
        core::mem::take(&mut self.window)
    }
}

/// Count, sum and longest of a second's waits.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Waits {
    pub count: u32,
    sum_us: u64,
    pub max_us: u64,
}

impl Waits {
    fn add(&mut self, us: u64) {
        self.count = self.count.saturating_add(1);
        self.sum_us += us;
        self.max_us = self.max_us.max(us);
    }

    pub fn mean_us(&self) -> u64 {
        self.sum_us.checked_div(u64::from(self.count)).unwrap_or(0)
    }

    fn text(&self) -> String {
        format!("{}x{}/{}", self.count, self.mean_us(), self.max_us)
    }
}

/// A second of `Arrivals`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ArrivalWindow {
    pub units: u32,
    /// From the socket last found empty until a pump read a frame's first packet, or the
    /// packet that completed a unit.
    pub start: Waits,
    pub done: Waits,
    /// Pumps that read packets, by their whole time.
    pub receive: Waits,
    pub recv_us: u64,
    pub commit_us: u64,
    pub recv_calls: u32,
    /// The most packets one pump read.
    pub burst_max: u32,
    gaps: u32,
    gap_sum_us: u64,
    gap_squares: u64,
    pub gap_max_us: u64,
    /// Filled in when the window is taken.
    pub host: video::HostWindow,
}

impl ArrivalWindow {
    fn gap(&mut self, gap_us: u64) {
        self.gaps = self.gaps.saturating_add(1);
        self.gap_sum_us += gap_us;
        self.gap_squares = self.gap_squares.saturating_add(gap_us * gap_us);
        self.gap_max_us = self.gap_max_us.max(gap_us);
    }

    /// The spread of the time between units, 0 without two of them.
    pub fn gap_sd_us(&self) -> u64 {
        let gaps = u64::from(self.gaps);
        let Some(mean) = self.gap_sum_us.checked_div(gaps) else {
            return 0;
        };
        (self.gap_squares / gaps)
            .saturating_sub(mean * mean)
            .isqrt()
    }

    /// For the stages log line, as count x mean/max us.
    pub fn socket_text(&self) -> String {
        format!(
            "socket_start={} socket_done={}",
            self.start.text(),
            self.done.text()
        )
    }

    /// The `stream: host` line, in us. `after_processing` is arrival minus capture minus
    /// Sunshine's processing time: its send pacing and the network. Arrival is stamped when
    /// the receive thread reads the packet, so the frame loop's turns are not in it; when the
    /// thread could not start it still includes the wait for the loop's pump.
    pub fn host_text(&self) -> String {
        let host = &self.host;
        format!(
            "stream: host frames={} reencoded={} capture_gap mean/sd={}/{} \
             processing mean/sd/max={}/{}/{} arrival sd/range={}/{} after_processing sd={} us",
            host.frames,
            host.reencoded,
            host.capture_gap.mean(),
            host.capture_gap.sd(),
            host.processing.mean(),
            host.processing.sd(),
            host.processing.max(),
            host.arrival.sd(),
            host.arrival.range(),
            host.after_processing.sd()
        )
    }

    /// The second's main-loop receive cost, for the stages log line.
    pub fn receive_text(&self) -> String {
        format!(
            "receive={} recv_us={} commit_us={} recv_calls={} burst_max={}",
            self.receive.text(),
            self.recv_us,
            self.commit_us,
            self.recv_calls,
            self.burst_max
        )
    }

    /// For the link log line.
    pub fn units_text(&self) -> String {
        format!(
            "received_units={} unit_gap sd/max us={}/{}",
            self.units,
            self.gap_sd_us(),
            self.gap_max_us
        )
    }
}

/// The `stream: link` log line: what the network delivered between two snapshots.
pub fn link_line(now: &video::Stats, before: &video::Stats) -> String {
    let delta = |pick: fn(&video::Stats) -> u64| pick(now).saturating_sub(pick(before));
    format!(
        "stream: link packets={} missing={} recovered={} unrecoverable_blocks={} \
         frames_lost={} waiting_drops={} stall_drops={} oversize={} idr_requests={} \
         idr_held={} invalid={} rejected={} undecryptable={}",
        delta(|s| s.packets),
        delta(|s| s.missing),
        delta(|s| s.fec_recovered),
        delta(|s| s.unrecoverable_blocks),
        delta(|s| s.frames_lost),
        delta(|s| s.waiting_drops),
        delta(|s| s.stall_drops),
        delta(|s| s.oversize),
        delta(|s| s.idr_requests),
        delta(|s| s.idr_held),
        delta(|s| s.invalid),
        delta(|s| s.rejected),
        delta(|s| s.undecryptable),
    )
}
const MAX_OPUS_SAMPLES: usize = 5760;
/// How long a stream that already received media rides out the PC refusing its datagrams
/// before it fails: a host-side blip should not end the session.
pub const REFUSED_GRACE_MS: u64 = 500;

pub type DirectMedia<'a, S, D, U, E, O> = Media<'a, S, D, DirectVideo<U, E>, DirectAudio<U, O>>;
pub type Opened<'a, S, D, U, E, O> = Result<DirectMedia<'a, S, D, U, E, O>, (Failure, Closed<D>)>;

/// Decodes one Opus packet into interleaved 16-bit PCM; samples per channel, None on failure.
pub trait OpusDecoder {
    fn decode(&mut self, packet: &[u8], pcm: &mut [i16]) -> Option<usize>;
}

/// Video events onto the control stream: a keyframe request is REQUEST_IDR on the urgent
/// channel, as moonlight-common-c sends it to hosts that support it.
pub struct ControlEvents<C: ControlSender> {
    pub control: C,
    pub unsent: u64,
}

impl<C: ControlSender> ControlEvents<C> {
    pub fn new(control: C) -> Self {
        Self { control, unsent: 0 }
    }
}

impl<C: ControlSender> video::Events for ControlEvents<C> {
    fn request_idr(&mut self) {
        let sent = self.control.send(
            kind::REQUEST_IDR,
            channel::URGENT,
            Delivery::Reliable,
            &[0, 0],
        );
        self.unsent += u64::from(sent.is_err());
    }

    fn frames_lost(&mut self, first: u32, last: u32) {
        self.control.frames_lost(first, last);
    }
}

fn send_ping<U: Datagram>(socket: &mut U, ping: &mut Ping, now_us: u64) -> Result<(), IoError> {
    let mut datagram = [0; 20];
    let Some(length) = ping.poll(now_us, &mut datagram) else {
        return Ok(());
    };
    match socket.send(&datagram[..length]) {
        Err(error) if !error.is_retry() => Err(error),
        _ => Ok(()),
    }
}

/// Refused datagrams on a socket that already received media, kept until one arrives again.
#[derive(Default)]
struct Refusals {
    since_ms: Option<u64>,
}

impl Refusals {
    /// Whether `error` ends the stream: any error but a refusal, a refusal before media
    /// arrived, or refusals for `REFUSED_GRACE_MS` with nothing received.
    fn fails(&mut self, error: IoError, received: bool, now_ms: u64) -> bool {
        if !matches!(error, IoError::Refused(_)) || !received {
            return true;
        }
        let since = *self.since_ms.get_or_insert(now_ms);
        now_ms.saturating_sub(since) >= REFUSED_GRACE_MS
    }

    fn received(&mut self) {
        self.since_ms = None;
    }
}

fn elapsed_us(from: Option<u64>, to: Option<u64>) -> u64 {
    from.zip(to).map_or(0, |(from, to)| to.saturating_sub(from))
}

fn connected<U: Datagram>(
    socket: &mut U,
    done: &mut bool,
    stream: Stream,
) -> Result<bool, Failure> {
    if !*done {
        *done = socket
            .poll_connect()
            .map_err(|error| Failure::Connect(stream, error))?;
    }
    Ok(*done)
}

pub struct DirectVideo<U: Datagram, E: video::Events> {
    socket: U,
    receiver: video::Receiver,
    ping: Ping,
    events: E,
    connected: bool,
    opened_ms: u64,
    draining: bool,
    refusals: Refusals,
    arrivals: Arrivals,
}

impl<U: Datagram, E: video::Events> DirectVideo<U, E> {
    pub fn new(
        socket: U,
        stream: &Negotiated,
        events: E,
        now_ms: u64,
    ) -> Result<Self, (Failure, U)> {
        match video::Receiver::new(session::video_config(stream, FRAME_BYTES)) {
            Ok(receiver) => Ok(Self {
                socket,
                receiver,
                ping: Ping::new(stream.video_ping),
                events,
                connected: false,
                opened_ms: now_ms,
                refusals: Refusals::default(),
                draining: false,
                arrivals: Arrivals::default(),
            }),
            Err(_) => Err((Failure::Invalid, socket)),
        }
    }

    pub fn stats(&self) -> video::Stats {
        self.receiver.stats()
    }

    pub fn events(&mut self) -> &mut E {
        &mut self.events
    }

    /// The same channel with `events` in place of its own, which come back.
    pub fn replace_events<F: video::Events>(self, events: F) -> (DirectVideo<U, F>, E) {
        let video = DirectVideo {
            socket: self.socket,
            receiver: self.receiver,
            ping: self.ping,
            events,
            connected: self.connected,
            opened_ms: self.opened_ms,
            draining: self.draining,
            refusals: self.refusals,
            arrivals: self.arrivals,
        };
        (video, self.events)
    }

    /// Waits up to `timeout_us` for a datagram once connected; None when the socket cannot
    /// wait.
    pub fn wait_readable(&mut self, timeout_us: u64) -> Option<bool> {
        if !self.connected {
            return None;
        }
        self.socket.wait_readable(timeout_us)
    }

    fn now_us(&self, now_ms: u64) -> u64 {
        self.socket.now_us().unwrap_or(now_ms.saturating_mul(1000))
    }
}

impl<U: Datagram, E: video::Events> VideoChannel for DirectVideo<U, E> {
    fn pump_video(&mut self, now_ms: u64) -> Result<(), Failure> {
        if !connected(&mut self.socket, &mut self.connected, Stream::Video)? {
            return Ok(());
        }
        let now_us = self.now_us(now_ms);
        let received = self.receiver.stats().packets > 0;
        if let Err(error) = send_ping(&mut self.socket, &mut self.ping, now_us)
            && self.refusals.fails(error, received, now_ms)
        {
            return Err(Failure::Udp(udp::Error::Io(error)));
        }
        let before = self.receiver.stats();
        let mut drained = false;
        let pump_start = self.socket.now_us();
        let (mut recv_us, mut commit_us, mut calls, mut packets) = (0, 0, 0, 0);
        for _ in 0..VIDEO_DATAGRAMS_PER_PUMP {
            let call_start = self.socket.now_us();
            let result = self.socket.recv(self.receiver.buffer());
            let call_end = self.socket.now_us();
            recv_us += elapsed_us(call_start, call_end);
            calls += 1;
            match result {
                Ok(length) => {
                    self.refusals.received();
                    self.receiver.commit(length, now_us, &mut self.events);
                    commit_us += elapsed_us(call_end, self.socket.now_us());
                    packets += 1;
                }
                Err(error) if error.is_retry() => {
                    drained = true;
                    break;
                }
                Err(error) if self.refusals.fails(error, received, now_ms) => {
                    return Err(Failure::Udp(udp::Error::Io(error)));
                }
                Err(_) => break,
            }
        }
        let pump_us = elapsed_us(pump_start, self.socket.now_us());
        self.arrivals
            .received(pump_us, recv_us, commit_us, calls, packets);
        let after = self.receiver.stats();
        self.arrivals.pumped(
            now_us,
            after.frames_begun - before.frames_begun,
            after.frames - before.frames,
        );
        if drained {
            self.arrivals.drained(self.now_us(now_ms));
        }
        let silent = after.packets == 0;
        if silent && now_ms.saturating_sub(self.opened_ms) >= FIRST_VIDEO_TIMEOUT_MS {
            return Err(Failure::Udp(udp::Error::ConnectTimeout));
        }
        Ok(())
    }

    fn video_record(&self) -> Option<Record<'_>> {
        self.receiver.peek().map(|frame| {
            let header = Header {
                payload_bytes: frame.data.len() as u32,
                sequence: frame.number,
                pts_us: frame.pts_us,
            };
            Record {
                header,
                raw_header: header.encode(),
                payload: frame.data,
            }
        })
    }

    fn local_arrival_us(&self) -> Option<u64> {
        self.receiver.peek().map(|frame| frame.received_us)
    }

    /// Sunshine sends its processing time in tenths of a ms, 0 when it has none.
    fn host_latency_us(&self) -> Option<u32> {
        self.receiver
            .peek()
            .map(|frame| u32::from(frame.host_latency) * 100)
            .filter(|host_us| *host_us != 0)
    }

    fn accept_video(&mut self) -> Result<(), Failure> {
        self.receiver.release();
        Ok(())
    }

    fn acknowledge_video(
        &mut self,
        _header: &[u8; HEADER_BYTES],
        _input: &[u8],
    ) -> Result<bool, Failure> {
        Ok(true)
    }

    fn video_drained(&self) -> bool {
        self.draining && self.receiver.ready() == 0
    }

    fn close_video(mut self) -> bool {
        self.socket.close().is_err()
    }

    fn begin_video_drain(&mut self) {
        self.draining = true;
    }

    fn link_stats(&self) -> Option<video::Stats> {
        Some(self.receiver.stats())
    }

    fn take_arrivals(&mut self) -> Option<ArrivalWindow> {
        let mut window = self.arrivals.take();
        window.host = self.receiver.take_host();
        Some(window)
    }

    fn listen_video(&mut self, now_ms: u64) {
        if self.connected && !self.draining {
            let _ = self.pump_video(now_ms);
        }
    }
}

pub struct DirectAudio<U: Datagram, O: OpusDecoder> {
    socket: U,
    receiver: audio::Receiver,
    ping: Ping,
    decoder: O,
    channels: usize,
    frame_samples: usize,
    packet: Vec<u8>,
    decoded: Vec<i16>,
    decoded_at: usize,
    decoded_len: usize,
    chunk: Vec<u8>,
    filled: usize,
    ready: bool,
    sequence: u32,
    timestamp_ms: u32,
    connected: bool,
    draining: bool,
    decode_failures: u64,
    refusals: Refusals,
}

impl<U: Datagram, O: OpusDecoder> DirectAudio<U, O> {
    /// Stereo only, the audio device's layout; other layouts return the socket.
    pub fn new(socket: U, stream: &Negotiated, decoder: O) -> Result<Self, (Failure, U)> {
        let receiver = match audio::Receiver::new(session::audio_config(stream)) {
            Ok(receiver) if stream.audio.channels == 2 => receiver,
            _ => return Err((Failure::Invalid, socket)),
        };
        let channels = usize::from(stream.audio.channels);
        Ok(Self {
            socket,
            receiver,
            ping: Ping::new(stream.audio_ping),
            decoder,
            channels,
            frame_samples: session::audio_frame_samples(stream),
            packet: vec![0; audio::MAX_PAYLOAD],
            decoded: vec![0; MAX_OPUS_SAMPLES * channels],
            decoded_at: 0,
            decoded_len: 0,
            chunk: vec![0; AUDIO_CHUNK_BYTES as usize],
            filled: 0,
            ready: false,
            sequence: 0,
            timestamp_ms: 0,
            connected: false,
            draining: false,
            decode_failures: 0,
            refusals: Refusals::default(),
        })
    }

    pub fn stats(&self) -> audio::Stats {
        self.receiver.stats()
    }

    pub fn decode_failures(&self) -> u64 {
        self.decode_failures
    }

    fn fill(&mut self, now_us: u64) {
        while !self.ready {
            if self.decoded_at < self.decoded_len {
                let space = (self.chunk.len() - self.filled) / 2;
                let take = space.min(self.decoded_len - self.decoded_at);
                let samples = &self.decoded[self.decoded_at..self.decoded_at + take];
                let out = &mut self.chunk[self.filled..self.filled + take * 2];
                for (bytes, sample) in out.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                    *bytes = sample.to_le_bytes();
                }
                self.decoded_at += take;
                self.filled += take * 2;
                self.ready = self.filled == self.chunk.len();
                continue;
            }
            let silence = self.frame_samples * self.channels;
            let samples = match self.receiver.next(now_us, &mut self.packet) {
                None => return,
                Some(audio::Packet::Opus {
                    length, timestamp, ..
                }) => {
                    if self.filled == 0 {
                        self.timestamp_ms = timestamp;
                    }
                    match self
                        .decoder
                        .decode(&self.packet[..length], &mut self.decoded)
                    {
                        Some(per_channel) => (per_channel * self.channels).min(self.decoded.len()),
                        None => {
                            self.decode_failures += 1;
                            self.decoded[..silence].fill(0);
                            silence
                        }
                    }
                }
                Some(audio::Packet::Lost { .. }) => {
                    self.decoded[..silence].fill(0);
                    silence
                }
            };
            self.decoded_at = 0;
            self.decoded_len = samples;
        }
    }
}

impl<U: Datagram, O: OpusDecoder> PcmChannel for DirectAudio<U, O> {
    fn pump_pcm(&mut self, now_ms: u64) -> Result<(), Failure> {
        if !connected(&mut self.socket, &mut self.connected, Stream::Audio)? {
            return Ok(());
        }
        let now_us = self.socket.now_us().unwrap_or(now_ms.saturating_mul(1000));
        let received = self.receiver.stats().packets > 0;
        if let Err(error) = send_ping(&mut self.socket, &mut self.ping, now_us)
            && self.refusals.fails(error, received, now_ms)
        {
            return Err(Failure::Udp(udp::Error::Io(error)));
        }
        for _ in 0..AUDIO_DATAGRAMS_PER_PUMP {
            match self.socket.recv(self.receiver.buffer()) {
                Ok(length) => {
                    self.refusals.received();
                    self.receiver.commit(length, now_us);
                }
                Err(error) if error.is_retry() => break,
                Err(error) if self.refusals.fails(error, received, now_ms) => {
                    return Err(Failure::Udp(udp::Error::Io(error)));
                }
                Err(_) => break,
            }
        }
        self.fill(now_us);
        Ok(())
    }

    fn pcm_record(&self) -> Option<Record<'_>> {
        self.ready.then(|| {
            let header = Header {
                payload_bytes: self.chunk.len() as u32,
                sequence: self.sequence,
                pts_us: u64::from(self.timestamp_ms) * 1000,
            };
            Record {
                header,
                raw_header: header.encode(),
                payload: &self.chunk,
            }
        })
    }

    fn consume_pcm(&mut self) -> Result<(), Failure> {
        self.ready = false;
        self.filled = 0;
        self.sequence = self.sequence.wrapping_add(1);
        Ok(())
    }

    fn acknowledge_pcm(&mut self, _header: &[u8; HEADER_BYTES]) -> Result<bool, Failure> {
        Ok(true)
    }

    fn pcm_drained(&self) -> bool {
        self.draining && !self.ready
    }

    fn close_pcm(mut self) -> bool {
        self.socket.close().is_err()
    }

    fn begin_pcm_drain(&mut self) {
        self.draining = true;
    }
}

/// Opens video and, when a decoder and device are given, audio. Audio that cannot open
/// leaves the stream silent rather than failing it.
pub fn open<'a, C, D, E, O>(
    connector: &mut C,
    stream: &Negotiated,
    events: E,
    decoder: Option<O>,
    audio: Option<(D, &'static mut Slots)>,
    now_ms: u64,
) -> Opened<'a, C::Socket, D, C::Datagram, E, O>
where
    C: UdpConnector,
    C::Socket: Socket + 'a,
    D: Device,
    E: video::Events,
    O: OpusDecoder,
{
    open_with(connector, stream, events, decoder, audio, now_ms, |video| {
        video
    })
}

/// `open`, with the video channel `video` makes of the direct one, as a thread that reads it.
#[allow(clippy::type_complexity)]
pub fn open_with<'a, C, D, E, O, V>(
    connector: &mut C,
    stream: &Negotiated,
    events: E,
    decoder: Option<O>,
    audio: Option<(D, &'static mut Slots)>,
    now_ms: u64,
    video: impl FnOnce(DirectVideo<C::Datagram, E>) -> V,
) -> Result<Media<'a, C::Socket, D, V, DirectAudio<C::Datagram, O>>, (Failure, Closed<D>)>
where
    C: UdpConnector,
    C::Socket: Socket + 'a,
    D: Device,
    E: video::Events,
    O: OpusDecoder,
    V: VideoChannel,
{
    let wrap = video;
    let closed = |audio| Closed {
        retained: false,
        audio,
        outcome: crate::media::Outcome::Aborted,
    };
    let socket = match connector.connect_datagram(stream.video_port) {
        Ok(socket) => socket,
        Err(error) => return Err((Failure::Connect(Stream::Video, error), closed(audio))),
    };
    let video = match DirectVideo::new(socket, stream, events, now_ms) {
        Ok(video) => video,
        Err((failure, mut socket)) => {
            let retained = socket.close().is_err();
            let mut closed = closed(audio);
            closed.retained = retained;
            return Err((failure, closed));
        }
    };
    let pcm = match (decoder, audio.is_some()) {
        (Some(decoder), true) => {
            connector
                .connect_datagram(stream.audio_port)
                .ok()
                .and_then(|socket| match DirectAudio::new(socket, stream, decoder) {
                    Ok(pcm) => Some(pcm),
                    Err((_, mut socket)) => {
                        let _ = socket.close();
                        None
                    }
                })
        }
        _ => None,
    };
    Media::with_channels(wrap(video), pcm, audio, AUDIO_CHUNK_BYTES as usize)
}
