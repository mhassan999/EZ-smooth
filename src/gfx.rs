//! Drawing primitives for the window, from EZ-vert's gfx.rs: its dark palette, Geist text,
//! Tabler-style icons (2 px strokes on a 24 px grid) and hover fades. Sizes are physical
//! px; callers multiply design px by the scale.

use std::collections::HashMap;
use std::time::Instant;
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, PremultipliedColorU8, Rect, Stroke, Transform};

// EZ-vert's tokens (ArkImage's dark palette).
pub const PANEL: u32 = 0x141925;
pub const PANEL2: u32 = 0x1C2230;
pub const LINE: u32 = 0x2A3142;
pub const S100: u32 = 0xF1F5F9;
pub const S300: u32 = 0xCBD5E1;
pub const S400: u32 = 0x94A3B8;
pub const S500: u32 = 0x64748B;
pub const S600: u32 = 0x475569;
pub const ACCENT: u32 = 0x00B2EB;
pub const ACCENT_FILL: u32 = 0x0080C5;
pub const ROSE: u32 = 0xFB7185;
pub const GREEN: u32 = 0x34D399;
pub const AMBER: u32 = 0xFBBF24;

pub fn rgb(c: u32, a: f32) -> Color {
    Color::from_rgba8((c >> 16) as u8, (c >> 8) as u8, c as u8, (a.clamp(0.0, 1.0) * 255.0).round() as u8)
}

pub fn paint(c: u32, a: f32) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(rgb(c, a));
    p.anti_alias = true;
    p
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::from_xywh(x, y, w.max(0.01), h.max(0.01)).unwrap()
}

pub fn inside(r: &Rect, x: f32, y: f32) -> bool {
    x >= r.left() && x < r.right() && y >= r.top() && y < r.bottom()
}

/// A pixel-aligned rectangle (hairlines stay crisp).
pub fn fill(pm: &mut Pixmap, r: Rect, c: u32, a: f32) {
    let (l, t) = (r.left().round(), r.top().round());
    let (rr, b) = (r.right().round().max(l + 1.0), r.bottom().round().max(t + 1.0));
    if let Some(s) = Rect::from_ltrb(l, t, rr, b) {
        let mut p = paint(c, a);
        p.anti_alias = false;
        pm.fill_rect(s, &p, Transform::identity(), None);
    }
}

pub fn rounded_path(r: Rect, rad: f32) -> Option<tiny_skia::Path> {
    let rad = rad.min(r.width() / 2.0).min(r.height() / 2.0);
    let (l, t, rt, b) = (r.left(), r.top(), r.right(), r.bottom());
    let k = 0.4477 * rad;
    let mut pb = PathBuilder::new();
    pb.move_to(l + rad, t);
    pb.line_to(rt - rad, t);
    pb.cubic_to(rt - k, t, rt, t + k, rt, t + rad);
    pb.line_to(rt, b - rad);
    pb.cubic_to(rt, b - k, rt - k, b, rt - rad, b);
    pb.line_to(l + rad, b);
    pb.cubic_to(l + k, b, l, b - k, l, b - rad);
    pb.line_to(l, t + rad);
    pb.cubic_to(l, t + k, l + k, t, l + rad, t);
    pb.close();
    pb.finish()
}

pub fn rrect(pm: &mut Pixmap, r: Rect, rad: f32, c: u32, a: f32) {
    if r.width() < 0.5 || r.height() < 0.5 || a <= 0.0 {
        return;
    }
    if let Some(path) = rounded_path(r, rad) {
        pm.fill_path(&path, &paint(c, a), FillRule::Winding, Transform::identity(), None);
    }
}

/// A rounded outline of width `w`, inside `r`.
pub fn rstroke(pm: &mut Pixmap, r: Rect, rad: f32, w: f32, c: u32, a: f32) {
    let inset = rect(r.left() + w / 2.0, r.top() + w / 2.0, r.width() - w, r.height() - w);
    if let Some(path) = rounded_path(inset, rad) {
        let st = Stroke { width: w, ..Default::default() };
        pm.stroke_path(&path, &paint(c, a), &st, Transform::identity(), None);
    }
}

pub fn circle(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, c: u32, a: f32) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
        pm.fill_path(&path, &paint(c, a), FillRule::Winding, Transform::identity(), None);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Face {
    Ui,
    Medium,
    Mono,
}

pub struct Fonts {
    ui: fontdue::Font,
    medium: fontdue::Font,
    mono: fontdue::Font,
    cache: HashMap<(char, u32, Face), (fontdue::Metrics, Vec<u8>)>,
}

