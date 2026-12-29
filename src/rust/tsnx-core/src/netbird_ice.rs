//! Minimal sans-IO STUN/ICE for NetBird direct paths.
use crate::rng;
use crate::time::Instant;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const BINDING_REQUEST: u16 = 0x0001;
pub const BINDING_SUCCESS: u16 = 0x0101;
const MAGIC: u32 = 0x2112A442;
const FP_XOR: u32 = 0x5354554e;
const MI: u16 = 0x0008;
const FP: u16 = 0x8028;
const USER: u16 = 0x0006;
const PRIORITY: u16 = 0x0024;
const CONTROLLING: u16 = 0x802a;
const CONTROLLED: u16 = 0x8029;
const XOR_MAPPED: u16 = 0x0020;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub ufrag: String,
    pub pwd: String,
}

pub fn random_creds() -> Credentials {
    const A: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut u = [0u8; 16];
    let mut p = [0u8; 32];
    rng::fill(&mut u);
    rng::fill(&mut p);
    Credentials {
        ufrag: u.iter().map(|x| A[*x as usize % A.len()] as char).collect(),
        pwd: p.iter().map(|x| A[*x as usize % A.len()] as char).collect(),
    }
}
impl Credentials {
    pub fn parse(s: &str) -> Option<Self> {
        let (u, p) = s.split_once(':')?;
        if u.is_empty() || p.is_empty() {
            return None;
        }
        Some(Self {
            ufrag: u.to_string(),
            pwd: p.to_string(),
        })
    }
}

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for ch in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, b) in ch.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}
fn hmac(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..20].copy_from_slice(&sha1(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    inner.extend(k.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(data);
    let ih = sha1(&inner);
    let mut outer = Vec::with_capacity(84);
    outer.extend(k.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&ih);
    sha1(&outer)
}
fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB88320
            } else {
                c >> 1
            };
        }
    }
    !c
}
fn attr(out: &mut Vec<u8>, typ: u16, val: &[u8]) {
    out.extend_from_slice(&typ.to_be_bytes());
    out.extend_from_slice(&(val.len() as u16).to_be_bytes());
    out.extend_from_slice(val);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
fn patch_len(m: &mut [u8], n: usize) {
    m[2..4].copy_from_slice(&(n as u16).to_be_bytes());
}
fn add_mi_fp(mut m: Vec<u8>, pwd: &str) -> Vec<u8> {
    let hlen = m.len();
    patch_len(&mut m, hlen - 20 + 24);
    let tag = hmac(pwd.as_bytes(), &m);
    m.extend_from_slice(&MI.to_be_bytes());
    m.extend_from_slice(&20u16.to_be_bytes());
    m.extend_from_slice(&tag);
    let fp = m.len();
    patch_len(&mut m, fp - 20 + 8);
    let c = crc32(&m) ^ FP_XOR;
    m.extend_from_slice(&FP.to_be_bytes());
    m.extend_from_slice(&4u16.to_be_bytes());
    m.extend_from_slice(&c.to_be_bytes());
    let total = m.len() - 20;
    patch_len(&mut m, total);
    m
}
fn header(typ: u16, tx: [u8; 12]) -> Vec<u8> {
    let mut v = Vec::with_capacity(64);
    v.extend_from_slice(&typ.to_be_bytes());
    v.extend_from_slice(&0u16.to_be_bytes());
    v.extend_from_slice(&MAGIC.to_be_bytes());
    v.extend_from_slice(&tx);
    v
}
fn encode_xor(addr: SocketAddr) -> Vec<u8> {
    let mut v = Vec::new();
    if let IpAddr::V4(ip) = addr.ip() {
        v.push(0);
        v.push(1);
        v.extend_from_slice(&(addr.port() ^ (MAGIC >> 16) as u16).to_be_bytes());
        let n = u32::from_be_bytes(ip.octets()) ^ MAGIC;
        v.extend_from_slice(&n.to_be_bytes());
    }
    v
}
fn decode_xor(v: &[u8]) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    if v[1] == 1 {
        let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
        let ip = u32::from_be_bytes([v[4], v[5], v[6], v[7]]) ^ MAGIC;
        return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port));
    }
    None
}

pub struct StunMessage {
    pub typ: u16,
    pub tx: [u8; 12],
    pub username: Option<String>,
    pub mapped: Option<SocketAddr>,
    pub is_controlling: Option<bool>,
}

