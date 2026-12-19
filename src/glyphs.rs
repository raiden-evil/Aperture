//! Shortcut labels: keyboard shortcuts as text, controller buttons as small
//! vector glyphs (PlayStation shapes, colored Xbox letters, a d-pad with the
//! pressed arm lit, chips for shoulders and menu buttons). Drawn with paths rather
//! than an icon font: nothing to ship or license, crisp at any scale, and the
//! colors follow the theme.
use crate::config::*;
use crate::gfx::*;

const PS_CROSS: u32 = 0xFF8AB8FF;
const PS_CIRCLE: u32 = 0xFFFF6E6E;
const PS_SQUARE: u32 = 0xFFF19AD6;
const PS_TRIANGLE: u32 = 0xFF3FD8B8;
const PS_BADGE: u32 = 0xFF25272C;
const XB_A: u32 = 0xFF2FA84F;
const XB_B: u32 = 0xFFE0383C;
const XB_X: u32 = 0xFF2D7FF9;
const XB_Y: u32 = 0xFFF0B400;
const DPAD_ON: u32 = 0xFF2D7FF9;

fn alpha(c: u32, a: u32) -> u32 {
    (c & 0x00FF_FFFF) | (a << 24)
}

enum Glyph {
    /// PlayStation face button: 1 square, 2 cross, 3 circle, 4 triangle
    Ps(u8),
    /// colored round button with a letter (Xbox / Steam A B X Y)
    Face(&'static str, u32),
    Dpad(u8),
    /// rounded outline with a short label (L1, RB, Share, 5…)
    Chip(String),
    /// device badge before a generic controller's or Stream Deck's buttons
    Pad,
    Deck,
}

fn glyph(dev: u32, b: u8) -> Glyph {
    if (PAD_UP..=PAD_LEFT).contains(&b) {
        return Glyph::Dpad(b);
    }
    match (dev, b) {
        (DEV_PS, 1..=4) => Glyph::Ps(b),
        (DEV_XBOX | DEV_STEAM, 1) => Glyph::Face("A", XB_A),
        (DEV_XBOX | DEV_STEAM, 2) => Glyph::Face("B", XB_B),
        (DEV_XBOX | DEV_STEAM, 3) => Glyph::Face("X", XB_X),
        (DEV_XBOX | DEV_STEAM, 4) => Glyph::Face("Y", XB_Y),
        (DEV_PS, 14) => Glyph::Chip("Touch".into()),
        (DEV_STEAM, 12) => Glyph::Chip("LG".into()),
        (DEV_STEAM, 13) => Glyph::Chip("RG".into()),
        (DEV_STEAM, 14) => Glyph::Chip("LP".into()),
        (DEV_STEAM, 15) => Glyph::Chip("RP".into()),
        (DEV_XBOX | DEV_PS | DEV_STEAM, _) => Glyph::Chip(pad_button_name(dev, b)),
        _ => Glyph::Chip(b.to_string()),
    }
}

fn glyphs(b: &Bind) -> Vec<Glyph> {
    let mut v = Vec::new();
    match b.dev {
        DEV_DECK => v.push(Glyph::Deck),
        DEV_XBOX | DEV_PS | DEV_STEAM => {}
        _ => v.push(Glyph::Pad),
    }
    v.extend(b.buttons_shown().into_iter().map(|x| glyph(b.dev, x)));
    v
}

const PLUS_W: f32 = 9.0;

/// Width of one glyph for glyph height `s`.
fn width(g: &Gfx, gl: &Glyph, s: f32) -> f32 {
    match gl {
        Glyph::Chip(t) => g.measure_at(t, s * 0.58, SEMI).0 + s * 0.55,
        Glyph::Pad => s * 1.3,
        _ => s,
    }
}

fn draw(g: &Gfx, gl: &Glyph, x: f32, cy: f32, s: f32, ink: u32) {
    let r = s / 2.0;
    let (cx, top) = (x + r, cy - r);
    match gl {
        Glyph::Ps(k) => {
            g.fill(&Path::circle(cx, cy, r), PS_BADGE);
            let w = (s * 0.1).max(1.3);
            let q = r * 0.46;
            match k {
                1 => g.stroke(&Path::rect(cx - q * 0.9, cy - q * 0.9, q * 1.8, q * 1.8), PS_SQUARE, w),
                2 => {
                    g.line(cx - q, cy - q, cx + q, cy + q, PS_CROSS, w);
                    g.line(cx + q, cy - q, cx - q, cy + q, PS_CROSS, w);
                }
                3 => g.stroke(&Path::circle(cx, cy, q), PS_CIRCLE, w),
                _ => {
                    let t = q * 1.15;
                    g.stroke(&Path::poly(&[(cx, cy - t), (cx + t * 0.9, cy + t * 0.6), (cx - t * 0.9, cy + t * 0.6)]), PS_TRIANGLE, w);
                }
            }
        }
        Glyph::Face(l, c) => {
            g.fill(&Path::circle(cx, cy, r), *c);
            g.text(l, x - 2.0, top, s + 4.0, s, s * 0.6, 0xFFFFFFFF, SEMI | CENTER);
        }
        Glyph::Dpad(dir) => {
            let a = s * 0.34; // arm width
            let (l, t) = (cx - a / 2.0, cy - a / 2.0);
            let arms = [
                (PAD_UP, [l, top, a, r - a / 2.0 + 0.5]),
                (PAD_DOWN, [l, cy + a / 2.0 - 0.5, a, r - a / 2.0 + 0.5]),
                (PAD_LEFT, [x, t, r - a / 2.0 + 0.5, a]),
                (PAD_RIGHT, [cx + a / 2.0 - 0.5, t, r - a / 2.0 + 0.5, a]),
            ];
            g.fill(&Path::rect(l, t, a, a), alpha(ink, 0x40));
            for (d, rc) in arms {
                g.fill(&Path::rrect(rc[0], rc[1], rc[2], rc[3], 1.2), if d == *dir { DPAD_ON } else { alpha(ink, 0x40) });
            }
        }
        Glyph::Chip(t) => {
            let w = width(g, gl, s);
            let h = s * 0.86;
            let p = Path::rrect(x + 0.5, cy - h / 2.0, w - 1.0, h, h * 0.32);
            g.fill(&p, alpha(ink, 0x16));
            g.stroke(&p, alpha(ink, 0x90), 1.0);
            g.text(t, x - 2.0, cy - h / 2.0, w + 4.0, h, s * 0.58, ink, SEMI | CENTER);
        }
        Glyph::Pad => {
            // gamepad silhouette: body, two grips, a cross and two buttons
            let w = s * 1.3;
            let body = Path::rrect(x, cy - s * 0.3, w, s * 0.6, s * 0.28);
            g.fill(&body, alpha(ink, 0x30));
            g.stroke(&body, alpha(ink, 0xB0), 1.0);
            let (lx, rx) = (x + w * 0.27, x + w * 0.73);
            g.line(lx - s * 0.12, cy, lx + s * 0.12, cy, ink, 1.1);
            g.line(lx, cy - s * 0.12, lx, cy + s * 0.12, ink, 1.1);
            g.fill(&Path::circle(rx - s * 0.08, cy + s * 0.05, s * 0.05), ink);
            g.fill(&Path::circle(rx + s * 0.08, cy - s * 0.05, s * 0.05), ink);
        }
        Glyph::Deck => {
            let p = Path::rrect(x, top + s * 0.1, s, s * 0.8, s * 0.16);
            g.fill(&p, PS_BADGE);
            let k = s * 0.17;
            for row in 0..2 {
                for col in 0..3 {
                    let (kx, ky) = (x + s * 0.17 + col as f32 * s * 0.25, top + s * 0.27 + row as f32 * s * 0.25);
                    g.fill(&Path::rrect(kx, ky, k, k, 1.0), if row == 0 && col == 1 { 0xFF6FA8FF } else { 0xFFBFC3CC });
                }
            }
        }
    }
}

fn total(g: &Gfx, gl: &[Glyph], s: f32) -> f32 {
    let between = gl.windows(2).filter(|w| !matches!(w[0], Glyph::Pad | Glyph::Deck)).count() as f32;
    gl.iter().map(|x| width(g, x, s)).sum::<f32>() + between * PLUS_W + gl.iter().filter(|x| matches!(x, Glyph::Pad | Glyph::Deck)).count() as f32 * 4.0
}

/// Draws a shortcut centered in the box: text for keys and mouse buttons,
/// glyphs joined by "+" for controller chords (shrunk to fit if needed).
pub fn draw_bind(g: &Gfx, b: &Bind, x: f32, y: f32, w: f32, h: f32, size: f32, ink: u32) {
    if !b.is_pad() {
        g.text(&b.name(), x, y, w, h, size, ink, SEMI | CENTER);
        return;
    }
    let gl = glyphs(b);
    let mut s = (h * 0.64).min(20.0);
    while total(g, &gl, s) > w && s > 9.0 {
        s -= 1.0;
    }
    let mut cx = x + (w - total(g, &gl, s)).max(0.0) / 2.0;
    let cy = y + h / 2.0;
    for (i, item) in gl.iter().enumerate() {
        draw(g, item, cx, cy, s, ink);
        cx += width(g, item, s);
        if matches!(item, Glyph::Pad | Glyph::Deck) {
            cx += 4.0;
        } else if i + 1 < gl.len() {
            g.text("+", cx, y, PLUS_W, h, s * 0.6, alpha(ink, 0xA0), SEMI | CENTER);
            cx += PLUS_W;
        }
    }
}