impl Fonts {
    pub fn new() -> Self {
        let load = |b: &[u8]| fontdue::Font::from_bytes(b, fontdue::FontSettings::default()).unwrap();
        Fonts {
            ui: load(include_bytes!("../assets/fonts/Geist-Regular.ttf")),
            medium: load(include_bytes!("../assets/fonts/Geist-Medium.ttf")),
            mono: load(include_bytes!("../assets/fonts/GeistMono-Regular.ttf")),
            cache: HashMap::new(),
        }
    }

    fn font(&self, f: Face) -> &fontdue::Font {
        match f {
            Face::Ui => &self.ui,
            Face::Medium => &self.medium,
            Face::Mono => &self.mono,
        }
    }

    pub fn width(&self, s: &str, px: f32, f: Face) -> f32 {
        s.chars().map(|c| self.font(f).metrics(c, px).advance_width).sum()
    }

    /// `s` cut with an ellipsis to fit in `max` px.
    pub fn fit(&self, s: &str, px: f32, f: Face, max: f32) -> String {
        if self.width(s, px, f) <= max {
            return s.to_string();
        }
        let ell = self.width("\u{2026}", px, f);
        let mut out = String::new();
        let mut w = 0.0;
        for c in s.chars() {
            let cw = self.font(f).metrics(c, px).advance_width;
            if w + cw + ell > max {
                break;
            }
            w += cw;
            out.push(c);
        }
        out.push('\u{2026}');
        out
    }

