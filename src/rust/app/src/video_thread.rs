//! Video received on its own thread, so packets are read when they come rather than when the
//! main loop gets to the socket. While the thread runs it owns the video socket and its
//! receiver: it reads, decrypts and reassembles, and copies each whole unit into a ring the
//! main loop takes them from. Keyframe requests and loss reports wait for the main loop, which
//! owns the control stream. The platform gives the thread, the lock and the clock.

extern crate alloc;

use crate::audio_thread::{Clock, Lock, Thread};
use crate::direct_media::{ArrivalWindow, DirectVideo};
use crate::media::{Failure, VideoChannel};
use alloc::{boxed::Box, vec};
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    marker::PhantomData,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};
use moonlight_nx2_core::media::{HEADER_BYTES, Header, Record};
use moonlight_nx2_io::udp::Datagram;
use moonlight_nx2_sunshine::video;

/// The longest the thread waits for the socket before it looks at its flags again.
pub const WAIT_US: u64 = 2_000;
/// How long the thread sleeps between reads when the socket cannot say it has data.
pub const SLEEP_US: u64 = 500;
/// Whole units the ring holds; the receiver keeps the rest until there is room.
pub const RING_UNITS: usize = 16;
/// Loss reports kept between two main-loop pumps; more widen the last one.
const LOST_RANGES: usize = 8;

/// Keyframe requests and lost frames the thread saw, for the main loop to send.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Queued {
    pub idr_requests: u32,
    lost: [(u32, u32); LOST_RANGES],
    lost_count: usize,
}

impl Queued {
    pub fn lost(&self) -> &[(u32, u32)] {
        &self.lost[..self.lost_count]
    }

    fn deliver<E: video::Events>(&self, events: &mut E) {
        for _ in 0..self.idr_requests {
            events.request_idr();
        }
        for &(first, last) in self.lost() {
            events.frames_lost(first, last);
        }
    }

    fn merge(&mut self, other: &Self) {
        self.idr_requests = self.idr_requests.saturating_add(other.idr_requests);
        for &(first, last) in other.lost() {
            video::Events::frames_lost(self, first, last);
        }
    }
}

impl video::Events for Queued {
    fn request_idr(&mut self) {
        self.idr_requests = self.idr_requests.saturating_add(1);
    }

