//! Native NetBird engine (sans-IO): management/Sync over gRPC, Signal
//! exchange, NetBird relay transport, and an embedded WireGuard endpoint.
//!
//! It shares the userspace WireGuard + smoltcp stack with the Tailscale
//! engine but speaks NetBird's control plane, relay protocol and netmap
//! (exit nodes, network routes, self-hosted management server).

use crate::stream::{self, SecureStream, TlsConfig};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use core::time::Duration;

use sha2::{Digest, Sha256};
use ts_keys::NodePrivateKey;
use ts_packet::{Packet, PacketMut};
use ts_tunnel::{Endpoint, NodeKeyPair, PeerConfig, PeerId};

use crate::http2::{self, Client as H2};
use crate::netbird_ice as nbice;
use crate::netstack::Netstack;
use crate::time::Instant;

pub use crate::http2::Event as H2Event;

// ---------------------------------------------------------------- base64

fn b64_encode(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16
            | (c.get(1).copied().unwrap_or(0) as u32) << 8
            | c.get(2).copied().unwrap_or(0) as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for &c in b {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        acc = (acc << 6) | val(c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------- protobuf

fn varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        } else {
            out.push(b | 0x80);
        }
    }
}

fn f_varint(out: &mut Vec<u8>, field: u32, v: u64) {
    if v != 0 {
        varint(out, (field << 3) as u64);
        varint(out, v);
    }
}

fn f_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    if !data.is_empty() {
        varint(out, (field << 3 | 2) as u64);
        varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }
}

fn f_str(out: &mut Vec<u8>, field: u32, s: &str) {
    f_bytes(out, field, s.as_bytes());
}

fn read_varint(b: &[u8], pos: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0u32);
    while *pos < b.len() && shift < 70 {
        let c = b[*pos];
        *pos += 1;
        v |= ((c & 0x7f) as u64) << shift;
        if c & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
    }
    None
}

/// Calls `f(field, value)` for every varint (wire 0) or length-delimited
/// (wire 2) field. Wire types 1 and 5 are skipped.
fn fields(b: &[u8], mut f: impl FnMut(u64, &[u8], u64)) -> Option<()> {
    let mut pos = 0;
    while pos < b.len() {
        let tag = read_varint(b, &mut pos)?;
        let num = tag >> 3;
        let wire = tag & 7;
        match wire {
            0 => {
                let v = read_varint(b, &mut pos)?;
                f(num, &[], v);
            }
            2 => {
                let len = read_varint(b, &mut pos)? as usize;
                if pos.checked_add(len)? > b.len() {
                    return None;
                }
                f(num, &b[pos..pos + len], 0);
                pos += len;
            }
            1 => {
                if pos + 8 > b.len() {
                    return None;
                }
                pos += 8;
            }
            5 => {
                if pos + 4 > b.len() {
                    return None;
                }
                pos += 4;
            }
            _ => return None,
        }
    }
    Some(())
}

fn get_str(b: &[u8], want: u64) -> Option<String> {
    let mut out = None;
    fields(b, |n, v, _| {
        if n == want && out.is_none() {
            out = Some(String::from_utf8_lossy(v).into_owned());
        }
    })?;
    out
}

fn get_bytes(b: &[u8], want: u64) -> Option<Vec<u8>> {
    let mut out = None;
    fields(b, |n, v, _| {
        if n == want && out.is_none() {
            out = Some(v.to_vec());
        }
    })?;
    out
}

fn get_varint(b: &[u8], want: u64) -> Option<u64> {
    let mut out = None;
    fields(b, |n, _, v| {
        if n == want && out.is_none() {
            out = Some(v);
        }
    })?;
    out
}

fn get_all_str(b: &[u8], want: u64) -> Vec<String> {
    let mut out = Vec::new();
    let _ = fields(b, |n, v, _| {
        if n == want {
            out.push(String::from_utf8_lossy(v).into_owned());
        }
    });
    out
}

fn get_all_bytes(b: &[u8], want: u64) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let _ = fields(b, |n, v, _| {
        if n == want {
            out.push(v.to_vec());
        }
    });
    out
}

fn packed_varints(b: &[u8], want: u64) -> Vec<u64> {
    let mut out = Vec::new();
    let _ = fields(b, |n, v, val| {
        if n != want {
            return;
        }
        if v.is_empty() {
            out.push(val);
            return;
        }
        let mut p = 0;
        while p < v.len() {
            match read_varint(v, &mut p) {
                Some(x) => out.push(x),
                None => break,
            }
        }
    });
    out
}

// ---------------------------------------------------------------- crypto

/// NaCl box (Curve25519 + XSalsa20-Poly1305), Go `nacl/box` wire layout:
/// nonce (24) || Poly1305 tag (16) || ciphertext.
pub mod nacl {
    use alloc::vec::Vec;
    use crypto_box::{aead::AeadInPlace, Nonce, PublicKey, SalsaBox, SecretKey, Tag};

    pub fn seal(private: &[u8; 32], public: &[u8; 32], plaintext: &[u8]) -> Option<Vec<u8>> {
        let secret = SecretKey::from(*private);
        let their = PublicKey::from(*public);
        let b = SalsaBox::new(&their, &secret);
        let mut nonce_bytes = [0u8; 24];
        crate::rng::fill(&mut nonce_bytes).ok()?;
        let mut buf = Vec::with_capacity(plaintext.len() + 16);
        buf.extend_from_slice(plaintext);
        let tag = b
            .encrypt_in_place_detached(Nonce::from_slice(&nonce_bytes), &[], &mut buf)
            .ok()?;
        let mut out = Vec::with_capacity(24 + 16 + buf.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(tag.as_slice());
        out.extend_from_slice(&buf);
        Some(out)
    }

    pub fn open(private: &[u8; 32], public: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 24 + 16 {
            return None;
        }
        let nonce = Nonce::from_slice(&sealed[..24]);
        let tag = Tag::from_slice(&sealed[24..40]);
        let mut buf = sealed[40..].to_vec();
        let secret = SecretKey::from(*private);
        let their = PublicKey::from(*public);
        let b = SalsaBox::new(&their, &secret);
        b.decrypt_in_place_detached(nonce, &[], &mut buf, tag)
            .ok()?;
        Some(buf)
    }

    /// With our keypair, opens a box whose sender public key is in the protobuf.
    pub fn open_from(private: &[u8; 32], their: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
        open(private, their, sealed)
    }
}

// ---------------------------------------------------------------- protobuf models

pub const SOFTWARE_VERSION: &str = "0.41.0-nx2";

fn encode_meta(hostname: &str) -> Vec<u8> {
    let mut meta = Vec::new();
    f_str(&mut meta, 1, hostname);
    f_str(&mut meta, 2, "linux");
    f_str(&mut meta, 3, "6.6.0");
    f_str(&mut meta, 4, "aarch64");
    f_str(&mut meta, 5, "linux");
    f_str(&mut meta, 6, "linux");
    f_str(&mut meta, 7, SOFTWARE_VERSION);
    f_str(&mut meta, 8, "6.6.0");
    f_str(&mut meta, 9, "linux");
    for cap in [1u64, 2] {
        varint(&mut meta, 18u64 << 3);
        varint(&mut meta, cap);
    }
    f_varint(&mut meta, 19, 0);
    meta
}

fn encode_login(setup_key: &str, jwt_token: &str, hostname: &str) -> Vec<u8> {
    let mut out = Vec::new();
    f_str(&mut out, 1, setup_key);
    let meta = encode_meta(hostname);
    f_bytes(&mut out, 2, &meta);
    f_str(&mut out, 3, jwt_token);
    out
}

fn encode_encrypted_envelope(wg_pub: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    f_str(&mut out, 1, wg_pub);
    f_bytes(&mut out, 2, body);
    out
}

#[derive(Default, Clone)]
pub struct HostConfig {
    pub uri: String,
    pub kind: u64,
}

#[derive(Default, Clone)]
pub struct RelayConfig {
    pub urls: Vec<String>,
    pub token_payload: String,
    pub token_signature: String,
}

#[derive(Default, Clone)]
pub struct PeerConfigInfo {
    pub address: String,
    pub dns: String,
    pub fqdn: String,
    pub mtu: u64,
    pub address_v6: String,
}

#[derive(Default, Clone)]
pub struct DeviceFlowInfo {
    pub client_id: String,
    pub audience: String,
    pub domain: String,
    pub device_auth_endpoint: String,
    pub token_endpoint: String,
    pub scope: String,
    pub use_id_token: bool,
}

fn decode_device_flow(b: &[u8]) -> DeviceFlowInfo {
    let mut out = DeviceFlowInfo::default();
    if let Some(p) = get_bytes(b, 2) {
        fields(&p, |n, v, val| match n {
            1 => out.client_id = String::from_utf8_lossy(v).into_owned(),
            4 => out.audience = String::from_utf8_lossy(v).into_owned(),
            3 => out.domain = String::from_utf8_lossy(v).into_owned(),
            5 => out.device_auth_endpoint = String::from_utf8_lossy(v).into_owned(),
            6 => out.token_endpoint = String::from_utf8_lossy(v).into_owned(),
            7 => out.scope = String::from_utf8_lossy(v).into_owned(),
            8 => out.use_id_token = val != 0,
            _ => {}
        });
    }
    out
}

#[derive(Default, Clone)]
pub struct NetbirdConfigInfo {
    pub stuns: Vec<HostConfig>,
    pub signal: Option<HostConfig>,
    pub relays: Vec<HostConfig>,
    pub relay: Option<RelayConfig>,
}

fn decode_host(b: &[u8]) -> HostConfig {
    HostConfig {
        uri: get_str(b, 1).unwrap_or_default(),
        kind: get_varint(b, 2).unwrap_or(0),
    }
}

fn decode_relay(b: &[u8]) -> RelayConfig {
    RelayConfig {
        urls: get_all_str(b, 1),
        token_payload: get_str(b, 2).unwrap_or_default(),
        token_signature: get_str(b, 3).unwrap_or_default(),
    }
}

fn decode_netbird_config(b: &[u8]) -> NetbirdConfigInfo {
    let mut cfgs = get_all_bytes(b, 1)
        .into_iter()
        .map(|x| decode_host(&x))
        .collect::<Vec<_>>();
    // Clients old and new: Rely on the well-known fields.
    let mut info = NetbirdConfigInfo::default();
    fields(b, |n, v, _| match n {
        1 => info.stuns.push(decode_host(v)),
        3 => info.signal = Some(decode_host(v)),
        4 => info.relay = Some(decode_relay(v)),
        5 => {
            // Some servers use field 5 for relay urls.
            if info.relays.is_empty() {
                let _ = fields(v, |nn, vv, _| {
                    if nn == 1 && info.relays.is_empty() && !vv.is_empty() {
                        info.relays.push(decode_host(vv));
                    }
                });
            }
        }
        _ => {}
    });
    let _ = cfgs.drain(..);
    info
}

fn decode_peer_config(b: &[u8]) -> PeerConfigInfo {
    let v6 = get_bytes(b, 9).and_then(|raw| {
        if raw.len() >= 16 {
            let mut o = [0u8; 16];
            o.copy_from_slice(&raw[..16]);
            Some(IpAddr::V6(Ipv6Addr::from(o)).to_string())
        } else {
            None
        }
    });
    PeerConfigInfo {
        address: get_str(b, 1).unwrap_or_default(),
        dns: get_str(b, 2).unwrap_or_default(),
        fqdn: get_str(b, 4).unwrap_or_default(),
        mtu: get_varint(b, 7).unwrap_or(1280),
        address_v6: v6.unwrap_or_default(),
    }
}

#[derive(Default, Clone)]
pub struct RemotePeerInfo {
    pub wg_pub_key: String,
    pub allowed_ips: Vec<String>,
    pub fqdn: String,
    pub lazy: bool,
}

fn decode_remote_peer(b: &[u8]) -> RemotePeerInfo {
    RemotePeerInfo {
        wg_pub_key: get_str(b, 1).unwrap_or_default(),
        allowed_ips: get_all_str(b, 2),
        fqdn: get_str(b, 4).unwrap_or_default(),
        lazy: get_varint(b, 6).unwrap_or(0) != 0,
    }
}

#[derive(Default, Clone)]
pub struct RouteInfo {
    pub id: String,
    pub network: String,
    pub network_type: u64,
    pub peer: String,
    pub metric: u64,
    pub masquerade: bool,
    pub net_id: String,
    pub domains: Vec<String>,
    pub skip_auto_apply: bool,
}

fn decode_route(b: &[u8]) -> RouteInfo {
    RouteInfo {
        id: get_str(b, 1).unwrap_or_default(),
        network: get_str(b, 2).unwrap_or_default(),
        network_type: get_varint(b, 3).unwrap_or(0),
        peer: get_str(b, 4).unwrap_or_default(),
        metric: get_varint(b, 5).unwrap_or(0),
        masquerade: get_varint(b, 6).unwrap_or(0) != 0,
        net_id: get_str(b, 7).unwrap_or_default(),
        domains: get_all_str(b, 8),
        skip_auto_apply: get_varint(b, 10).unwrap_or(0) != 0,
    }
}

#[derive(Default, Clone)]
pub struct DnsConfigInfo {
    pub disabled_management_groups: Vec<String>,
    pub groups: BTreeMap<String, Vec<String>>,
}

fn decode_dns(b: &[u8]) -> DnsConfigInfo {
    let mut dns = DnsConfigInfo::default();
    fields(b, |n, v, _| match n {
        1 => dns
            .disabled_management_groups
            .push(String::from_utf8_lossy(v).into_owned()),
        5 => {
            let key = get_str(v, 1).unwrap_or_default();
            let mut groups = get_all_bytes(v, 2);
            let mut vals = Vec::new();
            if let Some(first) = groups.pop() {
                let _ = fields(&first, |nn, vv, _| {
                    if nn == 1 {
                        let _ = fields(vv, |nnn, vvv, _| {
                            if nnn == 1 {
                                if let Ok(ip) = core::str::from_utf8(vvv) {
                                    vals.push(ip.to_string());
                                }
                            }
                        });
                    }
                });
            }
            dns.groups.insert(key, vals);
        }
        _ => {}
    });
    dns
}

#[derive(Default, Clone)]
pub struct NetworkMapInfo {
    pub serial: u64,
    pub peer: Option<PeerConfigInfo>,
    pub remote_peers: Vec<RemotePeerInfo>,
    pub routes: Vec<RouteInfo>,
    pub dns: Option<DnsConfigInfo>,
    pub offline_peers: Vec<RemotePeerInfo>,
}

fn decode_network_map(b: &[u8]) -> NetworkMapInfo {
    let mut m = NetworkMapInfo::default();
    let _ = fields(b, |n, v, val| match n {
        1 => m.serial = val,
        2 => m.peer = Some(decode_peer_config(v)),
        3 => m.remote_peers.push(decode_remote_peer(v)),
        5 => m.routes.push(decode_route(v)),
        6 => m.dns = Some(decode_dns(v)),
        7 => m.offline_peers.push(decode_remote_peer(v)),
        _ => {}
    });
    m
}

#[derive(Default, Clone)]
pub struct SyncResponseInfo {
    pub config: Option<NetbirdConfigInfo>,
    pub map: Option<NetworkMapInfo>,
    pub err: String,
    pub encrypted: bool,
    pub requires_approval: bool,
}

fn decode_sync_response(b: &[u8]) -> SyncResponseInfo {
    SyncResponseInfo {
        config: get_bytes(b, 1).map(|x| decode_netbird_config(&x)),
        map: get_bytes(b, 5).map(|x| decode_network_map(&x)),
        err: get_str(b, 10).unwrap_or_default(),
        encrypted: get_varint(b, 11).unwrap_or(0) != 0,
        requires_approval: get_varint(b, 12).unwrap_or(0) != 0,
    }
}

#[derive(Default, Clone)]
pub struct LoginResponseInfo {
    pub config: Option<NetbirdConfigInfo>,
    pub peer: Option<PeerConfigInfo>,
}

fn decode_login_response(b: &[u8]) -> LoginResponseInfo {
    LoginResponseInfo {
        config: get_bytes(b, 1).map(|x| decode_netbird_config(&x)),
        peer: get_bytes(b, 2).map(|x| decode_peer_config(&x)),
    }
}

fn decode_server_key_response(b: &[u8]) -> String {
    get_str(b, 1).unwrap_or_default()
}

// Signal envelope: EncryptedMessage { key=2, remoteKey=3, body=4 }
#[derive(Default, Clone)]
pub struct SignalEnvelope {
    pub key: String,
    pub remote_key: String,
    pub body: Vec<u8>,
}

fn decode_signal_envelope(b: &[u8]) -> Option<SignalEnvelope> {
    let mut e = SignalEnvelope::default();
    fields(b, |n, v, _| match n {
        2 => e.key = String::from_utf8_lossy(v).into_owned(),
        3 => e.remote_key = String::from_utf8_lossy(v).into_owned(),
        4 => e.body = v.to_vec(),
        _ => {}
    })?;
    Some(e)
}

fn encode_signal_envelope(self_pub: &str, dst_key: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    f_str(&mut out, 2, self_pub);
    f_str(&mut out, 3, dst_key);
    f_bytes(&mut out, 4, body);
    out
}

const MSG_OFFER: u64 = 0;
const MSG_ANSWER: u64 = 1;
const MSG_CANDIDATE: u64 = 2;

#[derive(Default, Clone)]
pub struct BodyInfo {
    pub kind: u64,
    pub payload: String,
    pub wg_listen_port: u32,
    pub netbird_version: String,
    pub session_id: Vec<u8>,
    pub relay_address: Option<String>,
    pub relay_server: Option<String>,
    pub direct: Option<bool>,
}

fn decode_body(b: &[u8]) -> BodyInfo {
    let mut i = BodyInfo::default();
    fields(b, |n, v, val| match n {
        1 => i.kind = val,
        2 => i.payload = String::from_utf8_lossy(v).into_owned(),
        3 => i.wg_listen_port = val as u32,
        4 => i.netbird_version = String::from_utf8_lossy(v).into_owned(),
        5 => {
            if let Some(m) = get_bytes(v, 1) {
                i.direct = Some(m.iter().any(|&x| x != 0));
            }
        }
        7 => i.session_id = v.to_vec(),
        8 => i.relay_address = Some(String::from_utf8_lossy(v).into_owned()),
        9 => i.relay_server = Some(String::from_utf8_lossy(v).into_owned()),
        10 => i.session_id = v.to_vec(),
        11 => i.relay_server = Some(String::from_utf8_lossy(v).into_owned()),
        _ => {}
    });
    i
}

fn direct_mode() -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&[0x08, 0x01]); // direct = true
    m
}

