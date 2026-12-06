//! The window: the Smooth button, what is running, and the few settings, in EZ-vert's look
//! (its palette, Geist type and hover fades), used like Lossless Scaling: press Smooth,
//! then click the player within 5 seconds, or press Ctrl+Alt+F with the player in front.
//!
//! Drawn with tiny-skia into a bitmap, only when something changed: between changes the
//! window costs nothing. The engine runs on its own thread; its status is read twice a
//! second.

use crate::engine::{self, Cmd, Engine, Flow, Settings, SoundState, Status};
use crate::gfx::{self, Face, Fades, Fonts, Icon, ACCENT, ACCENT_FILL, AMBER, GREEN, LINE, PANEL, PANEL2, ROSE, S100, S300, S400, S500, S600};
use std::cell::RefCell;
use std::time::Instant;
use tiny_skia::{Pixmap, Rect};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW};
use windows::Win32::UI::WindowsAndMessaging::*;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering::Relaxed};

// Layout, in design px (times the DPI scale).
const W: f32 = 400.0;
const H: f32 = 656.0;
const HEADER: f32 = 52.0;
const PAD: f32 = 16.0;
const BTN_Y: f32 = 68.0;
const BTN_H: f32 = 44.0;
const CARD_Y: f32 = 148.0;
const CARD_H: f32 = 104.0;
const ROWS_Y: f32 = 286.0;
const ROW_H: f32 = 46.0;
const FOOT_Y: f32 = 616.0;
const PILL_H: f32 = 28.0;

/// Seconds to pick the player after pressing Smooth.
const COUNTDOWN: f32 = 5.0;
const TIMER_ANIM: usize = 1;
const TIMER_POLL: usize = 2;
const HOTKEY_ID: i32 = 1;
const CLASS: PCWSTR = w!("EZ-smoothWindow");
const WM_MOUSELEAVE: u32 = 0x02A3;
const LOOKAHEADS: [f64; 3] = [80.0, 120.0, 160.0];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Min,
    Close,
    Smooth,
    /// row, choice
    Opt(u8, u8),
    Step(i8),
    Gpu,
    Update,
}

/// What a click leads to that must run outside the window's state (it pumps messages).
enum After {
    Nothing,
    Close,
    Minimize,
    GpuMenu(i32, i32),
    /// ask before downloading this release
    UpdateAsk,
}

/// Where "Check for updates" stands. It only runs when the user clicks it.
enum Upd {
    Idle,
    Checking,
    Current,
    Found(crate::update::Release),
    Downloading(String),
    Failed(String),
}

/// A background check or download, done: posted to the window.
const WM_UPDATE: u32 = WM_APP + 2;
enum UpdDone {
    Checked(Result<crate::update::Release, String>),
    Downloaded(Result<std::path::PathBuf, String>),
}
static UPD_DONE: std::sync::Mutex<Option<UpdDone>> = std::sync::Mutex::new(None);
/// The single-instance lock, let go before a new version starts.
static MUTEX: AtomicIsize = AtomicIsize::new(0);

enum Control {
    Pills(&'static [&'static str], usize),
    Stepper(String),
    Chip(String),
    Button(String),
}

/// The settings and the window's place, kept in %APPDATA%\EZ-smooth\settings.txt.
struct Config {
    settings: Settings,
    pos: Option<(i32, i32)>,
}

impl Config {
    fn path() -> std::path::PathBuf {
        let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
        base.join("EZ-smooth").join("settings.txt")
    }

    fn load() -> Config {
        let mut c = Config { settings: Settings::default(), pos: None };
        let text = std::fs::read_to_string(Self::path()).unwrap_or_default();
        let (mut x, mut y) = (None, None);
        for line in text.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            let s = &mut c.settings;
            match k {
                "flow" => {
                    s.flow = match v {
                        "full" => Flow::Full,
                        "half" => Flow::Half,
                        _ => Flow::Auto,
                    }
                }
                "lookahead" => {
                    if let Ok(ms) = v.parse::<f64>() {
                        s.lookahead_ms = LOOKAHEADS.iter().copied().min_by(|a, b| (a - ms).abs().total_cmp(&(b - ms).abs())).unwrap();
                    }
                }
                "gpu" => s.gpu = v.to_string(),
                "sound" => s.sound = v != "off",
                "sound_offset" => s.sound_offset_ms = v.parse::<f64>().unwrap_or(0.0).clamp(-200.0, 200.0),
                "fps_counter" => s.fps_counter = v == "on",
                "x" => x = v.parse().ok(),
                "y" => y = v.parse().ok(),
                _ => {}
            }
        }
        if let (Some(x), Some(y)) = (x, y) {
            c.pos = Some((x, y));
        }
        c
    }

    fn save(&self) {
        let s = &self.settings;
        let flow = match s.flow {
            Flow::Auto => "auto",
            Flow::Full => "full",
            Flow::Half => "half",
        };
        let mut t = format!(
            "flow={flow}\nlookahead={}\ngpu={}\nsound={}\nsound_offset={}\nfps_counter={}\n",
            s.lookahead_ms,
            s.gpu,
            if s.sound { "sync" } else { "off" },
            s.sound_offset_ms,
            if s.fps_counter { "on" } else { "off" }
        );
        if let Some((x, y)) = self.pos {
            t += &format!("x={x}\ny={y}\n");
        }
        let p = Self::path();
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, t);
    }
}

/// A frame rate's whole-multiple refresh rates among the common ones.
fn even_rates(fps: f64) -> Vec<u32> {
    [60u32, 75, 100, 120, 144, 165, 200, 240, 300, 360]
        .into_iter()
        .filter(|&r| {
            let k = r as f64 / fps;
            k >= 0.98 && (k - k.round()).abs() < 0.02
        })
        .collect()
}

