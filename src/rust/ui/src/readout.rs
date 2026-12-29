//! What the console and the running stream report, for the page header and the stream sheet.
//! Every field is optional: a reading the console did not give is left out of the page.

use crate::text::Text;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    /// Signal bars, 0 to 3.
    Wifi(u32),
    Wired,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Readout {
    pub battery_percent: Option<u32>,
    pub charging: bool,
    pub network: Option<Network>,
    pub clock: Option<(u8, u8)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamReadout {
    pub fps_x10: Option<u32>,
    pub bitrate_kbps: Option<u32>,
    /// Time from submitting a unit to its picture being read back.
    pub decode_us: Option<u32>,
    pub network_us: Option<u32>,
    pub session_s: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetbirdReadout {
    pub enabled: bool,
    pub state: u8,
    pub setup_key_set: bool,
    pub jwt_token_set: bool,
    pub accept_routes: bool,
    pub accept_exit_node: bool,
    pub peer_count: u32,
    pub self_ip: Text<47>,
    pub hostname: Text<63>,
    pub management_url: Text<159>,
    pub excluded_routes: Text<191>,
    pub sso_url: Text<255>,
    pub qr_size: u8,
    pub qr_modules: [u8; 3721],
    /// Discovery lists from the engine: ``network\ton\tpeer``, ``peer\ton``, ``name\tips\tpath``.
    pub routes_info: Text<2047>,
    pub exits_info: Text<511>,
    pub peers_info: Text<2047>,
    pub last_error: Text<127>,
}

impl Default for NetbirdReadout {
    fn default() -> Self {
        Self {
            enabled: false,
            state: 0,
            setup_key_set: false,
            jwt_token_set: false,
            accept_routes: true,
            accept_exit_node: false,
            peer_count: 0,
            self_ip: Text::new(),
            hostname: Text::of("switch2"),
            management_url: Text::of("https://api.netbird.io"),
            excluded_routes: Text::new(),
            sso_url: Text::new(),
            qr_size: 0,
            qr_modules: [0; 3721],
            routes_info: Text::new(),
            exits_info: Text::new(),
            peers_info: Text::new(),
            last_error: Text::new(),
        }
    }
}