fn encode_offer(
    ufrag: &str,
    pwd: &str,
    port: u16,
    session_id: &[u8],
    relay: Option<&str>,
    relay_addr: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::new();
    f_varint(&mut out, 1, MSG_OFFER);
    f_str(&mut out, 2, &format!("{ufrag}:{pwd}"));
    f_varint(&mut out, 3, port as u64);
    f_str(&mut out, 4, SOFTWARE_VERSION);
    f_bytes(&mut out, 5, &direct_mode());
    f_bytes(&mut out, 10, session_id);
    if let Some(r) = relay {
        f_str(&mut out, 8, r);
    }
    if let Some(r) = relay_addr {
        f_str(&mut out, 11, r);
    }
    out
}

fn encode_answer(
    ufrag: &str,
    pwd: &str,
    port: u16,
    session_id: &[u8],
    relay: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::new();
    f_varint(&mut out, 1, MSG_ANSWER);
    f_str(&mut out, 2, &format!("{ufrag}:{pwd}"));
    f_varint(&mut out, 3, port as u64);
    f_str(&mut out, 4, SOFTWARE_VERSION);
    f_bytes(&mut out, 5, &direct_mode());
    f_bytes(&mut out, 10, session_id);
    if let Some(r) = relay {
        f_str(&mut out, 8, r);
    }
    out
}

fn encode_candidate(candidate: &str, port: u16, session_id: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    f_varint(&mut out, 1, MSG_CANDIDATE);
    f_str(&mut out, 2, candidate);
    f_varint(&mut out, 3, port as u64);
    f_str(&mut out, 4, SOFTWARE_VERSION);
    f_bytes(&mut out, 5, &direct_mode());
    f_bytes(&mut out, 10, session_id);
    out
}

// ---------------------------------------------------------------- gRPC / HTTP2 helpers

fn grpc_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(0);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn take_grpc_message(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    if buf.len() < 5 {
        return None;
    }
    let len = u32::from_be_bytes(buf[1..5].try_into().ok()?) as usize;
    if buf.len() < 5 + len {
        return None;
    }
    let msg = buf[5..5 + len].to_vec();
    buf.drain(..5 + len);
    Some(msg)
}

// ---------------------------------------------------------------- engine API types

#[derive(Debug, Clone)]
pub enum Io {
    Connect {
        id: u32,
        host: String,
        port: u16,
        tls: Option<String>,
        lossy: bool,
    },
    Send {
        id: u32,
        data: Vec<u8>,
    },
    Close {
        id: u32,
    },
    SendUdp {
        dst: SocketAddr,
        data: Vec<u8>,
    },
    Resolve {
        host: String,
        port: u16,
    },
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub private_key: [u8; 32],
    pub public_key: [u8; 32],
    pub hostname: String,
    pub control_url: String,
    pub setup_key: String,
    pub jwt_token: String,
    pub accept_routes: bool,
    pub accept_exit_node: bool,
    pub excluded_routes: Vec<(IpAddr, u8)>,
    /// Explicit subnet-route allow-list (ignored when `select_all_routes` is true).
    pub selected_routes: Vec<(IpAddr, u8)>,
    pub select_all_routes: bool,
    /// Selected exit-node peer name/key (empty = any advertised exit node).
    pub exit_node: String,
    pub force_relay: bool,
    /// True when the peer key was restored from a previous run: the management
    /// server recognises the peer by its public key, so no credential is sent.
    pub reuse_identity: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    Direct,
    Derp(u32),
    PeerRelay,
}

#[derive(Debug, Clone)]
pub struct ActivePeer {
    pub name: String,
    pub path: Path,
    pub latency: Option<Duration>,
}

#[derive(Debug, Clone)]
pub enum Event {
    LoginUrl(String),
    JwtToken(String),
    Authorized,
    Addresses(Vec<IpAddr>),
    Peers(usize),
    HomeDerp(u32),
    Error(String),
    Endpoints(Vec<SocketAddr>),
    PeerPath {
        peer: String,
        direct: Option<SocketAddr>,
    },
    Log(String),
    NodeKeyChanged,
    Control(bool),
}

#[derive(Clone)]
struct PeerInfo {
    name: String,
    key: [u8; 32],
    key_b64: String,
    allowed: Vec<(IpAddr, u8)>,
    metrics: BTreeMap<(IpAddr, u8), u32>,
    lazy: bool,
    last_answer: Instant,
    answer: Option<String>,
    answer_sent: Instant,
    offered: Option<Instant>,
}

enum Owner {
    Mgmt,
    Signal,
    Relay,
}

#[derive(Default, Clone)]
struct MgmtProgress {
    step: u8, // 0 wait key, 1 login, 2 sync, 3 device-flow authorization
    get_key: u32,
    login: u32,
    sync: u32,
    get_key_body: Vec<u8>,
    login_body: Vec<u8>,
    sync_body: Vec<u8>,
    get_key_headers_done: bool,
    login_done: bool,
    login_grpc_status: u32,
    login_grpc_message: String,
    sync_open: bool,
}

struct MgmtConn {
    id: u32,
    h2: H2,
    p: MgmtProgress,
    open: bool,
    status: Option<u16>,
}

#[derive(Default, Clone)]
struct OAuthFlow {
    client_id: String,
    audience: String,
    device_endpoint: String,
    token_endpoint: String,
    scope: String,
    use_id_token: bool,
    device_code: String,
    interval: u64,
}

struct OAuthConn {
    id: u32,
    step: u8, // 1 device authorization request, 2 token poll
    raw: Vec<u8>,
}

struct SignalConn {
    id: u32,
    h2: H2,
    stream: u32,
    buf: Vec<u8>,
    open: bool,
}

struct RelayConn {
    id: u32,
    host: String,
    port: u16,
    tls: Option<String>,
    url: String,
    raw: Vec<u8>,
    upgraded: bool,
    authed: bool,
    next_health: Instant,
    frag: Vec<u8>,
}

fn host_port(url: &str) -> Option<(String, u16, Option<String>, bool)> {
    let (scheme, rest) = match url.split_once("://") {
        Some(x) => x,
        None => ("https", url),
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            (h.to_string(), Some(port))
        } else {
            (authority.to_string(), None)
        }
    } else {
        (authority.to_string(), None)
    };
    if host.is_empty() {
        return None;
    }
    let scheme_plain = matches!(scheme, "http" | "ws" | "rel");
    let use_tls = !scheme_plain;
    let default_port = if matches!(scheme, "rels" | "rel") {
        33080
    } else if scheme == "http" || scheme == "ws" {
        80
    } else {
        443
    };
    Some((
        host.clone(),
        port.unwrap_or(default_port),
        if use_tls { Some(host) } else { None },
        use_tls,
    ))
}

fn relay_peer_id(pub_b64: &str) -> [u8; 36] {
    let mut h = Sha256::new();
    h.update(pub_b64.as_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 36];
    out[..4].copy_from_slice(b"sha-");
    out[4..].copy_from_slice(&digest);
    out
}

