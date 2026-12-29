//! Software rasteriser for UI pages and golden-image tests.
//!
//! The console renders the page through ui.frag; this host mirror is enough to catch layout,
//! routing and text regressions without a Switch. Golden PNGs live in tests/golden.

extern crate std;

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use std::io::Write;

use crate::bridge::{Bridge, STORAGE_BYTES};
use crate::composer::Composer;
use crate::glyphs::Glyphs;
use crate::model::{Event, Op, item};
use crate::page::{
    BODY_OFFSET, IMAGES_OFFSET, ITEMS_OFFSET, MAX_IMAGES, MAX_ITEMS, MAX_SHAPES, MAX_TEXTS,
    SCREEN_HEIGHT, SCREEN_WIDTH, SHAPES_OFFSET, TEXTS_OFFSET,
};
use crate::png;
use crate::readout::NetbirdReadout;
use crate::settings::Capabilities;
use crate::store::{Files, Store};
use crate::text::Text;

const W: u32 = SCREEN_WIDTH;
const H: u32 = SCREEN_HEIGHT;
const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden");

struct MemFiles;

impl Files for MemFiles {
    fn read(&mut self, _name: &str, _buffer: &mut [u8]) -> Option<usize> {
        None
    }

    fn write(&mut self, _name: &str, _bytes: &[u8]) -> bool {
        true
    }
}

fn qr_matrix(size: u8, seed: u32) -> [u8; 3721] {
    let mut out = [0u8; 3721];
    let s = size as usize;
    if s == 0 || s * s > out.len() {
        return out;
    }
    for y in 0..s {
        for x in 0..s {
            let finder = |ox: usize, oy: usize| {
                let dx = x as isize - ox as isize;
                let dy = y as isize - oy as isize;
                if dx < 0 || dy < 0 || dx >= 7 || dy >= 7 {
                    return None;
                }
                let ring = dx == 0 || dx == 6 || dy == 0 || dy == 6;
                let core = (2..=4).contains(&dx) && (2..=4).contains(&dy);
                Some(ring || core)
            };
            let dark = finder(0, 0)
                .or_else(|| finder(s - 7, 0))
                .or_else(|| finder(0, s - 7))
                .unwrap_or_else(|| {
                    let timing = (x == 6 || y == 6) && x > 7 && y > 7 && x < s - 8 && y < s - 8;
                    if timing {
                        return (x + y) % 2 == 0;
                    }
                    let h = (x as u32)
                        .wrapping_mul(374761393)
                        .wrapping_add((y as u32).wrapping_mul(668265263))
                        .wrapping_add(seed.wrapping_mul(2246822519));
                    let h = (h ^ (h >> 13)).wrapping_mul(1274126177);
                    (h ^ (h >> 16)) & 1 == 1
                });
            out[y * s + x] = u8::from(dark);
        }
    }
    out
}

fn configured() -> NetbirdReadout {
    let mut nb = NetbirdReadout::default();
    nb.jwt_token_set = true;
    nb.enabled = true;
    nb.state = 2;
    nb.peer_count = 3;
    nb.self_ip = Text::of("100.101.102.103");
    nb.routes_info = Text::of(
        "10.20.0.0/16\t1\tgaming-pc\n192.168.50.0/24\t1\tgaming-pc\n172.16.8.0/24\t0\tlaptop\n10.99.0.0/24\t0\tnas",
    );
    nb.exits_info = Text::of("gaming-pc\t1\nnas\t0");
    nb.peers_info = Text::of(
        "gaming-pc\t100.101.102.104\tDirect\nlaptop\t100.101.102.105\tRelay\nnas\t100.101.102.106\tIdle",
    );
    nb
}

struct Harness {
    bridge: Bridge<MemFiles>,
    composer: Composer,
    page: Vec<u8>,
}

