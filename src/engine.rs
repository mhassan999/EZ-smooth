//! The live engine. It captures the player's window, recovers the video's frame clock,
//! finds shot changes, makes the in-between frames with RIFE on the GPU and shows real and
//! generated frames on a steady grid, a fixed look-ahead behind the player:
//!
//!   capture -> crop to the client area -> GPU analysis (duplicate check + thumbnail)
//!   -> commit (steady clock time, cut check against the previous frame)
//!   -> RIFE for the pair, in short slices so other GPU work never waits long
//!   -> each picture is queued with the compositor for the refresh it belongs at: real
//!      frame k at t_k + look-ahead, the generated one at the pair's midpoint + look-ahead.
//!
//! Real frames are copied to the screen untouched. A generated frame is shown only if it
//! was ready in time and the pair isn't a cut; otherwise the real frame simply stays up.
//! Pictures are queued tens of ms before they are due and the compositor puts each up at
//! its refresh, so a busy moment can't make one late; present statistics confirm it.
//!
//! The player's sound is delayed by exactly as much as its picture (audio.rs): how far
//! each real frame goes up after the player showed it is measured all the time, and the
//! sound follows that.

use crate::audio::{self, AudioDelay};
use crate::capture::{self, Capture};
use crate::clock::Clock;
use crate::detect::{Cuts, Thumb};
use crate::display::{now, Display, VBlank};
use crate::gpu::{Buf, Gpu, Timer};
use crate::present::Presenter;
use crate::rife::{Rife, Shaders, Weights};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use windows::core::Result;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::core::w;
use windows::Win32::System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flow {
    /// full resolution up to about 1080p, half above
    Auto,
    Full,
    Half,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub flow: Flow,
    /// how far behind the player the output runs (ms)
    pub lookahead_ms: f64,
    /// adapter name ("" = the high-performance one)
    pub gpu: String,
    /// delay the player's sound with the picture
    pub sound: bool,
    /// added to the sound's delay (ms), for a player whose own sound and picture are off
    pub sound_offset_ms: f64,
    /// the frame rate shown over the video
    pub fps_counter: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { flow: Flow::Auto, lookahead_ms: 80.0, gpu: String::new(), sound: true, sound_offset_ms: 0.0, fps_counter: false }
    }
}

/// How the sound is doing, for the interface.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SoundState {
    /// not delayed (switched off, or nothing running)
    #[default]
    Off,
    /// starting, or the player has made no sound yet
    Waiting,
    /// delayed, timing being matched to the mixer
    Matching,
    /// delayed in step with the picture
    Synced,
    /// can't be delayed (see the text)
    Failed,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Status {
    pub running: bool,
    pub visible: bool,
    pub title: String,
    pub size: (u32, u32),
    pub half: bool,
    pub src_fps: f64,
    pub out_fps: f64,
    pub rife_ms: f64,
    pub refresh_hz: f64,
    pub hdr: bool,
    pub cuts: u64,
    pub unsure: u64,
    pub late: u64,
    pub made: u64,
    /// pictures that reached the screen a refresh off their slot
    pub slips: u64,
    /// pictures replaced before reaching the screen
    pub dropped: u64,
    pub gpu: String,
    pub note: String,
    /// how far the picture trails the player (ms, measured)
    pub delay_ms: f64,
    /// frames are being made (off when the source is too fast for 2x at this refresh rate)
    pub doubling: bool,
    pub sound: SoundState,
    /// the sound's state in words (a problem, or the delay)
    pub sound_text: String,
}

pub enum Cmd {
    Start(isize),
    Stop,
    Configure(Settings),
    Quit,
}