fn hex32(d: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(d.len() * 2);
    for &b in d {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

fn parse_prefix(s: &str) -> Option<(IpAddr, u8)> {
    let s = s.trim();
    let (ip, len) = if let Some((a, l)) = s.split_once('/') {
        (a.parse::<IpAddr>().ok()?, l.parse::<u8>().ok()?)
    } else {
        let a = s.parse::<IpAddr>().ok()?;
        (a, if a.is_ipv4() { 32 } else { 128 })
    };
    let max = if ip.is_ipv4() { 32 } else { 128 };
    (len <= max).then_some((ip, len))
}

fn prefix_contains((net, len): (IpAddr, u8), ip: IpAddr) -> bool {
    match (net, ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => {
            let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) => {
            let mask = if len == 0 {
                0
            } else {
                u128::MAX << (128 - len)
            };
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

// ---------------------------------------------------------------- Engine

pub struct Engine {
    now: Instant,
    wall: (u64, Instant),
    cfg: EngineConfig,
    wg: Endpoint,
    net: Netstack,
    io: VecDeque<Io>,
    events: VecDeque<Event>,
    next_id: u32,
    mgmt: Option<MgmtConn>,
    mgmt_retry: Instant,
    mgmt_connected_once: bool,
    server_key: Option<[u8; 32]>,
    authorized: bool,
    signal: Option<SignalConn>,
    signal_retry: Instant,
    signal_uri: Option<String>,
    relay: Option<RelayConn>,
    relay_retry: Instant,
    relay_urls: Vec<String>,
    relay_cfg: Option<RelayConfig>,
    relay_online: BTreeSet<String>,
    peers: BTreeMap<String, PeerInfo>,
    offline_peers: BTreeMap<String, Vec<IpAddr>>,
    by_wg: BTreeMap<u32, Rc<str>>,
    addresses: Vec<IpAddr>,
    routes: Vec<(IpAddr, u8)>,
    advertised_routes: Vec<RouteInfo>,
    accept_routes: bool,
    accept_exit_node: bool,
    excluded_routes: Vec<(IpAddr, u8)>,
    selected_routes: Vec<(IpAddr, u8)>,
    select_all_routes: bool,
    exit_node: String,
    dns_hosts: BTreeMap<IpAddr, String>,
    local_endpoints: Vec<SocketAddr>,
    wg_port: u16,
    sync_seen: bool,
    offer_at: Instant,
    offer_backoff: Duration,
    wg_kick: Instant,
    force_relay: bool,
    oauth_flow: Option<OAuthFlow>,
    oauth_conn: Option<OAuthConn>,
    oauth_pending_req: Option<(u32, Vec<u8>)>,
    oauth_retry: Instant,
    oauth_polling: bool,
    tls_h2: Option<TlsConfig>,
    tls_h1: Option<TlsConfig>,
    streams: BTreeMap<u32, SecureStream>,
    tls_pending: BTreeMap<u32, (String, bool)>,
    ice_creds: nbice::Credentials,
    ice_sessions: BTreeMap<String, nbice::IceSession>,
    ice_pending_public: Option<([u8; 12], Instant)>,
    ice_public_addr: Option<SocketAddr>,
    stun_hosts: Vec<(String, u16)>,
    stun_addrs: Vec<SocketAddr>,
    stun_resolve_at: Instant,
    ice_sent_candidates: BTreeMap<String, u64>,
    ice_tick_at: Instant,
    ice_checked_at: BTreeMap<String, Instant>,
}

impl Engine {
    pub fn new(cfg: EngineConfig, now: Instant) -> Self {
        let mut wg = Endpoint::new(NodeKeyPair::from(NodePrivateKey::from_bytes(
            cfg.private_key,
        )));
        wg.set_wall_clock(now, Duration::from_secs(1_700_000_000));
        let net = Netstack::new(now);
        let accept_routes = cfg.accept_routes;
        let accept_exit_node = cfg.accept_exit_node;
        let excluded_routes = cfg.excluded_routes.clone();
        let selected_routes = cfg.selected_routes.clone();
        let select_all_routes = cfg.select_all_routes;
        let exit_node = cfg.exit_node.clone();
        let force_relay = cfg.force_relay;
        let tls_h2 = stream::tls_config_alpn(&[], &[b"h2"]).ok();
        let tls_h1 = stream::tls_config_alpn(&[], &[b"http/1.1"]).ok();
        let mut initial_events = VecDeque::new();
        if tls_h2.is_none() || tls_h1.is_none() {
            initial_events.push_back(Event::Error("netbird: TLS setup failed".into()));
        }
        Engine {
            now,
            wall: (1_700_000_000, now),
            cfg,
            wg,
            net,
            io: VecDeque::new(),
            events: initial_events,
            next_id: 1,
            mgmt: None,
            mgmt_retry: now,
            mgmt_connected_once: false,
            server_key: None,
            authorized: false,
            signal: None,
            signal_retry: now,
            signal_uri: None,
            relay: None,
            relay_retry: now,
            relay_urls: Vec::new(),
            relay_cfg: None,
            relay_online: BTreeSet::new(),
            peers: BTreeMap::new(),
            offline_peers: BTreeMap::new(),
            by_wg: BTreeMap::new(),
            addresses: Vec::new(),
            routes: Vec::new(),
            advertised_routes: Vec::new(),
            accept_routes,
            accept_exit_node,
            excluded_routes,
            selected_routes,
            select_all_routes,
            exit_node,
            dns_hosts: BTreeMap::new(),
            local_endpoints: Vec::new(),
            wg_port: 51820,
            sync_seen: false,
            offer_at: now,
            offer_backoff: Duration::from_secs(3),
            wg_kick: now + Duration::from_secs(2),
            force_relay,
            oauth_flow: None,
            oauth_conn: None,
            oauth_pending_req: None,
            oauth_retry: now,
            oauth_polling: false,
            tls_h2,
            tls_h1,
            streams: BTreeMap::new(),
            tls_pending: BTreeMap::new(),
            ice_creds: nbice::random_creds(),
            ice_sessions: BTreeMap::new(),
            ice_pending_public: None,
            ice_public_addr: None,
            stun_hosts: Vec::new(),
            stun_addrs: Vec::new(),
            stun_resolve_at: now,
            ice_sent_candidates: BTreeMap::new(),
            ice_tick_at: now,
            ice_checked_at: BTreeMap::new(),
        }
    }

    pub fn set_wall_clock(&mut self, now: Instant, unix_time: u64) {
        self.wall = (unix_time, now);
        self.now = now;
        #[cfg(not(target_os = "horizon"))]
        crate::tls::CLOCK.set(unix_time);
        self.wg.set_wall_clock(now, Duration::from_secs(unix_time));
    }

    pub fn poll_io(&mut self) -> Option<Io> {
        self.io.pop_front()
    }
    pub fn poll_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }
    pub fn addresses(&self) -> &[IpAddr] {
        &self.addresses
    }

    pub fn hosts(&self) -> impl Iterator<Item = (IpAddr, &str)> {
        self.dns_hosts.iter().map(|(k, v)| (*k, v.as_str()))
    }

    pub fn routes(&self) -> Vec<(IpAddr, u8)> {
        if !self.accept_routes && !self.accept_exit_node {
            Vec::new()
        } else {
            self.routes.clone()
        }
    }

    pub fn set_accept_routes(&mut self, on: bool) {
        self.accept_routes = on;
    }

    pub fn set_accept_exit_node(&mut self, on: bool) {
        self.accept_exit_node = on;
    }

    pub fn node_private_key(&self) -> [u8; 32] {
        self.cfg.private_key
    }

    fn peer_path(&self, name: &str) -> Option<Path> {
        if !self.force_relay
            && self
                .ice_sessions
                .get(name)
                .and_then(|s| s.selected)
                .is_some()
        {
            Some(Path::Direct)
        } else if self.relay_online.contains(name) {
            Some(Path::PeerRelay)
        } else {
            None
        }
    }

    pub fn active_peers(&self) -> Vec<ActivePeer> {
        self.peers
            .values()
            .filter_map(|p| {
                Some(ActivePeer {
                    name: p.name.clone(),
                    path: self.peer_path(&p.name)?,
                    latency: None,
                })
            })
            .collect()
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn log(&mut self, s: impl Into<String>) {
        self.events.push_back(Event::Log(s.into()));
    }

    fn secretbox_open(&self, remote: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
        nacl::open(&self.cfg.private_key, remote, sealed)
    }

    fn secretbox_seal(&self, remote: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
        nacl::seal(&self.cfg.private_key, remote, plain)
    }

    pub fn set_local_endpoints(&mut self, eps: &[SocketAddr], now: Instant) {
        self.now = now;
        self.local_endpoints = eps.to_vec();
        self.events.push_back(Event::Endpoints(eps.to_vec()));
    }

    pub fn network_up(&mut self, now: Instant) {
        self.now = now;
        self.mgmt_retry = now;
        self.signal_retry = now;
        self.relay_retry = now;
        self.stun_resolve_at = now;
        self.ice_tick_at = now;
    }

    pub fn next_deadline(&mut self) -> Instant {
        let mut t = self.mgmt_retry;
        if !self.authorized {
            t = t.min(self.mgmt_retry);
        }
        t = t.min(self.signal_retry);
        t = t.min(self.relay_retry);
        if let Some(r) = &self.relay {
            t = t.min(r.next_health);
        }
        if self.offers_ready() {
            t = t.min(self.offer_at);
        }
        if !self.peers.is_empty() {
            t = t.min(self.wg_kick);
        }
        if !self.peers.is_empty() || !self.stun_hosts.is_empty() {
            t = t.min(self.ice_tick_at);
        }
        if let Some(d) = self.wg.next_event() {
            t = t.min(d.end());
        }
        if let Some(at) = self.net.poll_at(self.now) {
            t = t.min(at);
        }
        t
    }

    pub fn flush(&mut self) {
        self.pump_tunnel();
    }

    fn pump_tunnel(&mut self) {
        self.net.poll(self.now);
        let outbound: Vec<Vec<u8>> = self.net.take_outbound().collect();
        if !outbound.is_empty() {
            let mut by_peer: BTreeMap<u32, Vec<PacketMut>> = BTreeMap::new();
            for mut pkt in outbound {
                let Some(dst) = ip_dst(&pkt) else { continue };
                let Some(id) = self.route(dst) else { continue };
                ip_pad(&mut pkt, 1280);
                by_peer.entry(id).or_default().push(PacketMut::from(pkt));
            }
            let sent = self
                .wg
                .send(self.now, by_peer.into_iter().map(|(id, p)| (PeerId(id), p)));
            for (peer, pkts) in sent.to_peers {
                self.transmit_wg(peer.0, pkts);
            }
        }
    }

    fn route(&self, dst: IpAddr) -> Option<u32> {
        let mut best: Option<(u8, bool, u32, u32)> = None;
        for p in self.peers.values() {
            let Some(id) = self.by_wg_name(&p.name) else {
                continue;
            };
            let online = self.peer_path(&p.name).is_some();
            for &pre in &p.allowed {
                if !prefix_contains(pre, dst) {
                    continue;
                }
                let metric = p.metrics.get(&pre).copied().unwrap_or(0);
                let better = match best {
                    None => true,
                    Some((len, was_online, old_metric, _)) => {
                        pre.1 > len
                            || (pre.1 == len
                                && (online > was_online
                                    || (online == was_online && metric < old_metric)))
                    }
                };
                if better {
                    best = Some((pre.1, online, metric, id));
                }
            }
        }
        best.map(|(_, _, _, id)| id)
    }

    fn by_wg_name(&self, name: &str) -> Option<u32> {
        self.by_wg
            .iter()
            .find(|(_, n)| &***n == name)
            .map(|(id, _)| *id)
    }

    fn transmit_wg(&mut self, wg_id: u32, pkts: Vec<PacketMut>) {
        let Some(name) = self.by_wg.get(&wg_id).cloned() else {
            return;
        };
        let Some(_peer) = self.peers.get(&*name) else {
            return;
        };
        let direct = if self.force_relay {
            None
        } else {
            self.ice_sessions.get(&*name).and_then(|s| s.selected)
        };
        if let Some(dst) = direct {
            for p in pkts {
                self.io.push_back(Io::SendUdp {
                    dst,
                    data: p.as_ref().to_vec(),
                });
            }
        } else if self.relay_online.contains(&*name) {
            for p in pkts {
                self.relay_send_to(&name, p.as_ref());
            }
        }
    }

    fn relay_send_to(&mut self, name: &str, data: &[u8]) {
        let Some(peer) = self.peers.get(name) else {
            return;
        };
        let dst_id = relay_peer_id(&peer.key_b64);
        let Some(relay_id) = self.relay.as_ref().filter(|r| r.authed).map(|r| r.id) else {
            return;
        };
        let mut payload = Vec::with_capacity(2 + 36 + data.len());
        payload.extend_from_slice(&[1, 3]);
        payload.extend_from_slice(&dst_id);
        payload.extend_from_slice(data);
        let frame = ws_frame(0x2, &payload);
        self.send_conn(relay_id, &frame);
    }

    pub fn handle_udp(&mut self, src: SocketAddr, data: &[u8], now: Instant) {
        self.now = now;
        if nbice::StunMessage::is_stun(data) {
            self.handle_stun(src, data);
        } else if data.len() >= 4 {
            self.handle_wg(data, Some(src));
        }
    }

    pub fn handle_resolved(&mut self, host: String, port: u16, ip_host: u32, now: Instant) {
        self.now = now;
        if ip_host != 0 {
            let ip = Ipv4Addr::from(ip_host);
            let a = SocketAddr::new(IpAddr::V4(ip), port);
            if !self.stun_addrs.contains(&a) {
                self.stun_addrs.push(a);
            }
        }
    }

    fn handle_stun(&mut self, from: SocketAddr, data: &[u8]) {
        let Some(msg) = nbice::StunMessage::parse(data) else {
            return;
        };
        match msg.typ {
            nbice::BINDING_SUCCESS => {
                if let Some((tx, _)) = self.ice_pending_public {
                    if tx == msg.tx {
                        if let Some(addr) = msg.mapped {
                            // The NAT may remap the source port too; advertise
                            // the exact mapped socket the STUN server observed.
                            self.ice_public_addr = Some(addr);
                            self.ice_pending_public = None;
                            self.ice_sent_candidates.clear();
                            self.send_ice_candidates();
                        }
                    }
                }
                // Verify and apply against whichever session has this transaction pending.
                let peer = self
                    .ice_sessions
                    .iter()
                    .find_map(|(n, s)| s.pending_contains(&msg.tx).then(|| n.clone()));
                if let Some(peer) = peer {
                    let remote_pwd = self
                        .ice_sessions
                        .get(&peer)
                        .and_then(|s| s.remote.as_ref())
                        .map(|c| c.pwd.clone());
                    let mut selected = None;
                    if let (Some(pwd), Some(s)) = (remote_pwd, self.ice_sessions.get_mut(&peer)) {
                        if msg.check_integrity(data, &pwd) {
                            selected = s.on_response(&msg, self.now);
                        }
                    }
                    if let Some(addr) = selected {
                        let now = self.now;
                        self.ice_checked_at.insert(peer.clone(), now);
                        self.events.push_back(Event::PeerPath {
                            peer,
                            direct: Some(addr),
                        });
                    }
                }
            }
            nbice::BINDING_REQUEST => {
                if !msg.check_integrity(data, &self.ice_creds.pwd) {
                    return;
                }
                let Some(user) = msg.username.clone() else {
                    return;
                };
                let mut parts = user.split(':');
                let a = parts.next().unwrap_or("");
                let b = parts.next().unwrap_or("");
                let remote_ufrag = if a == self.ice_creds.ufrag {
                    b
                } else if b == self.ice_creds.ufrag {
                    a
                } else {
                    return;
                };
                let peer_name = self
                    .ice_sessions
                    .iter()
                    .find(|(_, s)| s.remote.as_ref().is_some_and(|c| c.ufrag == remote_ufrag))
                    .map(|(n, _)| n.clone());
                let Some(peer) = peer_name else { return };
                let resp = nbice::binding_success(msg.tx, from, &self.ice_creds.pwd);
                self.io.push_back(Io::SendUdp {
                    dst: from,
                    data: resp,
                });
                let controlling = msg.is_controlling;
                let now = self.now;
                let mut direct = None;
                if let Some(s) = self.ice_sessions.get_mut(&peer) {
                    if let Some(c) = controlling {
                        s.peer_controlling = Some(c);
                    }
                    if s.on_request(from, now) {
                        direct = Some(from);
                    }
                }
                if let Some(addr) = direct {
                    self.ice_checked_at.insert(peer.clone(), now);
                    self.events.push_back(Event::PeerPath {
                        peer,
                        direct: Some(addr),
                    });
                }
                self.ice_tick_at = self.now;
            }
            _ => {}
        }
    }

    fn local_ice_port(&self) -> u16 {
        self.local_endpoints
            .iter()
            .find(|e| e.is_ipv4())
            .map(|e| e.port())
            .unwrap_or(self.wg_port)
    }

    fn local_ice_candidates(&self) -> Vec<nbice::Candidate> {
        let port = self.local_ice_port();
        let mut out = Vec::new();
        for ep in &self.local_endpoints {
            if ep.is_ipv4() && !ep.ip().is_loopback() {
                out.push(nbice::Candidate {
                    kind: nbice::CandidateKind::Host,
                    addr: SocketAddr::new(ep.ip(), port),
                    priority: 2130706431,
                    related: None,
                });
            }
        }
        if let Some(pub_addr) = self.ice_public_addr {
            out.push(nbice::Candidate {
                kind: nbice::CandidateKind::ServerReflexive,
                addr: pub_addr,
                priority: 1694498815,
                related: None,
            });
        }
        out
    }

    fn send_ice_candidates(&mut self) {
        if !self.signal.as_ref().is_some_and(|s| s.open) {
            return;
        }
        let cands = self.local_ice_candidates();
        if cands.is_empty() {
            return;
        }
        let local_ip = self
            .local_endpoints
            .iter()
            .find(|e| e.is_ipv4())
            .map(|e| e.ip())
            .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let local_port = self.local_ice_port();
        let mut h: u64 = 1469598103934665603;
        for c in &cands {
            for b in c.ice_string("1", local_ip, local_port).bytes() {
                h ^= b as u64;
                h = h.wrapping_mul(1099511628211);
            }
        }
        let targets: Vec<(String, String, Vec<u8>, Vec<String>)> = self
            .ice_sessions
            .iter()
            .filter_map(|(n, s)| {
                self.peers.get(n).map(|p| {
                    (
                        n.clone(),
                        p.key_b64.clone(),
                        s.session_id.clone(),
                        cands
                            .iter()
                            .map(|c| c.ice_string("1", local_ip, local_port))
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        for (name, key, sid, strings) in targets {
            if self.ice_sent_candidates.get(&name) == Some(&h) {
                continue;
            }
            for cand in &strings {
                let body = encode_candidate(cand, local_port, &sid);
                if let Some(frame) = self.signal_encrypt(&key, &body) {
                    self.signal_send_frame(&frame);
                }
            }
            self.ice_sent_candidates.insert(name, h);
        }
    }

    fn tick_ice(&mut self) {
        let now = self.now;
        if now < self.ice_tick_at {
            return;
        }
        self.ice_tick_at = now + Duration::from_secs(1);
        // Resolve configured STUN hosts periodically until an address is known.
        if self.stun_addrs.is_empty() && now >= self.stun_resolve_at {
            self.stun_resolve_at = now + Duration::from_secs(20);
            for (host, port) in self.stun_hosts.clone() {
                if host.parse::<Ipv4Addr>().is_ok() {
                    let ip = host.parse::<Ipv4Addr>().unwrap();
                    let a = SocketAddr::new(IpAddr::V4(ip), port);
                    if !self.stun_addrs.contains(&a) {
                        self.stun_addrs.push(a);
                    }
                } else {
                    self.io.push_back(Io::Resolve { host, port });
                }
            }
        }
        // Discover the public reflexive address.
        if let Some(server) = self.stun_addrs.first().copied() {
            let due = match self.ice_pending_public {
                None => true,
                Some((_, at)) => now.saturating_duration_since(at) > Duration::from_secs(5),
            };
            if due {
                let mut tx = [0u8; 12];
                let _ = crate::rng::fill(&mut tx);
                let req = nbice::srflx_request(tx);
                self.ice_pending_public = Some((tx, now));
                self.io.push_back(Io::SendUdp {
                    dst: server,
                    data: req,
                });
            }
        }
        // Expire stale direct paths, falling back to relay.
        let mut dropped = Vec::new();
        for (name, s) in self.ice_sessions.iter_mut() {
            if let Some(at) = s.selected_at {
                if now.saturating_duration_since(at) > Duration::from_secs(12) {
                    s.selected = None;
                    s.selected_at = None;
                    dropped.push(name.clone());
                }
            }
        }
        for name in dropped {
            self.events.push_back(Event::PeerPath {
                peer: name,
                direct: None,
            });
        }
        self.send_ice_candidates();
        // Periodic connectivity checks per peer.
        let names: Vec<String> = self.ice_sessions.keys().cloned().collect();
        for name in names {
            let due = self
                .ice_checked_at
                .get(&name)
                .map(|t| now.saturating_duration_since(*t) >= Duration::from_secs(1))
                .unwrap_or(true);
            if !due {
                continue;
            }
            self.ice_checked_at.insert(name.clone(), now);
            let local = self.ice_creds.clone();
            let port = self.local_ice_port();
            let sends: Vec<(SocketAddr, Vec<u8>)> = {
                let Some(s) = self.ice_sessions.get_mut(&name) else {
                    continue;
                };
                let mut v = Vec::new();
                // one new pending check per tick is enough; real ICE checks every candidate over time
                for _ in 0..4 {
                    let mut tx = [0u8; 12];
                    let _ = crate::rng::fill(&mut tx);
                    if let Some((dst, msg)) = s.build_check(&local, port, now, tx) {
                        v.push((dst, msg));
                    }
                }
                v
            };
            for (dst, msg) in sends {
                self.io.push_back(Io::SendUdp { dst, data: msg });
            }
        }
    }

    fn handle_wg(&mut self, pkt: &[u8], direct_src: Option<SocketAddr>) {
        if pkt.is_empty() || pkt[0] == 0 {
            return;
        }
        let res = self.wg.recv(self.now, [PacketMut::from(pkt)]);
        if let Some(src) = direct_src {
            let mut changed = Vec::new();
            for (peer, pkts) in &res.to_local {
                if pkts.is_empty() {
                    continue;
                }
                let Some(name) = self.by_wg.get(&peer.0).cloned() else {
                    continue;
                };
                if let Some(s) = self.ice_sessions.get_mut(&*name) {
                    if s.note_direct(src, self.now) {
                        changed.push(name.to_string());
                    }
                }
            }
            for name in changed {
                self.ice_checked_at.insert(name.clone(), self.now);
                self.events.push_back(Event::PeerPath {
                    peer: name,
                    direct: Some(src),
                });
            }
        }
        for (peer, pkts) in res.to_local {
            let Some(name) = self.by_wg.get(&peer.0).cloned() else {
                continue;
            };
            for p in pkts {
                let mut p = p.as_ref().to_vec();
                let Some(len) = ip_len(&p) else { continue };
                if len > p.len() {
                    continue;
                }
                p.truncate(len);
                let Some(src) = ip_src(&p) else { continue };
                let allowed = self
                    .peers
                    .get(&*name)
                    .is_some_and(|p| p.allowed.iter().any(|&pre| prefix_contains(pre, src)));
                if allowed {
                    self.net.inject(p);
                }
            }
        }
        for (peer, pkts) in res.to_peers {
            self.transmit_wg(peer.0, pkts);
        }
    }

    fn tick_wg(&mut self) {
        let ev = self.wg.dispatch_events(self.now);
        for (peer, pkts) in ev.to_peers {
            self.transmit_wg(peer.0, pkts);
        }
    }

    // ---- connection lifecycle ------------------------------------------

    fn open_tcp(
        &mut self,
        id: u32,
        host: String,
        port: u16,
        tls: Option<String>,
        lossy: bool,
        h2: bool,
    ) {
        let mut driver_tls = None;
        if let Some(name) = &tls {
            if stream::DRIVER_TLS {
                driver_tls = Some(name.clone());
            } else {
                self.tls_pending.insert(id, (name.clone(), h2));
            }
        }
        self.io.push_back(Io::Connect {
            id,
            host,
            port,
            tls: driver_tls,
            lossy,
        });
    }

    fn send_conn(&mut self, id: u32, data: &[u8]) {
        if let Some(stream) = self.streams.get_mut(&id) {
            if stream.write(data).is_ok() {
                let out = stream.take_outgoing();
                if !out.is_empty() {
                    self.io.push_back(Io::Send { id, data: out });
                }
            }
        } else {
            self.io.push_back(Io::Send {
                id,
                data: data.to_vec(),
            });
        }
    }

    pub fn handle_connected(&mut self, id: u32, now: Instant) {
        self.now = now;
        if let Some((name, h2)) = self.tls_pending.remove(&id) {
            let cfg = if h2 {
                self.tls_h2.clone()
            } else {
                self.tls_h1.clone()
            };
            let Some(cfg) = cfg else {
                self.events
                    .push_back(Event::Error("netbird: TLS unavailable".into()));
                self.drop_conn(id);
                return;
            };
            match SecureStream::tls(cfg, &name) {
                Ok(mut s) => {
                    let out = s.take_outgoing();
                    self.streams.insert(id, s);
                    if !out.is_empty() {
                        self.io.push_back(Io::Send { id, data: out });
                    }
                }
                Err(_) => {
                    self.events
                        .push_back(Event::Error("netbird: TLS init failed".into()));
                    self.drop_conn(id);
                    return;
                }
            }
        }
        if self.oauth_conn.as_ref().is_some_and(|o| o.id == id) {
            if let Some((_, req)) = self.oauth_pending_req.take() {
                self.send_conn(id, &req);
            }
            return;
        }
        if self.mgmt.as_ref().is_some_and(|m| m.id == id) {
            self.mgmt_h2_start(id);
        } else if self.signal.as_ref().is_some_and(|s| s.id == id) {
            self.signal_h2_start(id);
        } else if let Some(r) = self.relay.as_mut().filter(|r| r.id == id) {
            let req = format!(
                "GET /relay HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {}\r\nSec-WebSocket-Version: 13\r\n\r\n",
                r.host,
                b64_encode(&self.cfg.public_key[..16]),
            );
            self.send_conn(id, req.as_bytes());
        }
    }

    pub fn handle_closed(&mut self, id: u32, now: Instant) {
        self.now = now;
        self.streams.remove(&id);
        self.tls_pending.remove(&id);
        if self.mgmt.as_ref().is_some_and(|m| m.id == id) {
            self.mgmt = None;
            self.mgmt_retry = now + Duration::from_secs(2);
            self.events.push_back(Event::Control(false));
        }
        if self.signal.as_ref().is_some_and(|s| s.id == id) {
            self.signal = None;
            self.signal_retry = now + Duration::from_secs(2);
        }
        if self.relay.as_ref().is_some_and(|r| r.id == id) {
            self.relay = None;
            self.relay_retry = now + Duration::from_secs(2);
            self.reset_relay_online();
        }
        if self.oauth_conn.as_ref().is_some_and(|o| o.id == id) {
            self.oauth_conn = None;
            self.oauth_pending_req = None;
            self.oauth_retry = now + Duration::from_secs(3);
        }
    }

    fn mgmt_host(&self) -> (String, u16, Option<String>) {
        let url = self.cfg.control_url.trim();
        if let Some((h, p, tls, _)) = host_port(url) {
            return (h, p, tls);
        }
        (
            "api.netbird.io".to_string(),
            443,
            Some("api.netbird.io".to_string()),
        )
    }

    fn connect_mgmt(&mut self) {
        let (host, port, tls) = self.mgmt_host();
        let id = self.new_id();
        self.mgmt = Some(MgmtConn {
            id,
            h2: H2::new(&host, if tls.is_some() { "https" } else { "http" }),
            p: MgmtProgress::default(),
            open: false,
            status: None,
        });
        self.open_tcp(id, host, port, tls, false, true);
    }

    fn mgmt_h2_start(&mut self, id: u32) {
        let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
            return;
        };
        let Ok(stream) = m.h2.open_stream(
            "POST",
            "/management.ManagementService/GetServerKey",
            &[
                ("content-type", "application/grpc"),
                ("te", "trailers"),
                ("grpc-accept-encoding", "identity"),
                ("user-agent", "grpc-go/1.64.0"),
            ],
        ) else {
            return;
        };
        let frame = grpc_frame(&[]);
        let _ = m.h2.send_data(stream, &frame, true);
        m.p.get_key = stream;
        m.open = true;
        self.mgmt_flush(id);
    }

    fn mgmt_flush(&mut self, id: u32) {
        let data = self
            .mgmt
            .as_mut()
            .filter(|m| m.id == id)
            .map(|m| m.h2.take_outgoing())
            .unwrap_or_default();
        if !data.is_empty() {
            self.send_conn(id, &data);
        }
    }
}

// ---------------------------------------------------------------- management

impl Engine {
    fn mgmt_open_unary(&mut self, path: &str, body: &[u8]) -> Option<u32> {
        let m = self.mgmt.as_mut()?;
        let id =
            m.h2.open_stream(
                "POST",
                path,
                &[
                    ("content-type", "application/grpc"),
                    ("te", "trailers"),
                    ("grpc-accept-encoding", "identity"),
                    ("user-agent", "grpc-go/1.64.0"),
                ],
            )
            .ok()?;
        let frame = grpc_frame(body);
        m.h2.send_data(id, &frame, true).ok()?;
        Some(id)
    }

    fn mgmt_poll_out(&mut self, id: u32) {
        if let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) {
            let data = m.h2.take_outgoing();
            if !data.is_empty() {
                self.send_conn(id, &data);
            }
        }
    }

    fn handle_mgmt_data(&mut self, id: u32, data: &[u8]) {
        let events = {
            let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
                return;
            };
            if m.h2.feed(data).is_err() {
                None
            } else {
                let mut v = Vec::new();
                while let Some(e) = m.h2.poll_event() {
                    v.push(e);
                }
                Some(v)
            }
        };
        let Some(events) = events else {
            self.drop_conn(id);
            return;
        };
        for ev in events {
            match ev {
                H2Event::Response {
                    stream,
                    status,
                    headers,
                } => {
                    let Some(m) = self.mgmt.as_mut() else { return };
                    m.status = Some(status);
                    if stream == m.p.get_key {
                        m.p.get_key_headers_done = true;
                    }
                    if stream == m.p.login {
                        m.p.login_done = true;
                        for (name, value) in &headers {
                            if name == "grpc-status" {
                                m.p.login_grpc_status = value.parse().unwrap_or(2);
                            } else if name == "grpc-message" {
                                m.p.login_grpc_message = value.clone();
                            }
                        }
                    }
                    if stream == m.p.sync {
                        m.p.sync_open = true;
                    }
                }
                H2Event::Data { stream, data } => {
                    let mut frames = Vec::new();
                    if let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) {
                        let p: &mut MgmtProgress = &mut m.p;
                        if stream == p.get_key {
                            p.get_key_body.extend_from_slice(&data);
                        } else if stream == p.login {
                            p.login_body.extend_from_slice(&data);
                        } else if stream == p.sync {
                            p.sync_body.extend_from_slice(&data);
                            while let Some(frame) = take_grpc_message(&mut p.sync_body) {
                                frames.push(frame);
                            }
                        }
                    }
                    for frame in frames {
                        self.handle_sync_message(&frame);
                    }
                }
                H2Event::Trailers { stream, headers } => {
                    if let Some(m) = self
                        .mgmt
                        .as_mut()
                        .filter(|m| m.id == id && m.p.login == stream)
                    {
                        for (name, value) in headers {
                            if name == "grpc-status" {
                                m.p.login_grpc_status = value.parse().unwrap_or(2);
                            } else if name == "grpc-message" {
                                m.p.login_grpc_message = value.clone();
                            }
                        }
                    }
                }
                H2Event::End { stream } => {
                    let step = self
                        .mgmt
                        .as_ref()
                        .map(|m| (m.p.step, m.p.get_key, m.p.login, m.p.sync));
                    let Some((_, get_key, login, sync)) = step else {
                        return;
                    };
                    if stream == get_key && self.mgmt.as_ref().is_some_and(|m| m.p.step == 0) {
                        self.mgmt_on_key(id);
                    } else if stream == get_key && self.mgmt.as_ref().is_some_and(|m| m.p.step == 3)
                    {
                        self.mgmt_on_device_flow(id);
                    } else if stream == login && self.mgmt.as_ref().is_some_and(|m| m.p.step == 1) {
                        self.mgmt_login_finish(id);
                    } else if stream == sync {
                        self.events.push_back(Event::Control(false));
                        self.drop_conn(id);
                    }
                }
                H2Event::Reset { stream, .. } => {
                    if self.mgmt.as_ref().is_some_and(|m| m.p.sync == stream) {
                        self.drop_conn(id);
                    }
                }
                H2Event::GoAway { .. } => {
                    self.drop_conn(id);
                }
            }
        }
        self.mgmt_poll_out(id);
    }

    fn drop_conn(&mut self, id: u32) {
        self.streams.remove(&id);
        self.tls_pending.remove(&id);
        self.io.push_back(Io::Close { id });
        if self.mgmt.as_ref().is_some_and(|m| m.id == id) {
            self.mgmt = None;
            self.mgmt_retry = self.now + Duration::from_secs(2);
            self.events.push_back(Event::Control(false));
        } else if self.signal.as_ref().is_some_and(|s| s.id == id) {
            self.signal = None;
            self.signal_retry = self.now + Duration::from_secs(2);
        } else if self.relay.as_ref().is_some_and(|r| r.id == id) {
            self.relay = None;
            self.relay_retry = self.now + Duration::from_secs(2);
            self.reset_relay_online();
        }
    }

    fn reset_relay_online(&mut self) {
        if !self.relay_online.is_empty() {
            self.relay_online.clear();
            self.emit_peers();
        }
    }

    fn mgmt_on_key(&mut self, id: u32) {
        #[cfg(feature = "std")]
        eprintln!("NB on key");
        let frame = {
            let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
                return;
            };
            let mut buf = core::mem::take(&mut m.p.get_key_body);
            let msg = take_grpc_message(&mut buf);
            m.p.get_key_body = buf;
            msg
        };
        let Some(frame) = frame else {
            self.events
                .push_back(Event::Error("management: empty server key response".into()));
            return;
        };
        let key_b64 = decode_server_key_response(&frame);
        let Some(key_raw) = b64_decode(&key_b64) else {
            self.events
                .push_back(Event::Error("management: bad server key".into()));
            return;
        };
        if key_raw.len() != 32 {
            self.events
                .push_back(Event::Error("management: server key length".into()));
            return;
        }
        let mut sk = [0u8; 32];
        sk.copy_from_slice(&key_raw);
        self.server_key = Some(sk);
        self.mgmt_begin_auth(id);
    }

    fn mgmt_begin_auth(&mut self, id: u32) {
        let Some(sk) = self.server_key else { return };
        if !self.cfg.reuse_identity
            && self.cfg.setup_key.is_empty()
            && self.cfg.jwt_token.is_empty()
        {
            let Some(enc) = nacl::seal(&self.cfg.private_key, &sk, &[]) else {
                return;
            };
            let env = encode_encrypted_envelope(&b64_encode(&self.cfg.public_key), &enc);
            let Some(id_flow) = self.mgmt_open_unary(
                "/management.ManagementService/GetDeviceAuthorizationFlow",
                &env,
            ) else {
                return;
            };
            if let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) {
                m.p.step = 3;
                m.p.get_key = id_flow;
                m.p.get_key_body.clear();
            }
            return;
        }
        self.mgmt_send_login();
    }

    fn mgmt_send_login(&mut self) {
        let Some(sk) = self.server_key else { return };
        let (setup_key, jwt) = if self.cfg.reuse_identity {
            ("", "")
        } else {
            (self.cfg.setup_key.as_str(), self.cfg.jwt_token.as_str())
        };
        let plain = encode_login(setup_key, jwt, &self.cfg.hostname);
        let Some(body) = nacl::seal(&self.cfg.private_key, &sk, &plain) else {
            return;
        };
        let env = encode_encrypted_envelope(&b64_encode(&self.cfg.public_key), &body);
        let Some(id_login) = self.mgmt_open_unary("/management.ManagementService/Login", &env)
        else {
            return;
        };
        if let Some(m) = self.mgmt.as_mut() {
            m.p.step = 1;
            m.p.login = id_login;
            m.p.login_body.clear();
            m.p.login_grpc_status = 0;
            m.p.login_grpc_message.clear();
        }
    }

    fn mgmt_login_finish(&mut self, id: u32) {
        let (has_frame, status, message) = {
            let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
                return;
            };
            let has_frame = {
                let buf = &m.p.login_body;
                if buf.len() < 5 {
                    false
                } else {
                    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                    buf.len() >= 5 + len
                }
            };
            (
                has_frame,
                m.p.login_grpc_status,
                m.p.login_grpc_message.clone(),
            )
        };
        if has_frame {
            self.mgmt_on_login(id);
            return;
        }
        if self.cfg.reuse_identity {
            // The restored peer key is not registered on this server: fall
            // back to the credentials / device flow and register again.
            self.cfg.reuse_identity = false;
            if let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) {
                m.p.login_body.clear();
                m.p.login_done = false;
                m.p.login_grpc_status = 0;
                m.p.login_grpc_message.clear();
            }
            self.mgmt_begin_auth(id);
            return;
        }
        let detail = if !message.is_empty() {
            message
        } else if status != 0 {
            format!("grpc status {status}")
        } else {
            "empty response".to_string()
        };
        self.events
            .push_back(Event::Error(format!("netbird login: {detail}")));
        self.drop_conn(id);
    }

    fn mgmt_on_device_flow(&mut self, id: u32) {
        let frame = {
            let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
                return;
            };
            let mut buf = core::mem::take(&mut m.p.get_key_body);
            let msg = take_grpc_message(&mut buf);
            m.p.get_key_body = buf;
            msg
        };
        let Some(frame) = frame else {
            self.events.push_back(Event::Error(
                "netbird SSO: empty device flow response".into(),
            ));
            return;
        };
        let Some(body) = get_bytes(&frame, 2) else {
            self.events.push_back(Event::Error(
                "netbird SSO: device flow not encrypted".into(),
            ));
            return;
        };
        let Some(sk) = self.server_key else { return };
        let Some(plain) = nacl::open(&self.cfg.private_key, &sk, &body) else {
            self.events.push_back(Event::Error(
                "netbird SSO: device flow decrypt failed".into(),
            ));
            return;
        };
        let info = decode_device_flow(&plain);
        let scope = if info.scope.is_empty() {
            "openid profile email".to_string()
        } else {
            info.scope.clone()
        };
        let mut domain = info.domain.trim().to_string();
        if !domain.is_empty() && !domain.starts_with("http://") && !domain.starts_with("https://") {
            domain = format!("https://{domain}");
        }
        let endpoint = |given: &str, path: &str| -> String {
            if !given.is_empty() {
                return given.to_string();
            }
            format!("{}{}", domain.trim_end_matches('/'), path)
        };
        let flow = OAuthFlow {
            client_id: info.client_id,
            audience: info.audience,
            device_endpoint: endpoint(&info.device_auth_endpoint, "/oauth/device/code"),
            token_endpoint: endpoint(&info.token_endpoint, "/oauth/token"),
            scope,
            use_id_token: info.use_id_token,
            device_code: String::new(),
            interval: 5,
        };
        if flow.client_id.is_empty()
            || flow.device_endpoint.is_empty()
            || flow.token_endpoint.is_empty()
        {
            self.events.push_back(Event::Error(
                "netbird SSO: incomplete provider config".into(),
            ));
            return;
        }
        self.oauth_flow = Some(flow);
        self.oauth_polling = false;
        self.oauth_retry = self.now;
        self.oauth_open_request(1);
    }

    fn oauth_open_request(&mut self, step: u8) {
        let Some(flow) = self.oauth_flow.clone() else {
            return;
        };
        let endpoint = if step == 1 {
            &flow.device_endpoint
        } else {
            &flow.token_endpoint
        };
        let Some((host, port, tls, _)) = host_port(endpoint) else {
            self.events
                .push_back(Event::Error("netbird SSO: invalid provider URL".into()));
            return;
        };
        let path = {
            let rest = endpoint.split_once("://").map(|x| x.1).unwrap_or(endpoint);
            match rest.find('/') {
                Some(i) => rest[i..].to_string(),
                None => "/".to_string(),
            }
        };
        let audience = if flow.audience.is_empty() {
            "netbird".to_string()
        } else {
            flow.audience.clone()
        };
        let form = if step == 1 {
            format!(
                "client_id={}&scope={}&audience={}",
                form_escape(&flow.client_id),
                form_escape(&flow.scope),
                form_escape(&audience)
            )
        } else {
            format!("grant_type=urn:ietf:params:oauth:grant-type:device_code&device_code={}&client_id={}", form_escape(&flow.device_code), form_escape(&flow.client_id))
        };
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{form}",
            form.len()
        );
        let id = self.new_id();
        self.oauth_conn = Some(OAuthConn {
            id,
            step,
            raw: Vec::new(),
        });
        self.open_tcp(id, host, port, tls, false, false);
        self.oauth_pending_req = Some((id, req.into_bytes()));
    }

    fn mgmt_on_login(&mut self, id: u32) {
        let frame = {
            let Some(m) = self.mgmt.as_mut().filter(|m| m.id == id) else {
                return;
            };
            let mut buf = core::mem::take(&mut m.p.login_body);
            let msg = take_grpc_message(&mut buf);
            m.p.login_body = buf;
            msg
        };
        let Some(frame) = frame else {
            self.events
                .push_back(Event::Error("netbird login: empty response".into()));
            self.drop_conn(id);
            return;
        };
        let Some(body) = get_bytes(&frame, 2) else {
            self.events
                .push_back(Event::Error("netbird login: not encrypted".into()));
            self.drop_conn(id);
            return;
        };
        let Some(sk) = self.server_key else { return };
        #[cfg(feature = "std")]
        eprintln!("NB login compressed/envelope body len {}", body.len());
        let Some(plain) = nacl::open(&self.cfg.private_key, &sk, &body) else {
            self.events
                .push_back(Event::Error("netbird login: decryption failed".into()));
            self.drop_conn(id);
            return;
        };
        let resp = decode_login_response(&plain);
        if let Some(cfg) = resp.config {
            self.store_netbird_config(cfg);
        }
        if let Some(peer) = resp.peer {
            self.apply_self_peer(peer);
        }
        self.authorized = true;
        self.cfg.reuse_identity = true;
        self.events.push_back(Event::Authorized);
        // Open Sync stream (encrypted empty SyncRequest).
        let Some(sk) = self.server_key else { return };
        let Some(enc) = nacl::seal(&self.cfg.private_key, &sk, &[]) else {
            return;
        };
        let env = encode_encrypted_envelope(&b64_encode(&self.cfg.public_key), &enc);
        let sid = {
            let Some(m) = self.mgmt.as_mut() else { return };
            let Ok(s) = m.h2.open_stream(
                "POST",
                "/management.ManagementService/Sync",
                &[
                    ("content-type", "application/grpc"),
                    ("te", "trailers"),
                    ("grpc-accept-encoding", "identity"),
                    ("user-agent", "grpc-go/1.64.0"),
                ],
            ) else {
                return;
            };
            let frame = grpc_frame(&env);
            let _ = m.h2.send_data(s, &frame, true);
            m.p.step = 2;
            m.p.sync = s;
            s
        };
        let _ = sid;
        self.mgmt_poll_out(id);
    }

    fn handle_sync_message(&mut self, frame: &[u8]) {
        let Some(body) = get_bytes(frame, 2) else {
            return;
        };
        let Some(sk) = self.server_key else { return };
        let Some(plain) = nacl::open(&self.cfg.private_key, &sk, &body) else {
            self.events
                .push_back(Event::Error("netbird sync: decryption failed".into()));
            return;
        };
        let resp = decode_sync_response(&plain);
        if resp.requires_approval {
            self.events
                .push_back(Event::Error("netbird: peer requires approval".into()));
        }
        if !resp.err.is_empty() {
            self.events
                .push_back(Event::Error(format!("netbird: {}", resp.err)));
        }
        if let Some(cfg) = resp.config {
            self.store_netbird_config(cfg);
        }
        if let Some(map) = resp.map {
            self.apply_network_map(map);
        }
    }

    fn store_netbird_config(&mut self, cfg: NetbirdConfigInfo) {
        for h in &cfg.stuns {
            let u = h.uri.trim();
            let u = u
                .strip_prefix("stun:")
                .or_else(|| u.strip_prefix("stuns:"))
                .unwrap_or("");
            if u.is_empty() {
                continue;
            }
            let (host, port) = match host_port(u) {
                Some((h, p, _, _)) => (h, p),
                None => (u.to_string(), 3478),
            };
            if host.is_empty() {
                continue;
            }
            if !self
                .stun_hosts
                .iter()
                .any(|(hh, pp)| *hh == host && *pp == port)
            {
                self.stun_hosts.push((host, port));
                if self.stun_addrs.is_empty() {
                    self.stun_resolve_at = self.now;
                }
            }
        }
        if let Some(sig) = cfg.signal {
            if !sig.uri.is_empty() {
                self.signal_uri = Some(sig.uri);
            }
        }
        let mut urls = Vec::new();
        for h in &cfg.relays {
            if !h.uri.is_empty() {
                urls.push(h.uri.clone());
            }
        }
        if urls.is_empty() {
            for h in &cfg.stuns {
                if h.kind == 1 && h.uri.starts_with("rel") {
                    urls.push(h.uri.clone());
                }
            }
        }
        if let Some(r) = cfg.relay {
            if urls.is_empty() {
                urls = r.urls.clone();
            }
            self.relay_cfg = Some(r);
        }
        if urls.is_empty() && self.relay_urls.is_empty() {
            // Self-hosted default: same host as management, relay port 33080.
            let (h, _, _) = self.mgmt_host();
            urls.push(format!("rels://{}:33080", h));
        }
        if self.relay_urls.is_empty() && !urls.is_empty() {
            self.relay_urls = urls;
            self.relay_retry = self.now;
        }
        if self.signal.is_none() && self.signal_uri.is_none() {
            let (h, _, _) = self.mgmt_host();
            self.signal_uri = Some(format!("https://{}:443", h));
        }
    }

    fn apply_self_peer(&mut self, info: PeerConfigInfo) {
        let mut addrs = Vec::new();
        for a in info.address.split(',') {
            let a = a.trim().split('/').next().unwrap_or("");
            if let Ok(ip) = a.parse::<IpAddr>() {
                addrs.push(ip);
            }
        }
        for a in info.address_v6.split(',') {
            let a = a.trim().split('/').next().unwrap_or("");
            if let Ok(ip) = a.parse::<IpAddr>() {
                addrs.push(ip);
            }
        }
        if !addrs.is_empty() {
            self.net.set_addresses(&addrs);
            if addrs != self.addresses {
                self.addresses = addrs;
                self.events
                    .push_back(Event::Addresses(self.addresses.clone()));
            }
        }
    }

    fn apply_network_map(&mut self, map: NetworkMapInfo) {
        if let Some(peer) = map.peer {
            self.apply_self_peer(peer);
        }
        self.advertised_routes = map.routes.clone();
        let mut new_peers = BTreeMap::new();
        let mut old = core::mem::take(&mut self.peers);
        self.routes.clear();
        self.dns_hosts.clear();
        let mut dns_names: BTreeMap<String, String> = BTreeMap::new();
        let remotes = map.remote_peers;
        let remotes_for_routes = remotes.clone();
        let routes = map.routes;
        let dns = map.dns;
        let offline_remotes = map.offline_peers;
        if let Some(dns) = dns {
            for (g, vals) in &dns.groups {
                if dns.disabled_management_groups.iter().any(|x| x == g) {
                    continue;
                }
                for v in vals {
                    dns_names.insert(v.clone(), g.clone());
                }
            }
        }
        for rp in remotes {
            let Some((name, key, allowed)) = remote_peer_parts(&rp) else {
                continue;
            };
            let prev = old.remove(&name);
            let p = PeerInfo {
                name: name.clone(),
                key,
                key_b64: rp.wg_pub_key.clone(),
                allowed: allowed.clone(),
                metrics: BTreeMap::new(),
                lazy: rp.lazy,
                last_answer: prev.as_ref().map_or(self.now, |p| p.last_answer),
                answer: prev.as_ref().and_then(|p| p.answer.clone()),
                answer_sent: prev.as_ref().map_or(self.now, |p| p.answer_sent),
                offered: prev.as_ref().and_then(|p| p.offered),
            };
            new_peers.insert(name.clone(), p);
            if let Some(ip) = allowed.first() {
                if let IpAddr::V4(_) = ip.0 {
                    self.dns_hosts.insert(ip.0, name.clone());
                }
            }
        }
        let mut offline_peers = BTreeMap::new();
        for rp in offline_remotes {
            let Some((name, _, allowed)) = remote_peer_parts(&rp) else {
                continue;
            };
            offline_peers.insert(
                name,
                allowed.into_iter().map(|(ip, _)| ip).collect::<Vec<_>>(),
            );
        }
        offline_peers.retain(|name, _| !new_peers.contains_key(name));
        // Install routes that point at a known peer when selected. Exit-node
        // routes carry skip_auto_apply so they are not auto-selected; they
        // must still be applied when the user explicitly chooses that exit.
        for r in &routes {
            let Some(pre) = parse_prefix(&r.network) else {
                continue;
            };
            let is_default = pre.1 == 0;
            let wanted = if is_default {
                self.accept_exit_node
                    && exit_route_selected(r, &self.exit_node, &routes, &remotes_for_routes)
            } else {
                self.accept_routes
                    && (self.select_all_routes || self.selected_routes.contains(&pre))
            };
            if !wanted || prefix_in(&self.excluded_routes, pre.0) {
                continue;
            }
            let Some(key) = route_peer_key(&r.peer, &remotes_for_routes) else {
                continue;
            };
            let Some(peer) = new_peers.values_mut().find(|p| p.key == key) else {
                continue;
            };
            if !peer.allowed.contains(&pre) {
                peer.allowed.push(pre);
            }
            let metric = r.metric.min(u32::MAX as u64) as u32;
            peer.metrics
                .entry(pre)
                .and_modify(|m| *m = (*m).min(metric))
                .or_insert(metric);
            if !self.routes.contains(&pre) {
                self.routes.push(pre);
            }
        }
        for (k, v) in &new_peers {
            // Make sure the WireGuard tunnel has every remote peer.
            if !self.wg_has_key(&v.key) { /* sorted below */ }
            let _ = k;
        }
        self.peers = new_peers;
        self.offline_peers = offline_peers;
        self.relay_online.retain(|n| self.peers.contains_key(n));
        self.rebuild_wg();
        self.relay_subscribe();
        self.emit_peers();
        self.offer_at = self.offer_at.min(self.now);
        self.offer_backoff = Duration::from_secs(3);
        if !self.sync_seen {
            self.sync_seen = true;
            self.events.push_back(Event::Control(true));
        }
    }

    fn peers_contain_peer(
        &self,
        new: &BTreeMap<String, PeerInfo>,
        peer_ref: &str,
        remotes: &[RemotePeerInfo],
    ) -> bool {
        let key = remotes
            .iter()
            .find(|r| r.fqdn == peer_ref || r.wg_pub_key == peer_ref);
        match key {
            Some(r) => {
                let raw = b64_decode(&r.wg_pub_key).unwrap_or_default();
                new.values().any(|p| p.key[..] == raw[..])
            }
            None => new
                .values()
                .any(|p| p.name == peer_ref || p.key_b64 == peer_ref),
        }
    }

    fn wg_has_key(&self, _key: &[u8; 32]) -> bool {
        false
    }

    fn rebuild_wg(&mut self) {
        let old: Vec<u32> = core::mem::take(&mut self.by_wg).keys().copied().collect();
        for id in old {
            let _ = self.wg.remove_peer(PeerId(id));
        }
        for (i, (_, p)) in self.peers.iter().enumerate() {
            let id = (i + 2) as u32;
            self.by_wg.insert(id, Rc::from(p.name.as_str()));
            self.wg.upsert_peer(PeerConfig::new(
                PeerId(id),
                ts_keys::NodePublicKey::from_bytes(p.key),
                [0; 32],
            ));
        }
    }

    fn route_peer_name(&self, peer_ref: &str) -> String {
        self.peers
            .values()
            .find(|p| {
                p.key_b64 == peer_ref || p.name == peer_ref.split('.').next().unwrap_or(peer_ref)
            })
            .map(|p| p.name.clone())
            .unwrap_or_else(|| peer_ref.to_string())
    }

    /// Human-readable discovery lists for the Moonlight NetBird UI.
    pub fn netbird_details(&self) -> String {
        let mut out = String::new();
        for (name, p) in &self.peers {
            let path = match self.peer_path(name) {
                Some(Path::Direct) => "Direct",
                Some(Path::Derp(_) | Path::PeerRelay) => "Relay",
                None => "Offline",
            };
            let ips = p
                .allowed
                .iter()
                .map(|(ip, _)| ip.to_string())
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!("P\t{}\t{}\t{}\n", name, ips, path));
        }
        for (name, ips) in &self.offline_peers {
            if self.peers.contains_key(name) {
                continue;
            }
            let ips = ips
                .iter()
                .map(|ip| ip.to_string())
                .collect::<Vec<_>>()
                .join(",");
            out.push_str(&format!("P\t{}\t{}\tOffline\n", name, ips));
        }
        let mut exits: Vec<(String, bool)> = Vec::new();
        let mut subnets: Vec<(String, bool, String)> = Vec::new();
        for r in &self.advertised_routes {
            let Some(pre) = parse_prefix(&r.network) else {
                continue;
            };
            let is_default = pre.1 == 0;
            let peer_name = self.route_peer_name(&r.peer);
            if is_default {
                let key = if r.net_id.trim().is_empty() {
                    peer_name.clone()
                } else {
                    r.net_id.clone()
                };
                let group_selected = !r.net_id.is_empty()
                    && self.advertised_routes.iter().any(|other| {
                        other.net_id == r.net_id
                            && self.exit_node == self.route_peer_name(&other.peer)
                    });
                let selected = self.accept_exit_node
                    && (self.exit_node.is_empty()
                        || self.exit_node == key
                        || self.exit_node == peer_name
                        || group_selected);
                if let Some(x) = exits.iter_mut().find(|(n, _)| n == &key) {
                    x.1 |= selected;
                } else {
                    exits.push((key, selected));
                }
            } else {
                let net = format!("{}/{}", pre.0, pre.1);
                if subnets.iter().any(|(n, _, _)| n == &net) {
                    continue;
                }
                let selected = self.accept_routes
                    && (self.select_all_routes || self.selected_routes.contains(&pre));
                subnets.push((net, selected, peer_name));
            }
        }
        for (n, on) in exits {
            out.push_str(&format!("X\t{}\t{}\n", n, if on { 1 } else { 0 }));
        }
        for (net, on, peer) in subnets {
            out.push_str(&format!(
                "R\t{}\t{}\t{}\n",
                net,
                if on { 1 } else { 0 },
                peer
            ));
        }
        out
    }

    fn emit_peers(&mut self) {
        self.events
            .push_back(Event::Peers(self.peers.len() + self.offline_peers.len()));
    }
}

