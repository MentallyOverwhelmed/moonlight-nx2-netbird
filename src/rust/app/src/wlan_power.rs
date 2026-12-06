//! Wi-Fi power save is off while the app is in front: why each change was asked, the
//! `wlan:` line it logs, and the retries after an "off" the radio refused.

extern crate alloc;

use alloc::{format, string::String};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Reason {
    Start,
    FocusBack,
    Wake,
    FocusLoss,
    Exit,
    Launch,
    Retry,
}

impl Reason {
    pub const ALL: [Self; 7] = [
        Self::Start,
        Self::FocusBack,
        Self::Wake,
        Self::FocusLoss,
        Self::Exit,
        Self::Launch,
        Self::Retry,
    ];

    pub fn from_code(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| *reason as u32 == code)
    }

    /// Whether power save goes off for this change; the others put it back on.
    pub fn turns_off(self) -> bool {
        !matches!(self, Self::FocusLoss | Self::Exit)
    }

    fn text(self) -> &'static str {
        match self {
            Self::Start => "app start",
            Self::FocusBack => "focus back",
            Self::Wake => "wake",
            Self::FocusLoss => "focus loss",
            Self::Exit => "app exit",
            Self::Launch => "stream launch",
            Self::Retry => "retry",
        }
    }
}

/// One finished SetPowerSaveMode.
pub fn set_line(reason: Reason, enable: bool, result: u32, took_us: u64) -> String {
    let mode = if enable { "on" } else { "off" };
    format!(
        "wlan: power save {mode} ({}) result=0x{result:x} took_us={took_us}",
        reason.text()
    )
}

/// The service refused: the radio is left alone and nothing more is logged.
pub fn refused_line(open: u32, create: u32) -> String {
    format!("wlan: power save left alone open=0x{open:x} create=0x{create:x}")
}

/// Waits before each retry of a refused "off", about 30 s in all.
pub const RETRY_MS: [u64; 6] = [500, 1_000, 2_000, 4_000, 8_000, 16_000];

/// Retries an "off" the radio refused, as after a wake before Wi-Fi is back. Only a failed
/// "off" arms it; any other set ends it, and its line tells how many retries it replaced.
#[derive(Debug, Default)]
pub struct Retry {
    armed: bool,
    tries: usize,
    due_ms: Option<u64>,
}

impl Retry {
    /// Whether a retry should be asked now; never out of focus.
    pub fn due(&mut self, in_focus: bool, now_ms: u64) -> bool {
        if !in_focus || self.due_ms.is_none_or(|due| now_ms < due) {
            return false;
        }
        self.due_ms = None;
        self.tries += 1;
        true
    }

    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    /// Takes a finished set and returns the line to log, if any. A failed retry stays quiet
    /// until the last one.
    pub fn report(
        &mut self,
        reason: Reason,
        enable: bool,
        result: u32,
        took_us: u64,
        now_ms: u64,
    ) -> Option<String> {
        if reason != Reason::Retry {
            let mut line = set_line(reason, enable, result, took_us);
            if self.armed {
                line.push_str(&format!(" after retries={}", self.tries));
            }
            self.cancel();
            if !enable && result != 0 {
                *self = Self {
                    armed: true,
                    tries: 0,
                    due_ms: Some(now_ms + RETRY_MS[0]),
                };
            }
            return Some(line);
        }
        if !self.armed {
            return None;
        }
        let tries = self.tries;
        if result == 0 {
            self.cancel();
            return Some(format!(
                "wlan: power save off on retry {tries} result=0x0 took_us={took_us}"
            ));
        }
        if let Some(wait) = RETRY_MS.get(tries) {
            self.due_ms = Some(now_ms + wait);
            return None;
        }
        self.cancel();
        Some(format!(
            "wlan: power save off gave up after {tries} retries result=0x{result:x}"
        ))
    }
}