    fn frames_lost(&mut self, first: u32, last: u32) {
        match self.lost_count {
            LOST_RANGES => {
                let widened = &mut self.lost[LOST_RANGES - 1];
                widened.0 = widened.0.min(first);
                widened.1 = widened.1.max(last);
            }
            count => {
                self.lost[count] = (first, last);
                self.lost_count += 1;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    offset: usize,
    header: Header,
    raw_header: [u8; HEADER_BYTES],
    received_us: Option<u64>,
    host_us: Option<u32>,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            offset: 0,
            header: Header {
                payload_bytes: 0,
                sequence: 0,
                pts_us: 0,
            },
            raw_header: [0; HEADER_BYTES],
            received_us: None,
            host_us: None,
        }
    }
}

/// Whole units from the thread to the main loop: one writer, one reader, no lock. Each unit
/// is contiguous; the writer skips to the start when the end has no room.
pub struct UnitRing {
    bytes: NonNull<u8>,
    capacity: usize,
    slots: [UnsafeCell<Slot>; RING_UNITS],
    /// Units pushed and popped since the start; their difference is how many wait.
    pushed: AtomicUsize,
    popped: AtomicUsize,
    /// The writer's alone.
    write_at: UnsafeCell<usize>,
}

unsafe impl Send for UnitRing {}
unsafe impl Sync for UnitRing {}

impl UnitRing {
    pub fn new(capacity: usize) -> Self {
        let bytes = Box::leak(vec![0u8; capacity.max(1)].into_boxed_slice());
        Self {
            bytes: NonNull::from(bytes).cast(),
            capacity: capacity.max(1),
            slots: core::array::from_fn(|_| UnsafeCell::new(Slot::default())),
            pushed: AtomicUsize::new(0),
            popped: AtomicUsize::new(0),
            write_at: UnsafeCell::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.pushed
            .load(Ordering::Acquire)
            .wrapping_sub(self.popped.load(Ordering::Acquire))
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Where a unit of `length` bytes fits, if it does now.
    fn place(&self, pushed: usize, popped: usize, length: usize) -> Option<usize> {
        if pushed == popped {
            return (length <= self.capacity).then_some(0);
        }
        let oldest = unsafe { (*self.slots[popped % RING_UNITS].get()).offset };
        let newest = unsafe { (*self.slots[pushed.wrapping_sub(1) % RING_UNITS].get()).offset };
        let at = unsafe { *self.write_at.get() };
        if newest < oldest {
            (at + length <= oldest).then_some(at)
        } else if at + length <= self.capacity {
            Some(at)
        } else {
            (length <= oldest).then_some(0)
        }
    }

    /// Writer side: copies the unit in; false when it does not fit now.
    pub fn push(
        &self,
        record: &Record<'_>,
        received_us: Option<u64>,
        host_us: Option<u32>,
    ) -> bool {
        let pushed = self.pushed.load(Ordering::Relaxed);
        let popped = self.popped.load(Ordering::Acquire);
        if pushed.wrapping_sub(popped) == RING_UNITS {
            return false;
        }
        let length = record.payload.len();
        let Some(offset) = self.place(pushed, popped, length) else {
            return false;
        };
        unsafe {
            core::ptr::copy_nonoverlapping(
                record.payload.as_ptr(),
                self.bytes.as_ptr().add(offset),
                length,
            );
            *self.slots[pushed % RING_UNITS].get() = Slot {
                offset,
                header: record.header,
                raw_header: record.raw_header,
                received_us,
                host_us,
            };
            *self.write_at.get() = offset + length;
        }
        self.pushed.store(pushed.wrapping_add(1), Ordering::Release);
        true
    }

    fn front_slot(&self) -> Option<&Slot> {
        let popped = self.popped.load(Ordering::Relaxed);
        (self.pushed.load(Ordering::Acquire) != popped)
            .then(|| unsafe { &*self.slots[popped % RING_UNITS].get() })
    }

    /// Reader side: the oldest unit.
    pub fn front(&self) -> Option<Record<'_>> {
        self.front_slot().map(|slot| Record {
            header: slot.header,
            raw_header: slot.raw_header,
            payload: unsafe {
                core::slice::from_raw_parts(
                    self.bytes.as_ptr().add(slot.offset),
                    slot.header.payload_bytes as usize,
                )
            },
        })
    }

    pub fn front_received_us(&self) -> Option<u64> {
        self.front_slot().and_then(|slot| slot.received_us)
    }

    pub fn front_host_us(&self) -> Option<u32> {
        self.front_slot().and_then(|slot| slot.host_us)
    }

    /// Reader side: frees the oldest unit.
    pub fn pop(&self) {
        let popped = self.popped.load(Ordering::Relaxed);
        if self.pushed.load(Ordering::Acquire) != popped {
            self.popped.store(popped.wrapping_add(1), Ordering::Release);
        }
    }
}

impl Drop for UnitRing {
    fn drop(&mut self) {
        let bytes = core::ptr::slice_from_raw_parts_mut(self.bytes.as_ptr(), self.capacity);
        drop(unsafe { Box::from_raw(bytes) });
    }
}

/// What the thread did since the last `take_report`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub wakes: u32,
    /// Waits that ended because the socket had data.
    pub readable: u32,
    /// Times a whole unit waited in the receiver because the ring was full.
    pub ring_full: u32,
    pub longest_turn_us: u64,
}

/// What the thread hands the main loop under the lock.
#[derive(Default)]
struct State {
    failure: Option<Failure>,
    queued: Queued,
    stats: Option<video::Stats>,
    /// The arrivals the thread set aside at the main loop's last ask.
    arrivals: ArrivalWindow,
    asked: u32,
    answered: u32,
    drained: bool,
    report: Report,
}

struct Shared<U: Datagram, L: Lock> {
    stop: AtomicBool,
    draining: AtomicBool,
    lock: L,
    state: UnsafeCell<State>,
    ring: UnitRing,
    /// The thread's alone from its start to its join.
    worker: UnsafeCell<Option<DirectVideo<U, Queued>>>,
}

unsafe impl<U: Datagram + Send, L: Lock> Sync for Shared<U, L> {}

impl<U: Datagram, L: Lock> Shared<U, L> {
    fn with_state<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        self.lock.lock();
        let result = f(unsafe { &mut *self.state.get() });
        self.lock.unlock();
        result
    }
}

/// Moves what the receiver finished into the ring, oldest first; true when one did not fit.
fn hand_over<U: Datagram>(worker: &mut DirectVideo<U, Queued>, ring: &UnitRing) -> bool {
    while let Some(record) = worker.video_record() {
        if !ring.push(&record, worker.local_arrival_us(), worker.host_latency_us()) {
            return true;
        }
        let _ = worker.accept_video();
    }
    false
}