struct App {
    hwnd: HWND,
    engine: Engine,
    cfg: Config,
    fonts: Fonts,
    scale: f32,
    fades: Fades<Hit>,
    tracking: bool,
    press: Option<Hit>,
    countdown: Option<Instant>,
    status: Status,
    adapters: Vec<String>,
    /// a short message under the button, until then
    flash: Option<(String, u32, Instant)>,
    hotkey: bool,
    update: Upd,
    /// the pixels last drawn (BGRA, opaque)
    bits: Vec<u32>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn lo(l: isize) -> i32 {
    (l & 0xFFFF) as u16 as i16 as i32
}

fn hi(l: isize) -> i32 {
    ((l >> 16) & 0xFFFF) as u16 as i16 as i32
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn class_name(h: HWND) -> String {
    let mut b = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

impl App {
    fn r(&self, x: f32, y: f32, w: f32, h: f32) -> Rect {
        let s = self.scale;
        gfx::rect(x * s, y * s, w * s, h * s)
    }

    fn running(&self) -> bool {
        self.status.running
    }

    // ------------------------------------------------------------- the settings rows

    fn rows(&self) -> Vec<(&'static str, String, Control)> {
        let s = &self.cfg.settings;
        let flow = match s.flow {
            Flow::Auto => 0,
            Flow::Full => 1,
            Flow::Half => 2,
        };
        let la = LOOKAHEADS.iter().position(|&v| v == s.lookahead_ms).unwrap_or(0);
        let gpu = if s.gpu.is_empty() { "Automatic".to_string() } else { s.gpu.clone() };
        let gpu_sub = if s.gpu.is_empty() {
            match self.adapters.first() {
                Some(a) => format!("The fastest: {a}"),
                None => "The fastest one".into(),
            }
        } else {
            "Runs the motion and the made frames".into()
        };
        vec![
            ("Motion detail", "Half is faster above 1080p".into(), Control::Pills(&["Auto", "Full", "Half"], flow)),
            ("Look-ahead", "How far it trails the player".into(), Control::Pills(&["80 ms", "120 ms", "160 ms"], la)),
            ("Sound", "Delayed with the picture, so it stays in sync".into(), Control::Pills(&["Sync", "Off"], if s.sound { 0 } else { 1 })),
            ("Sound offset", "Only for a player whose own sound is off".into(), Control::Stepper(if s.sound_offset_ms == 0.0 { "0 ms".into() } else { format!("{:+.0} ms", s.sound_offset_ms) })),
            ("Graphics card", gpu_sub, Control::Chip(gpu)),
            ("Frame rate counter", "Shown over the video, never in it".into(), Control::Pills(&["Off", "On"], s.fps_counter as usize)),
            {
                let (sub, button) = match &self.update {
                    Upd::Idle => ("Only when you click, never on its own".to_string(), "Check"),
                    Upd::Checking => ("Asking GitHub\u{2026}".into(), "Check"),
                    Upd::Current => (format!("You have the latest ({})", env!("CARGO_PKG_VERSION")), "Check"),
                    Upd::Found(r) => (format!("EZ-smooth {} is out", r.version), "Update\u{2026}"),
                    Upd::Downloading(v) => (format!("Downloading {v}\u{2026}"), "Update\u{2026}"),
                    Upd::Failed(e) => (format!("Couldn't check: {e}"), "Check"),
                };
                ("Check for updates", sub, Control::Button(button.into()))
            },
        ]
    }

    /// Every clickable area (physical px).
    fn hits(&self) -> Vec<(Hit, Rect)> {
        let s = self.scale;
        let mut v = Vec::new();
        let btn = 32.0;
        let top = (HEADER - btn) / 2.0;
        v.push((Hit::Close, self.r(W - PAD - btn + 6.0, top, btn, btn)));
        v.push((Hit::Min, self.r(W - PAD - 2.0 * btn + 2.0, top, btn, btn)));
        v.push((Hit::Smooth, self.r(PAD, BTN_Y, W - 2.0 * PAD, BTN_H)));
        for (i, (_, _, ctl)) in self.rows().iter().enumerate() {
            let y = ROWS_Y + i as f32 * ROW_H + (ROW_H - PILL_H) / 2.0;
            let right = W - PAD;
            match ctl {
                Control::Pills(opts, _) => {
                    let pw = opts.iter().map(|o| self.fonts.width(o, 12.5 * s, Face::Medium) / s + 22.0).fold(52.0f32, f32::max);
                    let gap = 6.0;
                    let n = opts.len() as f32;
                    let x0 = right - n * pw - (n - 1.0) * gap;
                    for k in 0..opts.len() {
                        v.push((Hit::Opt(i as u8, k as u8), self.r(x0 + k as f32 * (pw + gap), y, pw, PILL_H)));
                    }
                }
                Control::Stepper(_) => {
                    v.push((Hit::Step(1), self.r(right - PILL_H, y, PILL_H, PILL_H)));
                    v.push((Hit::Step(-1), self.r(right - PILL_H - 64.0 - PILL_H, y, PILL_H, PILL_H)));
                }
                Control::Chip(text) => {
                    let w = (self.fonts.width(text, 12.5 * s, Face::Medium) / s + 40.0).min(200.0);
                    v.push((Hit::Gpu, self.r(right - w, y, w, PILL_H)));
                }
                Control::Button(text) => {
                    let w = self.fonts.width(text, 12.5 * s, Face::Medium) / s + 28.0;
                    v.push((Hit::Update, self.r(right - w, y, w, PILL_H)));
                }
            }
        }
        v
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.hits().into_iter().find(|(_, r)| gfx::inside(r, x, y)).map(|(h, _)| h)
    }

    // ------------------------------------------------------------- drawing

    fn render(&mut self, pw: u32, ph: u32) -> Pixmap {
        let s = self.scale;
        let mut pm = Pixmap::new(pw.max(1), ph.max(1)).unwrap();
        pm.fill(gfx::rgb(PANEL, 1.0));
        let hits = self.hits();
        self.draw_header(&mut pm, &hits);
        self.draw_button(&mut pm, &hits);
        self.draw_card(&mut pm);
        self.fonts.draw(&mut pm, "Settings", 11.0 * s, Face::Medium, PAD * s, (ROWS_Y - 6.0) * s, S500, 1.0);
        self.draw_rows(&mut pm, &hits);
        // footer
        gfx::fill(&mut pm, gfx::rect(0.0, FOOT_Y * s, pw as f32, 1.0), LINE, 1.0);
        let base = (FOOT_Y + 24.0) * s;
        self.fonts.draw(&mut pm, &format!("EZ-smooth {}", env!("CARGO_PKG_VERSION")), 11.5 * s, Face::Ui, PAD * s, base, S600, 1.0);
        let (right, rc) = match self.refresh_tip() {
            Some(t) => (t, S500),
            None => ("Every real frame shown untouched".to_string(), S600),
        };
        let right = self.fonts.fit(&right, 11.5 * s, Face::Ui, (W - 2.0 * PAD - 110.0) * s);
        let rw = self.fonts.width(&right, 11.5 * s, Face::Ui);
        self.fonts.draw(&mut pm, &right, 11.5 * s, Face::Ui, (W - PAD) * s - rw, base, rc, 1.0);
        pm
    }

    /// While frames are made: the refresh rates that would show them perfectly evenly,
    /// if this one can't (48 fps at 180 Hz alternates 3 and 4 refreshes a frame).
    fn refresh_tip(&self) -> Option<String> {
        let st = &self.status;
        let out = 2.0 * st.src_fps;
        if !st.running || !st.doubling || st.refresh_hz <= 0.0 || out <= 0.0 {
            return None;
        }
        let k = st.refresh_hz / out;
        if (k - k.round()).abs() < 0.02 {
            return None;
        }
        let good: Vec<String> = even_rates(out).iter().take(2).map(|r| r.to_string()).collect();
        (!good.is_empty()).then(|| format!("{} Hz would pace {:.0} fps evenly", good.join(" or "), out))
    }

    fn draw_header(&mut self, pm: &mut Pixmap, hits: &[(Hit, Rect)]) {
        let s = self.scale;
        crate::icon::wordmark(pm, PAD * s, (HEADER / 2.0 + 6.0) * s, 18.0 * s, S100);
        for (h, r) in hits.iter().filter(|(h, _)| matches!(h, Hit::Min | Hit::Close)) {
            let a = self.fades.amount(*h);
            if a > 0.0 {
                gfx::rrect(pm, *r, 6.0 * s, if *h == Hit::Close { gfx::mix(PANEL2, 0x7F1D2D, a) } else { PANEL2 }, a);
            }
            let ic = if *h == Hit::Min { Icon::Minus } else { Icon::X };
            gfx::icon(pm, ic, r.left() + r.width() / 2.0, r.top() + r.height() / 2.0, 18.0 * s, gfx::mix(S400, S100, a), 1.0);
        }
        gfx::fill(pm, gfx::rect(0.0, HEADER * s - 1.0, pm.width() as f32, 1.0), LINE, 1.0);
    }

    fn draw_button(&mut self, pm: &mut Pixmap, hits: &[(Hit, Rect)]) {
        let s = self.scale;
        let Some(&(_, r)) = hits.iter().find(|(h, _)| *h == Hit::Smooth) else { return };
        let a = self.fades.amount(Hit::Smooth);
        let rad = 8.0 * s;
        let (cx, base) = (r.left() + r.width() / 2.0, r.top() + r.height() / 2.0 + 5.0 * s);
        if let Some(t0) = self.countdown {
            // the time left, as a bar filling the button
            let k = (t0.elapsed().as_secs_f32() / COUNTDOWN).min(1.0);
            gfx::rrect(pm, r, rad, PANEL2, 1.0);
            if let Some(path) = gfx::rounded_path(r, rad) {
                let mut mask = tiny_skia::Mask::new(pm.width(), pm.height()).unwrap();
                mask.fill_path(&path, tiny_skia::FillRule::Winding, true, tiny_skia::Transform::identity());
                let fillr = gfx::rect(r.left(), r.top(), r.width() * k, r.height());
                pm.fill_rect(fillr, &gfx::paint(ACCENT_FILL, 0.45), tiny_skia::Transform::identity(), Some(&mask));
            }
            gfx::rstroke(pm, r, rad, 1.0 * s, gfx::mix(ACCENT_FILL, ACCENT, a), 1.0);
            let left = (COUNTDOWN - t0.elapsed().as_secs_f32()).ceil().max(1.0);
            self.fonts.center(pm, &format!("Click the player window\u{2026} {left:.0}"), 14.0 * s, Face::Medium, cx, base, S100, 1.0);
        } else if self.running() {
            gfx::rrect(pm, r, rad, PANEL2, 0.8 + 0.2 * a);
            gfx::rstroke(pm, r, rad, 1.0 * s, gfx::mix(LINE, ROSE, a * 0.8), 1.0);
            let label = "Stop";
            let tw = self.fonts.width(label, 14.0 * s, Face::Medium);
            let x = cx - (tw + 24.0 * s) / 2.0;
            gfx::icon(pm, Icon::Stop, x + 8.0 * s, r.top() + r.height() / 2.0, 18.0 * s, gfx::mix(S300, ROSE, a), 1.0);
            self.fonts.draw(pm, label, 14.0 * s, Face::Medium, x + 24.0 * s, base, gfx::mix(S100, 0xFFFFFF, a), 1.0);
        } else {
            gfx::rrect(pm, r, rad, gfx::mix(ACCENT_FILL, ACCENT, a), 1.0);
            let label = "Smooth a window";
            let tw = self.fonts.width(label, 14.0 * s, Face::Medium);
            let x = cx - (tw + 28.0 * s) / 2.0;
            gfx::icon(pm, Icon::Frames, x + 9.0 * s, r.top() + r.height() / 2.0, 20.0 * s, 0xFFFFFF, 1.0);
            self.fonts.draw(pm, label, 14.0 * s, Face::Medium, x + 28.0 * s, base, 0xFFFFFF, 1.0);
        }
        // the line under it: a message, else how it works
        let (text, color) = match &self.flash {
            Some((t, c, until)) if Instant::now() < *until => (t.clone(), *c),
            _ => {
                let t = if self.countdown.is_some() {
                    "Esc or a second click cancels"
                } else if self.running() {
                    "Ctrl+Alt+F stops it too"
                } else if self.hotkey {
                    "Then click the player within 5 s, or press Ctrl+Alt+F in it"
                } else {
                    "Then click the player within 5 s (Ctrl+Alt+F is taken)"
                };
                (t.to_string(), S500)
            }
        };
        let t = self.fonts.fit(&text, 12.0 * s, Face::Ui, (W - 2.0 * PAD) * s);
        self.fonts.center(pm, &t, 12.0 * s, Face::Ui, cx, (BTN_Y + BTN_H + 20.0) * s, color, 1.0);
    }

    fn draw_card(&mut self, pm: &mut Pixmap) {
        let s = self.scale;
        let r = self.r(PAD, CARD_Y, W - 2.0 * PAD, CARD_H);
        gfx::rrect(pm, r, 10.0 * s, PANEL2, 0.55);
        gfx::rstroke(pm, r, 10.0 * s, 1.0 * s, LINE, 1.0);
        let st = self.status.clone();
        let x = (PAD + 14.0) * s;
        let maxw = (W - 2.0 * PAD - 28.0) * s;
        let line = |n: f32| (CARD_Y + 24.0 + n * 21.0) * s;
        let failed = !st.running && !st.note.is_empty();
        // 1: what is running
        let (dot, title, tcolor) = if st.running {
            (if st.visible { GREEN } else { ACCENT }, if st.visible { st.title.clone() } else { format!("Starting on {}", st.title) }, S100)
        } else if failed {
            (ROSE, "Stopped".to_string(), S100)
        } else {
            (S600, "Ready".to_string(), S300)
        };
        gfx::circle(pm, x + 4.0 * s, line(0.0) - 4.5 * s, 4.0 * s, dot, 1.0);
        let size = if st.running && st.size.0 > 0 { format!("{}\u{d7}{}", st.size.0, st.size.1) } else { String::new() };
        let sw = if size.is_empty() { 0.0 } else { self.fonts.width(&size, 11.5 * s, Face::Mono) + 10.0 * s };
        let t = self.fonts.fit(&title, 13.5 * s, Face::Medium, maxw - 16.0 * s - sw);
        self.fonts.draw(pm, &t, 13.5 * s, Face::Medium, x + 16.0 * s, line(0.0), tcolor, 1.0);
        if !size.is_empty() {
            self.fonts.draw(pm, &size, 11.5 * s, Face::Mono, x + maxw - sw + 10.0 * s, line(0.0), S500, 1.0);
        }
        if st.running {
            // 2: the rates
            let rates = if st.src_fps > 0.0 {
                format!("{:.3} \u{2192} {:.0} fps   {:.0} Hz   RIFE {:.1} ms{}", st.src_fps, st.out_fps, st.refresh_hz, st.rife_ms, if st.half { " (half)" } else { "" })
            } else {
                format!("waiting for frames   {:.0} Hz", st.refresh_hz)
            };
            let t = self.fonts.fit(&rates, 12.0 * s, Face::Mono, maxw);
            self.fonts.draw(pm, &t, 12.0 * s, Face::Mono, x, line(1.0), S300, 1.0);
            // 3: shot changes and frames made (or a note)
            let (t3, c3) = if !st.note.is_empty() {
                (st.note.clone(), S400)
            } else {
                let paused = if st.doubling { String::new() } else { "   (source too fast to double here)".to_string() };
                (format!("{} shot change{} kept clean   {} frames made{paused}", st.cuts, if st.cuts == 1 { "" } else { "s" }, st.made), S400)
            };
            let t = self.fonts.fit(&t3, 12.0 * s, Face::Ui, maxw);
            self.fonts.draw(pm, &t, 12.0 * s, Face::Ui, x, line(2.0), c3, 1.0);
        } else {
            let t2 = "Play a video, press Smooth, then click the player.";
            self.fonts.draw(pm, t2, 12.0 * s, Face::Ui, x, line(1.0), S400, 1.0);
            let (t3, c3) = if failed { (st.note.clone(), ROSE) } else { ("At a shot change the real frame is held, never blended.".to_string(), S500) };
            let t = self.fonts.fit(&t3, 12.0 * s, Face::Ui, maxw);
            self.fonts.draw(pm, &t, 12.0 * s, Face::Ui, x, line(2.0), c3, 1.0);
        }
        // 4: the sound
        let on = self.cfg.settings.sound;
        let (ic, text, color) = match (st.running, on) {
            (_, false) => (Icon::Muted, "Sound not delayed (off in settings)".to_string(), S500),
            (false, true) => (Icon::Speaker, "Sound will be delayed to match the picture".to_string(), S500),
            (true, true) => match st.sound {
                SoundState::Synced => (Icon::Speaker, st.sound_text.clone(), GREEN),
                SoundState::Matching => (Icon::Speaker, st.sound_text.clone(), ACCENT),
                SoundState::Failed => (Icon::Speaker, format!("Sound: {}", st.sound_text), ROSE),
                SoundState::Waiting => (Icon::Speaker, if st.sound_text.is_empty() { "Sound starting".into() } else { st.sound_text.clone() }, S400),
                SoundState::Off => (Icon::Speaker, "Sound starting".to_string(), S400),
            },
        };
        gfx::icon(pm, ic, x + 6.0 * s, line(3.0) - 4.5 * s, 15.0 * s, color, 1.0);
        let t = self.fonts.fit(&text, 12.0 * s, Face::Ui, maxw - 20.0 * s);
        self.fonts.draw(pm, &t, 12.0 * s, Face::Ui, x + 20.0 * s, line(3.0), color, 1.0);
    }

    fn draw_rows(&mut self, pm: &mut Pixmap, hits: &[(Hit, Rect)]) {
        let s = self.scale;
        for (i, (label, sub, ctl)) in self.rows().into_iter().enumerate() {
            let y = ROWS_Y + i as f32 * ROW_H;
            if i > 0 {
                gfx::fill(pm, gfx::rect(PAD * s, y * s, (W - 2.0 * PAD) * s, 1.0), LINE, 0.6);
            }
            self.fonts.draw(pm, label, 13.0 * s, Face::Medium, PAD * s, (y + 19.0) * s, S100, 1.0);
            // the sub-line stops short of the control
            let ctl_left = hits.iter().filter(|(h, _)| matches!(h, Hit::Opt(r, _) if *r as usize == i) || (i == 3 && matches!(h, Hit::Step(_))) || (i == 4 && *h == Hit::Gpu) || (i == 6 && *h == Hit::Update)).map(|(_, r)| r.left()).fold(f32::MAX, f32::min);
            let subw = (ctl_left - 12.0 * s - PAD * s).max(40.0 * s);
            let t = self.fonts.fit(&sub, 11.5 * s, Face::Ui, subw);
            self.fonts.draw(pm, &t, 11.5 * s, Face::Ui, PAD * s, (y + 35.0) * s, S500, 1.0);
            match ctl {
                Control::Pills(opts, chosen) => {
                    for (h, r) in hits.iter().filter(|(h, _)| matches!(h, Hit::Opt(r, _) if *r as usize == i)) {
                        let Hit::Opt(_, k) = h else { continue };
                        let on = *k as usize == chosen;
                        let a = self.fades.amount(*h);
                        if on {
                            gfx::rrect(pm, *r, 6.0 * s, ACCENT_FILL, 1.0);
                        } else {
                            gfx::rrect(pm, *r, 6.0 * s, PANEL2, 0.7 + 0.3 * a);
                            gfx::rstroke(pm, *r, 6.0 * s, 1.0 * s, gfx::mix(LINE, S600, a), 1.0);
                        }
                        let c = if on { 0xFFFFFF } else { gfx::mix(S300, S100, a) };
                        self.fonts.center(pm, opts[*k as usize], 12.5 * s, Face::Medium, r.left() + r.width() / 2.0, r.top() + 18.5 * s, c, 1.0);
                    }
                }
                Control::Stepper(text) => {
                    let mut mid = (0.0, 0.0);
                    for (h, r) in hits.iter().filter(|(h, _)| matches!(h, Hit::Step(_))) {
                        let a = self.fades.amount(*h);
                        gfx::rrect(pm, *r, 6.0 * s, PANEL2, 0.7 + 0.3 * a);
                        gfx::rstroke(pm, *r, 6.0 * s, 1.0 * s, gfx::mix(LINE, S600, a), 1.0);
                        let ic = if *h == Hit::Step(1) { Icon::Plus } else { Icon::Minus };
                        gfx::icon(pm, ic, r.left() + r.width() / 2.0, r.top() + r.height() / 2.0, 14.0 * s, gfx::mix(S300, S100, a), 1.0);
                        if *h == Hit::Step(-1) {
                            mid.0 = r.right();
                        } else {
                            mid.1 = r.left();
                        }
                    }
                    let zero = self.cfg.settings.sound_offset_ms == 0.0;
                    self.fonts.center(pm, &text, 12.5 * s, Face::Medium, (mid.0 + mid.1) / 2.0, (y + ROW_H / 2.0 + 4.5) * s, if zero { S300 } else { S100 }, 1.0);
                }
                Control::Chip(text) => {
                    if let Some((h, r)) = hits.iter().find(|(h, _)| *h == Hit::Gpu) {
                        let a = self.fades.amount(*h);
                        gfx::rrect(pm, *r, 6.0 * s, PANEL2, 0.7 + 0.3 * a);
                        gfx::rstroke(pm, *r, 6.0 * s, 1.0 * s, gfx::mix(LINE, S600, a), 1.0);
                        let t = self.fonts.fit(&text, 12.5 * s, Face::Medium, r.width() - 36.0 * s);
                        self.fonts.draw(pm, &t, 12.5 * s, Face::Medium, r.left() + 12.0 * s, r.top() + 18.5 * s, gfx::mix(S300, S100, a), 1.0);
                        gfx::icon(pm, Icon::Chevron, r.right() - 15.0 * s, r.top() + r.height() / 2.0, 14.0 * s, gfx::mix(S400, S100, a), 1.0);
                    }
                }
                Control::Button(text) => {
                    if let Some((h, r)) = hits.iter().find(|(h, _)| *h == Hit::Update) {
                        let a = self.fades.amount(*h);
                        let busy = matches!(self.update, Upd::Checking | Upd::Downloading(_));
                        let found = matches!(self.update, Upd::Found(_));
                        if found {
                            gfx::rrect(pm, *r, 6.0 * s, ACCENT_FILL, 0.85 + 0.15 * a);
                        } else {
                            gfx::rrect(pm, *r, 6.0 * s, PANEL2, 0.7 + 0.3 * a);
                            gfx::rstroke(pm, *r, 6.0 * s, 1.0 * s, gfx::mix(LINE, S600, a), 1.0);
                        }
                        let c = if busy { S500 } else if found { 0xFFFFFF } else { gfx::mix(S300, S100, a) };
                        self.fonts.center(pm, &text, 12.5 * s, Face::Medium, r.left() + r.width() / 2.0, r.top() + 18.5 * s, c, 1.0);
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------- painting

    fn redraw(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// Keeps the frame timer on while something moves.
    fn animate(&self) {
        unsafe {
            if self.fades.moving() || self.countdown.is_some() || self.flash.as_ref().is_some_and(|f| Instant::now() < f.2) {
                SetTimer(Some(self.hwnd), TIMER_ANIM, 16, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_ANIM);
            }
        }
    }

    fn paint(&mut self) {
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(self.hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let (pw, ph) = ((rc.right - rc.left).max(1) as u32, (rc.bottom - rc.top).max(1) as u32);
            let pm = self.render(pw, ph);
            self.bits.clear();
            self.bits.extend(pm.pixels().iter().map(|p| 0xFF00_0000 | (p.red() as u32) << 16 | (p.green() as u32) << 8 | p.blue() as u32));
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: pw as i32, biHeight: -(ph as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
                ..Default::default()
            };
            SetDIBitsToDevice(hdc, 0, 0, pw, ph, 0, 0, 0, ph, self.bits.as_ptr() as _, &bi, DIB_RGB_COLORS);
            let _ = EndPaint(self.hwnd, &ps);
        }
    }

    // ------------------------------------------------------------- input

    fn mouse_move(&mut self, x: i32, y: i32) {
        if !self.tracking {
            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking = true;
        }
        let h = self.hit(x as f32, y as f32);
        if self.fades.set(h) {
            self.redraw();
            self.animate();
        }
    }

    fn leave(&mut self) {
        self.tracking = false;
        if self.fades.set(None) {
            self.redraw();
            self.animate();
        }
    }

    fn configure(&mut self) {
        self.cfg.save();
        self.engine.send(Cmd::Configure(self.cfg.settings.clone()));
        self.redraw();
    }

    fn say(&mut self, text: &str, color: u32) {
        self.flash = Some((text.to_string(), color, Instant::now() + std::time::Duration::from_secs(4)));
        self.redraw();
        self.animate();
    }

    fn click(&mut self, h: Hit) -> After {
        match h {
            Hit::Close => return After::Close,
            Hit::Min => return After::Minimize,
            Hit::Smooth => {
                if self.countdown.take().is_some() {
                    // a second click cancels
                } else if self.running() {
                    self.engine.send(Cmd::Stop);
                    self.status.running = false;
                } else {
                    self.countdown = Some(Instant::now());
                    self.flash = None;
                }
                self.animate();
                self.poll_soon();
            }
            Hit::Opt(row, k) => {
                let s = &mut self.cfg.settings;
                match row {
                    0 => s.flow = [Flow::Auto, Flow::Full, Flow::Half][k as usize],
                    1 => s.lookahead_ms = LOOKAHEADS[k as usize],
                    2 => s.sound = k == 0,
                    5 => s.fps_counter = k == 1,
                    _ => {}
                }
                self.configure();
            }
            Hit::Step(d) => {
                let s = &mut self.cfg.settings;
                s.sound_offset_ms = (s.sound_offset_ms + 5.0 * d as f64).clamp(-200.0, 200.0);
                self.configure();
            }
            Hit::Update => match self.update {
                Upd::Checking | Upd::Downloading(_) => {}
                Upd::Found(_) => return After::UpdateAsk,
                _ => {
                    self.update = Upd::Checking;
                    let hwnd = self.hwnd.0 as isize;
                    std::thread::spawn(move || {
                        let r = crate::update::latest();
                        *UPD_DONE.lock().unwrap() = Some(UpdDone::Checked(r));
                        unsafe {
                            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_UPDATE, WPARAM(0), LPARAM(0));
                        }
                    });
                }
            },
            Hit::Gpu => {
                if let Some((_, r)) = self.hits().into_iter().find(|(h, _)| *h == Hit::Gpu) {
                    let mut pt = POINT { x: r.left() as i32, y: r.bottom() as i32 + 2 };
                    unsafe {
                        let _ = ClientToScreen(self.hwnd, &mut pt);
                    }
                    return After::GpuMenu(pt.x, pt.y);
                }
            }
        }
        self.redraw();
        After::Nothing
    }

    /// Starts on `target`, if it can be the player.
    fn start_on(&mut self, target: HWND, hotkey: bool) {
        let class = class_name(target);
        if target.is_invalid() {
            self.say("No window was in front", AMBER);
        } else if target == self.hwnd {
            self.say(if hotkey { "Press Ctrl+Alt+F with the player in front" } else { "That's EZ-smooth itself: click the player during the countdown" }, AMBER);
        } else if ["Shell_TrayWnd", "Shell_SecondaryTrayWnd", "Progman", "WorkerW"].contains(&class.as_str()) {
            self.say("Click the player's window, not the desktop or taskbar", AMBER);
        } else {
            self.engine.send(Cmd::Start(target.0 as isize));
            self.status.running = true;
            self.status.visible = false;
            self.status.note.clear();
            self.status.title = engine::window_title(target);
            self.poll_soon();
        }
        self.redraw();
    }

    /// The hotkey: stops, or starts on the window in front.
    fn hotkey(&mut self) {
        self.countdown = None;
        if self.running() {
            self.engine.send(Cmd::Stop);
            self.status.running = false;
            self.redraw();
            self.poll_soon();
        } else {
            let fg = unsafe { GetForegroundWindow() };
            self.start_on(fg, true);
        }
        self.animate();
    }

    fn tick(&mut self) {
        if let Some(t0) = self.countdown {
            if t0.elapsed().as_secs_f32() >= COUNTDOWN {
                self.countdown = None;
                let fg = unsafe { GetForegroundWindow() };
                self.start_on(fg, false);
            }
        }
        self.redraw();
        self.animate();
    }

    fn poll_soon(&self) {
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_POLL, 250, None);
        }
    }

    /// Reads the engine's status; redraws if anything shown changed.
    fn poll(&mut self) {
        let st = self.engine.status();
        if st != self.status {
            self.status = st;
            self.redraw();
        }
        let every = if self.status.running { 500 } else { 1000 };
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_POLL, every, None);
        }
    }

    fn dpi_changed(&mut self, dpi: u32, suggested: &RECT) {
        self.scale = dpi.max(96) as f32 / 96.0;
        let (w, h) = ((W * self.scale).round() as i32, (H * self.scale).round() as i32);
        unsafe {
            let _ = SetWindowPos(self.hwnd, None, suggested.left, suggested.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
        }
        self.redraw();
    }

    fn remember_place(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            if IsIconic(self.hwnd).as_bool() || GetWindowRect(self.hwnd, &mut rc).is_err() {
                return;
            }
        }
        self.cfg.pos = Some((rc.left, rc.top));
    }
}

/// Dark context menus, as the rest of Windows 11 in dark mode (uxtheme's unnamed
/// SetPreferredAppMode, ordinal 135; FlushMenuThemes, 136).
fn dark_menus() {
    unsafe {
        let Ok(m) = LoadLibraryW(w!("uxtheme.dll")) else { return };
        if let Some(f) = GetProcAddress(m, PCSTR_ORD(135)) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            f(2);
        }
        if let Some(f) = GetProcAddress(m, PCSTR_ORD(136)) {
            let f: unsafe extern "system" fn() = std::mem::transmute(f);
            f();
        }
    }
}

#[allow(non_snake_case)]
fn PCSTR_ORD(n: usize) -> windows::core::PCSTR {
    windows::core::PCSTR(n as *const u8)
}

fn gpu_menu(hwnd: HWND, x: i32, y: i32) {
    let Some((adapters, cur)) = with_app(|a| (a.adapters.clone(), a.cfg.settings.gpu.clone())) else { return };
    let cmd = unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let auto = wide("Automatic (the fastest)");
        let _ = AppendMenuW(m, MF_STRING | if cur.is_empty() { MF_CHECKED } else { MF_UNCHECKED }, 1, PCWSTR(auto.as_ptr()));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        let names: Vec<Vec<u16>> = adapters.iter().map(|a| wide(a)).collect();
        for (i, (a, n)) in adapters.iter().zip(&names).enumerate() {
            let _ = AppendMenuW(m, MF_STRING | if *a == cur { MF_CHECKED } else { MF_UNCHECKED }, 2 + i, PCWSTR(n.as_ptr()));
        }
        let _ = SetForegroundWindow(hwnd);
        let c = TrackPopupMenuEx(m, (TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN).0, x, y, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
        c.0 as usize
    };
    if cmd == 0 {
        return;
    }
    with_app(|a| {
        a.cfg.settings.gpu = if cmd == 1 { String::new() } else { adapters.get(cmd - 2).cloned().unwrap_or_default() };
        a.configure();
    });
}

fn ask(hwnd: HWND, text: &str) -> bool {
    let (t, c) = (wide(text), wide("EZ-smooth"));
    unsafe { MessageBoxW(Some(hwnd), PCWSTR(t.as_ptr()), PCWSTR(c.as_ptr()), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

/// A newer release was found: download it only if the user says yes.
fn update_ask(hwnd: HWND) {
    let Some(Some((version, url, name))) = with_app(|a| match &a.update {
        Upd::Found(r) => Some((r.version.clone(), r.url.clone(), r.name.clone())),
        _ => None,
    }) else {
        return;
    };
    let text = format!(
        "EZ-smooth {version} is available (you have {}).\n\nDownload it from GitHub now? It is saved next to this one as {name}; this version stays as it is.",
        env!("CARGO_PKG_VERSION")
    );
    if !ask(hwnd, &text) {
        return;
    }
    with_app(|a| {
        a.update = Upd::Downloading(version.clone());
        a.redraw();
    });
    let h = hwnd.0 as isize;
    std::thread::spawn(move || {
        let r = crate::update::download(&crate::update::Release { version, url, name });
        *UPD_DONE.lock().unwrap() = Some(UpdDone::Downloaded(r));
        unsafe {
            let _ = PostMessageW(Some(HWND(h as _)), WM_UPDATE, WPARAM(0), LPARAM(0));
        }
    });
}

/// A check or download finished.
fn update_done(hwnd: HWND) {
    let Some(done) = UPD_DONE.lock().unwrap().take() else { return };
    match done {
        UpdDone::Checked(r) => {
            with_app(|a| {
                a.update = match r {
                    Ok(r) if crate::update::newer(&r.version) => Upd::Found(r),
                    Ok(_) => Upd::Current,
                    Err(e) => Upd::Failed(e),
                };
                a.redraw();
            });
        }
        UpdDone::Downloaded(Err(e)) => {
            with_app(|a| {
                a.update = Upd::Failed(e);
                a.redraw();
            });
        }
        UpdDone::Downloaded(Ok(path)) => {
            with_app(|a| {
                a.update = Upd::Current;
                a.redraw();
            });
            let text = format!("Saved as {}.\n\nOpen the new version now? This one closes.", path.display());
            if ask(hwnd, &text) {
                unsafe {
                    let m = MUTEX.swap(0, Relaxed);
                    if m != 0 {
                        let _ = CloseHandle(HANDLE(m as _));
                    }
                    let _ = DestroyWindow(hwnd);
                }
                let _ = std::process::Command::new(&path).spawn();
            }
        }
    }
}

fn run_after(hwnd: HWND, a: After) {
    unsafe {
        match a {
            After::Nothing => {}
            After::Close => {
                let _ = DestroyWindow(hwnd);
            }
            After::Minimize => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            After::GpuMenu(x, y) => gpu_menu(hwnd, x, y),
            After::UpdateAsk => update_ask(hwnd),
        }
    }
}

// ------------------------------------------------------------------ the notification-area icon

/// Clicks on the icon in the notification area ("hidden icons").
const WM_TRAY: u32 = WM_APP + 1;
/// Explorer's message after it restarts: the icon has to be added again.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static TRAY_ICON: AtomicIsize = AtomicIsize::new(0);

fn tray_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: HICON(TRAY_ICON.load(Relaxed) as _),
        ..Default::default()
    };
    for (i, c) in "EZ-smooth".encode_utf16().enumerate() {
        d.szTip[i] = c;
    }
    d
}

fn tray_add(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &tray_data(hwnd));
    }
}

fn tray_remove(hwnd: HWND) {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &tray_data(hwnd));
    }
}