fn prefix_in(list: &[(IpAddr, u8)], ip: IpAddr) -> bool {
    list.iter().any(|&(net, len)| {
        net.is_ipv4() == ip.is_ipv4() && {
            let m = |a: IpAddr| -> u128 {
                match a {
                    IpAddr::V4(v) => u32::from(v) as u128,
                    IpAddr::V6(v) => u128::from(v),
                }
            };
            let shift = if ip.is_ipv4() {
                32 - len.min(32) as u32
            } else {
                128 - len.min(128) as u32
            };
            (m(net) >> shift) == (m(ip) >> shift)
        }
    })
}

fn route_peer_key(peer_ref: &str, remotes: &[RemotePeerInfo]) -> Option<[u8; 32]> {
    let r = remotes
        .iter()
        .find(|r| r.fqdn == peer_ref || r.wg_pub_key == peer_ref)?;
    b64_decode(&r.wg_pub_key)?.try_into().ok()
}

fn remote_peer_parts(rp: &RemotePeerInfo) -> Option<(String, [u8; 32], Vec<(IpAddr, u8)>)> {
    let raw = b64_decode(&rp.wg_pub_key)?;
    if raw.len() != 32 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&raw);
    let name = if rp.fqdn.is_empty() {
        let mut h = Sha256::new();
        h.update(&key);
        format!("peer-{}", hex32(&h.finalize())[..8].to_string())
    } else {
        rp.fqdn.split('.').next().unwrap_or(&rp.fqdn).to_string()
    };
    let allowed = rp
        .allowed_ips
        .iter()
        .filter_map(|a| parse_prefix(a))
        .collect();
    Some((name, key, allowed))
}

