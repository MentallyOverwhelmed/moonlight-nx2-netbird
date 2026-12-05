//! Wi-Fi power save off while the app is in front, set by a worker thread so no radio call
//! runs on the frame loop. C side: src/rust/nro/wlan.c.

use crate::device::log;
use moonlight_nx2_app::wlan_power::{self, Reason};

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
}

impl PowerSave {
    pub fn start() -> Self {
        if unsafe { moonlightWlanPowerSaveStart() } {
            request(Reason::Start);
        } else {
            log("wlan: power save worker did not start");
        }
        Self { in_focus: true }
    }

    pub fn tick(&mut self, in_focus: bool, woke: bool) {
        if in_focus != self.in_focus {
            self.in_focus = in_focus;
            request(if in_focus {
                Reason::FocusBack
            } else {
                Reason::FocusLoss
            });
        } else if woke && in_focus {
            request(Reason::Wake);
        }
        drain();
    }

    pub fn stop(&mut self) {
        unsafe { moonlightWlanPowerSaveStop(Reason::Exit as u32) };
        drain();
    }
}

fn request(reason: Reason) {
    unsafe { moonlightWlanPowerSave(!reason.turns_off(), reason as u32) };
}

fn drain() {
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
        if failed {
            log(&wlan_power::refused_line(refused[0], refused[1]));
        } else if let Some(reason) = Reason::from_code(code) {
            log(&wlan_power::set_line(reason, enable, result, ns / 1_000));
        }
    }
}
