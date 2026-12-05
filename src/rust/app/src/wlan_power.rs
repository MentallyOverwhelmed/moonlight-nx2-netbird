//! Wi-Fi power save is off while the app is in front: why each change was asked, and the
//! `wlan:` line it logs.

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
}

impl Reason {
    pub const ALL: [Self; 5] = [
        Self::Start,
        Self::FocusBack,
        Self::Wake,
        Self::FocusLoss,
        Self::Exit,
    ];

    pub fn from_code(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| *reason as u32 == code)
    }

    /// Whether power save goes off for this change; the others put it back on.
    pub fn turns_off(self) -> bool {
        matches!(self, Self::Start | Self::FocusBack | Self::Wake)
    }

    fn text(self) -> &'static str {
        match self {
            Self::Start => "app start",
            Self::FocusBack => "focus back",
            Self::Wake => "wake",
            Self::FocusLoss => "focus loss",
            Self::Exit => "app exit",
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