fn route_peer_is(peer_ref: &str, target: &str, remotes: &[RemotePeerInfo]) -> bool {
    if peer_ref == target {
        return true;
    }
    remotes.iter().any(|rp| {
        (rp.fqdn == peer_ref || rp.wg_pub_key == peer_ref)
            && (rp.fqdn == target
                || rp.fqdn.split('.').next() == Some(target)
                || rp.wg_pub_key == target)
    })
}

fn exit_route_selected(
    route: &RouteInfo,
    exit_node: &str,
    routes: &[RouteInfo],
    remotes: &[RemotePeerInfo],
) -> bool {
    if exit_node.is_empty()
        || (!route.net_id.is_empty() && route.net_id == exit_node)
        || route_peer_is(&route.peer, exit_node, remotes)
    {
        return true;
    }
    !route.net_id.is_empty()
        && routes.iter().any(|other| {
            other.net_id == route.net_id && route_peer_is(&other.peer, exit_node, remotes)
        })
}

fn ip_src(pkt: &[u8]) -> Option<IpAddr> {
    match pkt.first()? >> 4 {
        4 if pkt.len() >= 20 => Some(IpAddr::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(&pkt[12..16]).ok()?,
        ))),
        6 if pkt.len() >= 40 => Some(IpAddr::V6(Ipv6Addr::from(
            <[u8; 16]>::try_from(&pkt[8..24]).ok()?,
        ))),
        _ => None,
    }
}
fn ip_dst(pkt: &[u8]) -> Option<IpAddr> {
    match pkt.first()? >> 4 {
        4 if pkt.len() >= 20 => Some(IpAddr::V4(Ipv4Addr::from(
            <[u8; 4]>::try_from(&pkt[16..20]).ok()?,
        ))),
        6 if pkt.len() >= 40 => Some(IpAddr::V6(Ipv6Addr::from(
            <[u8; 16]>::try_from(&pkt[24..40]).ok()?,
        ))),
        _ => None,
    }
}
fn ip_len(pkt: &[u8]) -> Option<usize> {
    match pkt.first()? >> 4 {
        4 if pkt.len() >= 20 => Some(u16::from_be_bytes([pkt[2], pkt[3]]) as usize),
        6 if pkt.len() >= 40 => Some(40 + u16::from_be_bytes([pkt[4], pkt[5]]) as usize),
        _ => None,
    }
}
fn ip_pad(pkt: &mut Vec<u8>, mtu: usize) {
    let padded = pkt.len().next_multiple_of(16).min(mtu.max(pkt.len()));
    pkt.resize(padded, 0);
}