impl Harness {
    fn new() -> Self {
        let atlas = include_bytes!("../fonts/glyphs.bin");
        let mut backing = vec![0u8; STORAGE_BYTES];
        let storage: &mut [u8; STORAGE_BYTES] = backing.as_mut_slice().try_into().unwrap();
        let mut bridge = Bridge::new(
            storage,
            &[],
            Some(Store::new(MemFiles)),
            Capabilities::ALL,
            1,
        );
        bridge.reduce(&Event::Attached);
        bridge.reduce(&Event::Command {
            op: Op::X,
            item: 0,
            value: 0,
        });
        bridge.reduce(&Event::Command {
            op: Op::Focus,
            item: item::CATEGORY + 4,
            value: 0,
        });
        let glyphs = Glyphs::new(atlas).expect("glyph atlas");
        Self {
            bridge,
            composer: Composer::new(glyphs, 0),
            page: Vec::new(),
        }
    }

    fn cmd(&mut self, op: Op, item: u32, value: i32) {
        self.bridge.reduce(&Event::Command { op, item, value });
    }

    fn render(&mut self) -> Vec<u8> {
        let mut backing = vec![0u8; STORAGE_BYTES];
        let storage: &mut [u8; STORAGE_BYTES] = backing.as_mut_slice().try_into().unwrap();
        self.bridge.invalidate();
        self.bridge
            .publish(storage, &mut self.composer, 0)
            .expect("publish page");
        let range = self.bridge.shown_page();
        self.page = rasterise(&storage[range]);
        self.page.clone()
    }
}

fn word(page: &[u8], at: usize) -> u32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&page[at..at + 4]);
    u32::from_ne_bytes(bytes)
}

fn color_bytes(color: u32) -> (u8, u8, u8, u8) {
    (
        color as u8,
        (color >> 8) as u8,
        (color >> 16) as u8,
        (color >> 24) as u8,
    )
}

