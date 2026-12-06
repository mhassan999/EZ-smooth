//! The EZ-smooth logo and icon, drawn in code (as EZ-vert's): build.rs makes the exe's
//! .ico from it, the window's header draws the wordmark and the window takes the icon.
//!
//! Wordmark: "EZ" in the accent gradient and "-smooth" in light slate, Plus Jakarta Sans
//! Bold. Icon: on EZ-vert's gradient tile, two real frames in white with the frame that is
//! made between them, fainter and a little shorter.

use std::sync::OnceLock;
use tiny_skia::{Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point, PremultipliedColorU8, Rect, SpreadMode, Transform};

const TOP: (u8, u8, u8) = (0x00, 0xB2, 0xEB);
const BOTTOM: (u8, u8, u8) = (0x00, 0x6E, 0xB0);
/// the wordmark's "smooth": a lighter cyan into the accent
const FROM: u32 = 0x5EDCFF;
const TO: u32 = 0x00A3E0;

fn font() -> &'static fontdue::Font {
    static F: OnceLock<fontdue::Font> = OnceLock::new();
    F.get_or_init(|| fontdue::Font::from_bytes(&include_bytes!("../assets/fonts/PlusJakartaSans-Bold.ttf")[..], fontdue::FontSettings::default()).unwrap())
}

fn rgb(c: u32) -> (f32, f32, f32) {
    (((c >> 16) & 0xFF) as f32, ((c >> 8) & 0xFF) as f32, (c & 0xFF) as f32)
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = rgb(a);
    let (br, bg, bb) = rgb(b);
    let l = |x: f32, y: f32| (x + (y - x) * t).round() as u32;
    l(ar, br) << 16 | l(ag, bg) << 8 | l(ab, bb)
}

/// Width of `s` at `px`, with kerning and `track` px between letters.
fn text_width(s: &str, px: f32, track: f32) -> f32 {
    let f = font();
    let mut w = 0.0;
    let mut prev = None;
    for c in s.chars() {
        if let Some(p) = prev {
            w += f.horizontal_kern(p, c, px).unwrap_or(0.0) + track;
        }
        w += f.metrics(c, px).advance_width;
        prev = Some(c);
    }
    w
}

/// Draws `s` (baseline `base`), coloured per pixel by `color(x)`, over what is there
/// (premultiplied, so it works on a transparent pixmap too). Returns the advance.
fn text(pm: &mut Pixmap, s: &str, px: f32, track: f32, x: f32, base: f32, color: &dyn Fn(f32) -> u32) -> f32 {
    let f = font();
    let (w, h) = (pm.width() as i32, pm.height() as i32);
    let mut pen = x;
    let mut prev = None;
    for c in s.chars() {
        if let Some(p) = prev {
            pen += f.horizontal_kern(p, c, px).unwrap_or(0.0) + track;
        }
        let (m, cov) = f.rasterize(c, px);
        let gx = (pen + m.xmin as f32).round() as i32;
        let gy = (base - m.height as f32 - m.ymin as f32).round() as i32;
        let pixels = pm.pixels_mut();
        for yy in 0..m.height as i32 {
            for xx in 0..m.width as i32 {
                let (qx, qy) = (gx + xx, gy + yy);
                if qx < 0 || qy < 0 || qx >= w || qy >= h {
                    continue;
                }
                let k = cov[(yy * m.width as i32 + xx) as usize] as f32 / 255.0;
                if k <= 0.0 {
                    continue;
                }
                let (r, g, b) = rgb(color(qx as f32));
                let d = &mut pixels[(qy * w + qx) as usize];
                let inv = 1.0 - k;
                let ch = |s: f32, dv: u8| (s * k + dv as f32 * inv).round().min(255.0) as u8;
                let na = (255.0 * k + d.alpha() as f32 * inv).round().min(255.0) as u8;
                let (nr, ng, nb) = (ch(r, d.red()).min(na), ch(g, d.green()).min(na), ch(b, d.blue()).min(na));
                *d = PremultipliedColorU8::from_rgba(nr, ng, nb, na).unwrap_or(*d);
            }
        }
        pen += m.advance_width;
        prev = Some(c);
    }
    pen - x
}

/// The wordmark with its baseline at `base` (cap height about 0.72 `px`). Returns its width.
pub fn wordmark(pm: &mut Pixmap, x: f32, base: f32, px: f32, rest: u32) -> f32 {
    let track = -0.02 * px;
    // "EZ" in the accent gradient (as EZ-vert's), then "-smooth" in light slate
    let w1 = text_width("EZ", px, track);
    let ez = text(pm, "EZ", px, track, x, base, &|qx| mix(FROM, TO, (qx - x) / w1.max(1.0)));
    let x2 = x + ez + track;
    let w = text(pm, "-smooth", px, track, x2, base, &|_| rest);
    x2 + w - x
}

fn rounded(pb: &mut PathBuilder, l: f32, t: f32, r: f32, b: f32, rad: f32) {
    let rad = rad.min((r - l) / 2.0).min((b - t) / 2.0);
    let k = 0.4477 * rad;
    pb.move_to(l + rad, t);
    pb.line_to(r - rad, t);
    pb.cubic_to(r - k, t, r, t + k, r, t + rad);
    pb.line_to(r, b - rad);
    pb.cubic_to(r, b - k, r - k, b, r - rad, b);
    pb.line_to(l + rad, b);
    pb.cubic_to(l + k, b, l, b - k, l, b - rad);
    pb.line_to(l, t + rad);
    pb.cubic_to(l, t + k, l + k, t, l + rad, t);
    pb.close();
}

fn fill_round(pm: &mut Pixmap, r: Rect, rad: f32, c: Color) {
    let mut pb = PathBuilder::new();
    rounded(&mut pb, r.left(), r.top(), r.right(), r.bottom(), rad);
    if let Some(path) = pb.finish() {
        let mut p = Paint::default();
        p.set_color(c);
        p.anti_alias = true;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
}

/// The app icon at `n` px.
pub fn draw(n: u32) -> Pixmap {
    let mut pm = Pixmap::new(n, n).unwrap();
    let s = n as f32;
    let m = s * 0.04;
    let mut pb = PathBuilder::new();
    rounded(&mut pb, m, m, s - m, s - m, s * 0.24);
    let path = pb.finish().unwrap();
    let mut p = Paint::default();
    p.anti_alias = true;
    p.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(s * 0.4, s),
        vec![GradientStop::new(0.0, Color::from_rgba8(TOP.0, TOP.1, TOP.2, 255)), GradientStop::new(1.0, Color::from_rgba8(BOTTOM.0, BOTTOM.1, BOTTOM.2, 255))],
        SpreadMode::Pad,
        Transform::identity(),
    )
    .unwrap();
    pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    // Three frames; on whole pixels at small sizes, so they stay sharp.
    let snap = |v: f32| if n <= 32 { v.round() } else { v };
    let (bw, gap) = (snap((s * 0.15).max(2.0)), snap((s * 0.07).max(1.0)));
    let (h, hm) = (snap(s * 0.48), snap(s * 0.36));
    let x0 = snap((s - 3.0 * bw - 2.0 * gap) / 2.0);
    let rad = (s * 0.035).max(0.5);
    for (i, (fh, a)) in [(h, 255u8), (hm, 140), (h, 255)].into_iter().enumerate() {
        let x = x0 + i as f32 * (bw + gap);
        let y = snap((s - fh) / 2.0);
        fill_round(&mut pm, Rect::from_xywh(x, y, bw, fh).unwrap(), rad, Color::from_rgba8(255, 255, 255, a));
    }
    pm
}
