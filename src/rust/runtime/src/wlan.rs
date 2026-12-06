//! Wi-Fi power save off while the app is in front, set by a worker thread so no radio call
//! runs on the frame loop. C side: src/rust/nro/wlan.c.

use crate::device::log;
use moonlight_nx2_app::wlan_power::{self, Reason, Retry};

unsafe extern "C" {
    fn moonlightWlanPowerSaveStart() -> bool;
    fn moonlightWlanPowerSave(enable: bool, reason: u32);
    fn moonlightWlanPowerSaveReport(
        reason: *mut u32,
        enable: *mut bool,
        result: *mut u32,
        ns: *mut u64,
        failed: *mut bool,
        refused: *mut [u32; 2],
    ) -> bool;
    fn moonlightWlanPowerSaveStop(reason: u32);
}

pub struct PowerSave {
    in_focus: bool,
    launching: bool,
    retry: Retry,
}

impl PowerSave {
    pub fn start() -> Self {
        if unsafe { moonlightWlanPowerSaveStart() } {
            request(Reason::Start);
        } else {
            log("wlan: power save worker did not start");
        }
        Self {
            in_focus: true,
            launching: false,
            retry: Retry::default(),
        }
    }

    /// One request a tick at most; `launching` is the stream launch screen.
    pub fn tick(&mut self, in_focus: bool, woke: bool, launching: bool, now_ms: u64) {
        let launched = launching && !self.launching;
        self.launching = launching;
        if in_focus != self.in_focus {
            self.in_focus = in_focus;
            if in_focus {
                request(Reason::FocusBack);
            } else {
                self.retry.cancel();
                request(Reason::FocusLoss);
            }
        } else if woke && in_focus {
            request(Reason::Wake);
        } else if launched && in_focus {
            request(Reason::Launch);
        } else if self.retry.due(in_focus, now_ms) {
            request(Reason::Retry);
        }
        self.drain(now_ms);
    }

    pub fn stop(&mut self, now_ms: u64) {
        self.retry.cancel();
        unsafe { moonlightWlanPowerSaveStop(Reason::Exit as u32) };
        self.drain(now_ms);
    }

    fn drain(&mut self, now_ms: u64) {
        let (mut code, mut enable, mut result, mut ns) = (0, false, 0, 0);
        let (mut failed, mut refused) = (false, [0; 2]);
        while unsafe {
            moonlightWlanPowerSaveReport(
                &mut code,
                &mut enable,
                &mut result,
                &mut ns,
                &mut failed,
                &mut refused,
            )
        } {
            let line = if failed {
                Some(wlan_power::refused_line(refused[0], refused[1]))
            } else {
                Reason::from_code(code).and_then(|reason| {
                    self.retry
                        .report(reason, enable, result, ns / 1_000, now_ms)
                })
            };
            if let Some(line) = line {
                log(&line);
            }
        }
    }
}

fn request(reason: Reason) {
    unsafe { moonlightWlanPowerSave(!reason.turns_off(), reason as u32) };
}