fn show_window(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
    }
}

/// The icon's right-click menu: open, smooth or stop, exit.
fn tray_menu(hwnd: HWND) {
    let running = with_app(|a| a.running()).unwrap_or(false);
    let cmd = unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let open = wide("Open EZ-smooth");
        let smooth = wide(if running { "Stop" } else { "Smooth a window" });
        let exit = wide("Exit");
        let _ = AppendMenuW(m, MF_STRING, 1, PCWSTR(open.as_ptr()));
        let _ = AppendMenuW(m, MF_STRING, 2, PCWSTR(smooth.as_ptr()));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(m, MF_STRING, 3, PCWSTR(exit.as_ptr()));
        let _ = SetMenuDefaultItem(m, 1, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let c = TrackPopupMenuEx(m, (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN).0, pt.x, pt.y, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
        c.0
    };
    match cmd {
        1 => show_window(hwnd),
        2 => {
            // starting needs the window for the countdown; stopping doesn't
            if !running {
                show_window(hwnd);
            }
            if let Some(after) = with_app(|a| a.click(Hit::Smooth)) {
                run_after(hwnd, after);
            }
        }
        3 => unsafe {
            let _ = DestroyWindow(hwnd);
        },
        _ => {}
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_UPDATE {
        update_done(hwnd);
        return LRESULT(0);
    }
    if msg == WM_TRAY {
        match lp.0 as u32 {
            WM_LBUTTONUP => show_window(hwnd),
            WM_RBUTTONUP | WM_CONTEXTMENU => tray_menu(hwnd),
            _ => {}
        }
        return LRESULT(0);
    }
    if msg != 0 && msg == TASKBAR_CREATED.load(Relaxed) {
        tray_add(hwnd);
        return LRESULT(0);
    }
    match msg {
        // the whole window is ours to draw (Windows keeps the frame's shadow and corners)
        WM_NCCALCSIZE if wp.0 != 0 => return LRESULT(0),
        WM_NCACTIVATE => return DefWindowProcW(hwnd, msg, wp, LPARAM(-1)),
        WM_NCHITTEST => {
            let mut pt = POINT { x: lo(lp.0), y: hi(lp.0) };
            let _ = ScreenToClient(hwnd, &mut pt);
            let r = with_app(|a| {
                let (x, y) = (pt.x as f32, pt.y as f32);
                if y < HEADER * a.scale && a.hit(x, y).is_none() {
                    HTCAPTION
                } else {
                    HTCLIENT
                }
            });
            return LRESULT(r.unwrap_or(HTCLIENT) as isize);
        }
        // no maximizing from the caption
        WM_NCLBUTTONDBLCLK => return LRESULT(0),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            if with_app(|a| a.paint()).is_none() {
                let _ = ValidateRect(Some(hwnd), None);
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            with_app(|a| a.mouse_move(lo(lp.0), hi(lp.0)));
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            with_app(|a| a.leave());
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            with_app(|a| {
                a.press = a.hit(lo(lp.0) as f32, hi(lp.0) as f32);
                if a.press.is_some() {
                    SetCapture(hwnd);
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let after = with_app(|a| {
                let h = a.hit(lo(lp.0) as f32, hi(lp.0) as f32);
                match a.press.take() {
                    Some(p) if Some(p) == h => a.click(p),
                    _ => After::Nothing,
                }
            });
            if let Some(after) = after {
                run_after(hwnd, after);
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            let vk = wp.0 as u16;
            with_app(|a| {
                if vk == VK_ESCAPE.0 && a.countdown.take().is_some() {
                    a.redraw();
                    a.animate();
                }
            });
            return LRESULT(0);
        }
        WM_HOTKEY => {
            if wp.0 as i32 == HOTKEY_ID {
                with_app(|a| a.hotkey());
            }
            return LRESULT(0);
        }
        WM_TIMER => {
            match wp.0 {
                TIMER_ANIM => {
                    with_app(|a| a.tick());
                }
                TIMER_POLL => {
                    with_app(|a| a.poll());
                }
                _ => {}
            }
            return LRESULT(0);
        }
        WM_DPICHANGED => {
            let r = *(lp.0 as *const RECT);
            with_app(|a| a.dpi_changed(hi(wp.0 as isize) as u32, &r));
            return LRESULT(0);
        }
        WM_EXITSIZEMOVE => {
            with_app(|a| {
                a.remember_place();
                a.cfg.save();
            });
        }
        WM_QUERYENDSESSION => return LRESULT(1),
        WM_ENDSESSION => {
            if wp.0 != 0 {
                // Windows is ending: put the player's sound back now
                APP.with(|a| drop(a.borrow_mut().take()));
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            return LRESULT(0);
        }
        WM_DESTROY => {
            tray_remove(hwnd);
            let app = APP.with(|a| a.borrow_mut().take());
            if let Some(mut a) = app {
                a.remember_place();
                a.cfg.save();
                // dropping the engine stops it and puts the player's sound back
                drop(a);
            }
            PostQuitMessage(0);
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// An HICON from a pixmap (straight-alpha BGRA, as Windows wants).
fn hicon(pm: &Pixmap) -> Option<HICON> {
    unsafe {
        let (w, h) = (pm.width() as i32, pm.height() as i32);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let dc = GetDC(None);
        let color = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok();
        ReleaseDC(None, dc);
        let color = color?;
        let dst = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
        for (i, p) in pm.pixels().iter().enumerate() {
            let c = p.demultiply();
            dst[i * 4] = c.blue();
            dst[i * 4 + 1] = c.green();
            dst[i * 4 + 2] = c.red();
            dst[i * 4 + 3] = c.alpha();
        }
        let mask = CreateBitmap(w, h, 1, 1, None);
        let ii = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(mask.into());
        let _ = DeleteObject(color.into());
        icon
    }
}

/// Runs the window until it is closed.
pub fn run() {
    unsafe {
        // One window: a second start brings the first to the front.
        let mutex = CreateMutexW(None, false, w!("Local\\EZ-smooth-single-instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(CLASS, PCWSTR::null()) {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
            return;
        }
        MUTEX.store(mutex.map_or(0, |m| m.0 as isize), Relaxed);
        // a run that was cut short may have left a player turned down
        crate::audio::restore_journal();
        dark_menus();
        let Ok(inst) = GetModuleHandleW(None) else { return };
        let big = hicon(&crate::icon::draw(GetSystemMetrics(SM_CXICON).max(32) as u32));
        let small = hicon(&crate::icon::draw(GetSystemMetrics(SM_CXSMICON).max(16) as u32));
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            hIcon: big.unwrap_or_default(),
            hIconSm: small.unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        });
        let cfg = Config::load();
        // Created at 96 dpi size first; the real size follows once its monitor is known.
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!("EZ-smooth"), WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX, 0, 0, W as i32, H as i32, None, None, Some(inst.into()), None) else { return };
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let (ww, wh) = ((W * scale).round() as i32, (H * scale).round() as i32);
        // the saved place if it is still on a screen, else the middle of the work area
        let (x, y) = match cfg.pos {
            Some((x, y)) if !MonitorFromPoint(POINT { x: x + 40, y: y + 20 }, MONITOR_DEFAULTTONULL).is_invalid() => (x, y),
            _ => {
                let mut wa = RECT::default();
                let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut wa as *mut RECT as _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
                ((wa.left + wa.right - ww) / 2, (wa.top + wa.bottom - wh) / 2)
            }
        };
        let _ = SetWindowPos(hwnd, None, x, y, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);
        // Windows 11: dark frame, rounded corners, a hairline border in the palette's line
        // colour, and the frame's shadow (kept by a sliver of frame in the client area).
        let dark: BOOL = true.into();
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as _, 4);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as _, 4);
        let border = COLORREF(((LINE & 0xFF) << 16) | (LINE & 0xFF00) | ((LINE >> 16) & 0xFF));
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &border as *const _ as _, 4);
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let hotkey = RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'F' as u32).is_ok();
        let engine = Engine::spawn(cfg.settings.clone());
        let app = App {
            hwnd,
            engine,
            cfg,
            fonts: Fonts::new(),
            scale,
            fades: Fades::default(),
            tracking: false,
            press: None,
            countdown: None,
            status: Status::default(),
            adapters: crate::gpu::adapters(),
            flash: None,
            hotkey,
            update: Upd::Idle,
            bits: Vec::new(),
        };
        APP.with(|a| *a.borrow_mut() = Some(app));
        let _ = ShowWindow(hwnd, SW_SHOW);
        // the icon in the notification area ("hidden icons")
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Relaxed);
        TRAY_ICON.store(small.map_or(0, |i| i.0 as isize), Relaxed);
        tray_add(hwnd);
        with_app(|a| a.poll());
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