impl StunMessage {
    pub fn is_stun(d: &[u8]) -> bool {
        d.len() >= 20 && d[0] & 0xc0 == 0 && d[4..8] == MAGIC.to_be_bytes()
    }
    pub fn parse(d: &[u8]) -> Option<Self> {
        if !Self::is_stun(d) {
            return None;
        }
        let typ = u16::from_be_bytes([d[0], d[1]]);
        let len = u16::from_be_bytes([d[2], d[3]]) as usize;
        let end = (20 + len).min(d.len());
        let mut m = StunMessage {
            typ,
            tx: d[8..20].try_into().ok()?,
            username: None,
            mapped: None,
            is_controlling: None,
        };
        let mut off = 20;
        while off + 4 <= end {
            let t = u16::from_be_bytes([d[off], d[off + 1]]);
            let l = u16::from_be_bytes([d[off + 2], d[off + 3]]) as usize;
            if off + 4 + l > end {
                break;
            }
            let v = &d[off + 4..off + 4 + l];
            match t {
                USER => m.username = Some(String::from_utf8_lossy(v).into_owned()),
                XOR_MAPPED => m.mapped = decode_xor(v),
                0x0012 if v.len() >= 8 && v[1] == 1 => {
                    m.mapped = Some(SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(v[4], v[5], v[6], v[7])),
                        u16::from_be_bytes([v[2], v[3]]),
                    ))
                }
                CONTROLLING => m.is_controlling = Some(true),
                CONTROLLED => m.is_controlling = Some(false),
                _ => {}
            }
            off += 4 + ((l + 3) & !3);
        }
        Some(m)
    }
    pub fn check_integrity(&self, raw: &[u8], pwd: &str) -> bool {
        let mut off = 20;
        let len = u16::from_be_bytes([raw[2], raw[3]]) as usize;
        let end = (20 + len).min(raw.len());
        while off + 4 <= end {
            let t = u16::from_be_bytes([raw[off], raw[off + 1]]);
            let l = u16::from_be_bytes([raw[off + 2], raw[off + 3]]) as usize;
            if t == MI {
                if l != 20 || off + 24 > raw.len() {
                    return false;
                }
                let mut prefix = raw[..off].to_vec();
                let pl = prefix.len() - 20 + 24;
                patch_len(&mut prefix, pl);
                return hmac(pwd.as_bytes(), &prefix) == raw[off + 4..off + 24];
            }
            off += 4 + ((l + 3) & !3);
        }
        false
    }
}

