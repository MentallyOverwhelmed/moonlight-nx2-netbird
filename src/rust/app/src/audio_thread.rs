//! Audio played from its own thread, so it does not wait on the main loop's turns. While the
//! thread runs it owns the PCM channel and the audio output; the main loop only reads its
//! report and stops it. The platform gives the thread, the lock and the clock.

extern crate alloc;

use crate::media::{self, Closed, Failure, Outcome, PcmChannel};
use alloc::boxed::Box;
use core::{
    cell::UnsafeCell,
    ffi::c_void,
    marker::PhantomData,
    ptr::NonNull,
    sync::atomic::{AtomicBool, Ordering},
};
use moonlight_nx2_core::media::HEADER_BYTES;
use moonlight_nx2_io::audio::{self, Device, Output, Retained};

/// How long the thread sleeps between turns: about as often as the main loop's waits pumped
/// audio, far inside the output's 30 ms.
pub const WAKE_US: u64 = 2_000;
/// A turn that starts this long after the previous one let a whole chunk go by.
pub const LATE_WAKE_US: u64 = 10_000;

/// The platform's mutex. The audio thread may preempt its holder, so it has to block in the
/// kernel, never spin.
pub trait Lock: Sync {
    fn lock(&self);
    fn unlock(&self);
}

/// The platform's monotonic clock and sleep.
pub trait Clock {
    fn now_us() -> u64;
    fn sleep_us(us: u64);
}

/// A platform thread, made stopped and started once its argument is ready.
pub trait Thread: Sized {
    fn create(entry: extern "C" fn(*mut c_void), argument: *mut c_void) -> Option<Self>;
    /// False when the thread could not start; it is then only joined.
    fn start(&mut self) -> bool;
    /// Waits for a started thread to return, then frees it. An unstarted one is only freed.
    fn join(self);
}

/// What the thread did. `records` and `audio` count from the start; the wake figures count
/// since the last `AudioThread::take_report`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Report {
    pub audio: audio::Stats,
    pub records: u64,
    pub wakes: u32,
    /// The longest time from one turn's start to the next.
    pub longest_gap_us: u64,
    pub longest_turn_us: u64,
    /// Turns that started more than `LATE_WAKE_US` after the previous one.
    pub late_wakes: u32,
    /// Set once; the thread stops playing at its first failure.
    pub failure: Option<Failure>,
}

impl Report {
    pub fn record(&mut self, turn: &Turn) {
        self.audio = turn.audio;
        self.records += u64::from(turn.records);
        self.wakes += 1;
        if let Some(gap_us) = turn.gap_us {
            self.longest_gap_us = self.longest_gap_us.max(gap_us);
            self.late_wakes += u32::from(gap_us > LATE_WAKE_US);
        }
        self.longest_turn_us = self.longest_turn_us.max(turn.took_us);
        self.failure = self.failure.or(turn.failure);
    }

    fn restart_window(&mut self) {
        self.wakes = 0;
        self.longest_gap_us = 0;
        self.longest_turn_us = 0;
        self.late_wakes = 0;
    }
}

/// One turn of the thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Turn {
    /// Since the previous turn's start; None for the first turn.
    pub gap_us: Option<u64>,
    pub took_us: u64,
    pub records: u32,
    pub failure: Option<Failure>,
    pub audio: audio::Stats,
}

/// The thread's side: the PCM channel, the output and a release acknowledgement still held.
pub struct Worker<P: PcmChannel, D: Device> {
    pcm: P,
    output: Output<D>,
    held: Option<[u8; HEADER_BYTES]>,
    last_us: Option<u64>,
}

impl<P: PcmChannel, D: Device> Worker<P, D> {
    pub fn new(pcm: P, output: Output<D>) -> Self {
        Self {
            pcm,
            output,
            held: None,
            last_us: None,
        }
    }

    /// Reads, plays and acknowledges what came, as a media step does.
    pub fn turn<C: Clock>(&mut self) -> Turn {
        let start_us = C::now_us();
        let gap_us = self.last_us.map(|last| start_us.saturating_sub(last));
        self.last_us = Some(start_us);
        let mut records = 0;
        let stepped = media::step_pcm(
            &mut self.pcm,
            Some(&mut self.output),
            &mut self.held,
            start_us / 1000,
            &mut records,
        );
        Turn {
            gap_us,
            took_us: C::now_us().saturating_sub(start_us),
            records,
            failure: stepped.err(),
            audio: self.output.stats(),
        }
    }

    /// Closes the channel and the output; the device comes back unless it may still hold
    /// the memory.
    pub fn close(self) -> Closed<D> {
        let mut retained = self.pcm.close_pcm();
        let audio = match self.output.close() {
            (_, Retained::Returned(device, slots)) => Some((device, slots)),
            (_, Retained::Kept) => {
                retained = true;
                None
            }
        };
        Closed {
            retained,
            audio,
            outcome: Outcome::Aborted,
        }
    }
}