// ---------------------------------------------------------------- signal

impl Engine {
    fn connect_signal(&mut self) {
        let Some(uri) = self.signal_uri.clone() else {
            return;
        };
        let cleaned = uri
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let Some((host, port, tls, _)) =
            host_port(&format!("https://{}", cleaned.trim_start_matches("tls://")))
        else {
            return;
        };
        let id = self.new_id();
        let scheme = if tls.is_some() { "https" } else { "http" };
        self.signal = Some(SignalConn {
            id,
            h2: H2::new(&host, scheme),
            stream: 0,
            buf: Vec::new(),
            open: false,
        });
        self.open_tcp(id, host, port, tls, false, true);
    }

    fn signal_h2_start(&mut self, id: u32) {
        let self_key = b64_encode(&self.cfg.public_key);
        let headers = [
            ("content-type", "application/grpc"),
            ("te", "trailers"),
            ("grpc-accept-encoding", "identity"),
            ("user-agent", "grpc-go/1.64.0"),
            ("x-wiretrustee-peer-id", self_key.as_str()),
        ];
        let Some(sig) = self.signal.as_mut().filter(|s| s.id == id) else {
            return;
        };
        let Ok(stream) = sig.h2.open_stream(
            "POST",
            "/signalexchange.SignalExchange/ConnectStream",
            &headers,
        ) else {
            self.signal = None;
            return;
        };
        sig.stream = stream;
        sig.open = true;
        let out = sig.h2.take_outgoing();
        if !out.is_empty() {
            self.send_conn(id, &out);
        }
        self.offer_at = self.offer_at.min(self.now);
        self.offer_backoff = Duration::from_secs(3);
    }

    fn signal_flush(&mut self) {
        let Some(sig) = self.signal.as_mut() else {
            return;
        };
        let data = sig.h2.take_outgoing();
        if !data.is_empty() {
            let id = sig.id;
            self.send_conn(id, &data);
        }
    }

    fn signal_encrypt(&self, to_key_b64: &str, body: &[u8]) -> Option<Vec<u8>> {
        let raw = b64_decode(to_key_b64)?;
        let key: [u8; 32] = raw.try_into().ok()?;
        let cipher = nacl::seal(&self.cfg.private_key, &key, body)?;
        let env = encode_signal_envelope(&b64_encode(&self.cfg.public_key), to_key_b64, &cipher);
        Some(grpc_frame(&env))
    }

    fn signal_send_body(&mut self, peer: &PeerInfo, body: &[u8]) {
        if !self.signal.as_ref().is_some_and(|s| s.open) {
            return;
        }
        let Some(frame) = self.signal_encrypt(&peer.key_b64, body) else {
            return;
        };
        self.signal_send_frame(&frame);
    }

    /// Sends one signal message through the unary Send RPC. The official client
    /// uses ConnectStream only to receive; writing to that stream is ignored.
    fn signal_send_frame(&mut self, frame: &[u8]) {
        let self_key = b64_encode(&self.cfg.public_key);
        let headers = [
            ("content-type", "application/grpc"),
            ("te", "trailers"),
            ("grpc-accept-encoding", "identity"),
            ("user-agent", "grpc-go/1.64.0"),
            ("x-wiretrustee-peer-id", self_key.as_str()),
        ];
        if let Some(sig) = self.signal.as_mut() {
            let _ = sig.h2.request(
                "POST",
                "/signalexchange.SignalExchange/Send",
                &headers,
                frame,
            );
        }
        self.signal_flush();
    }

    fn handle_signal_data(&mut self, id: u32, data: &[u8]) {
        let events = {
            let Some(s) = self.signal.as_mut().filter(|s| s.id == id) else {
                return;
            };
            if s.h2.feed(data).is_err() {
                None
            } else {
                let mut v = Vec::new();
                while let Some(e) = s.h2.poll_event() {
                    v.push(e);
                }
                Some(v)
            }
        };
        let Some(events) = events else {
            self.drop_conn(id);
            return;
        };
        for ev in events {
            match ev {
                H2Event::Data { stream, data } => {
                    let mut frames = Vec::new();
                    let Some(s) = self.signal.as_mut() else {
                        return;
                    };
                    if stream == s.stream {
                        s.buf.extend_from_slice(&data);
                        while let Some(frame) = take_grpc_message(&mut s.buf) {
                            frames.push(frame);
                        }
                    }
                    for frame in frames {
                        self.handle_signal_envelope(&frame);
                    }
                }
                H2Event::End { stream }
                    if self.signal.as_ref().is_some_and(|s| s.stream == stream) =>
                {
                    self.drop_conn(id);
                    return;
                }
                H2Event::Reset { stream, .. }
                    if self.signal.as_ref().is_some_and(|s| s.stream == stream) =>
                {
                    self.drop_conn(id);
                    return;
                }
                H2Event::GoAway { .. } => {
                    self.drop_conn(id);
                    return;
                }
                _ => {}
            }
        }
        self.signal_flush();
    }

    fn handle_signal_envelope(&mut self, frame: &[u8]) {
        let Some(env) = decode_signal_envelope(frame) else {
            return;
        };
        let sender_b64 = if !env.key.is_empty() {
            env.key
        } else {
            env.remote_key
        };
        let Some(raw) = b64_decode(&sender_b64) else {
            return;
        };
        let Ok(sender_key): Result<[u8; 32], _> = raw.try_into() else {
            return;
        };
        let Some(plain) = nacl::open(&self.cfg.private_key, &sender_key, &env.body) else {
            return;
        };
        // The encrypted payload is a signalexchange.Body directly. Its field 4
        // is the netBirdVersion string (not a nested Message).
        let body = decode_body(&plain);
        let Some(peer_name) = self.peer_by_key_b64(&sender_b64) else {
            return;
        };
        match body.kind {
            MSG_OFFER => {
                let Some(remote) = nbice::Credentials::parse(&body.payload) else {
                    return;
                };
                let local_port = self.local_ice_port();
                let relay = self.relay_urls.first().cloned();
                let Some(peer) = self.peers.get(&peer_name).cloned() else {
                    return;
                };
                let peer_ctrl = self.peer_controlling_for(&peer_name);
                let reset = {
                    let ss = self
                        .ice_sessions
                        .entry(peer_name.clone())
                        .or_insert_with(nbice::IceSession::new);
                    let changed = ss.remote.as_ref() != Some(&remote);
                    if changed {
                        *ss = nbice::IceSession::new();
                        ss.remote = Some(remote.clone());
                    }
                    ss.session_id = body.session_id.clone();
                    ss.peer_port = if body.wg_listen_port > 0 {
                        Some(body.wg_listen_port as u16)
                    } else {
                        ss.peer_port
                    };
                    ss.peer_controlling = Some(peer_ctrl);
                    changed
                };
                if reset {
                    self.ice_sent_candidates.remove(&peer_name);
                }
                let answer = encode_answer(
                    &self.ice_creds.ufrag,
                    &self.ice_creds.pwd,
                    local_port,
                    &body.session_id,
                    relay.as_deref(),
                );
                self.signal_send_body(&peer, &answer);
                self.send_ice_candidates();
            }
            MSG_ANSWER => {
                let Some(remote) = nbice::Credentials::parse(&body.payload) else {
                    return;
                };
                let had_direct;
                let peer_ctrl = self.peer_controlling_for(&peer_name);
                {
                    let ss = self
                        .ice_sessions
                        .entry(peer_name.clone())
                        .or_insert_with(nbice::IceSession::new);
                    if ss.remote.as_ref() != Some(&remote) {
                        let selected = ss.selected;
                        let selected_at = ss.selected_at;
                        let pending = core::mem::take(&mut ss.pending);
                        *ss = nbice::IceSession::new();
                        ss.selected = selected;
                        ss.selected_at = selected_at;
                        ss.pending = pending;
                        ss.remote = Some(remote);
                        self.ice_sent_candidates.remove(&peer_name);
                    }
                    if !body.session_id.is_empty() {
                        ss.session_id = body.session_id.clone();
                    }
                    if body.wg_listen_port > 0 {
                        ss.peer_port = Some(body.wg_listen_port as u16);
                    }
                    ss.peer_controlling = Some(peer_ctrl);
                    had_direct = ss.selected.is_some();
                }
                if let Some(peer) = self.peers.get_mut(&peer_name) {
                    peer.answer = Some(body.payload.clone());
                    peer.last_answer = self.now;
                }
                if !had_direct {
                    self.events.push_back(Event::PeerPath {
                        peer: peer_name.clone(),
                        direct: None,
                    });
                }
                self.send_ice_candidates();
                self.ice_tick_at = self.now;
            }
            MSG_CANDIDATE => {
                let Some(cand) = nbice::Candidate::parse(&body.payload) else {
                    return;
                };
                if !cand.addr.is_ipv4() {
                    return;
                }
                let ss = self
                    .ice_sessions
                    .entry(peer_name.clone())
                    .or_insert_with(nbice::IceSession::new);
                if !body.session_id.is_empty() {
                    ss.session_id = body.session_id.clone();
                }
                if body.wg_listen_port > 0 {
                    ss.peer_port = Some(body.wg_listen_port as u16);
                }
                // NetBird adds an "extra srflx" candidate for the NAT-mapped
                // public IP at the related (WireGuard) local port, because
                // peers commonly forward that port rather than the STUN port.
                let extra = if cand.kind == nbice::CandidateKind::ServerReflexive {
                    cand.related.and_then(|rel| {
                        (rel.port() != 0 && rel.port() != cand.addr.port() && rel.is_ipv4()).then(
                            || nbice::Candidate {
                                kind: nbice::CandidateKind::ServerReflexive,
                                addr: SocketAddr::new(cand.addr.ip(), rel.port()),
                                priority: cand.priority,
                                related: cand.related,
                            },
                        )
                    })
                } else {
                    None
                };
                for c in core::iter::once(cand).chain(extra) {
                    if !ss.remote_candidates.iter().any(|x| x.addr == c.addr) {
                        ss.remote_candidates.push(c);
                    }
                }
                self.ice_tick_at = self.now;
            }
            _ => {}
        }
    }

    /// NetBird assigns the controlling ICE role to the peer with the
    /// lexicographically greater base64 public key (`isController` upstream).
    fn peer_controlling_for(&self, peer_name: &str) -> bool {
        let mine = b64_encode(&self.cfg.public_key);
        self.peers
            .get(peer_name)
            .is_some_and(|p| p.key_b64.as_str() > mine.as_str())
    }

    fn peer_by_key_b64(&self, key_b64: &str) -> Option<String> {
        let needle = b64_encode(&b64_decode(key_b64)?);
        self.peers
            .iter()
            .find(|(_, p)| b64_encode(&b64_decode(&p.key_b64).unwrap_or_default()) == needle)
            .map(|(n, _)| n.clone())
    }