    /// Draws `s` with its baseline at `base`. Returns the advance.
    pub fn draw(&mut self, pm: &mut Pixmap, s: &str, px: f32, f: Face, x: f32, base: f32, color: u32, a: f32) -> f32 {
        let mut pen = x.round();
        let base = base.round();
        let w = pm.width() as i32;
        let h = pm.height() as i32;
        let (cr, cg, cb) = ((color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF);
        let alpha = (a.clamp(0.0, 1.0) * 256.0) as u32;
        for c in s.chars() {
            let key = (c, (px * 64.0) as u32, f);
            if !self.cache.contains_key(&key) {
                let g = self.font(f).rasterize(c, px);
                self.cache.insert(key, g);
            }
            let (m, cov) = &self.cache[&key];
            let gx = (pen + m.xmin as f32).round() as i32;
            let gy = (base - m.height as f32 - m.ymin as f32).round() as i32;
            let pixels = pm.pixels_mut();
            for yy in 0..m.height as i32 {
                for xx in 0..m.width as i32 {
                    let (qx, qy) = (gx + xx, gy + yy);
                    if qx < 0 || qy < 0 || qx >= w || qy >= h {
                        continue;
                    }
                    let k = (cov[(yy * m.width as i32 + xx) as usize] as u32 * alpha) >> 8;
                    if k == 0 {
                        continue;
                    }
                    let d = &mut pixels[(qy * w + qx) as usize];
                    let inv = 255 - k;
                    let blend = |s: u32, dv: u8| ((s * k + dv as u32 * inv) / 255) as u8;
                    *d = PremultipliedColorU8::from_rgba(blend(cr, d.red()), blend(cg, d.green()), blend(cb, d.blue()), ((k * 255 + d.alpha() as u32 * inv) / 255) as u8).unwrap_or(*d);
                }
            }
            pen += m.advance_width;
        }
        pen - x
    }

    /// Draws `s` centred on `cx`.
    pub fn center(&mut self, pm: &mut Pixmap, s: &str, px: f32, f: Face, cx: f32, base: f32, color: u32, a: f32) {
        let w = self.width(s, px, f);
        self.draw(pm, s, px, f, cx - w / 2.0, base, color, a);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    X,
    Minus,
    Plus,
    Chevron,
    /// a speaker: the sound
    Speaker,
    /// a speaker struck through: sound off
    Muted,
    /// a filled square: stop
    Stop,
    /// three frames, the middle one made: start
    Frames,
}

/// Draws an icon of `size` px centred on (cx, cy).
pub fn icon(pm: &mut Pixmap, ic: Icon, cx: f32, cy: f32, size: f32, c: u32, a: f32) {
    let s = size / 24.0;
    let tr = Transform::from_row(s, 0.0, 0.0, s, cx - 12.0 * s, cy - 12.0 * s);
    let p = paint(c, a);
    let mut pb = PathBuilder::new();
    match ic {
        Icon::X => {
            pb.move_to(18.0, 6.0);
            pb.line_to(6.0, 18.0);
            pb.move_to(6.0, 6.0);
            pb.line_to(18.0, 18.0);
        }
        Icon::Minus => {
            pb.move_to(5.0, 12.0);
            pb.line_to(19.0, 12.0);
        }
        Icon::Plus => {
            pb.move_to(12.0, 5.0);
            pb.line_to(12.0, 19.0);
            pb.move_to(5.0, 12.0);
            pb.line_to(19.0, 12.0);
        }
        Icon::Chevron => {
            pb.move_to(7.0, 10.0);
            pb.line_to(12.0, 15.0);
            pb.line_to(17.0, 10.0);
        }
        Icon::Speaker | Icon::Muted => {
            pb.move_to(4.0, 9.5);
            pb.line_to(7.5, 9.5);
            pb.line_to(12.0, 5.5);
            pb.line_to(12.0, 18.5);
            pb.line_to(7.5, 14.5);
            pb.line_to(4.0, 14.5);
            pb.close();
            if ic == Icon::Speaker {
                pb.move_to(15.5, 9.0);
                pb.quad_to(17.5, 12.0, 15.5, 15.0);
                pb.move_to(18.0, 6.5);
                pb.quad_to(22.0, 12.0, 18.0, 17.5);
            } else {
                pb.move_to(16.0, 9.5);
                pb.line_to(21.0, 14.5);
                pb.move_to(21.0, 9.5);
                pb.line_to(16.0, 14.5);
            }
        }
        Icon::Stop => {
            if let Some(path) = rounded_path(rect(6.5, 6.5, 11.0, 11.0), 2.0) {
                pm.fill_path(&path, &p, FillRule::Winding, tr, None);
            }
            return;
        }
        Icon::Frames => {
            // two real frames and, between them, the one that is made
            for (x, k) in [(3.0f32, 1.0f32), (9.75, 0.45), (16.5, 1.0)] {
                if let Some(path) = rounded_path(rect(x, 6.0, 4.5, 12.0), 1.5) {
                    pm.fill_path(&path, &paint(c, a * k), FillRule::Winding, tr, None);
                }
            }
            return;
        }
    }
    if let Some(path) = pb.finish() {
        let st = Stroke { width: 2.0, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Default::default() };
        pm.stroke_path(&path, &p, &st, tr, None);
    }
}

/// Colour `a` blended toward `b` by `t` (0..1).
pub fn mix(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ch = |sh: u32| {
        let (x, y) = (((a >> sh) & 0xFF) as f32, ((b >> sh) & 0xFF) as f32);
        ((x + (y - x) * t).round() as u32) << sh
    };
    ch(16) | ch(8) | ch(0)
}

/// Every hover change animates over this time (EZ-vert's).
pub const HOVER_ANIM: f32 = 0.25;

/// Hover amounts (0..1) per target: the new target rises and the old one falls over
/// HOVER_ANIM, ease-out, each from where it was.
pub struct Fades<K: PartialEq + Copy> {
    items: Vec<(K, f32, f32, Instant)>,
    cur: Option<K>,
}

impl<K: PartialEq + Copy> Default for Fades<K> {
    fn default() -> Self {
        Fades { items: Vec::new(), cur: None }
    }
}

impl<K: PartialEq + Copy> Fades<K> {
    fn at(from: f32, to: f32, t0: Instant, now: Instant) -> f32 {
        let k = ((now - t0).as_secs_f32() / HOVER_ANIM).min(1.0);
        let e = 1.0 - (1.0 - k) * (1.0 - k);
        from + (to - from) * e
    }

    /// Hovers `hover`; true if that changed.
    pub fn set(&mut self, hover: Option<K>) -> bool {
        if hover == self.cur {
            return false;
        }
        self.cur = hover;
        let now = Instant::now();
        for it in self.items.iter_mut() {
            let to = if Some(it.0) == hover { 1.0 } else { 0.0 };
            if to != it.2 {
                *it = (it.0, Self::at(it.1, it.2, it.3, now), to, now);
            }
        }
        if let Some(h) = hover {
            if !self.items.iter().any(|i| i.0 == h) {
                self.items.push((h, 0.0, 1.0, now));
            }
        }
        self.items.retain(|i| i.2 > 0.0 || Self::at(i.1, i.2, i.3, now) > 0.0);
        true
    }

    pub fn cur(&self) -> Option<K> {
        self.cur
    }

    pub fn amount(&self, k: K) -> f32 {
        let now = Instant::now();
        self.items.iter().find(|i| i.0 == k).map(|i| Self::at(i.1, i.2, i.3, now)).unwrap_or(0.0)
    }

    pub fn moving(&self) -> bool {
        let now = Instant::now();
        self.items.iter().any(|i| (now - i.3).as_secs_f32() < HOVER_ANIM)
    }
}