struct Shared<P: PcmChannel, D: Device, L: Lock> {
    stop: AtomicBool,
    lock: L,
    report: UnsafeCell<Report>,
    /// The thread's alone from its start to its join.
    worker: UnsafeCell<Option<Worker<P, D>>>,
}

unsafe impl<P: PcmChannel + Send, D: Device + Send, L: Lock> Sync for Shared<P, D, L> {}

impl<P: PcmChannel, D: Device, L: Lock> Shared<P, D, L> {
    fn with_report<R>(&self, f: impl FnOnce(&mut Report) -> R) -> R {
        self.lock.lock();
        let result = f(unsafe { &mut *self.report.get() });
        self.lock.unlock();
        result
    }
}

extern "C" fn run<P, D, L, C>(argument: *mut c_void)
where
    P: PcmChannel + Send,
    D: Device + Send,
    L: Lock,
    C: Clock,
{
    let shared = unsafe { &*argument.cast::<Shared<P, D, L>>() };
    let Some(worker) = (unsafe { &mut *shared.worker.get() }) else {
        return;
    };
    while !shared.stop.load(Ordering::Acquire) {
        let turn = worker.turn::<C>();
        shared.with_report(|report| report.record(&turn));
        if turn.failure.is_some() {
            return;
        }
        C::sleep_us(WAKE_US);
    }
}

/// The main loop's side of the audio thread.
pub struct AudioThread<P, D, L, C, T>
where
    P: PcmChannel + Send,
    D: Device + Send,
    L: Lock,
    C: Clock,
    T: Thread,
{
    shared: NonNull<Shared<P, D, L>>,
    thread: Option<T>,
    clock: PhantomData<C>,
}

impl<P, D, L, C, T> AudioThread<P, D, L, C, T>
where
    P: PcmChannel + Send,
    D: Device + Send,
    L: Lock,
    C: Clock,
    T: Thread,
{
    /// Makes the thread, then hands it what `take` gives and starts it. `Ok(None)` when
    /// nothing was taken: there is no thread, and `take` was not called, or `take` gave
    /// nothing. `Err` when the thread took the audio but could not start; it is closed.
    pub fn start(
        lock: L,
        take: impl FnOnce() -> Option<(P, Output<D>)>,
    ) -> Result<Option<Self>, Closed<D>> {
        let shared = NonNull::from(Box::leak(Box::new(Shared {
            stop: AtomicBool::new(false),
            lock,
            report: UnsafeCell::new(Report::default()),
            worker: UnsafeCell::new(None),
        })));
        let free = || unsafe { Box::from_raw(shared.as_ptr()) };
        let Some(mut thread) = T::create(run::<P, D, L, C>, shared.as_ptr().cast()) else {
            drop(free());
            return Ok(None);
        };
        let Some((pcm, output)) = take() else {
            thread.join();
            drop(free());
            return Ok(None);
        };
        unsafe { *(*shared.as_ptr()).worker.get() = Some(Worker::new(pcm, output)) };
        if !thread.start() {
            thread.join();
            let worker = free().worker.into_inner();
            return Err(worker.map_or_else(unclosed, Worker::close));
        }
        Ok(Some(Self {
            shared,
            thread: Some(thread),
            clock: PhantomData,
        }))
    }

    fn shared(&self) -> &Shared<P, D, L> {
        unsafe { self.shared.as_ref() }
    }

    /// The report so far, and a new window for the wake figures.
    pub fn take_report(&mut self) -> Report {
        self.shared().with_report(|report| {
            let taken = *report;
            report.restart_window();
            taken
        })
    }

    pub fn failure(&self) -> Option<Failure> {
        self.shared().with_report(|report| report.failure)
    }

    /// Stops the thread and waits for it, then closes the channel and output here.
    pub fn stop(mut self) -> Closed<D> {
        self.halt().unwrap_or_else(unclosed)
    }

    fn halt(&mut self) -> Option<Closed<D>> {
        let thread = self.thread.take()?;
        self.shared().stop.store(true, Ordering::Release);
        thread.join();
        let shared = unsafe { Box::from_raw(self.shared.as_ptr()) };
        shared.worker.into_inner().map(Worker::close)
    }
}

impl<P, D, L, C, T> Drop for AudioThread<P, D, L, C, T>
where
    P: PcmChannel + Send,
    D: Device + Send,
    L: Lock,
    C: Clock,
    T: Thread,
{
    fn drop(&mut self) {
        drop(self.halt());
    }
}

fn unclosed<D>() -> Closed<D> {
    Closed {
        retained: false,
        audio: None,
        outcome: Outcome::Aborted,
    }
}