fn blend(dst: &mut [u8], color: u32, alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0) * ((color >> 24) as f32 / 255.0);
    if alpha <= 0.0 {
        return;
    }
    let (r, g, b, _) = color_bytes(color);
    let inv = 1.0 - alpha;
    dst[0] = (r as f32 * alpha + dst[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[1] = (g as f32 * alpha + dst[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[2] = (b as f32 * alpha + dst[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[3] = 255;
}

fn blend_rgba(dst: &mut [u8], r: u8, g: u8, b: u8, alpha: f32) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    let inv = 1.0 - alpha;
    dst[0] = (r as f32 * alpha + dst[0] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[1] = (g as f32 * alpha + dst[1] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[2] = (b as f32 * alpha + dst[2] as f32 * inv).round().clamp(0.0, 255.0) as u8;
    dst[3] = 255;
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn rounded_box(px: f32, py: f32, x: f32, y: f32, w: f32, h: f32, radius: f32) -> f32 {
    let half_w = w * 0.5;
    let half_h = h * 0.5;
    let r = radius.clamp(0.0, half_w.min(half_h));
    let qx = (px - (x + half_w)).abs() - (half_w - r);
    let qy = (py - (y + half_h)).abs() - (half_h - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

fn in_bounds(x: u32, y: u32) -> bool {
    x < W && y < H
}

fn rasterise(page: &[u8]) -> Vec<u8> {
    let background = word(page, 32);
    let (br, bg, bb, _) = color_bytes(background);
    let mut canvas = vec![0u8; (W * H * 4) as usize];
    for pixel in canvas.chunks_exact_mut(4) {
        pixel[0] = br;
        pixel[1] = bg;
        pixel[2] = bb;
        pixel[3] = 255;
    }

    let shapes = word(page, 44).min(MAX_SHAPES as u32) as usize;
    for index in 0..shapes {
        let row = SHAPES_OFFSET + index * 32;
        let (x, y, w, h) = (
            word(page, row),
            word(page, row + 4),
            word(page, row + 8),
            word(page, row + 12),
        );
        let fill = word(page, row + 16);
        let style = word(page, row + 20);
        let stroke = word(page, row + 24);
        let radius = (style & 0xff) as f32;
        let stroke_width = ((style >> 8) & 0xff) as f32;
        let dashed = (style >> 16) & 1 != 0;
        if w == 0 || h == 0 {
            continue;
        }
        let pad = stroke_width * 0.5 + 1.0;
        let x0 = (x as f32 - pad).max(0.0) as u32;
        let y0 = (y as f32 - pad).max(0.0) as u32;
        let x1 = ((x + w) as f32 + pad).min(W as f32) as u32;
        let y1 = ((y + h) as f32 + pad).min(H as f32) as u32;
        for py in y0..y1 {
            for px in x0..x1 {
                if !in_bounds(px, py) {
                    continue;
                }
                let dist = rounded_box(
                    px as f32 + 0.5,
                    py as f32 + 0.5,
                    x as f32,
                    y as f32,
                    w as f32,
                    h as f32,
                    radius,
                );
                let offset = ((py * W + px) * 4) as usize;
                let cutout = dst_cutout(fill);
                if !cutout {
                    blend(&mut canvas[offset..offset + 4], fill, 1.0 - smoothstep(-0.5, 0.5, dist));
                }
                if stroke_width > 0.0 {
                    let half = stroke_width * 0.5;
                    let line = 1.0 - smoothstep(half - 0.65, half + 0.65, dist.abs());
                    let mut dash = line;
                    if dashed {
                        let along = (px as f32 + py as f32) % 12.0;
                        if along > 7.0 {
                            dash = 0.0;
                        }
                    }
                    if dash > 0.0 {
                        blend(&mut canvas[offset..offset + 4], stroke, dash * 0.9);
                    }
                }
            }
        }
    }

    let texts = word(page, 20).min(MAX_TEXTS as u32) as usize;
    for index in 0..texts {
        let row = TEXTS_OFFSET + index * 32;
        let (x, y, w, h) = (
            word(page, row),
            word(page, row + 4),
            word(page, row + 8),
            word(page, row + 12),
        );
        let offset = word(page, row + 16) as usize;
        let color = word(page, row + 20);
        if offset == u32::MAX as usize || w == 0 || h == 0 {
            continue;
        }
        let start = BODY_OFFSET + offset;
        if start + (w * h) as usize > page.len() {
            continue;
        }
        for sy in 0..h {
            let py = y + sy;
            if py >= H {
                break;
            }
            for sx in 0..w {
                let px = x + sx;
                if px >= W {
                    break;
                }
                let alpha = page[start + (sy * w + sx) as usize] as f32 / 255.0;
                if alpha <= 0.0 {
                    continue;
                }
                let at = ((py * W + px) * 4) as usize;
                blend(&mut canvas[at..at + 4], color, alpha);
            }
        }
    }

    let images = word(page, 24).min(MAX_IMAGES as u32) as usize;
    for index in 0..images {
        let row = IMAGES_OFFSET + index * 32;
        let (x, y, shown_w, shown_h) = (
            word(page, row),
            word(page, row + 4),
            word(page, row + 8),
            word(page, row + 12),
        );
        let offset = word(page, row + 16) as usize;
        let format = word(page, row + 20);
        let source0 = word(page, row + 24);
        let source1 = word(page, row + 28);
        if offset == u32::MAX as usize || shown_w == 0 || shown_h == 0 || format != 1 {
            continue;
        }
        let (src_w, radius) = if source0 == 0 && source1 == 0 {
            (shown_w, 0u32)
        } else {
            (source0 & 0xffff, source0 >> 16)
        };
        let src_h = if source0 == 0 && source1 == 0 {
            shown_h
        } else {
            source1
        };
        if src_w == 0 || src_h == 0 {
            continue;
        }
        let start = BODY_OFFSET + offset;
        if start + (src_w as usize * src_h as usize * 4) > page.len() {
            continue;
        }
        for oy in 0..shown_h {
            let py = y + oy;
            if py >= H {
                break;
            }
            for ox in 0..shown_w {
                let px = x + ox;
                if px >= W {
                    break;
                }
                let mut coverage = 1.0;
                if radius > 0 {
                    let dist = rounded_box(
                        ox as f32 + 0.5,
                        oy as f32 + 0.5,
                        0.0,
                        0.0,
                        shown_w as f32,
                        shown_h as f32,
                        radius as f32,
                    );
                    coverage = 1.0 - smoothstep(-0.5, 0.5, dist);
                    if coverage <= 0.0 {
                        continue;
                    }
                }
                let sx = ((ox as f32 + 0.5) * src_w as f32 / shown_w as f32)
                    .floor()
                    .min((src_w - 1) as f32) as u32;
                let sy = ((oy as f32 + 0.5) * src_h as f32 / shown_h as f32)
                    .floor()
                    .min((src_h - 1) as f32) as u32;
                let source_at = start + ((sy * src_w + sx) * 4) as usize;
                let alpha = page[source_at + 3] as f32 / 255.0 * coverage;
                if alpha <= 0.0 {
                    continue;
                }
                let at = ((py * W + px) * 4) as usize;
                blend_rgba(
                    &mut canvas[at..at + 4],
                    page[source_at],
                    page[source_at + 1],
                    page[source_at + 2],
                    alpha,
                );
            }
        }
    }

    let _ = word(page, ITEMS_OFFSET);
    canvas
}

fn dst_cutout(color: u32) -> bool {
    color == 0
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend((body.len() as u32).to_be_bytes());
    let mut typed = kind.to_vec();
    typed.extend_from_slice(body);
    out.extend_from_slice(&typed);
    out.extend(crc32(&typed).to_be_bytes());
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
    for row in rgba.chunks(width as usize * 4) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut zlib = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    zlib.write_all(&raw).unwrap();
    let stream = zlib.finish().unwrap();
    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 6, 0, 0, 0]);
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &stream);
    chunk(&mut out, b"IEND", &[]);
    out
}

fn check(name: &str, actual: &[u8]) {
    let path = format!("{GOLDEN}/{name}.png");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(GOLDEN).unwrap();
        std::fs::write(&path, encode_png(W, H, actual)).unwrap();
        return;
    }
    let png = std::fs::read(&path)
        .unwrap_or_else(|_| panic!("missing golden {path}; run with UPDATE_GOLDEN=1 to create it"));
    let expected = png::decode(&png).unwrap_or_else(|| panic!("bad golden PNG {path}"));
    assert_eq!(
        (expected.width, expected.height),
        (W, H),
        "{name}: wrong size"
    );
    assert_eq!(
        expected.bytes.as_slice(),
        actual,
        "{name}: UI pixels changed ({path})"
    );
}

#[test]
fn netbird_ui_golden_images() {
    let mut first = Harness::new();
    check("first-run", &first.render());

    first.cmd(Op::A, item::NETBIRD_SSO, 0);
    check("sign-in-chooser", &first.render());

    let mut waiting = NetbirdReadout::default();
    waiting.sso_url = Text::of("https://login.netbird.io/activate?user_code=PTVT-QHLQ");
    waiting.qr_size = 33;
    waiting.qr_modules = qr_matrix(33, 7);
    first.bridge.set_netbird(waiting);
    check("sso-qr-in-subview", &first.render());

    let mut err = NetbirdReadout::default();
    err.last_error = Text::of("netbird sso: authorization expired, try again");
    first.cmd(Op::B, 0, 0);
    first.bridge.set_netbird(err);
    check("first-run-error", &first.render());

    let mut whole = Harness::new();
    whole.bridge.set_netbird(configured());
    check("configured", &whole.render());

    whole.cmd(Op::A, item::NETBIRD_ROUTES, 0);
    check("subnet-routes", &whole.render());
    whole.cmd(Op::B, 0, 0);

    whole.cmd(Op::A, item::NETBIRD_EXIT_NODE, 0);
    check("exit-node", &whole.render());
    whole.cmd(Op::B, 0, 0);

    whole.cmd(Op::A, item::NETBIRD_PEERS, 0);
    check("peers", &whole.render());
}