pub struct Engine {
    tx: Sender<Cmd>,
    wake: isize,
    pub status: Arc<Mutex<Status>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Engine {
    pub fn spawn(settings: Settings) -> Engine {
        let (tx, rx) = mpsc::channel();
        let wake = unsafe { CreateEventW(None, false, false, None) }.expect("event").0 as isize;
        let status = Arc::new(Mutex::new(Status::default()));
        let st = status.clone();
        let thread = std::thread::Builder::new().name("engine".into()).spawn(move || run(rx, HANDLE(wake as _), st, settings)).unwrap();
        Engine { tx, wake, status, thread: Some(thread) }
    }

    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
        unsafe {
            let _ = SetEvent(HANDLE(self.wake as _));
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The player's sound, delayed to match the picture. Held across sessions on the same
/// window (a resize rebuilds the session, not this).
struct Sound {
    hwnd: isize,
    delay: AudioDelay,
    /// the delay asked for (ms)
    set: f64,
}

impl Sound {
    fn start(hwnd: isize, ms: f64) -> Sound {
        let pid = audio::player_process(HWND(hwnd as _));
        Sound { hwnd, delay: AudioDelay::start(pid, ms), set: ms }
    }

    /// Asks for `ms`. Small changes are left alone: each change is a jump in the sound.
    fn want(&mut self, ms: f64) {
        if (ms - self.set).abs() > 1.5 {
            self.delay.set_delay(ms);
            self.set = ms;
        }
    }

    fn state(&self, picture_ms: f64) -> (SoundState, String) {
        let a = self.delay.status.lock().unwrap().clone();
        if !a.running {
            return if a.note.is_empty() { (SoundState::Waiting, "Starting".into()) } else { (SoundState::Failed, a.note) };
        }
        if a.sessions == 0 {
            return (SoundState::Waiting, "Waiting for the player's sound".into());
        }
        if picture_ms > 0.0 && a.delay_ms > picture_ms + 3.0 {
            // the device can't hold the sound back so little
            return (SoundState::Failed, format!("{:.0} ms late: this sound device needs a look-ahead of {:.0} ms or more", a.delay_ms - picture_ms, a.min_ms.ceil()));
        }
        if a.locked {
            (SoundState::Synced, format!("In sync, {:.0} ms behind the player", a.delay_ms))
        } else {
            (SoundState::Matching, format!("{:.0} ms behind the player, matching", a.delay_ms))
        }
    }
}

/// Device-wide state that outlives sessions.
struct Core {
    g: Gpu,
    sh: Shaders,
    wt: Weights,
}

enum End {
    Stop,
    Quit,
    Restart,
    Switch(isize),
}

fn run(rx: Receiver<Cmd>, wake: HANDLE, status: Arc<Mutex<Status>>, mut settings: Settings) {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    // Pictures are queued a refresh or two ahead: the thread must wake on time.
    let mut task = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Playback"), &mut task) }.ok();
    run_loop(rx, wake, status, &mut settings);
    if let Some(h) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
}

fn run_loop(rx: Receiver<Cmd>, wake: HANDLE, status: Arc<Mutex<Status>>, settings: &mut Settings) {
    let mut core: Option<Core> = None;
    let mut next: Option<isize> = None;
    let mut sound: Option<Sound> = None;
    loop {
        let cmd = match next.take() {
            Some(h) => Cmd::Start(h),
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        match cmd {
            Cmd::Quit => return,
            Cmd::Stop => {}
            Cmd::Configure(s) => {
                if s.gpu != settings.gpu {
                    core = None;
                }
                *settings = s;
            }
            Cmd::Start(h) => {
                if core.is_none() {
                    match (|| -> Result<Core> {
                        let g = Gpu::new(Some(&settings.gpu))?;
                        let sh = Shaders::new(&g)?;
                        let wt = Weights::new(&g)?;
                        Ok(Core { g, sh, wt })
                    })() {
                        Ok(c) => core = Some(c),
                        Err(e) => {
                            status.lock().unwrap().note = format!("GPU unavailable: {e}");
                            continue;
                        }
                    }
                }
                let c = core.as_ref().unwrap();
                status.lock().unwrap().gpu = c.g.name.clone();
                loop {
                    let r = Session::new(c, HWND(h as _), settings, wake, &status).and_then(|mut s| s.run(&rx, settings, &status, &mut sound));
                    match r {
                        Ok(End::Restart) => continue,
                        Ok(End::Stop) => break,
                        Ok(End::Quit) => {
                            drop(sound.take());
                            status.lock().unwrap().running = false;
                            return;
                        }
                        Ok(End::Switch(h2)) => {
                            next = Some(h2);
                            break;
                        }
                        Err(e) => {
                            status.lock().unwrap().note = format!("Stopped: {e}");
                            break;
                        }
                    }
                }
                // stopped: the player's own sound comes back
                drop(sound.take());
                let mut st = status.lock().unwrap();
                st.running = false;
                st.visible = false;
                st.sound = SoundState::Off;
                st.sound_text.clear();
            }
        }
    }
}

// ------------------------------------------------------------------ geometry

#[derive(Clone, Copy, PartialEq, Debug)]
struct Geo {
    /// client area on screen
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    /// client area inside the captured frame
    ox: i32,
    oy: i32,
}

fn geometry(hwnd: HWND) -> Option<Geo> {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as _, 4).is_ok() && cloaked != 0 {
            return None;
        }
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc).ok()?;
        let mut p = POINT::default();
        if !ClientToScreen(hwnd, &mut p).as_bool() {
            return None;
        }
        let mut fb = RECT::default();
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut fb as *mut _ as _, std::mem::size_of::<RECT>() as u32).ok()?;
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        if w < 64 || h < 64 {
            return None;
        }
        Some(Geo { x: p.x, y: p.y, w: w as u32, h: h as u32, ox: p.x - fb.left, oy: p.y - fb.top })
    }
}

pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

// ------------------------------------------------------------------ session

const SRC_SLOTS: usize = 10;
const MID_SLOTS: usize = 3;
/// Output buffers to start with (the presenter adds more if a fast source needs them).
const OUT_BUFFERS: usize = 8;
/// A captured frame differing from the previous one in fewer pixels than this (per
/// million) is the same picture presented again (or only a blinking caret changed).
const DUP_PPM: u64 = 50;
/// Mean |warp0 - warp1| (luma, 0..1) above which RIFE couldn't line the frames up.
const UNSURE: f32 = 0.06;
/// Calibrated GPU time per RIFE slice (ms): our other GPU work never waits longer.
const SLICE_MS: f64 = 4.0;

struct Tex {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    rtv: ID3D11RenderTargetView,
}

impl Tex {
    fn new(g: &Gpu, w: u32, h: u32) -> Result<Tex> {
        let tex = g.texture(w, h, None)?;
        Ok(Tex { srv: g.srv(&tex)?, rtv: g.rtv(&tex)?, tex })
    }
}

