//! The console's thread, lock and clock behind `app::audio_thread`. C side:
//! src/rust/nro/platform.c.

extern crate alloc;

use crate::{audio_device::Audout, device::log, net::UdpSocket, opus::HwOpus, sdk};
use alloc::format;
use core::{cell::UnsafeCell, ffi::c_void};
use moonlight_nx2_app::{
    audio_thread::{self, Clock, Lock, Thread},
    direct_media::DirectAudio,
};

unsafe extern "C" {
    fn moonlightAudioThreadCreate(
        entry: extern "C" fn(*mut c_void),
        argument: *mut c_void,
        priority: *mut i32,
        core: *mut i32,
    ) -> bool;
    fn moonlightAudioThreadStart() -> bool;
    fn moonlightAudioThreadJoin();
    fn moonlightAudioThreadCore() -> i32;
}

pub type AudioThread =
    audio_thread::AudioThread<DirectAudio<UdpSocket, HwOpus>, Audout, SdkLock, SdkClock, SdkThread>;

/// libounce's mutex, which waits in the kernel.
#[derive(Default)]
pub struct SdkLock(UnsafeCell<u32>);

unsafe impl Sync for SdkLock {}

impl Lock for SdkLock {
    fn lock(&self) {
        unsafe { sdk::mutexLock(self.0.get()) }
    }

    fn unlock(&self) {
        unsafe { sdk::mutexUnlock(self.0.get()) }
    }
}

pub struct SdkClock;

impl Clock for SdkClock {
    fn now_us() -> u64 {
        unsafe { sdk::moonlightNowNs() / 1000 }
    }

    fn sleep_us(us: u64) {
        unsafe { sdk::svcSleepThread(us.saturating_mul(1000) as i64) }
    }
}

/// The process's one audio thread.
pub struct SdkThread(());

impl Thread for SdkThread {
    fn create(entry: extern "C" fn(*mut c_void), argument: *mut c_void) -> Option<Self> {
        let (mut priority, mut core) = (0, 0);
        if !unsafe { moonlightAudioThreadCreate(entry, argument, &mut priority, &mut core) } {
            log("audio: no thread; played from the frame loop");
            return None;
        }
        match core {
            0.. => log(&format!("audio: thread priority={priority:#x} core={core}")),
            _ => log(&format!(
                "audio: thread priority={priority:#x} core=default"
            )),
        }
        Some(Self(()))
    }

    fn start(&mut self) -> bool {
        unsafe { moonlightAudioThreadStart() }
    }

    fn join(self) {
        unsafe { moonlightAudioThreadJoin() }
    }
}

/// The core the audio thread runs on, once it has run.
pub fn core() -> Option<u32> {
    u32::try_from(unsafe { moonlightAudioThreadCore() }).ok()
}
