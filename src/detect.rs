//! Shot-change detection on 1/8-size thumbnails made on the GPU: luma (0..255) and the
//! BT.709 colour-difference planes Cb and Cr (128 = grey). Three signals here: luma
//! histogram change, colour histogram change, and mean pixel change against a running
//! baseline; a fourth, RIFE failing to line the two frames up, is checked after
//! interpolation (engine). Colour matters on its own: two shots can match in brightness,
//! and RIFE lines up two pictures that differ only in colour without complaint, so a frame
//! made between them would be a colour blend.
//! Tuned so that anything uncertain counts as a cut: a false cut only holds one real
//! frame a little longer, a missed one would show a glitched blend.

use std::collections::VecDeque;

const BINS: usize = 64;
/// The colour histogram: CB x CB bins over (Cb, Cr), 32 levels wide, filled bilinearly so
/// a small shift moves a little weight, never a whole bin.
const CB: usize = 8;

pub struct Thumb {
    /// luma
    px: Vec<f32>,
    hist: [f32; BINS],
    colour: [f32; CB * CB],
}

impl Thumb {
    /// `planes`: luma, Cb and Cr, one after the other, each the same size.
    pub fn new(mut planes: Vec<f32>) -> Thumb {
        let n = planes.len() / 3;
        let mut hist = [0f32; BINS];
        let mut colour = [0f32; CB * CB];
        let width = 256.0 / CB as f32;
        let top = (CB - 1) as f32;
        for i in 0..n {
            let v = planes[i];
            hist[((v.max(0.0) as usize) * BINS / 256).min(BINS - 1)] += 1.0;
            // bin k is centred on (k + 0.5) * width
            let fx = (planes[n + i] / width - 0.5).clamp(0.0, top);
            let fy = (planes[2 * n + i] / width - 0.5).clamp(0.0, top);
            let (x0, y0) = (fx as usize, fy as usize);
            let (x1, y1) = ((x0 + 1).min(CB - 1), (y0 + 1).min(CB - 1));
            let (ax, ay) = (fx - x0 as f32, fy - y0 as f32);
            colour[y0 * CB + x0] += (1.0 - ax) * (1.0 - ay);
            colour[y0 * CB + x1] += ax * (1.0 - ay);
            colour[y1 * CB + x0] += (1.0 - ax) * ay;
            colour[y1 * CB + x1] += ax * ay;
        }
        let k = 1.0 / n.max(1) as f32;
        hist.iter_mut().for_each(|h| *h *= k);
        colour.iter_mut().for_each(|h| *h *= k);
        planes.truncate(n);
        Thumb { px: planes, hist, colour }
    }
}

pub struct Cuts {
    recent: VecDeque<f32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    pub cut: bool,
    /// mean luma change per thumbnail pixel (0..255)
    pub mad: f32,
    /// luma histogram change (0..2)
    pub hist: f32,
    /// colour histogram change (0..2)
    pub colour: f32,
}

impl Default for Cuts {
    fn default() -> Self {
        Self::new()
    }
}

impl Cuts {
    pub fn new() -> Cuts {
        Cuts { recent: VecDeque::with_capacity(32) }
    }

    pub fn check(&mut self, a: &Thumb, b: &Thumb) -> Verdict {
        if a.px.len() != b.px.len() || a.px.is_empty() {
            return Verdict { cut: true, mad: 0.0, hist: 0.0, colour: 0.0 };
        }
        let mad = a.px.iter().zip(&b.px).map(|(x, y)| (x - y).abs()).sum::<f32>() / a.px.len() as f32;
        let hist = a.hist.iter().zip(&b.hist).map(|(x, y)| (x - y).abs()).sum::<f32>();
        let colour = a.colour.iter().zip(&b.colour).map(|(x, y)| (x - y).abs()).sum::<f32>();
        let base = if self.recent.len() < 5 {
            3.0
        } else {
            let mut v: Vec<f32> = self.recent.iter().copied().collect();
            v.sort_by(|x, y| x.total_cmp(y));
            v[v.len() / 2]
        };
        let cut = hist > 0.6 || colour > 0.6 || (mad > (4.0 * base).max(12.0) && (hist > 0.25 || colour > 0.25));
        if !cut {
            if self.recent.len() == 30 {
                self.recent.pop_front();
            }
            self.recent.push_back(mad);
        }
        Verdict { cut, mad, hist, colour }
    }

    pub fn reset(&mut self) {
        self.recent.clear();
    }
}