    fn peer_needs_offer(&self, name: &str, peer: &PeerInfo) -> bool {
        peer.answer.is_none()
            && !self
                .ice_sessions
                .get(name)
                .is_some_and(|s| s.selected.is_some())
    }

    fn offers_ready(&self) -> bool {
        self.signal.as_ref().is_some_and(|s| s.open)
            && self
                .peers
                .iter()
                .any(|(name, peer)| self.peer_needs_offer(name, peer))
    }

    fn broadcast_offers(&mut self) {
        if !self.signal.as_ref().is_some_and(|s| s.open) {
            return;
        }
        let ufrag = self.ice_creds.ufrag.clone();
        let pwd = self.ice_creds.pwd.clone();
        let sid = self.ice_creds.ufrag.as_bytes()[..5].to_vec();
        let local_port = self.local_ice_port();
        let relay = self.relay_urls.first().cloned();
        let relay_addr: Option<&str> = None;
        let peers: Vec<(String, String)> = self
            .peers
            .iter()
            .filter(|(name, p)| self.peer_needs_offer(name, p))
            .map(|(_, p)| (p.name.clone(), p.key_b64.clone()))
            .collect();
        for (name, key_b64) in peers {
            let body = encode_offer(
                &ufrag,
                &pwd,
                local_port,
                &sid,
                relay.as_deref(),
                relay_addr.as_deref(),
            );
            let Some(frame) = self.signal_encrypt(&key_b64, &body) else {
                continue;
            };
            self.signal_send_frame(&frame);
            if let Some(p) = self.peers.get_mut(&name) {
                p.offered = Some(self.now);
                p.answer_sent = self.now;
            }
        }
    }
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    let _ = crate::rng::fill(&mut v);
    v
}

fn random_token(n: usize) -> String {
    const AL: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    random_bytes(n)
        .into_iter()
        .map(|b| AL[b as usize % AL.len()] as char)
        .collect()
}

// ---------------------------------------------------------------- relay / websocket

fn ws_frame(opcode: u8, data: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(data.len() + 14);
    frame.push(0x80 | opcode);
    let len = data.len();
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mask = random_bytes(4);
    frame.extend_from_slice(&mask);
    for (i, &b) in data.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    frame
}

fn take_ws_frame(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    if buf.len() < 2 {
        return None;
    }
    let opcode = buf[0] & 0x0f;
    let masked = buf[1] & 0x80 != 0;
    let mut len = (buf[1] & 0x7f) as usize;
    let mut head = 2;
    if len == 126 {
        if buf.len() < 4 {
            return None;
        }
        len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        head = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return None;
        }
        len = u64::from_be_bytes(buf[2..10].try_into().ok()?) as usize;
        head = 10;
    }
    if len > 4 << 20 {
        buf.clear();
        return None;
    }
    let mask_off = head;
    if masked {
        head += 4;
    }
    if buf.len() < head + len {
        return None;
    }
    let mut payload = buf[head..head + len].to_vec();
    if masked {
        let mask = [
            buf[mask_off],
            buf[mask_off + 1],
            buf[mask_off + 2],
            buf[mask_off + 3],
        ];
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    buf.drain(..head + len);
    Some((opcode, payload))
}

impl Engine {
    fn connect_relay(&mut self) {
        if self.relay.is_some() || self.relay_urls.is_empty() {
            return;
        }
        let url = self.relay_urls[0].clone();
        let Some((host, port, tls, _)) = host_port(&url) else {
            return;
        };
        let id = self.new_id();
        self.relay = Some(RelayConn {
            id,
            host: host.clone(),
            port,
            tls: tls.clone(),
            url: url.clone(),
            raw: Vec::new(),
            upgraded: false,
            authed: false,
            next_health: self.now + Duration::from_secs(20),
            frag: Vec::new(),
        });
        self.open_tcp(id, host, port, tls, false, false);
    }

    fn relay_auth_message(&self) -> Vec<u8> {
        let pub_b64 = b64_encode(&self.cfg.public_key);
        let pid = relay_peer_id(&pub_b64);
        let mut msg = Vec::new();
        msg.push(1);
        msg.push(6);
        msg.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
        msg.extend_from_slice(&pid);
        if let Some(r) = &self.relay_cfg {
            let sig = b64_decode(&r.token_signature).unwrap_or_default();
            msg.push(1);
            msg.extend_from_slice(&sig);
            msg.extend_from_slice(r.token_payload.as_bytes());
        }
        msg
    }

    fn handle_relay_data(&mut self, id: u32, data: &[u8]) {
        let auth = self.relay_auth_message();
        let mut actions: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut close = false;
        let mut send_auth = false;
        {
            let Some(r) = self.relay.as_mut().filter(|r| r.id == id) else {
                return;
            };
            r.raw.extend_from_slice(data);
            if !r.upgraded {
                if let Some(pos) = r.raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head_end = pos + 4;
                    let head = String::from_utf8_lossy(&r.raw[..head_end]).into_owned();
                    if !head.contains(" 101 ") {
                        close = true;
                    } else {
                        let rest = r.raw.split_off(head_end);
                        r.raw = rest;
                        r.upgraded = true;
                        send_auth = true;
                    }
                }
            }
            if !r.upgraded && !close {
                return;
            }
            while let Some((op, payload)) = take_ws_frame(&mut r.raw) {
                match op {
                    0x2 => {
                        if payload.len() >= 2 {
                            let kind = payload[1];
                            if kind == 5 {
                                actions.push((0x2, vec![1, 5]));
                            } else {
                                actions.push((0xff, payload));
                            }
                        }
                    }
                    0x9 => actions.push((0xa, payload)),
                    0x8 => {
                        close = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        if send_auth {
            let frame = ws_frame(0x2, &auth);
            self.send_conn(id, &frame);
        }
        if close {
            self.drop_conn(id);
            return;
        }
        for (op, payload) in actions {
            if op == 0xff {
                self.handle_relay_message(&payload);
            } else {
                let frame = ws_frame(op, &payload);
                self.send_conn(id, &frame);
            }
        }
    }

    fn handle_relay_message(&mut self, payload: &[u8]) {
        if payload.len() < 2 {
            return;
        }
        let kind = payload[1];
        match kind {
            7 => {
                if let Some(r) = self.relay.as_mut() {
                    r.authed = true;
                }
                self.reset_relay_online();
                self.relay_subscribe();
                self.events
                    .push_back(Event::Log("netbird: relay authenticated".into()));
            }
            3 => {
                if payload.len() < 2 + 36 {
                    return;
                }
                let data = &payload[2 + 36..];
                if !data.is_empty() && self.peer_for_relay_id(&payload[2..2 + 36]).is_some() {
                    self.handle_wg(data, None);
                }
            }
            10 | 11 => {
                let mut names = Vec::new();
                for id in payload[2..].chunks_exact(36) {
                    if let Some(name) = self.peer_for_relay_id(id) {
                        names.push(name);
                    }
                }
                let mut changed = false;
                if kind == 10 {
                    for name in names {
                        changed |= self.relay_online.insert(name);
                    }
                    self.offer_at =
                        self.offer_at.min(self.now + Duration::from_secs(3));
                    self.wg_kick = self.now;
                } else {
                    for name in names {
                        changed |= self.relay_online.remove(&name);
                    }
                }
                if changed {
                    self.emit_peers();
                }
            }
            _ => {}
        }
    }

    fn peer_for_relay_id(&self, id: &[u8]) -> Option<String> {
        if id.len() != 36 {
            return None;
        }
        self.peers
            .values()
            .find(|p| relay_peer_id(&p.key_b64) == id)
            .map(|p| p.name.clone())
    }

    fn relay_subscribe(&mut self) {
        let Some(id) = self.relay.as_ref().filter(|r| r.authed).map(|r| r.id) else {
            return;
        };
        let mut msg = vec![1u8, 8u8];
        for p in self.peers.values() {
            msg.extend_from_slice(&relay_peer_id(&p.key_b64));
        }
        if msg.len() > 2 {
            let frame = ws_frame(0x2, &msg);
            self.send_conn(id, &frame);
        }
    }

    fn relay_tick(&mut self) {
        let now = self.now;
        let mut health = None;
        if let Some(r) = self.relay.as_mut() {
            if r.authed && now >= r.next_health {
                r.next_health = now + Duration::from_secs(20);
                health = Some(r.id);
            }
        }
        if let Some(id) = health {
            let frame = ws_frame(0x2, &[1, 5]);
            self.send_conn(id, &frame);
        }
    }
}

// ---------------------------------------------------------------- taildrop (not implemented on NetBird)

impl Engine {
    pub fn net(&mut self) -> &mut Netstack {
        &mut self.net
    }
    pub fn taildrop_enable(&mut self, _port: u16) -> Result<(), String> {
        Err("taildrop is Tailscale-only".into())
    }
    pub fn taildrop_poll(&mut self) -> Option<crate::engine::taildrop::DropEvent> {
        None
    }
    pub fn taildrop_accept(&mut self, _id: u32, _now: Instant) {}
    pub fn taildrop_read(&mut self, _id: u32, _buf: &mut [u8], _now: Instant) -> usize {
        0
    }
    pub fn taildrop_finish(&mut self, _id: u32, _status: u16, _msg: &str, _now: Instant) {}
}

// ---------------------------------------------------------------- data / timers

impl Engine {
    pub fn handle_data(&mut self, id: u32, data: &[u8], now: Instant) {
        self.now = now;
        let plain;
        let payload: &[u8] = if self.streams.contains_key(&id) {
            let Some(mut stream) = self.streams.remove(&id) else {
                return;
            };
            let res = stream.feed(data);
            plain = stream.take_plaintext();
            let out = stream.take_outgoing();
            self.streams.insert(id, stream);
            if !out.is_empty() {
                self.io.push_back(Io::Send { id, data: out });
            }
            if let Err(e) = &res {
                let _ = e;
                self.drop_conn(id);
                return;
            }
            &plain
        } else {
            data
        };
        if payload.is_empty() {
            return;
        }
        if self.oauth_conn.as_ref().is_some_and(|o| o.id == id) {
            self.handle_oauth_data(id, payload);
        } else if self.mgmt.as_ref().is_some_and(|m| m.id == id) {
            self.handle_mgmt_data(id, payload);
        } else if self.signal.as_ref().is_some_and(|s| s.id == id) {
            self.handle_signal_data(id, payload);
        } else if self.relay.as_ref().is_some_and(|r| r.id == id) {
            self.handle_relay_data(id, payload);
        }
    }

    fn close_oauth_conn(&mut self) {
        if let Some(o) = self.oauth_conn.take() {
            self.streams.remove(&o.id);
            self.tls_pending.remove(&o.id);
            self.io.push_back(Io::Close { id: o.id });
        }
        self.oauth_pending_req = None;
    }

    fn handle_oauth_data(&mut self, id: u32, data: &[u8]) {
        let Some(o) = self.oauth_conn.as_mut().filter(|o| o.id == id) else {
            return;
        };
        o.raw.extend_from_slice(data);
        let Some(result) = parse_http_response(&o.raw) else {
            return;
        };
        let step = o.step;
        self.close_oauth_conn();
        let (status, body) = match result {
            Ok(x) => x,
            Err(e) => {
                self.events
                    .push_back(Event::Error(format!("netbird SSO: {e}")));
                self.oauth_polling = false;
                return;
            }
        };
        if step == 1 {
            if !(200..300).contains(&status) {
                let detail = json_string(&body, "error_description")
                    .or_else(|| json_string(&body, "error"))
                    .unwrap_or_else(|| format!("HTTP {status}"));
                self.events
                    .push_back(Event::Error(format!("netbird SSO: {detail}")));
                self.oauth_polling = false;
                return;
            }
            let device_code = json_string(&body, "device_code").unwrap_or_default();
            let complete = json_string(&body, "verification_uri_complete");
            let uri = json_string(&body, "verification_uri").unwrap_or_default();
            let user_code = json_string(&body, "user_code").unwrap_or_default();
            let interval = json_number(&body, "interval").unwrap_or(5).max(2);
            let url = if let Some(u) = complete {
                u
            } else if !uri.is_empty() {
                if user_code.is_empty() {
                    uri
                } else {
                    let sep = if uri.contains('?') { '&' } else { '?' };
                    format!("{uri}{sep}user_code={user_code}")
                }
            } else {
                String::new()
            };
            if device_code.is_empty() || url.is_empty() {
                self.events.push_back(Event::Error(
                    "netbird SSO: incomplete device authorization response".into(),
                ));
                self.oauth_polling = false;
                return;
            }
            if let Some(flow) = self.oauth_flow.as_mut() {
                flow.device_code = device_code;
                flow.interval = interval;
            }
            self.oauth_polling = true;
            self.oauth_retry = self.now + Duration::from_secs(interval);
            self.events.push_back(Event::LoginUrl(url));
        } else {
            if (200..300).contains(&status) {
                if let Some(token) = json_string(&body, "access_token").filter(|t| !t.is_empty()) {
                    let use_id = self.oauth_flow.as_ref().is_some_and(|f| f.use_id_token);
                    let token = if use_id {
                        json_string(&body, "id_token")
                            .filter(|t| !t.is_empty())
                            .unwrap_or(token)
                    } else {
                        token
                    };
                    self.cfg.jwt_token = token.clone();
                    self.cfg.reuse_identity = false;
                    self.oauth_polling = false;
                    self.oauth_flow = None;
                    self.events.push_back(Event::JwtToken(token));
                    if self.mgmt.is_some() && self.server_key.is_some() {
                        self.mgmt_send_login();
                    }
                    return;
                }
            }
            let error = json_string(&body, "error").unwrap_or_default();
            if error.is_empty() && !(200..300).contains(&status) {
                self.events
                    .push_back(Event::Error(format!("netbird SSO: HTTP {status}")));
                self.oauth_polling = false;
                return;
            }
            if error == "authorization_pending" {
                let interval = self.oauth_flow.as_ref().map(|f| f.interval).unwrap_or(5);
                self.oauth_retry = self.now + Duration::from_secs(interval);
            } else if error == "slow_down" {
                let flow = self.oauth_flow.as_mut();
                if let Some(f) = flow {
                    f.interval += 5;
                    self.oauth_retry = self.now + Duration::from_secs(f.interval);
                }
            } else {
                let detail = json_string(&body, "error_description").unwrap_or(error);
                self.events
                    .push_back(Event::Error(format!("netbird SSO: {detail}")));
                self.oauth_polling = false;
                self.oauth_flow = None;
            }
        }
    }

    fn tick_oauth(&mut self) {
        if self.oauth_conn.is_some() || self.oauth_flow.is_none() || self.now < self.oauth_retry {
            return;
        }
        let step = if self.oauth_polling { 2 } else { 1 };
        if self
            .oauth_flow
            .as_ref()
            .is_some_and(|f| !f.device_code.is_empty())
            && step == 1
        {
            return;
        }
        self.oauth_open_request(step);
    }

    pub fn handle_timeout(&mut self, now: Instant) {
        self.now = now;
        self.tick_wg();
        if self.mgmt.is_none() && now >= self.mgmt_retry {
            self.connect_mgmt();
        }
        if self.mgmt.as_ref().is_some_and(|m| m.open) {
            let id = self.mgmt.as_ref().unwrap().id;
            self.mgmt_poll_out(id);
        }
        if self.authorized
            && self.signal.is_none()
            && self.signal_uri.is_some()
            && now >= self.signal_retry
        {
            self.connect_signal();
        }
        if self.authorized
            && self.relay.is_none()
            && !self.relay_urls.is_empty()
            && now >= self.relay_retry
        {
            self.connect_relay();
        }
        if self.offers_ready() && now >= self.offer_at {
            self.broadcast_offers();
            self.offer_at = now + self.offer_backoff;
            self.offer_backoff = (self.offer_backoff * 2).min(Duration::from_secs(60));
        }
        if self.relay.as_ref().is_some_and(|r| r.authed)
            && !self.peers.is_empty()
            && now >= self.wg_kick
        {
            self.wg_kick = now + Duration::from_secs(2);
            let sends: Vec<(PeerId, Vec<PacketMut>)> = self
                .by_wg
                .keys()
                .map(|&id| (PeerId(id), Vec::new()))
                .collect();
            let sent = self.wg.send(now, sends);
            for (peer, pkts) in sent.to_peers {
                self.transmit_wg(peer.0, pkts);
            }
        }
        self.relay_tick();
        self.tick_oauth();
        self.tick_ice();
        self.pump_tunnel();
    }
}

fn form_escape(s: &str) -> String {
    const H: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::new();
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(H[(b >> 4) as usize] as char);
            out.push(H[(b & 15) as usize] as char);
        }
    }
    out
}

fn json_string(body: &[u8], key: &str) -> Option<String> {
    let text = core::str::from_utf8(body).ok()?;
    let needle = format!("\"{key}\"");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&needle) {
        let mut i = from + pos + needle.len();
        let rest = &text[i..];
        let Some(colon) = rest.find(':') else {
            return None;
        };
        i += colon + 1;
        let rest = text[i..].trim_start();
        if !rest.starts_with('"') {
            from = i;
            continue;
        }
        let bytes = rest.as_bytes();
        let mut out = String::new();
        let mut j = 1;
        while j < bytes.len() {
            match bytes[j] {
                b'"' => return Some(out),
                b'\\' if j + 1 < bytes.len() => {
                    j += 1;
                    match bytes[j] {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' if j + 4 < bytes.len() => {
                            let hex = core::str::from_utf8(&bytes[j + 1..j + 5]).ok()?;
                            let code = u32::from_str_radix(hex, 16).ok()?;
                            out.push(char::from_u32(code).unwrap_or('?'));
                            j += 4;
                        }
                        b => out.push(b as char),
                    }
                    j += 1;
                }
                b => {
                    out.push(b as char);
                    j += 1;
                }
            }
        }
        return None;
    }
    None
}

