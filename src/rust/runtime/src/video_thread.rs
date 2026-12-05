//! The console's receive thread behind `app::video_thread`, with the audio thread's lock and
//! clock. C side: src/rust/nro/platform.c.

extern crate alloc;

use crate::{
    audio_thread::{SdkClock, SdkLock},
    device::log,
    frontend_stream::Control,
    net::UdpSocket,
};
use alloc::format;
use core::ffi::c_void;
use moonlight_nx2_app::{audio_thread::Thread, direct_media::ControlEvents, video_thread};

unsafe extern "C" {
    fn moonlightVideoThreadCreate(
        entry: extern "C" fn(*mut c_void),
        argument: *mut c_void,
        priority: *mut i32,
        core: *mut i32,
    ) -> bool;
    fn moonlightVideoThreadStart() -> bool;
    fn moonlightVideoThreadJoin();
    fn moonlightVideoThreadCore() -> i32;
    fn moonlightPlatformFileExists(path: *const core::ffi::c_char) -> bool;
}

pub type VideoPath =
    video_thread::VideoPath<UdpSocket, ControlEvents<Control>, SdkLock, SdkClock, SdkThread>;

/// With this file on the SD card the main loop reads the video socket itself, as before the
/// thread, so one build can be compared both ways.
const IN_LOOP: &core::ffi::CStr = c"sdmc:/switch/moonlight-nx2/video-in-loop";

/// The lock that asks for the thread, None when the tester asked for the main loop.
pub fn wanted() -> Option<SdkLock> {
    if unsafe { moonlightPlatformFileExists(IN_LOOP.as_ptr()) } {
        log("video: received in the frame loop (video-in-loop)");
        return None;
    }
    Some(SdkLock::default())
}

/// The process's one receive thread.
pub struct SdkThread(());

impl Thread for SdkThread {
    fn create(entry: extern "C" fn(*mut c_void), argument: *mut c_void) -> Option<Self> {
        let (mut priority, mut core) = (0, 0);
        if !unsafe { moonlightVideoThreadCreate(entry, argument, &mut priority, &mut core) } {
            log("video: no receive thread; received in the frame loop");
            return None;
        }
        match core {
            0.. => log(&format!(
                "video: receive thread priority={priority:#x} core={core}"
            )),
            _ => log(&format!(
                "video: receive thread priority={priority:#x} core=default"
            )),
        }
        Some(Self(()))
    }

    fn start(&mut self) -> bool {
        unsafe { moonlightVideoThreadStart() }
    }

    fn join(self) {
        unsafe { moonlightVideoThreadJoin() }
    }
}

/// The core the receive thread runs on, once it has run.
pub fn core() -> Option<u32> {
    u32::try_from(unsafe { moonlightVideoThreadCore() }).ok()
}
