//! Sunshine without the PC helper: the console's identity, PIN pairing, serverinfo, the app
//! list and covers over HTTP and pinned TLS, the stream's launch and control, and its RTP
//! video and audio with FEC. Sans-IO; sockets are moonlight-nx2-io's.
//! Component docs and tests live in moonlight-nx2-dev/src/rust/sunshine.

#![no_std]

extern crate alloc;

pub mod apps;
pub mod audio;
pub mod control;
pub mod control_stream;
pub mod enet;
pub mod exchange;
pub mod hex;
pub mod http;
pub mod identity;
pub mod input;
pub mod launch;
pub mod media;
pub mod pairing;
pub mod random;
pub mod rs;
pub mod rtp;
pub mod rtsp;
pub mod seal;
pub mod serverinfo;
pub mod session;
pub mod stream;
pub mod tls;
pub mod video;
pub mod xml;

/// The ports Sunshine serves the GameStream HTTP API on.
pub const HTTP_PORT: u16 = 47989;
pub const HTTPS_PORT: u16 = 47984;
/// The web UI where the user types the console's PIN.
pub const WEB_UI_PORT: u16 = 47990;

/// Sunshine's ports, each at a fixed offset from the HTTP port it is set up with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ports {
    pub base: u16,
}

impl Ports {
    pub const DEFAULT: Self = Self { base: HTTP_PORT };

    pub const fn http(self) -> u16 {
        self.base
    }

    /// Until serverinfo says otherwise.
    pub const fn https(self) -> u16 {
        self.base.wrapping_sub(5)
    }

    pub const fn web_ui(self) -> u16 {
        self.base.wrapping_add(1)
    }

    /// The media ports until SETUP names them.
    pub const fn video(self) -> u16 {
        self.base.wrapping_add(9)
    }

    pub const fn control(self) -> u16 {
        self.base.wrapping_add(10)
    }

    pub const fn audio(self) -> u16 {
        self.base.wrapping_add(11)
    }

    /// When the launch reply's session URL has none.
    pub const fn rtsp(self) -> u16 {
        self.base.wrapping_add(21)
    }
}