extern "C" fn run<U, L, C>(argument: *mut c_void)
where
    U: Datagram + Send,
    L: Lock,
    C: Clock,
{
    let shared = unsafe { &*argument.cast::<Shared<U, L>>() };
    let Some(worker) = (unsafe { &mut *shared.worker.get() }) else {
        return;
    };
    while !shared.stop.load(Ordering::Acquire) {
        let readable = match worker.wait_readable(WAIT_US) {
            Some(readable) => readable,
            None => {
                C::sleep_us(SLEEP_US);
                false
            }
        };
        let start_us = C::now_us();
        if shared.draining.load(Ordering::Acquire) {
            worker.begin_video_drain();
        }
        let pumped = worker.pump_video(start_us / 1000);
        let full = hand_over(worker, &shared.ring);
        let queued = core::mem::take(worker.events());
        let took_us = C::now_us().saturating_sub(start_us);
        let failed = shared.with_state(|state| {
            state.failure = state.failure.or(pumped.err());
            state.queued.merge(&queued);
            state.stats = worker.link_stats();
            state.drained = worker.video_drained();
            if state.asked != state.answered {
                state.arrivals = worker.take_arrivals().unwrap_or_default();
                state.answered = state.asked;
            }
            let report = &mut state.report;
            report.wakes = report.wakes.saturating_add(1);
            report.readable = report.readable.saturating_add(u32::from(readable));
            report.ring_full = report.ring_full.saturating_add(u32::from(full));
            report.longest_turn_us = report.longest_turn_us.max(took_us);
            state.failure.is_some()
        });
        if failed {
            return;
        }
    }
}

/// The main loop's side of the receive thread, a `VideoChannel` over the ring.
pub struct ThreadedVideo<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    shared: NonNull<Shared<U, L>>,
    thread: Option<T>,
    events: E,
    clock: PhantomData<C>,
}

impl<U, E, L, C, T> ThreadedVideo<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    /// Hands `direct` to a new thread; gives it back when there is no thread or it did not
    /// start, for the main loop to read the socket itself.
    pub fn start(
        direct: DirectVideo<U, E>,
        lock: L,
        ring_bytes: usize,
    ) -> Result<Self, Box<DirectVideo<U, E>>> {
        let (worker, events) = direct.replace_events(Queued::default());
        let shared = NonNull::from(Box::leak(Box::new(Shared {
            stop: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            lock,
            state: UnsafeCell::new(State::default()),
            ring: UnitRing::new(ring_bytes),
            worker: UnsafeCell::new(Some(worker)),
        })));
        let back = |events: E| {
            let shared = unsafe { Box::from_raw(shared.as_ptr()) };
            let worker = shared.worker.into_inner().expect("the worker never left");
            Box::new(worker.replace_events(events).0)
        };
        let Some(mut thread) = T::create(run::<U, L, C>, shared.as_ptr().cast()) else {
            return Err(back(events));
        };
        if !thread.start() {
            thread.join();
            return Err(back(events));
        }
        Ok(Self {
            shared,
            thread: Some(thread),
            events,
            clock: PhantomData,
        })
    }

    fn shared(&self) -> &Shared<U, L> {
        unsafe { self.shared.as_ref() }
    }

    pub fn take_report(&mut self) -> Report {
        self.shared()
            .with_state(|state| core::mem::take(&mut state.report))
    }

    pub fn events(&mut self) -> &mut E {
        &mut self.events
    }

    /// Stops the thread and waits for it; the socket comes back to this thread.
    fn halt(&mut self) -> Option<DirectVideo<U, Queued>> {
        let thread = self.thread.take()?;
        self.shared().stop.store(true, Ordering::Release);
        thread.join();
        let shared = unsafe { Box::from_raw(self.shared.as_ptr()) };
        shared.worker.into_inner()
    }
}

impl<U, E, L, C, T> Drop for ThreadedVideo<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    fn drop(&mut self) {
        if let Some(worker) = self.halt() {
            worker.close_video();
        }
    }
}

impl<U, E, L, C, T> VideoChannel for ThreadedVideo<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    /// Sends what the thread asked for and reports its failure; the thread does the reading.
    fn pump_video(&mut self, _now_ms: u64) -> Result<(), Failure> {
        let (queued, failure) = self
            .shared()
            .with_state(|state| (core::mem::take(&mut state.queued), state.failure));
        queued.deliver(&mut self.events);
        failure.map_or(Ok(()), Err)
    }

    fn video_record(&self) -> Option<Record<'_>> {
        self.shared().ring.front()
    }

    fn local_arrival_us(&self) -> Option<u64> {
        self.shared().ring.front_received_us()
    }

    fn host_latency_us(&self) -> Option<u32> {
        self.shared().ring.front_host_us()
    }

    fn accept_video(&mut self) -> Result<(), Failure> {
        self.shared().ring.pop();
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
        let shared = self.shared();
        shared.draining.load(Ordering::Acquire)
            && shared.ring.is_empty()
            && shared.with_state(|state| state.drained)
    }

    fn close_video(mut self) -> bool {
        self.halt().is_some_and(|worker| worker.close_video())
    }

    fn begin_video_drain(&mut self) {
        self.shared().draining.store(true, Ordering::Release);
    }

    fn link_stats(&self) -> Option<video::Stats> {
        self.shared().with_state(|state| state.stats)
    }

    /// The window the thread set aside at the last ask, and a new ask for the next one.
    fn take_arrivals(&mut self) -> Option<ArrivalWindow> {
        Some(self.shared().with_state(|state| {
            state.asked = state.asked.wrapping_add(1);
            core::mem::take(&mut state.arrivals)
        }))
    }
}