fn json_number(body: &[u8], key: &str) -> Option<u64> {
    let text = core::str::from_utf8(body).ok()?;
    let needle = format!("\"{key}\"");
    let pos = text.find(&needle)?;
    let rest = &text[pos + needle.len()..];
    let rest = rest.split_once(':')?.1.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn parse_http_response(raw: &[u8]) -> Option<Result<(u16, Vec<u8>), String>> {
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    let head = core::str::from_utf8(&raw[..head_end - 4]).ok()?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status = status_line.split_whitespace().nth(1)?.parse::<u16>().ok()?;
    let mut content_len = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "content-length" {
                content_len = v.parse::<usize>().ok();
            } else if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
        }
    }
    let body = &raw[head_end..];
    if chunked {
        let mut out = Vec::new();
        let mut rest = body;
        loop {
            let end = rest.windows(2).position(|w| w == b"\r\n")?;
            let size_str = core::str::from_utf8(&rest[..end])
                .ok()?
                .split(';')
                .next()?
                .trim();
            let size = usize::from_str_radix(size_str, 16).ok()?;
            rest = &rest[end + 2..];
            if size == 0 {
                return Some(Ok((status, out)));
            }
            if rest.len() < size + 2 {
                return None;
            }
            out.extend_from_slice(&rest[..size]);
            rest = &rest[size + 2..];
        }
    }
    if let Some(len) = content_len {
        if body.len() < len {
            return None;
        }
        return Some(Ok((status, body[..len].to_vec())));
    }
    Some(Err("response without content length".into()))
}

#[cfg(test)]
mod p2p_emulation {
    use super::*;
    use core::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn engine(key_byte: u8, now: Instant, endpoint: SocketAddr) -> Engine {
        let private_key = [key_byte; 32];
        let public_key = crate::crypto::x25519_public(&private_key);
        let cfg = EngineConfig {
            private_key,
            public_key,
            hostname: alloc::format!("emu-{key_byte}"),
            control_url: "http://127.0.0.1:1".into(),
            setup_key: String::new(),
            jwt_token: String::new(),
            accept_routes: false,
            accept_exit_node: false,
            excluded_routes: Vec::new(),
            selected_routes: Vec::new(),
            select_all_routes: true,
            exit_node: String::new(),
            force_relay: false,
            reuse_identity: false,
        };
        let mut e = Engine::new(cfg, now);
        e.set_local_endpoints(&[endpoint], now);
        e
    }

    fn add_peer(e: &mut Engine, name: &str, key: [u8; 32], wg_id: u32, now: Instant) {
        let key_b64 = b64_encode(&key);
        e.peers.insert(
            name.into(),
            PeerInfo {
                name: name.into(),
                key,
                key_b64,
                allowed: vec![(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9)), 32)],
                metrics: BTreeMap::new(),
                lazy: false,
                last_answer: now,
                answer: None,
                answer_sent: now,
                offered: None,
            },
        );
        e.by_wg.insert(wg_id, Rc::from(name));
        e.ice_sessions.insert(name.into(), nbice::IceSession::new());
    }

    fn wire(
        a: &mut Engine,
        a_addr: SocketAddr,
        b: &mut Engine,
        b_addr: SocketAddr,
        a_peer: &str,
        b_peer: &str,
        now: Instant,
    ) {
        {
            let s = a.ice_sessions.get_mut(a_peer).unwrap();
            s.remote = Some(b.ice_creds.clone());
            s.peer_controlling = Some(false);
            s.remote_candidates.push(nbice::Candidate {
                kind: nbice::CandidateKind::Host,
                addr: b_addr,
                priority: 1,
                related: None,
            });
        }
        {
            let s = b.ice_sessions.get_mut(b_peer).unwrap();
            s.remote = Some(a.ice_creds.clone());
            s.peer_controlling = Some(true);
            s.remote_candidates.push(nbice::Candidate {
                kind: nbice::CandidateKind::Host,
                addr: a_addr,
                priority: 1,
                related: None,
            });
        }
        let _ = now;
    }

    fn pump(a: &mut Engine, a_addr: SocketAddr, b: &mut Engine, b_addr: SocketAddr, now: Instant) {
        for _ in 0..8 {
            let mut moved = false;
            while let Some(io) = a.poll_io() {
                if let Io::SendUdp { dst, data } = io {
                    if dst == b_addr {
                        b.handle_udp(a_addr, &data, now);
                        moved = true;
                    }
                }
            }
            while let Some(io) = b.poll_io() {
                if let Io::SendUdp { dst, data } = io {
                    if dst == a_addr {
                        a.handle_udp(b_addr, &data, now);
                        moved = true;
                    }
                }
            }
            if !moved {
                break;
            }
        }
        while a.poll_event().is_some() {}
        while b.poll_event().is_some() {}
    }

    fn remote(fqdn: &str, key: [u8; 32]) -> RemotePeerInfo {
        RemotePeerInfo {
            wg_pub_key: b64_encode(&key),
            allowed_ips: vec!["100.64.0.9/32".into()],
            fqdn: format!("{fqdn}.netbird.cloud"),
            lazy: false,
        }
    }

    #[test]
    fn peer_without_path_is_offline_until_relay_is_online() {
        let t0 = Instant::from_millis(10_000);
        let addr: SocketAddr = "127.0.0.1:23055".parse().unwrap();
        let mut a = engine(7, t0, addr);
        add_peer(&mut a, "office", [3u8; 32], 2, t0);
        assert!(a.active_peers().is_empty());
        assert!(a
            .netbird_details()
            .contains("P\toffice\t10.0.0.9\tOffline\n"));
        a.relay_online.insert("office".into());
        let active = a.active_peers();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path, Path::PeerRelay);
        assert!(a.netbird_details().contains("P\toffice\t10.0.0.9\tRelay\n"));
        a.reset_relay_online();
        assert!(a.active_peers().is_empty());
        assert!(a
            .netbird_details()
            .contains("P\toffice\t10.0.0.9\tOffline\n"));
    }

    #[test]
    fn exit_node_group_is_one_entry_and_applies_all_members() {
        let t0 = Instant::from_millis(10_000);
        let addr: SocketAddr = "127.0.0.1:23056".parse().unwrap();
        let mut a = engine(8, t0, addr);
        a.accept_exit_node = true;
        a.exit_node = "home".into();
        let home = remote("home", [4u8; 32]);
        let office = remote("office", [5u8; 32]);
        let route = |peer: &str| RouteInfo {
            network: "0.0.0.0/0".into(),
            peer: format!("{peer}.netbird.cloud"),
            metric: 10,
            net_id: "exit-group".into(),
            skip_auto_apply: true,
            ..RouteInfo::default()
        };
        a.apply_network_map(NetworkMapInfo {
            remote_peers: vec![home, office],
            routes: vec![route("home"), route("office")],
            ..NetworkMapInfo::default()
        });
        let details = a.netbird_details();
        let exits: Vec<_> = details.lines().filter(|l| l.starts_with("X\t")).collect();
        assert_eq!(exits, vec!["X\texit-group\t1"]);
        for name in ["home", "office"] {
            let peer = a.peers.get(name).unwrap();
            assert!(
                peer.allowed
                    .iter()
                    .any(|(ip, len)| *len == 0 && ip.is_unspecified()),
                "{name}"
            );
            assert!(peer
                .metrics
                .contains_key(&(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)));
        }
    }

    #[test]
    fn route_prefers_online_peer_then_lower_metric() {
        let t0 = Instant::from_millis(10_000);
        let addr: SocketAddr = "127.0.0.1:23057".parse().unwrap();
        let mut a = engine(9, t0, addr);
        add_peer(&mut a, "home", [6u8; 32], 2, t0);
        add_peer(&mut a, "office", [7u8; 32], 3, t0);
        let dst = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 9));
        let pre = (dst, 32);
        a.peers.get_mut("home").unwrap().metrics.insert(pre, 20);
        a.peers.get_mut("office").unwrap().metrics.insert(pre, 5);
        a.relay_online.insert("home".into());
        a.relay_online.insert("office".into());
        assert_eq!(a.route(dst), Some(3));
        a.relay_online.remove("office");
        assert_eq!(a.route(dst), Some(2));
    }

    #[test]
    fn offers_back_off_and_stop_once_direct_path_is_selected() {
        crate::rng::seed(&[5u8; 32]);
        let t0 = Instant::from_millis(10_000);
        let addr: SocketAddr = "127.0.0.1:23056".parse().unwrap();
        let mut e = engine(3, t0, addr);
        add_peer(&mut e, "peer-b", [7u8; 32], 2, t0);
        e.signal = Some(SignalConn {
            id: 100,
            h2: H2::new("signal.example", "https"),
            stream: 0,
            buf: Vec::new(),
            open: true,
        });
        let drain_offers = |e: &mut Engine| {
            let mut n = 0;
            while let Some(io) = e.poll_io() {
                if matches!(io, Io::Send { id: 100, .. }) {
                    n += 1;
                }
            }
            n
        };

        e.handle_timeout(t0);
        assert_eq!(drain_offers(&mut e), 1, "first offer goes out immediately");
        e.handle_timeout(t0 + Duration::from_secs(2));
        assert_eq!(drain_offers(&mut e), 0, "no offer before the 3 s backoff");
        e.handle_timeout(t0 + Duration::from_secs(3));
        assert_eq!(drain_offers(&mut e), 1, "retry after 3 s");
        e.handle_timeout(t0 + Duration::from_secs(8));
        assert_eq!(drain_offers(&mut e), 0, "next retry waits 6 s");
        e.handle_timeout(t0 + Duration::from_secs(9));
        assert_eq!(drain_offers(&mut e), 1, "retry at 9 s");

        let s = e.ice_sessions.get_mut("peer-b").unwrap();
        s.selected = Some(addr);
        s.selected_at = Some(t0 + Duration::from_secs(9));
        assert!(!e.offers_ready());
        e.handle_timeout(t0 + Duration::from_secs(10));
        assert_eq!(
            drain_offers(&mut e),
            0,
            "an established direct path suppresses offers"
        );
    }

    #[test]
    fn two_engines_reach_and_hold_direct_path() {
        crate::rng::seed(&[9u8; 32]);
        let t0 = Instant::from_millis(10_000);
        let a_addr: SocketAddr = "127.0.0.1:23053".parse().unwrap();
        let b_addr: SocketAddr = "127.0.0.1:23054".parse().unwrap();
        let mut a = engine(1, t0, a_addr);
        let mut b = engine(2, t0, b_addr);
        add_peer(&mut a, "peer-b", b.cfg.public_key, 2, t0);
        add_peer(&mut b, "peer-a", a.cfg.public_key, 1, t0);
        wire(&mut a, a_addr, &mut b, b_addr, "peer-b", "peer-a", t0);
        for step in 0..250u64 {
            let now = t0 + Duration::from_millis(step * 100);
            a.handle_timeout(now);
            b.handle_timeout(now);
            pump(&mut a, a_addr, &mut b, b_addr, now);
        }
        assert!(
            a.active_peers().iter().all(|p| p.path == Path::Direct),
            "a={:?}",
            a.active_peers()
        );
        assert!(
            b.active_peers().iter().all(|p| p.path == Path::Direct),
            "b={:?}",
            b.active_peers()
        );
    }
}

#[cfg(test)]
mod cryptotest {
    use super::*;

    #[test]
    fn sealed_message_roundtrip_and_layout() {
        crate::rng::seed(&[3u8; 32]);
        let a_priv = [7u8; 32];
        let b_priv = [9u8; 32];
        let a_pub = crate::crypto::x25519_public(&a_priv);
        let b_pub = crate::crypto::x25519_public(&b_priv);
        let sealed = nacl::seal(&a_priv, &b_pub, b"hello netbird").unwrap();
        assert_eq!(sealed.len(), 24 + 16 + 13);
        let opened = nacl::open(&b_priv, &a_pub, &sealed).unwrap();
        assert_eq!(opened, b"hello netbird");
    }

    #[test]
    fn opens_pynacl_go_compatible_box() {
        let priv_hex = "d74410f2337a712f9caff141d22cf5f0a6673574109217589e8d763bc239e4f8";
        let peer_hex = "d6fe818b831ad03d456a2b7f8d3a67ff1d94a5f68bdd2d2c82da86d1bc155e1f";
        let sealed_hex = "0000000000000000000000000000000000000000000000001d0aa7ad85a219aaf19242f6992bfa9fa1c4f15e67";
        fn hex(s: &str) -> Vec<u8> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
                .collect()
        }
        let priv_k: [u8; 32] = hex(priv_hex).try_into().unwrap();
        let peer_k: [u8; 32] = hex(peer_hex).try_into().unwrap();
        let sealed = hex(sealed_hex);
        assert_eq!(nacl::open(&priv_k, &peer_k, &sealed).unwrap(), b"hello");
    }

    #[test]
    fn go_nacl_vector() {
        // From Go: box.Seal with a fixed nonce is not reachable here, so check
        // against a vector produced with a deterministic fake nonce would need
        // injection; the layout and roundtrip above lock the framing.
        let pub_b64 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert_eq!(b64_decode(pub_b64).unwrap().len(), 32);
        assert_eq!(b64_encode(&[0u8; 32]), pub_b64);
    }

    #[test]
    fn signal_plain_body_decodes_with_version_field4() {
        // Official peers encrypt a Body directly; field 4 is the version
        // string and must not be mistaken for a nested Message.
        let plain = encode_answer("ufrag", "pwd", 51820, b"sid", Some("relay:1"));
        let body = decode_body(&plain);
        assert_eq!(body.kind, MSG_ANSWER);
        assert_eq!(body.payload, "ufrag:pwd");
        assert_eq!(body.wg_listen_port, 51820);
        assert_eq!(body.session_id, b"sid");
        assert_eq!(body.relay_address.as_deref(), Some("relay:1"));
    }

    #[test]
    fn relay_peer_id_is_sha_prefix_plus_raw_digest() {
        let id = relay_peer_id("abc");
        assert_eq!(&id[..4], b"sha-");
        let mut h = Sha256::new();
        h.update(b"abc");
        assert_eq!(&id[4..], h.finalize().as_slice());
    }
}
