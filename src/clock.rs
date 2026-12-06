//! Recovers a source's steady frame clock from jittery capture timestamps.
//!
//! A player hands its frames to the compositor on refresh boundaries, so a 23.976 fps
//! video on a 180 Hz screen is captured 7 or 8 refreshes apart (38.9 / 44.4 ms). A
//! least-squares line through the recent frames (indexed in source frames, so a frame the
//! player dropped doesn't bend it) gives the steady time each frame was meant for, and the
//! output is laid out on that steady grid: 48 evenly spaced frames, not a 7/8 stutter.
//! A pause, seek or rate change restarts the line.

use std::collections::VecDeque;

/// Frames in the fit (about 2 s at 24 fps).
const WINDOW: usize = 48;

pub struct Clock {
    /// (source index, capture time) since the last restart
    pts: VecDeque<(f64, f64)>,
    idx: f64,
    last: f64,
    period: f64,
    off_grid: u32,
}

impl Default for Clock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock {
    pub fn new() -> Clock {
        Clock { pts: VecDeque::new(), idx: 0.0, last: 0.0, period: 0.0, off_grid: 0 }
    }

    /// The source frame period, once a few frames are in.
    pub fn period(&self) -> Option<f64> {
        (self.pts.len() >= 4).then_some(self.period)
    }

    /// The steady time of a frame captured at `t` (seconds), and whether the clock
    /// restarted with it.
    pub fn push(&mut self, t: f64) -> (f64, bool) {
        let mut restart = self.pts.is_empty();
        if !restart {
            if self.pts.len() >= 4 {
                let gap = (t - self.last) / self.period;
                let n = gap.round();
                // 1..4 source frames later and near the grid: same clock (n > 1: the
                // player dropped frames). Anything else: pause, seek or new rate.
                if !(1.0..=4.0).contains(&n) || (gap - n).abs() > 0.45 {
                    restart = true;
                } else {
                    self.idx += n;
                }
            } else {
                let d = t - self.pts.back().unwrap().1;
                if !(0.002..=0.25).contains(&d) {
                    restart = true;
                } else {
                    self.idx += 1.0;
                }
            }
        }
        if restart {
            self.pts.clear();
            self.idx = 0.0;
            self.off_grid = 0;
        }
        self.pts.push_back((self.idx, t));
        if self.pts.len() > WINDOW {
            self.pts.pop_front();
        }
        let mut s = t;
        if self.pts.len() >= 3 {
            let (slope, at) = fit(&self.pts, self.idx);
            if slope > 0.002 {
                self.period = slope;
                s = at;
                // A real rate change shows as captures drifting off the line.
                if (s - t).abs() > (0.3 * slope).max(0.004) {
                    self.off_grid += 1;
                    if self.off_grid >= 3 {
                        self.pts.clear();
                        self.pts.push_back((0.0, t));
                        self.idx = 0.0;
                        self.off_grid = 0;
                        self.last = t;
                        return (t, true);
                    }
                } else {
                    self.off_grid = 0;
                }
            }
        }
        // never run backwards or bunch up
        if !restart && self.pts.len() > 1 && s < self.last + 0.25 * self.period {
            s = self.last + 0.25 * self.period;
        }
        self.last = s;
        (s, restart)
    }
}

/// Least-squares line through (index, time); returns (slope, value at `x`).
fn fit(pts: &VecDeque<(f64, f64)>, x: f64) -> (f64, f64) {
    let n = pts.len() as f64;
    let t0 = pts[0].1;
    let (mx, my) = pts.iter().fold((0.0, 0.0), |(a, b), &(i, t)| (a + i, b + (t - t0)));
    let (mx, my) = (mx / n, my / n);
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for &(i, t) in pts {
        sxy += (i - mx) * (t - t0 - my);
        sxx += (i - mx) * (i - mx);
    }
    let slope = if sxx > 0.0 { sxy / sxx } else { 0.0 };
    (slope, t0 + my + slope * (x - mx))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 23.976 fps presented on a 180 Hz grid: the steady times come out evenly spaced.
    #[test]
    fn smooths_refresh_quantization() {
        let mut c = Clock::new();
        let (p, r) = (1001.0 / 24000.0, 1.0 / 180.0);
        let mut out = Vec::new();
        for k in 0..200 {
            let ideal = 10.0 + k as f64 * p;
            let captured = (ideal / r).ceil() * r + 0.0004;
            out.push(c.push(captured).0);
        }
        let d: Vec<f64> = out.windows(2).skip(60).map(|w| w[1] - w[0]).collect();
        let worst = d.iter().map(|x| (x - p).abs()).fold(0.0, f64::max);
        assert!(worst < 0.0005, "spacing error {worst}");
        assert!((c.period().unwrap() - p).abs() < 0.0002);
    }

    #[test]
    fn dropped_frame_keeps_the_clock_and_pause_restarts_it() {
        let mut c = Clock::new();
        let p = 1.0 / 24.0;
        for k in 0..30 {
            c.push(k as f64 * p);
        }
        let (s, restart) = c.push(31.0 * p); // frame 30 dropped by the player
        assert!(!restart && (s - 31.0 * p).abs() < 0.001);
        let (_, restart) = c.push(31.0 * p + 2.0); // paused for 2 s
        assert!(restart);
    }
}