/// The stream's video: read by the main loop's turns and waits, or by its own thread.
pub enum VideoPath<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    Loop(Box<DirectVideo<U, E>>),
    Thread(ThreadedVideo<U, E, L, C, T>),
}

impl<U, E, L, C, T> VideoPath<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    /// The thread when `lock` is given and it starts, otherwise the main loop.
    pub fn start(direct: DirectVideo<U, E>, lock: Option<L>, ring_bytes: usize) -> Self {
        match lock {
            Some(lock) => match ThreadedVideo::start(direct, lock, ring_bytes) {
                Ok(thread) => Self::Thread(thread),
                Err(direct) => Self::Loop(direct),
            },
            None => Self::Loop(Box::new(direct)),
        }
    }

    pub fn threaded(&self) -> bool {
        matches!(self, Self::Thread(_))
    }

    pub fn take_report(&mut self) -> Option<Report> {
        match self {
            Self::Loop(_) => None,
            Self::Thread(thread) => Some(thread.take_report()),
        }
    }

    pub fn events(&mut self) -> &mut E {
        match self {
            Self::Loop(direct) => direct.events(),
            Self::Thread(thread) => thread.events(),
        }
    }
}

impl<U, E, L, C, T> VideoChannel for VideoPath<U, E, L, C, T>
where
    U: Datagram + Send,
    E: video::Events,
    L: Lock,
    C: Clock,
    T: Thread,
{
    fn pump_video(&mut self, now_ms: u64) -> Result<(), Failure> {
        match self {
            Self::Loop(direct) => direct.pump_video(now_ms),
            Self::Thread(thread) => thread.pump_video(now_ms),
        }
    }

    fn video_record(&self) -> Option<Record<'_>> {
        match self {
            Self::Loop(direct) => direct.video_record(),
            Self::Thread(thread) => thread.video_record(),
        }
    }

    fn local_arrival_us(&self) -> Option<u64> {
        match self {
            Self::Loop(direct) => direct.local_arrival_us(),
            Self::Thread(thread) => thread.local_arrival_us(),
        }
    }

    fn host_latency_us(&self) -> Option<u32> {
        match self {
            Self::Loop(direct) => direct.host_latency_us(),
            Self::Thread(thread) => thread.host_latency_us(),
        }
    }

    fn accept_video(&mut self) -> Result<(), Failure> {
        match self {
            Self::Loop(direct) => direct.accept_video(),
            Self::Thread(thread) => thread.accept_video(),
        }
    }

    fn acknowledge_video(
        &mut self,
        header: &[u8; HEADER_BYTES],
        input: &[u8],
    ) -> Result<bool, Failure> {
        match self {
            Self::Loop(direct) => direct.acknowledge_video(header, input),
            Self::Thread(thread) => thread.acknowledge_video(header, input),
        }
    }

    fn video_drained(&self) -> bool {
        match self {
            Self::Loop(direct) => direct.video_drained(),
            Self::Thread(thread) => thread.video_drained(),
        }
    }

    fn close_video(self) -> bool {
        match self {
            Self::Loop(direct) => (*direct).close_video(),
            Self::Thread(thread) => thread.close_video(),
        }
    }

    fn begin_video_drain(&mut self) {
        match self {
            Self::Loop(direct) => direct.begin_video_drain(),
            Self::Thread(thread) => thread.begin_video_drain(),
        }
    }

    fn link_stats(&self) -> Option<video::Stats> {
        match self {
            Self::Loop(direct) => direct.link_stats(),
            Self::Thread(thread) => thread.link_stats(),
        }
    }

    fn take_arrivals(&mut self) -> Option<ArrivalWindow> {
        match self {
            Self::Loop(direct) => direct.take_arrivals(),
            Self::Thread(thread) => thread.take_arrivals(),
        }
    }

    fn listen_video(&mut self, now_ms: u64) {
        if let Self::Loop(direct) = self {
            direct.listen_video(now_ms);
        }
    }
}