/// The generated frame between a source frame and the next one.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Mid {
    /// waiting for the next frame
    Open,
    /// RIFE is making it
    Queued,
    /// made, in mid slot n
    Ready(usize),
    /// handed to the compositor
    Sent,
    /// not shown: shot change, RIFE unsure, gap in the video, not ready in time,
    /// interpolation off, no refresh of its own between the two real frames
    Cut,
    Unsure,
    Gap,
    Late,
    Off,
    Tight,
}

struct Src {
    seq: u64,
    slot: usize,
    t: f64,
    thumb: Thumb,
    mid: Mid,
}

struct Pending {
    slot: usize,
    raw: f64,
    first: bool,
}

struct Job {
    a: u64,
    mid: usize,
    next: usize,
    fence: u64,
    inflight: bool,
    started: f64,
}

/// A picture of the output timeline.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pic {
    Src(u64),
    Mid(u64),
}

fn tag(p: Pic) -> u64 {
    match p {
        Pic::Src(s) => s << 1,
        Pic::Mid(s) => (s << 1) | 1,
    }
}

fn untag(t: u64) -> Pic {
    if t & 1 == 0 {
        Pic::Src(t >> 1)
    } else {
        Pic::Mid(t >> 1)
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AnalyzeParams {
    ow: u32,
    oh: u32,
    rest: [u32; 10],
}

#[derive(Default)]
struct Counts {
    cuts: u64,
    unsure: u64,
    late: u64,
    made: u64,
    /// pictures that reached the screen a refresh off the one they were queued for
    slips: u64,
    /// pictures replaced before they reached the screen
    dropped: u64,
}

struct Session<'a> {
    c: &'a Core,
    hwnd: HWND,
    geo: Geo,
    d: f64,
    cap: Capture,
    out: Presenter,
    vb: VBlank,
    vb_ev: HANDLE,
    cap_ev: HANDLE,
    fence_ev: HANDLE,
    wake: HANDLE,
    rife: Rife,
    est: Vec<f64>,
    src: Vec<Tex>,
    src_busy: Vec<bool>,
    mid: Vec<Tex>,
    thumb: Buf,
    changed: Buf,
    st_thumb: Vec<ID3D11Buffer>,
    st_changed: Vec<ID3D11Buffer>,
    acb: ID3D11Buffer,
    tw: u32,
    th: u32,
    pending: VecDeque<Pending>,
    last_cap: Option<usize>,
    sources: VecDeque<Src>,
    seq: u64,
    clock: Clock,
    cuts: Cuts,
    jobs: VecDeque<u64>,
    job: Option<Job>,
    fence: ID3D11Fence,
    fence_val: u64,
    /// the next picture to hand to the compositor
    next: Pic,
    /// the refresh the last queued picture goes up at (QPC seconds)
    last_target: f64,
    /// the refresh the first queued picture goes up at
    first_target: Option<f64>,
    /// a refresh time and the refresh period, from present statistics
    grid: Option<(f64, f64)>,
    interpolate: bool,
    /// how far real frames went up after the player showed them (s), the latest ones
    delays: VecDeque<f64>,
    /// since when the output has been hidden
    hidden_since: Option<f64>,
    /// a picture has reached the screen (counts start from there)
    seen: bool,
    /// the frame-rate counter: what it shows, and the type to draw it
    counter: Option<String>,
    fonts: Option<crate::gfx::Fonts>,
    // stats
    shown: VecDeque<f64>,
    rife_ms: f64,
    counts: Counts,
    dups: u64,
    last_status: f64,
    resize_since: Option<f64>,
    trace: Option<std::fs::File>,
}

impl<'a> Session<'a> {
    fn new(c: &'a Core, hwnd: HWND, settings: &Settings, wake: HANDLE, status: &Arc<Mutex<Status>>) -> Result<Session<'a>> {
        let g = &c.g;
        if !capture::supported() {
            return Err(windows::core::Error::new(E_NOTIMPL, "window capture isn't supported on this Windows version"));
        }
        let geo = geometry(hwnd).ok_or_else(|| windows::core::Error::new(E_INVALIDARG, "the window is minimized or too small"))?;
        let (w, h) = (geo.w, geo.h);
        let ev = || unsafe { CreateEventW(None, false, false, None) };
        let (vb_ev, cap_ev, fence_ev) = (ev()?, ev()?, ev()?);
        let display = Display::for_window(g, hwnd);
        let half = match settings.flow {
            Flow::Full => false,
            Flow::Half => true,
            Flow::Auto => (w as u64 * h as u64) > 2_400_000,
        };
        let rife = Rife::new(g, &c.sh, &c.wt, w, h, half)?;
        let src: Vec<Tex> = (0..SRC_SLOTS).map(|_| Tex::new(g, w, h)).collect::<Result<_>>()?;
        let mid: Vec<Tex> = (0..MID_SLOTS).map(|_| Tex::new(g, w, h)).collect::<Result<_>>()?;
        let est = calibrate(g, &c.sh, &rife, &src[0], &src[1], &mid[0])?;
        let rife_ms = est.iter().sum();
        let (tw, th) = (w / 8, h / 8);
        let thumb = g.structured(tw * th * 3, 4, None, true)?;
        let changed = g.raw(4)?;
        let st_thumb = (0..SRC_SLOTS).map(|_| g.staging(tw * th * 3 * 4)).collect::<Result<_>>()?;
        let st_changed = (0..SRC_SLOTS).map(|_| g.staging(16)).collect::<Result<_>>()?;
        let acb = g.constants(&AnalyzeParams { ow: tw, oh: th, ..Default::default() })?;
        let fence: ID3D11Fence = unsafe {
            let mut f: Option<ID3D11Fence> = None;
            g.dev.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f)?;
            f.unwrap()
        };
        let mut out = Presenter::new(g, w, h, OUT_BUFFERS)?;
        out.follow(hwnd, geo.x, geo.y);
        let cap = Capture::new(g, hwnd, cap_ev)?;
        let vb = VBlank::start(display.output.clone(), vb_ev);
        let trace = std::env::var_os("EZSMOOTH_TRACE").and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
        {
            let mut st = status.lock().unwrap();
            st.running = true;
            st.visible = false;
            st.title = window_title(hwnd);
            st.size = (w, h);
            st.half = half;
            st.hdr = display.hdr;
            st.note = if display.hdr { "HDR is on: frames are captured as 8-bit SDR".into() } else { String::new() };
            st.cuts = 0;
            st.unsure = 0;
            st.late = 0;
            st.made = 0;
            st.slips = 0;
            st.dropped = 0;
        }
        Ok(Session {
            c,
            hwnd,
            geo,
            d: settings.lookahead_ms.clamp(40.0, 400.0) / 1000.0,
            cap,
            out,
            vb,
            vb_ev,
            cap_ev,
            fence_ev,
            wake,
            rife,
            est,
            src,
            src_busy: vec![false; SRC_SLOTS],
            mid,
            thumb,
            changed,
            st_thumb,
            st_changed,
            acb,
            tw,
            th,
            pending: VecDeque::new(),
            last_cap: None,
            sources: VecDeque::new(),
            seq: 0,
            clock: Clock::new(),
            cuts: Cuts::new(),
            jobs: VecDeque::new(),
            job: None,
            fence,
            fence_val: 0,
            next: Pic::Src(1),
            last_target: 0.0,
            first_target: None,
            grid: None,
            interpolate: true,
            delays: VecDeque::new(),
            hidden_since: None,
            seen: false,
            counter: None,
            fonts: None,
            shown: VecDeque::new(),
            rife_ms,
            counts: Counts::default(),
            dups: 0,
            last_status: 0.0,
            resize_since: None,
            trace,
        })
    }

    fn log(&mut self, args: std::fmt::Arguments) {
        if let Some(f) = self.trace.as_mut() {
            let _ = f.write_fmt(args);
            let _ = f.write_all(b"\n");
        }
    }

    /// Starts or stops delaying the sound, as the settings say.
    fn sync_sound(&self, sound: &mut Option<Sound>, settings: &Settings) {
        let me = self.hwnd.0 as isize;
        if sound.as_ref().is_some_and(|s| !settings.sound || s.hwnd != me) {
            drop(sound.take());
        }
        if settings.sound && sound.is_none() {
            // until the picture's delay is measured: the look-ahead plus half a refresh
            let ms = (self.d + self.period() / 2.0) * 1000.0 + settings.sound_offset_ms;
            *sound = Some(Sound::start(me, ms));
        }
    }

    fn run(&mut self, rx: &Receiver<Cmd>, settings: &mut Settings, status: &Arc<Mutex<Status>>, sound: &mut Option<Sound>) -> Result<End> {
        self.sync_sound(sound, settings);
        // Woken by refreshes (to follow the window and poll readbacks), captured frames,
        // finished GPU work, present statistics and commands.
        let handles = [self.vb_ev, self.cap_ev, self.fence_ev, self.out.stats_event, self.wake];
        loop {
            unsafe {
                MsgWaitForMultipleObjects(Some(&handles), false, 50, QS_ALLINPUT);
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            loop {
                match rx.try_recv() {
                    Ok(Cmd::Stop) => return Ok(End::Stop),
                    Ok(Cmd::Quit) => return Ok(End::Quit),
                    Ok(Cmd::Start(h)) => return Ok(if h == self.hwnd.0 as isize { End::Stop } else { End::Switch(h) }),
                    Ok(Cmd::Configure(s)) => {
                        let rebuild = s.flow != settings.flow || s.gpu != settings.gpu || s.lookahead_ms != settings.lookahead_ms;
                        *settings = s;
                        if rebuild {
                            return Ok(End::Restart);
                        }
                        self.sync_sound(sound, settings);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(End::Quit),
                }
            }

            // Follow the window: gone -> stop; resized -> rebuild once it settles.
            if unsafe { !IsWindow(Some(self.hwnd)).as_bool() } {
                return Ok(End::Stop);
            }
            let geo = geometry(self.hwnd);
            match geo {
                Some(g) if (g.w, g.h) != (self.geo.w, self.geo.h) => {
                    let since = *self.resize_since.get_or_insert(now());
                    self.out.show(false);
                    if now() - since > 0.15 {
                        return Ok(End::Restart);
                    }
                }
                Some(g) => {
                    self.resize_since = None;
                    self.geo = g;
                    self.out.follow(self.hwnd, g.x, g.y);
                }
                None => self.out.show(false),
            }

            self.take_captures()?;
            self.read_analysis();
            self.run_rife()?;
            self.schedule()?;
            self.feedback();
            self.release();
            let started = self.first_target.is_some_and(|t| now() >= t - self.period());
            self.out.show(geo.is_some() && self.resize_since.is_none() && started);
            if self.out.visible {
                self.hidden_since = None;
            } else {
                self.hidden_since.get_or_insert(now());
            }
            if now() - self.last_status > 0.25 {
                self.publish(status, sound, settings);
            }
        }
    }

    // -------------------------------------------------------------- timing

    /// The refresh period (seconds).
    fn period(&self) -> f64 {
        self.grid.map_or_else(|| self.vb.period(), |g| g.1)
    }

    /// The first refresh at or after `t`.
    fn refresh_at(&self, t: f64) -> f64 {
        // A refresh the compositor reported recently, else the vblank thread's last one.
        let (anchor, period) = match self.grid {
            Some((a, p)) if now() - a < 1.0 => (a, p),
            _ => (self.vb.last(), self.vb.period()),
        };
        anchor + ((t - anchor) / period - 1e-4).ceil() * period
    }

    /// Fence completion wakes the engine as soon as the GPU work so far is done.
    fn signal(&mut self) -> Result<u64> {
        let g = &self.c.g;
        self.fence_val += 1;
        unsafe {
            g.ctx.Signal(&self.fence, self.fence_val)?;
            self.fence.SetEventOnCompletion(self.fence_val, self.fence_ev)?;
            g.ctx.Flush();
        }
        Ok(self.fence_val)
    }

    // -------------------------------------------------------------- capture + analysis

    fn take_captures(&mut self) -> Result<()> {
        let g = &self.c.g;
        let mut any = false;
        for f in self.cap.take() {
            let (ox, oy) = (self.geo.ox.max(0) as u32, self.geo.oy.max(0) as u32);
            if f.size.0 < ox + self.geo.w || f.size.1 < oy + self.geo.h {
                continue; // the window is changing size
            }
            let Some(slot) = (0..SRC_SLOTS).find(|&i| !self.src_busy[i] && Some(i) != self.last_cap) else {
                continue; // can't happen with sane settings; drop rather than stall
            };
            self.src_busy[slot] = true;
            let prev = self.last_cap.unwrap_or(slot);
            unsafe {
                let ctx = &g.ctx;
                let bx = D3D11_BOX { left: ox, top: oy, front: 0, right: ox + self.geo.w, bottom: oy + self.geo.h, back: 1 };
                ctx.CopySubresourceRegion(&self.src[slot].tex, 0, 0, 0, 0, &f.tex, 0, Some(&bx));
                ctx.ClearUnorderedAccessViewUint(self.changed.uav.as_ref().unwrap(), &[0; 4]);
                ctx.CSSetShader(&self.c.sh.analyze, None);
                ctx.CSSetConstantBuffers(0, Some(&[Some(self.acb.clone())]));
                ctx.CSSetShaderResources(0, Some(&[Some(self.src[slot].srv.clone()), Some(self.src[prev].srv.clone())]));
                let uavs = [self.thumb.uav.clone(), self.changed.uav.clone()];
                ctx.CSSetUnorderedAccessViews(0, 2, Some(uavs.as_ptr()), None);
                ctx.Dispatch(self.tw.div_ceil(8), self.th.div_ceil(8), 1);
                let none: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
                ctx.CSSetUnorderedAccessViews(0, 2, Some(none.as_ptr()), None);
                ctx.CSSetShaderResources(0, Some(&[None, None]));
                ctx.CopyResource(&self.st_thumb[slot], &self.thumb.buf);
                ctx.CopyResource(&self.st_changed[slot], &self.changed.buf);
            }
            self.pending.push_back(Pending { slot, raw: f.time, first: self.last_cap.is_none() });
            self.last_cap = Some(slot);
            any = true;
        }
        if any {
            self.signal()?;
        }
        Ok(())
    }

    fn read_analysis(&mut self) {
        let g = &self.c.g;
        while let Some(p) = self.pending.front() {
            let slot = p.slot;
            let changed = unsafe {
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if g.ctx.Map(&self.st_changed[slot], 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)).is_err() {
                    break; // not done yet (results come back in order)
                }
                let v = *(m.pData as *const u32) as u64;
                g.ctx.Unmap(&self.st_changed[slot], 0);
                v
            };
            let p = self.pending.pop_front().unwrap();
            let total = self.geo.w as u64 * self.geo.h as u64;
            if !p.first && changed * 1_000_000 < total * DUP_PPM {
                self.dups += 1;
                self.src_busy[slot] = false;
                continue;
            }
            let px = unsafe {
                let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                if g.ctx.Map(&self.st_thumb[slot], 0, D3D11_MAP_READ, 0, Some(&mut m)).is_ok() {
                    let v = std::slice::from_raw_parts(m.pData as *const f32, (self.tw * self.th * 3) as usize).to_vec();
                    g.ctx.Unmap(&self.st_thumb[slot], 0);
                    v
                } else {
                    Vec::new()
                }
            };
            self.commit(slot, p.raw, Thumb::new(px));
        }
    }

    fn commit(&mut self, slot: usize, raw: f64, thumb: Thumb) {
        let (t, restart) = self.clock.push(raw);
        self.seq += 1;
        let seq = self.seq;
        let mut verdict = None;
        if let Some(prev) = self.sources.back_mut() {
            if prev.mid == Mid::Open {
                prev.mid = if restart || t - prev.t > 0.25 {
                    Mid::Gap
                } else if !self.interpolate {
                    Mid::Off
                } else {
                    let v = self.cuts.check(&prev.thumb, &thumb);
                    verdict = Some(v);
                    if v.cut {
                        self.counts.cuts += 1;
                        Mid::Cut
                    } else {
                        self.jobs.push_back(prev.seq);
                        Mid::Queued
                    }
                };
            }
        }
        if restart {
            self.cuts.reset();
        }
        self.log(format_args!("commit {seq} raw {raw:.6} t {t:.6} restart {restart}"));
        if let Some(v) = verdict {
            self.log(format_args!("check {} {} mad {:.2} hist {:.3} colour {:.3}", seq - 1, if v.cut { "CUT" } else { "same" }, v.mad, v.hist, v.colour));
        }
        self.sources.push_back(Src { seq, slot, t, thumb, mid: Mid::Open });
        // Source fast enough that 2x would pass the refresh rate, or more than the GPU
        // can keep up with: show the real frames only.
        if let Some(p) = self.clock.period() {
            self.interpolate = p > 1.9 * self.period() && self.rife_ms / 1000.0 < 0.85 * p;
        }
    }

    // -------------------------------------------------------------- interpolation

    fn find(&self, seq: u64) -> Option<usize> {
        let first = self.sources.front()?.seq;
        let i = seq.checked_sub(first)? as usize;
        (i < self.sources.len()).then_some(i)
    }

    /// The refresh a generated frame for pair (i, i+1) would go up at.
    fn mid_refresh(&self, i: usize) -> f64 {
        self.refresh_at((self.sources[i].t + self.sources[i + 1].t) / 2.0 + self.d)
    }

    /// How long before its refresh a picture must be queued (and when to give up on one).
    fn margin(&self) -> f64 {
        1.5 * self.period() + 0.003
    }

    fn run_rife(&mut self) -> Result<()> {
        // Finish the running job's slice.
        if let Some(job) = self.job.as_mut() {
            if job.inflight && unsafe { self.fence.GetCompletedValue() } >= job.fence {
                job.inflight = false;
            }
        }
        if self.job.as_ref().is_some_and(|j| !j.inflight && j.next == self.rife.pass_count()) {
            let job = self.job.take().unwrap();
            let ms = (now() - job.started) * 1000.0;
            self.rife_ms = self.rife_ms * 0.9 + ms * 0.1;
            let unsure = self.rife.read_stats(&self.c.g, true).is_some_and(|s| s > UNSURE);
            if let Some(i) = self.find(job.a) {
                let s = &mut self.sources[i];
                if s.mid == Mid::Queued {
                    if unsure {
                        s.mid = Mid::Unsure;
                        self.counts.unsure += 1;
                    } else {
                        s.mid = Mid::Ready(job.mid);
                        self.counts.made += 1;
                    }
                }
            }
        }
        // Start the next job that can still make its refresh.
        while self.job.is_none() {
            let Some(a) = self.jobs.pop_front() else { break };
            let Some(i) = self.find(a) else { continue };
            if i + 1 >= self.sources.len() || self.sources[i].mid != Mid::Queued {
                continue;
            }
            let total = self.est.iter().sum::<f64>() / 1000.0;
            let due = self.mid_refresh(i) - self.margin();
            if now() + total * 1.3 > due {
                self.sources[i].mid = Mid::Late;
                self.counts.late += 1;
                continue;
            }
            let used: Vec<usize> = self.sources.iter().filter_map(|s| if let Mid::Ready(m) = s.mid { Some(m) } else { None }).collect();
            let Some(m) = (0..MID_SLOTS).find(|m| !used.contains(m)) else {
                self.sources[i].mid = Mid::Late;
                self.counts.late += 1;
                continue;
            };
            self.job = Some(Job { a, mid: m, next: 0, fence: 0, inflight: false, started: now() });
        }
        // Issue the next slice.
        let Some((a, inflight)) = self.job.as_ref().map(|j| (j.a, j.inflight)) else { return Ok(()) };
        if inflight {
            return Ok(());
        }
        let i = match self.find(a) {
            Some(i) if i + 1 < self.sources.len() && self.sources[i].mid == Mid::Queued => i,
            _ => {
                self.job = None; // dropped meanwhile
                return Ok(());
            }
        };
        let budget = SLICE_MS.min(600.0 * self.period());
        let (start, mid) = {
            let j = self.job.as_ref().unwrap();
            (j.next, j.mid)
        };
        let mut end = start;
        let mut cost = 0.0;
        while end < self.rife.pass_count() && (end == start || cost + self.est[end] <= budget) {
            cost += self.est[end];
            end += 1;
        }
        let (a_srv, b_srv) = (&self.src[self.sources[i].slot].srv, &self.src[self.sources[i + 1].slot].srv);
        self.rife.encode(&self.c.g, &self.c.sh, start..end, a_srv, b_srv, &self.mid[mid].rtv);
        if end == self.rife.pass_count() {
            self.rife.copy_stats(&self.c.g);
        }
        let fence = self.signal()?;
        let job = self.job.as_mut().unwrap();
        job.next = end;
        job.fence = fence;
        job.inflight = true;
        Ok(())
    }

    // -------------------------------------------------------------- presentation

    /// Hands the compositor every picture that is next in line and ready, each for the
    /// refresh it belongs at: real frame k at t_k + D, the generated frame between k and
    /// k+1 at their midpoint + D. Pictures go out in order, typically tens of ms ahead.
    fn schedule(&mut self) -> Result<()> {
        loop {
            let (seq, is_mid) = match self.next {
                Pic::Src(s) => (s, false),
                Pic::Mid(s) => (s, true),
            };
            let Some(i) = self.find(seq) else {
                match self.sources.front() {
                    Some(f) if f.seq > seq => {
                        self.next = Pic::Src(f.seq);
                        continue;
                    }
                    _ => break,
                }
            };
            let period = self.period();
            let t = now();
            if !is_mid {
                let want = self.refresh_at(self.sources[i].t + self.d);
                // Never on or before the previous picture's refresh, never too late to make.
                let target = self.refresh_at(want.max(self.last_target + 0.5 * period).max(t + 1.25 * period));
                let slot = self.sources[i].slot;
                if !self.out.queue(&self.c.g, &self.src[slot].tex, target, tag(Pic::Src(seq)))? {
                    break;
                }
                if target > want + 0.5 * period {
                    self.counts.late += 1;
                }
                // The player showed this frame at its (steady) time; it goes up at target.
                if self.delays.len() >= 64 {
                    self.delays.pop_front();
                }
                self.delays.push_back(target - self.sources[i].t);
                self.log(format_args!("queue Src({seq}) for {target:.6} want {want:.6} now {t:.6}"));
                self.last_target = target;
                self.first_target.get_or_insert(target);
                self.next = Pic::Mid(seq);
            } else {
                if i + 1 >= self.sources.len() {
                    break; // the next frame isn't here yet
                }
                let target = self.mid_refresh(i);
                let next_real = self.refresh_at(self.sources[i + 1].t + self.d);
                // a refresh of its own between the two real frames
                let room = target > self.last_target + 0.5 * period && target < next_real - 0.5 * period;
                match self.sources[i].mid {
                    Mid::Ready(m) if room && target > t + 1.25 * period => {
                        if !self.out.queue(&self.c.g, &self.mid[m].tex, target, tag(Pic::Mid(seq)))? {
                            break;
                        }
                        self.log(format_args!("queue Mid({seq}) for {target:.6} now {t:.6}"));
                        self.last_target = target;
                        self.sources[i].mid = Mid::Sent;
                    }
                    Mid::Queued if room && target > t + self.margin() => break, // still being made
                    Mid::Queued | Mid::Ready(_) => {
                        self.sources[i].mid = if room {
                            self.counts.late += 1;
                            Mid::Late
                        } else {
                            Mid::Tight
                        };
                        let why = self.sources[i].mid;
                        self.log(format_args!("drop Mid({seq}) {why:?} target {target:.6} now {t:.6}"));
                    }
                    _ => {}
                }
                self.next = Pic::Src(seq + 1);
            }
        }
        Ok(())
    }

    /// Reads back when pictures reached the screen.
    fn feedback(&mut self) {
        let shown = self.out.feedback();
        for l in std::mem::take(&mut self.out.log) {
            self.log(format_args!("{l}"));
        }
        if shown.is_empty() {
            return;
        }
        let visible = self.out.visible;
        for s in shown {
            let counted = visible && self.seen;
            match s.at {
                None => {
                    if counted {
                        self.counts.dropped += 1;
                    }
                    self.log(format_args!("never shown {:?} target {:.6}", untag(s.tag), s.target));
                }
                Some(at) => {
                    let period = if self.out.period > 0.0 { self.out.period } else { self.vb.period() };
                    let off = ((at - s.target) / period).round() as i64;
                    if off != 0 && counted {
                        self.counts.slips += 1;
                    }
                    self.seen = true;
                    self.grid = Some((at, period));
                    self.shown.push_back(at);
                    self.log(format_args!("shown {:?} at {at:.6} target {:.6} off {off}", untag(s.tag), s.target));
                }
            }
        }
        let t = now();
        while self.shown.front().is_some_and(|&a| a < t - 1.0) {
            self.shown.pop_front();
        }
    }

    /// Frees source frames whose pictures have all been handed over.
    fn release(&mut self) {
        let front = match self.next {
            Pic::Src(s) | Pic::Mid(s) => s,
        };
        while self.sources.len() > 1 && self.sources[0].seq < front {
            let s0 = self.sources[0].seq;
            if self.job.as_ref().is_some_and(|j| j.a == s0 || j.a + 1 == s0) {
                break;
            }
            let s = self.sources.pop_front().unwrap();
            self.src_busy[s.slot] = false;
        }
    }

    fn publish(&mut self, status: &Arc<Mutex<Status>>, sound: &mut Option<Sound>, settings: &Settings) {
        self.last_status = now();
        // The picture's delay: the median of the latest real frames' (each is late by up
        // to a refresh, as the refresh grid falls).
        let picture = if self.delays.is_empty() {
            None
        } else {
            let mut d: Vec<f64> = self.delays.iter().copied().collect();
            d.sort_by(f64::total_cmp);
            Some(d[d.len() / 2])
        };
        let (state, text) = match sound.as_mut() {
            Some(snd) => {
                // Hidden for a while (minimized): the player's own picture is what's seen,
                // so the sound is held back as little as the device allows.
                let hidden = self.hidden_since.is_some_and(|h| now() - h > 1.0);
                if hidden {
                    snd.want(0.0);
                } else if let Some(p) = picture {
                    snd.want(p * 1000.0 + settings.sound_offset_ms);
                }
                snd.state(if hidden { 0.0 } else { picture.map_or(0.0, |p| p * 1000.0 + settings.sound_offset_ms) })
            }
            None => (SoundState::Off, String::new()),
        };
        let out_fps = self.out_rate();
        self.draw_counter(settings.fps_counter && self.out.visible, out_fps);
        let mut st = status.lock().unwrap();
        st.delay_ms = picture.map_or(0.0, |p| p * 1000.0);
        st.doubling = self.interpolate;
        st.sound = state;
        st.sound_text = text;
        st.visible = self.out.visible;
        st.src_fps = self.clock.period().map_or(0.0, |p| 1.0 / p);
        st.out_fps = out_fps;
        st.rife_ms = self.rife_ms;
        st.refresh_hz = 1.0 / self.period();
        st.cuts = self.counts.cuts;
        st.unsure = self.counts.unsure;
        st.late = self.counts.late;
        st.made = self.counts.made;
        st.slips = self.counts.slips;
        st.dropped = self.counts.dropped;
    }
}

impl Session<'_> {
    /// Pictures shown per second, over the last second: from the span between the first
    /// and last (a count alone reads one short when the latest is still on its way back).
    /// Paused, it falls to 0 within the second.
    fn out_rate(&mut self) -> f64 {
        let t = now();
        while self.shown.front().is_some_and(|&a| a < t - 1.0) {
            self.shown.pop_front();
        }
        let n = self.shown.len();
        match (self.shown.front(), self.shown.back()) {
            (Some(&a), Some(&b)) if n >= 2 && b - a >= 0.25 => (n - 1) as f64 / (b - a),
            _ => n as f64,
        }
    }

    /// The frame-rate counter at the output's top left: pictures shown per second, and the
    /// source's rate.
    fn draw_counter(&mut self, on: bool, out_fps: f64) {
        use crate::gfx::{self, Face};
        if !on {
            if self.counter.take().is_some() {
                let _ = self.out.label(&self.c.g, None, 0.0, 0.0);
            }
            return;
        }
        let out = out_fps.round() as u32;
        let src = self.clock.period().map_or(0.0, |p| 1.0 / p);
        let text = format!("{out}|{src:.0}|{}", self.interpolate);
        if self.counter.as_deref() == Some(text.as_str()) {
            return;
        }
        let s = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(self.hwnd) }.max(96) as f32 / 96.0;
        let fonts = self.fonts.get_or_insert_with(gfx::Fonts::new);
        let (big, small) = (format!("{out}"), format!(" / {src:.0} fps"));
        let (bw, sw) = (fonts.width(&big, 16.0 * s, Face::Medium), fonts.width(&small, 12.0 * s, Face::Ui));
        let (w, h) = ((26.0 * s + bw + sw).ceil() as u32, (28.0 * s).ceil() as u32);
        let Some(mut pm) = tiny_skia::Pixmap::new(w, h) else { return };
        let r = gfx::rect(0.0, 0.0, w as f32, h as f32);
        gfx::rrect(&mut pm, r, 8.0 * s, gfx::PANEL, 1.0);
        gfx::rstroke(&mut pm, r, 8.0 * s, s, gfx::LINE, 1.0);
        gfx::circle(&mut pm, 11.0 * s, h as f32 / 2.0, 3.5 * s, if self.interpolate { gfx::GREEN } else { gfx::S500 }, 1.0);
        let base = h as f32 / 2.0 + 6.0 * s;
        let x = 19.0 * s;
        fonts.draw(&mut pm, &big, 16.0 * s, Face::Medium, x, base, gfx::S100, 1.0);
        fonts.draw(&mut pm, &small, 12.0 * s, Face::Ui, x + bw, base, gfx::S400, 1.0);
        let px: Vec<u8> = pm.pixels().iter().flat_map(|p| [p.blue(), p.green(), p.red(), p.alpha()]).collect();
        if self.out.label(&self.c.g, Some((&px, w, h)), 12.0 * s, 12.0 * s).is_ok() {
            self.counter = Some(text);
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.vb_ev);
            let _ = CloseHandle(self.cap_ev);
            let _ = CloseHandle(self.fence_ev);
        }
    }
}

/// Per-pass GPU cost (ms) at this size, to slice the network.
fn calibrate(g: &Gpu, sh: &Shaders, rife: &Rife, a: &Tex, b: &Tex, out: &Tex) -> Result<Vec<f64>> {
    let n = rife.pass_count();
    let mut timer = Timer::new(g)?;
    let mut best = vec![f64::MAX; n];
    for _ in 0..4 {
        timer.begin(g);
        timer.mark(g, "start");
        for p in 0..n {
            rife.encode(g, sh, p..p + 1, &a.srv, &b.srv, &out.rtv);
            timer.mark(g, "p");
        }
        for (p, (_, ms)) in timer.end(g).iter().enumerate() {
            best[p] = best[p].min(*ms);
        }
    }
    // The minimum over runs is the cost on an idle GPU; leave headroom for a busy one.
    Ok(best.iter().map(|ms| ms.max(0.005) * 1.25).collect())
}