pub fn binding_request(
    local: &Credentials,
    remote: &Credentials,
    tx: [u8; 12],
    controlling: bool,
    priority: u32,
) -> Vec<u8> {
    let mut m = header(BINDING_REQUEST, tx);
    // ICE USERNAME is receiver_ufrag:sender_ufrag (RFC 8445); the peer
    // asserts its own ufrag first, then ours.
    attr(
        &mut m,
        USER,
        format!("{}:{}", remote.ufrag, local.ufrag).as_bytes(),
    );
    if controlling {
        attr(&mut m, CONTROLLING, &0u64.to_be_bytes());
    } else {
        attr(&mut m, CONTROLLED, &0u64.to_be_bytes());
    }
    attr(&mut m, PRIORITY, &priority.to_be_bytes());
    if controlling {
        // Controlled peers only nominate the pair when a check carries USE-CANDIDATE.
        attr(&mut m, 0x0025, &[]);
    }
    add_mi_fp(m, &remote.pwd)
}
pub fn binding_success(tx: [u8; 12], mapped: SocketAddr, pwd: &str) -> Vec<u8> {
    let mut m = header(BINDING_SUCCESS, tx);
    attr(&mut m, XOR_MAPPED, &encode_xor(mapped));
    add_mi_fp(m, pwd)
}
pub fn srflx_request(tx: [u8; 12]) -> Vec<u8> {
    header(BINDING_REQUEST, tx)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CandidateKind {
    Host,
    ServerReflexive,
    PeerReflexive,
    Relay,
}
#[derive(Clone, Debug)]
pub struct Candidate {
    pub kind: CandidateKind,
    pub addr: SocketAddr,
    pub priority: u32,
    /// For srflx candidates: the local host address/port behind the NAT.
    pub related: Option<SocketAddr>,
}
impl Candidate {
    pub fn parse(s: &str) -> Option<Self> {
        let p: Vec<&str> = s.split_whitespace().collect();
        if p.len() < 8 || p[6] != "typ" {
            return None;
        }
        let ip: IpAddr = p[4].parse().ok()?;
        let port: u16 = p[5].parse().ok()?;
        let prio: u32 = p.get(3).and_then(|x| x.parse().ok()).unwrap_or(1);
        let kind = match p[7] {
            "host" => CandidateKind::Host,
            "srflx" => CandidateKind::ServerReflexive,
            "prflx" => CandidateKind::PeerReflexive,
            "relay" => CandidateKind::Relay,
            _ => return None,
        };
        let mut raddr = None;
        let mut rport = None;
        for i in 8..p.len() {
            if p[i] == "raddr" {
                raddr = p.get(i + 1).and_then(|x| x.parse::<IpAddr>().ok());
            } else if p[i] == "rport" {
                rport = p.get(i + 1).and_then(|x| x.parse::<u16>().ok());
            }
        }
        let related = match (raddr, rport) {
            (Some(a), Some(r)) if r != 0 => Some(SocketAddr::new(a, r)),
            _ => None,
        };
        Some(Candidate {
            kind,
            addr: SocketAddr::new(ip, port),
            priority: prio,
            related,
        })
    }
    pub fn ice_string(&self, foundation: &str, local_ip: IpAddr, local_port: u16) -> String {
        let typ = match self.kind {
            CandidateKind::Host => "host",
            CandidateKind::ServerReflexive => "srflx",
            CandidateKind::PeerReflexive => "prflx",
            CandidateKind::Relay => "relay",
        };
        match self.kind {
            CandidateKind::ServerReflexive => format!(
                "candidate:{} 1 udp {} {} {} typ srflx raddr {} rport {}",
                foundation,
                self.priority,
                self.addr.ip(),
                self.addr.port(),
                local_ip,
                local_port
            ),
            _ => format!(
                "candidate:{} 1 udp {} {} {} typ {}",
                foundation,
                self.priority,
                self.addr.ip(),
                self.addr.port(),
                typ
            ),
        }
    }
}

#[derive(Clone)]
pub struct Pending {
    tx: [u8; 12],
    cand: Candidate,
    sent: Instant,
}

#[derive(Clone)]
pub struct IceSession {
    pub remote: Option<Credentials>,
    pub peer_controlling: Option<bool>,
    pub peer_port: Option<u16>,
    pub session_id: Vec<u8>,
    pub remote_candidates: Vec<Candidate>,
    pub pending: Vec<Pending>,
    pub selected: Option<SocketAddr>,
    pub selected_at: Option<Instant>,
}

impl IceSession {
    pub fn new() -> Self {
        Self {
            remote: None,
            peer_controlling: None,
            peer_port: None,
            session_id: Vec::new(),
            remote_candidates: Vec::new(),
            pending: Vec::new(),
            selected: None,
            selected_at: None,
        }
    }
    pub fn add_reflexive(&mut self, addr: SocketAddr) -> bool {
        if self.remote_candidates.iter().any(|c| c.addr == addr) {
            return false;
        }
        self.remote_candidates.insert(
            0,
            Candidate {
                kind: CandidateKind::PeerReflexive,
                addr,
                priority: 1,
                related: None,
            },
        );
        true
    }
    pub fn build_check(
        &mut self,
        local: &Credentials,
        local_port: u16,
        now: Instant,
        tx: [u8; 12],
    ) -> Option<(SocketAddr, Vec<u8>)> {
        let remote = self.remote.clone()?;
        self.pending
            .retain(|p| now.saturating_duration_since(p.sent) < core::time::Duration::from_secs(3));
        // spread checks among candidates
        let c = self
            .remote_candidates
            .iter()
            .find(|c| !self.pending.iter().any(|p| p.cand.addr == c.addr))?
            .clone();
        // The candidate address (including a NAT-mapped srflx port) is the wire
        // endpoint; `peer_port` is the WireGuard listen port and must not replace it.
        let dest = c.addr;
        // `peer_controlling` describes the remote peer; the local role is the opposite.
        let controlling = !self.peer_controlling.unwrap_or(true);
        let data = binding_request(local, &remote, tx, controlling, c.priority);
        self.pending.push(Pending {
            tx,
            cand: Candidate { addr: dest, ..c },
            sent: now,
        });
        Some((dest, data))
    }
    /// An authenticated Binding Request proves the direct path in both
    /// directions: our reply and our own checks to `from` use the same
    /// mapping. Refresh (or establish) the selection from it.
    pub fn on_request(&mut self, from: SocketAddr, now: Instant) -> bool {
        self.add_reflexive(from);
        match self.selected {
            Some(sel) if sel == from => {
                self.selected_at = Some(now);
                true
            }
            Some(_)
                if self.selected_at.is_some_and(|t| {
                    now.saturating_duration_since(t) < core::time::Duration::from_secs(10)
                }) =>
            {
                false
            }
            _ => {
                self.selected = Some(from);
                self.selected_at = Some(now);
                true
            }
        }
    }
    pub fn on_response(&mut self, msg: &StunMessage, now: Instant) -> Option<SocketAddr> {
        let idx = self.pending.iter().position(|p| p.tx == msg.tx)?;
        let check = self.pending.remove(idx);
        let addr = check.cand.addr;
        if let Some(sel) = self.selected {
            if sel == addr {
                self.selected_at = Some(now);
                return Some(addr);
            }
            if self
                .selected_at
                .map(|t| now.saturating_duration_since(t) < core::time::Duration::from_secs(10))
                .unwrap_or(false)
            {
                return None;
            }
        }
        self.selected = Some(addr);
        self.selected_at = Some(now);
        Some(addr)
    }
    /// Authenticated WireGuard data from `from` proves this direct address is
    /// alive even if ICE keepalive checks were missed. Returns true only when
    /// the selection changed (so callers need not publish on every packet).
    pub fn note_direct(&mut self, from: SocketAddr, now: Instant) -> bool {
        self.add_reflexive(from);
        let changed = self.selected != Some(from);
        self.selected = Some(from);
        self.selected_at = Some(now);
        changed
    }
    pub fn pending_contains(&self, tx: &[u8; 12]) -> bool {
        self.pending.iter().any(|p| p.tx == *tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stun_roundtrip_and_candidate() {
        let a = random_creds();
        let b = random_creds();
        let mut tx = [0u8; 12];
        tx[0] = 7;
        let req = binding_request(&a, &b, tx, true, 1234);
        let msg = StunMessage::parse(&req).unwrap();
        assert_eq!(msg.typ, BINDING_REQUEST);
        assert_eq!(
            msg.username.as_deref(),
            Some(format!("{}:{}", b.ufrag, a.ufrag).as_str())
        );
        assert_eq!(msg.is_controlling, Some(true));
        assert!(msg.check_integrity(&req, &b.pwd));
        assert!(!msg.check_integrity(&req, "wrong"));
        let from: SocketAddr = "192.0.2.10:5000".parse().unwrap();
        let resp = binding_success(tx, from, &b.pwd);
        let rm = StunMessage::parse(&resp).unwrap();
        assert_eq!(rm.typ, BINDING_SUCCESS);
        assert_eq!(rm.mapped, Some(from));
        assert!(rm.check_integrity(&resp, &b.pwd));
        let c =
            Candidate::parse("candidate:233 1 udp 2130706431 203.0.113.7 51820 typ host").unwrap();
        assert_eq!(c.kind, CandidateKind::Host);
        assert_eq!(c.addr.port(), 51820);
        let s = c.ice_string("233", IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 51820);
        assert_eq!(Candidate::parse(&s).unwrap().addr, c.addr);
        let r = Candidate::parse(
            "candidate:7 1 udp 1694498815 203.0.113.9 39929 typ srflx raddr 192.168.1.5 rport 51820",
        )
        .unwrap();
        assert_eq!(r.addr.port(), 39929);
        assert_eq!(r.related, Some("192.168.1.5:51820".parse().unwrap()));
    }

    #[test]
    fn incoming_request_refreshes_selection() {
        let mut s = IceSession::new();
        let a: SocketAddr = "203.0.113.5:51820".parse().unwrap();
        let t0 = Instant::from_millis(1_000);
        assert!(s.on_request(a, t0));
        assert_eq!(s.selected, Some(a));
        let t1 = t0 + core::time::Duration::from_secs(11);
        assert!(s.on_request(a, t1));
        assert_eq!(s.selected_at, Some(t1));
    }

    #[test]
    fn check_uses_candidate_port_and_local_controlling_role() {
        let local = random_creds();
        let remote = random_creds();
        let mut s = IceSession::new();
        s.remote = Some(remote.clone());
        s.peer_port = Some(57909);
        s.peer_controlling = Some(false);
        let srflx: SocketAddr = "189.195.202.82:59063".parse().unwrap();
        s.remote_candidates.push(Candidate {
            kind: CandidateKind::ServerReflexive,
            addr: srflx,
            priority: 1694498815,
            related: None,
        });
        let (dst, req) = s
            .build_check(&local, 5354, Instant::from_millis(0), [1; 12])
            .unwrap();
        assert_eq!(dst, srflx);
        let msg = StunMessage::parse(&req).unwrap();
        assert_eq!(msg.is_controlling, Some(true));
        assert!(msg.check_integrity(&req, &remote.pwd));
        let mut off = 20;
        let mut use_candidate = false;
        while off + 4 <= req.len() {
            let t = u16::from_be_bytes([req[off], req[off + 1]]);
            let l = u16::from_be_bytes([req[off + 2], req[off + 3]]) as usize;
            if t == 0x0025 && l == 0 {
                use_candidate = true;
            }
            off += 4 + ((l + 3) & !3);
        }
        assert!(use_candidate);
    }
}
