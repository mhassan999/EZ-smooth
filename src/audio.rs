//! Keeps the sound in step with the delayed picture.
//!
//! The output runs a fixed look-ahead behind the player, so its sound must too. Windows can
//! capture the sound of one process tree (process loopback, Windows 10 2004 and later), but
//! only after the mixer volume of that process has been applied: muting the player would
//! silence the capture as well. So EZ-smooth turns the player's mixer channels down to
//! −100 dB instead, captures that, and plays it on the same device `delay` later with the
//! gain restored. The mixer works in 32-bit float, where scaling by 10⁻⁵ and back keeps all
//! 24 bits of precision, so nothing is lost. Capture and playback run on the same audio
//! engine clock: once the delay is set it can't drift.
//!
//! Timing. Our own sound is captured the same way, and the first frame we write carries an
//! inaudible mark, so both sounds are timed by capture timestamps. Each capture stamps its
//! packets on a grid of its own phase (up to a few ms apart for the same mixing pass): ours
//! is put on the player's grid. That is exact within a mixing period (10 ms), but a capture
//! can see a stream whole periods off from what the device mixes, differently each time the
//! player's stream starts. The mixer's peak meter for the player's session settles it. The
//! meter is read before the volume, so it still shows the player's sound at full level, and
//! it is updated once a pass: each time it rises, it shows the peak of exactly one pass of
//! the player's sound, and that pass is found among the captured packets. Which of our
//! frames the device mixed in the same pass follows from how far it has read our stream.
//! So the timing is held to what the device actually mixes, all the time, with no sound of
//! its own.
//!
//! The volumes EZ-smooth changed are journaled. They're put back on exit; if EZ-smooth is
//! killed, a small guard process puts them back, and so does the next start.

use crate::display::now;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use windows::core::{implement, w, Interface, Ref, Result, BOOL, GUID, HRESULT, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId};

/// The player's own output level while EZ-smooth plays it delayed: −100 dB, inaudible.
pub const QUIET: f32 = 1e-5;
/// How much later than `now + padding` a frame written now reaches the capture point, in
/// device periods, until it is measured (it varies by a period from stream to stream).
const GUESS_PERIODS: f64 = 3.0;
/// The inaudible sample (2^-64, -385 dBFS) written first, to find our own stream's timing.
const MARK: f32 = 5.421_011e-20;
/// Captured sound kept, so the delay can grow (the picture jumps back) without a gap.
const HISTORY: f64 = 2.0;
/// Cross-fade for jumps in the delay (frames).
const FADE: usize = 96;
/// Sound captured until this long after a volume change of ours is silenced: Windows ramps
/// volume changes (about 75 ms here), and until it's done the level is in between.
const SETTLE: f64 = 0.15;
/// How far from the capture timestamps' own timing the meter's match is looked for.
const SEARCH: f64 = 0.05;
/// Marks our own mixer changes (the event context).
const CONTEXT: GUID = GUID::from_u128(0x6c2f8a51_3b0e_4d5c_9f6e_2a7d4b1c8e30);

struct Com(bool);
impl Com {
    fn init() -> Com {
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct Event(HANDLE);
impl Event {
    fn new() -> Result<Event> {
        Ok(Event(unsafe { CreateEventW(None, false, false, None)? }))
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn take_pwstr(r: Result<PWSTR>) -> Option<String> {
    let p = r.ok()?;
    unsafe {
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn device_id(dev: &IMMDevice) -> Option<String> {
    take_pwstr(unsafe { dev.GetId() })
}

fn default_device() -> Result<IMMDevice> {
    unsafe { enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole) }
}

/// 32-bit float with the device's channels and rate: what the shared-mode engine mixes in,
/// so nothing is converted on the way through.
#[derive(Clone, Copy)]
struct Format {
    ext: WAVEFORMATEXTENSIBLE,
}

impl Format {
    fn of(client: &IAudioClient) -> Result<Format> {
        unsafe {
            let p = client.GetMixFormat()?;
            let mix = *p;
            let mask = if mix.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE && mix.cbSize >= 22 { (*(p as *const WAVEFORMATEXTENSIBLE)).dwChannelMask } else { 0 };
            CoTaskMemFree(Some(p as *const _));
            let ch = mix.nChannels;
            let mut ext = WAVEFORMATEXTENSIBLE::default();
            ext.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
            ext.Format.nChannels = ch;
            ext.Format.nSamplesPerSec = mix.nSamplesPerSec;
            ext.Format.wBitsPerSample = 32;
            ext.Format.nBlockAlign = ch * 4;
            ext.Format.nAvgBytesPerSec = mix.nSamplesPerSec * ch as u32 * 4;
            ext.Format.cbSize = 22;
            ext.Samples.wValidBitsPerSample = 32;
            ext.dwChannelMask = if mask != 0 { mask } else if ch == 2 { 3 } else { 0 };
            ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
            Ok(Format { ext })
        }
    }
    fn channels(&self) -> usize {
        self.ext.Format.nChannels as usize
    }
    fn rate(&self) -> f64 {
        self.ext.Format.nSamplesPerSec as f64
    }
    fn ptr(&self) -> *const WAVEFORMATEX {
        &self.ext as *const _ as *const WAVEFORMATEX
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(isize);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        unsafe { SetEvent(HANDLE(self.0 as _)) }
    }
}

/// An audio client that captures what `pid` and its child processes play.
fn process_loopback(pid: u32) -> Result<IAudioClient> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE },
            },
        };
        // The blob points at `params` on this stack: PROPVARIANT's destructor would try to
        // free it (PropVariantClear), so it must never run.
        let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob.cbSize = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        inner.Anonymous.blob.pBlobData = &params as *const _ as *mut u8;
        let ev = Event::new()?;
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(ev.0 .0 as isize).into();
        let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv as *const PROPVARIANT), &handler)?;
        if WaitForSingleObject(ev.0, 5000) != WAIT_OBJECT_0 {
            return Err(windows::core::Error::new(E_FAIL, "the sound capture didn't start"));
        }
        let mut hr = HRESULT(0);
        let mut unk: Option<windows::core::IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| windows::core::Error::from(E_FAIL))?.cast::<IAudioClient>()
    }
}

/// `pid` and every process descended from it.
pub fn process_tree(pid: u32) -> Vec<u32> {
    let mut parent = Vec::new();
    unsafe {
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            if Process32FirstW(snap, &mut e).is_ok() {
                loop {
                    parent.push((e.th32ProcessID, e.th32ParentProcessID));
                    if Process32NextW(snap, &mut e).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
        }
    }
    let mut tree = vec![pid];
    let mut i = 0;
    while i < tree.len() {
        let p = tree[i];
        for &(c, pp) in &parent {
            if pp == p && c != p && c != 0 && !tree.contains(&c) {
                tree.push(c);
            }
        }
        i += 1;
    }
    tree
}

fn exe_name(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let s = String::from_utf16_lossy(&buf[..n as usize]);
        s.rsplit('\\').next().unwrap_or("").to_string()
    }
}

/// The process whose sound belongs to the player window: its own, except for store apps,
/// whose frame belongs to ApplicationFrameHost and whose content (and sound) to the app.
pub fn player_process(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if exe_name(pid).eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        struct Find {
            host: u32,
            found: u32,
        }
        unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
            let f = &mut *(lp.0 as *mut Find);
            let mut p = 0u32;
            GetWindowThreadProcessId(h, Some(&mut p));
            if p != 0 && p != f.host {
                f.found = p;
                return false.into();
            }
            true.into()
        }
        let mut f = Find { host: pid, found: 0 };
        unsafe {
            let _ = EnumChildWindows(Some(hwnd), Some(each), LPARAM(&mut f as *mut Find as isize));
        }
        if f.found != 0 {
            return f.found;
        }
    }
    pid
}

// ------------------------------------------------------------------ the player's volume

/// What the audio thread is told by mixer callbacks (which run on other threads).
#[derive(Default)]
struct Flags {
    sessions: AtomicBool,
    volume: AtomicBool,
    wake: AtomicIsize,
}

impl Flags {
    fn poke(&self, which: &AtomicBool) {
        which.store(true, Relaxed);
        let h = self.wake.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(h as _));
            }
        }
    }
}

#[implement(IAudioSessionNotification)]
struct NewSession(Arc<Flags>);

impl IAudioSessionNotification_Impl for NewSession_Impl {
    fn OnSessionCreated(&self, _s: Ref<IAudioSessionControl>) -> Result<()> {
        self.0.poke(&self.0.sessions);
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEvents(Arc<Flags>);

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _n: &PCWSTR, _c: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnIconPathChanged(&self, _p: &PCWSTR, _c: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(&self, _v: f32, _m: BOOL, _c: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnChannelVolumeChanged(&self, _n: u32, _v: *const f32, _i: u32, ctx: *const GUID) -> Result<()> {
        if ctx.is_null() || unsafe { *ctx } != CONTEXT {
            self.0.poke(&self.0.volume);
        }
        Ok(())
    }
    fn OnGroupingParamChanged(&self, _g: *const GUID, _c: *const GUID) -> Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _s: AudioSessionState) -> Result<()> {
        self.0.poke(&self.0.sessions);
        Ok(())
    }
    fn OnSessionDisconnected(&self, _r: AudioSessionDisconnectReason) -> Result<()> {
        self.0.poke(&self.0.sessions);
        Ok(())
    }
}

struct Held {
    id: String,
    device: String,
    ctl: IAudioSessionControl,
    vol: IChannelAudioVolume,
    /// the channel volumes found (what to put back, and what is reproduced)
    orig: Vec<f32>,
    events: IAudioSessionEvents,
    /// the session's peak meter (read before the volume)
    meter: Option<IAudioMeterInformation>,
}

struct Watched {
    mgr: IAudioSessionManager2,
    note: IAudioSessionNotification,
    id: String,
}

/// Holds the player's mixer sessions at `orig × level`. The channel volumes are used, not
/// the master volume: players such as VLC show the master volume as their own slider.
struct Quiet {
    level: f32,
    held: Vec<Held>,
    watched: Vec<Watched>,
    flags: Arc<Flags>,
}

fn near(a: f32, b: f32) -> bool {
    (a - b).abs() <= b.abs() * 1e-3 + 1e-12
}

impl Quiet {
    fn new(level: f32, flags: Arc<Flags>) -> Quiet {
        Quiet { level, held: Vec::new(), watched: Vec::new(), flags }
    }

    /// Watches every active output device for new sessions and turns down each session of
    /// `pids` not held yet. Returns how many were turned down.
    fn scan(&mut self, pids: &[u32]) -> usize {
        let Ok(en) = enumerator() else { return 0 };
        let mut added = 0;
        unsafe {
            let Ok(devs) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return 0 };
            for d in 0..devs.GetCount().unwrap_or(0) {
                let Ok(dev) = devs.Item(d) else { continue };
                let Some(dev_id) = device_id(&dev) else { continue };
                let mgr = match self.watched.iter().find(|w| w.id == dev_id) {
                    Some(w) => w.mgr.clone(),
                    None => {
                        let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                        let _ = mgr.GetSessionEnumerator(); // needed before registering
                        let note: IAudioSessionNotification = NewSession(self.flags.clone()).into();
                        if mgr.RegisterSessionNotification(&note).is_ok() {
                            self.watched.push(Watched { mgr: mgr.clone(), note, id: dev_id.clone() });
                        }
                        mgr
                    }
                };
                let Ok(list) = mgr.GetSessionEnumerator() else { continue };
                for i in 0..list.GetCount().unwrap_or(0) {
                    let Ok(ctl) = list.GetSession(i) else { continue };
                    let Ok(c2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                    let Ok(pid) = c2.GetProcessId() else { continue };
                    if !pids.contains(&pid) {
                        continue;
                    }
                    let Some(id) = take_pwstr(c2.GetSessionInstanceIdentifier()) else { continue };
                    if self.held.iter().any(|h| h.id == id) {
                        continue;
                    }
                    let Ok(vol) = ctl.cast::<IChannelAudioVolume>() else { continue };
                    let n = vol.GetChannelCount().unwrap_or(0) as usize;
                    let mut orig = vec![0f32; n];
                    if n == 0 || vol.GetAllVolumes(&mut orig).is_err() {
                        continue;
                    }
                    let q: Vec<f32> = orig.iter().map(|v| v * self.level).collect();
                    if vol.SetAllVolumes(&q, &CONTEXT).is_err() {
                        continue;
                    }
                    let events: IAudioSessionEvents = SessionEvents(self.flags.clone()).into();
                    let _ = ctl.RegisterAudioSessionNotification(&events);
                    let meter = ctl.cast::<IAudioMeterInformation>().ok();
                    self.held.push(Held { id, device: dev_id.clone(), ctl, vol, orig, events, meter });
                    added += 1;
                }
            }
        }
        if added > 0 {
            self.write_journal();
        }
        added
    }

    /// Where something else set a held session's volumes, those become the volumes to
    /// reproduce, and the session is turned down again. Returns how many changed.
    fn check(&mut self) -> usize {
        let mut changed = 0;
        for h in &mut self.held {
            let mut cur = vec![0f32; h.orig.len()];
            if unsafe { h.vol.GetAllVolumes(&mut cur) }.is_err() {
                continue;
            }
            if cur.iter().zip(&h.orig).all(|(c, o)| near(*c, o * self.level)) {
                continue;
            }
            h.orig = cur;
            let q: Vec<f32> = h.orig.iter().map(|v| v * self.level).collect();
            unsafe {
                let _ = h.vol.SetAllVolumes(&q, &CONTEXT);
            }
            changed += 1;
        }
        if changed > 0 {
            self.write_journal();
        }
        changed
    }

    fn set_level(&mut self, level: f32) {
        self.level = level;
        for h in &self.held {
            let q: Vec<f32> = h.orig.iter().map(|v| v * level).collect();
            unsafe {
                let _ = h.vol.SetAllVolumes(&q, &CONTEXT);
            }
        }
        self.write_journal();
    }

    /// The peak meters of the player's sessions on `dev`.
    fn meters(&self, dev: &str) -> Vec<IAudioMeterInformation> {
        self.held.iter().filter(|h| h.device == dev).filter_map(|h| h.meter.clone()).collect()
    }

    /// The devices the player is playing on now.
    fn active_devices(&self) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        for h in &self.held {
            if unsafe { h.ctl.GetState() }.is_ok_and(|s| s == AudioSessionStateActive) && !v.contains(&h.device) {
                v.push(h.device.clone());
            }
        }
        v
    }

    /// Puts back the volumes we changed (unless something else changed them since).
    fn restore(&mut self) {
        for h in self.held.drain(..) {
            unsafe {
                let mut cur = vec![0f32; h.orig.len()];
                if h.vol.GetAllVolumes(&mut cur).is_ok() && cur.iter().zip(&h.orig).all(|(c, o)| near(*c, o * self.level)) {
                    let _ = h.vol.SetAllVolumes(&h.orig, &CONTEXT);
                }
                let _ = h.ctl.UnregisterAudioSessionNotification(&h.events);
            }
        }
        self.write_journal();
    }

    fn write_journal(&self) {
        let p = journal_path();
        if self.held.is_empty() {
            let _ = std::fs::remove_file(&p);
            return;
        }
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let mut text = String::new();
        for h in &self.held {
            let v: Vec<String> = h.orig.iter().map(|x| x.to_string()).collect();
            text += &format!("{}\t{}\t{}\n", h.id, v.join(","), self.level);
        }
        let _ = std::fs::write(&p, text);
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        self.restore();
        for w in self.watched.drain(..) {
            unsafe {
                let _ = w.mgr.UnregisterSessionNotification(&w.note);
            }
        }
    }
}

fn journal_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("EZ-smooth").join("volumes.txt")
}

/// Puts back volumes a previous run left turned down (it crashed or was killed).
pub fn restore_journal() {
    let p = journal_path();
    let Ok(text) = std::fs::read_to_string(&p) else { return };
    let mut want: Vec<(String, Vec<f32>, f32)> = Vec::new();
    for l in text.lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if f.len() == 3 {
            let v: Vec<f32> = f[1].split(',').filter_map(|x| x.parse().ok()).collect();
            if let Ok(level) = f[2].parse() {
                want.push((f[0].to_string(), v, level));
            }
        }
    }
    let _com = Com::init();
    if let Ok(en) = enumerator() {
        unsafe {
            if let Ok(devs) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
                for d in 0..devs.GetCount().unwrap_or(0) {
                    let Ok(dev) = devs.Item(d) else { continue };
                    let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                    let Ok(list) = mgr.GetSessionEnumerator() else { continue };
                    for i in 0..list.GetCount().unwrap_or(0) {
                        let Ok(s) = list.GetSession(i) else { continue };
                        let Ok(s2) = s.cast::<IAudioSessionControl2>() else { continue };
                        let Some(id) = take_pwstr(s2.GetSessionInstanceIdentifier()) else { continue };
                        let Some((_, orig, level)) = want.iter().find(|w| w.0 == id) else { continue };
                        let Ok(vol) = s.cast::<IChannelAudioVolume>() else { continue };
                        let mut cur = vec![0f32; orig.len()];
                        if vol.GetAllVolumes(&mut cur).is_ok() && cur.iter().zip(orig).all(|(c, o)| near(*c, o * level)) {
                            let _ = vol.SetAllVolumes(orig, &CONTEXT);
                        }
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&p);
}

/// `--audio-guard <pid>`: waits for EZ-smooth (`pid`) to exit, then puts back any volumes
/// it left turned down. Started once, the first time sound is delayed.
pub fn guard(args: &[String]) -> std::result::Result<(), String> {
    let pid: u32 = args.first().and_then(|v| v.parse().ok()).ok_or("usage: --audio-guard <pid>")?;
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).map_err(|e| e.to_string())?;
        WaitForSingleObject(h, INFINITE);
        let _ = CloseHandle(h);
    }
    restore_journal();
    Ok(())
}

fn spawn_guard() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use std::os::windows::process::CommandExt;
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::process::Command::new(exe).args(["--audio-guard", &std::process::id().to_string()]).creation_flags(0x0800_0000).spawn();
        }
    });
}

// ------------------------------------------------------------------ the delay line

/// Captured sound on a continuous timeline: frame k was captured at `origin + k / fs`.
struct Line {
    ch: usize,
    fs: f64,
    gain: f32,
    origin: Option<f64>,
    /// when the next packet should start, if it follows on without a gap
    next: Option<f64>,
    base: i64,
    buf: VecDeque<f32>,
    /// capture-time ranges to play as silence
    mute: Vec<(f64, f64)>,
    /// times the safety cut-out tripped
    trips: u32,
}

impl Line {
    fn new(ch: usize, fs: f64, gain: f32) -> Line {
        Line { ch, fs, gain, origin: None, next: None, base: 0, buf: VecDeque::new(), mute: Vec::new(), trips: 0 }
    }
    fn end(&self) -> i64 {
        self.base + (self.buf.len() / self.ch) as i64
    }
    fn index(&self, t: f64) -> Option<i64> {
        self.origin.map(|o| ((t - o) * self.fs).round() as i64)
    }

    /// Adds a packet captured at `t` (`data` None: silence).
    fn push(&mut self, t: f64, data: Option<&[f32]>, frames: usize) {
        let o = *self.origin.get_or_insert(t);
        let at = ((t - o) * self.fs).round() as i64;
        // Packets follow on frame by frame; only a real gap (judged from the previous
        // packet, so slow drift between the clocks never counts) is filled with silence.
        let gap = self.next.map_or(0.0, |n| t - n);
        if self.buf.is_empty() || gap > HISTORY {
            self.buf.clear();
            self.base = at;
        } else if gap > 0.004 {
            self.buf.extend(std::iter::repeat_n(0.0, (gap * self.fs).round() as usize * self.ch));
        }
        self.next = Some(t + frames as f64 / self.fs);
        match data {
            Some(d) => self.buf.extend(d.iter().copied()),
            None => self.buf.extend(std::iter::repeat_n(0.0, frames * self.ch)),
        }
        let keep = (HISTORY * self.fs) as usize * self.ch;
        if self.buf.len() > keep {
            let drop = (self.buf.len() - keep) / self.ch * self.ch;
            self.buf.drain(..drop);
            self.base += (drop / self.ch) as i64;
        }
        let first = o + self.base as f64 / self.fs;
        self.mute.retain(|m| m.1 >= first);
    }

    fn mute(&mut self, from: f64, to: f64) {
        self.mute.push((from, to));
    }

    /// Fills `out` (interleaved) with the frames from timeline index `from` on, gain
    /// applied: silence where nothing was captured or the sound is muted.
    fn read(&mut self, from: i64, out: &mut [f32]) {
        out.fill(0.0);
        let frames = (out.len() / self.ch) as i64;
        let (lo, hi) = (from.max(self.base), (from + frames).min(self.end()));
        for k in lo..hi {
            let s = ((k - self.base) as usize) * self.ch;
            let d = ((k - from) as usize) * self.ch;
            for c in 0..self.ch {
                out[d + c] = self.buf[s + c] * self.gain;
            }
        }
        if let Some(o) = self.origin {
            for &(a, b) in &self.mute {
                let ka = (((a - o) * self.fs).floor() as i64).max(from);
                let kb = (((b - o) * self.fs).ceil() as i64).min(from + frames);
                if ka < kb {
                    out[((ka - from) as usize) * self.ch..((kb - from) as usize) * self.ch].fill(0.0);
                }
            }
        }
        // Never let a gain error through: sound at the player's full level amplified by
        // 1/QUIET would be deafening. Real sound stays well below +12 dBFS.
        if out.iter().any(|v| v.abs() > 4.0) {
            out.fill(0.0);
            self.trips += 1;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AudioStatus {
    pub running: bool,
    /// the delay in effect (ms)
    pub delay_ms: f64,
    /// the smallest delay possible on this device (ms)
    pub min_ms: f64,
    /// peak of the sound played over the last quarter second
    pub level: f32,
    /// the player's mixer sessions held turned down
    pub sessions: usize,
    /// times the sound ran out (the capture stalled)
    pub underruns: u32,
    /// times the safety cut-out silenced a block
    pub trips: u32,
    /// the timing is held to what the device mixes (the player's meter was matched)
    pub locked: bool,
    /// a problem, for the user
    pub note: String,
    /// how the timing was found and followed (diagnostic)
    pub timing: String,
}

struct Ctl {
    stop: AtomicBool,
    delay: AtomicU64,
    flags: Arc<Flags>,
}

/// Plays `pid`'s sound `delay` later on the device it plays on, holding the original
/// inaudible. Dropping it puts everything back.
pub struct AudioDelay {
    ctl: Arc<Ctl>,
    pub status: Arc<Mutex<AudioStatus>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AudioDelay {
    pub fn start(pid: u32, delay_ms: f64) -> AudioDelay {
        AudioDelay::start_at(pid, delay_ms, QUIET)
    }

    /// As `start`, holding the original at `level` instead of QUIET (for tests).
    fn start_at(pid: u32, delay_ms: f64, level: f32) -> AudioDelay {
        spawn_guard();
        let wake = unsafe { CreateEventW(None, false, false, None) }.map(|h| h.0 as isize).unwrap_or(0);
        let flags = Arc::new(Flags { wake: AtomicIsize::new(wake), ..Default::default() });
        let ctl = Arc::new(Ctl { stop: AtomicBool::new(false), delay: AtomicU64::new(delay_ms.to_bits()), flags });
        let status = Arc::new(Mutex::new(AudioStatus::default()));
        let (c, st) = (ctl.clone(), status.clone());
        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                if let Err(e) = run(pid, level, &c, &st) {
                    let mut g = st.lock().unwrap();
                    g.running = false;
                    g.note = format!("sound sync stopped: {}", e.message());
                }
            })
            .ok();
        AudioDelay { ctl, status, thread }
    }

    /// The delay to keep (ms); 0 is as little as the device allows. A change is made at
    /// once, with a short cross-fade: the sound jumps like the picture does.
    pub fn set_delay(&self, ms: f64) {
        if self.ctl.delay.swap(ms.to_bits(), Relaxed) != ms.to_bits() {
            self.ctl.flags.poke(&AtomicBool::new(false));
        }
    }
}

impl Drop for AudioDelay {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Relaxed);
        self.ctl.flags.poke(&AtomicBool::new(false));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let h = self.ctl.flags.wake.swap(0, Relaxed);
        if h != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(h as _));
            }
        }
    }
}

/// The capture of the player and the playback on its device.
struct Pipe {
    dev: String,
    ch: usize,
    fs: f64,
    cap: IAudioClient,
    capc: IAudioCaptureClient,
    cap_ev: Event,
    out: IAudioClient,
    outc: IAudioRenderClient,
    out_ev: Event,
    frames: usize,
    period: f64,
    started: bool,
    /// a capture of our own sound, taken like the player's
    tap: Option<(IAudioClient, IAudioCaptureClient)>,
    tap_ev: Event,
    /// frames written so far
    written: u64,
    /// for each capture, a packet's timestamp and length: its grid
    cap_grid: Option<(f64, f64)>,
    tap_grid: Option<(f64, f64)>,
    /// the player capture's timestamps are kept on its first grid: the next packet's
    /// expected time, and how far the raw timestamps have moved off it
    cap_next: Option<f64>,
    cap_shift: f64,
    /// when the first frame written was captured, by our capture's timestamps (the mark)
    mark: Option<f64>,
    /// where the mark was in its packet: how many frames of a stream the device holds
    /// between reading and mixing them (its pass mixes the frames read up to this before)
    fifo: Option<usize>,
    /// our capture's timestamps minus the player capture's for the same mixing pass
    snap: Option<f64>,
    /// recent `now + padding - written / fs`: its low end moves only if the stream slips
    base: VecDeque<f64>,
    base0: Option<f64>,
    /// how much later than `now + padding` a written frame reaches the capture point
    lat: Option<f64>,
}

impl Pipe {
    fn open(pid: u32, dev: &IMMDevice) -> Result<Pipe> {
        unsafe {
            let out: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let fmt = Format::of(&out)?;
            let cap = process_loopback(pid)?;
            cap.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, fmt.ptr(), None)?;
            let cap_ev = Event::new()?;
            cap.SetEventHandle(cap_ev.0)?;
            let capc: IAudioCaptureClient = cap.GetService()?;
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, 200_000, 0, fmt.ptr(), None)?;
            let out_ev = Event::new()?;
            out.SetEventHandle(out_ev.0)?;
            let outc: IAudioRenderClient = out.GetService()?;
            let frames = out.GetBufferSize()? as usize;
            let mut def = 0i64;
            out.GetDevicePeriod(Some(&mut def), None)?;
            // Our own sound, captured the same way as the player's: where the mark shows up
            // there says when our frames get there, whatever the engine buffers.
            let tap_ev = Event::new()?;
            let tap = process_loopback(std::process::id()).and_then(|t| {
                t.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, fmt.ptr(), None)?;
                t.SetEventHandle(tap_ev.0)?;
                let c: IAudioCaptureClient = t.GetService()?;
                t.Start()?;
                Ok((t, c))
            });
            cap.Start()?;
            Ok(Pipe { dev: device_id(dev).unwrap_or_default(), ch: fmt.channels(), fs: fmt.rate(), cap, capc, cap_ev, out, outc, out_ev, frames, period: def as f64 * 1e-7, started: false, tap: tap.ok(), tap_ev, written: 0, cap_grid: None, tap_grid: None, cap_next: None, cap_shift: 0.0, mark: None, fifo: None, snap: None, base: VecDeque::new(), base0: None, lat: None })
        }
    }

    fn latency(&self) -> f64 {
        self.lat.unwrap_or(GUESS_PERIODS * self.period)
    }

    /// The smallest delay that never reads sound not captured yet.
    fn min_delay(&self) -> f64 {
        self.frames as f64 / self.fs + self.latency() + self.period + 0.003
    }

    /// Our capture's clock put on the player capture's. Both captures take their packets
    /// from the same mixing passes, but each stamps them on a grid of its own phase.
    fn snap(&mut self) -> f64 {
        if self.snap.is_none() {
            if let (Some((a, pa)), Some((b, pb))) = (self.cap_grid, self.tap_grid) {
                let d = b - a;
                self.snap = Some(if pa > 0.0 && (pa - pb).abs() < 1e-6 { d - pa * (d / pa).round() } else { 0.0 });
            }
        }
        self.snap.unwrap_or(0.0)
    }

    /// Reads the capture of our own sound: the mark, and the grid of its packets.
    fn watch(&mut self) -> Result<()> {
        let Some((tap, tc)) = self.tap.as_ref() else { return Ok(()) };
        unsafe {
            while tc.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                tc.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let ts = qpc as f64 * 1e-7;
                self.tap_grid = Some((ts, frames as f64 / self.fs));
                let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
                let d = if silent { None } else { Some(std::slice::from_raw_parts(data as *const f32, frames as usize * self.ch)) };
                if DIAG_ON.load(Relaxed) {
                    DIAG.lock().unwrap().1.put(ts, d, frames as usize, self.ch, self.fs);
                }
                if self.mark.is_none() {
                    if let Some(i) = d.and_then(|s| s.iter().position(|v| *v != 0.0)) {
                        self.mark = Some(ts + (i / self.ch) as f64 / self.fs);
                        self.fifo = Some(i / self.ch);
                        self.base.clear();
                    }
                }
                tc.ReleaseBuffer(frames)?;
            }
            if self.lat.is_some() && self.snap.is_some() && !DIAG_ON.load(Relaxed) {
                let _ = tap.Stop();
                self.tap = None;
            }
        }
        Ok(())
    }

    /// When frame `f` (counted from the first written) reaches the capture point, on the
    /// player capture's clock, once the mark is seen.
    fn frame_time(&mut self, f: u64) -> Option<f64> {
        let m = self.mark?;
        Some(m - self.snap() + f as f64 / self.fs)
    }

    /// When the next frame written (number `written`) reaches the capture point, on the
    /// player capture's clock, given `w_pad = now + padding`. Exact once the mark is seen.
    /// Returns (time, a note if the timing was just learned or the stream slipped).
    fn next_time(&mut self, w_pad: f64) -> (f64, Option<String>) {
        let k = self.written as f64 / self.fs;
        let Some(m) = self.mark else { return (w_pad + self.latency(), None) };
        let snap = self.snap();
        self.base.push_back(w_pad - k);
        if self.base.len() > 64 {
            self.base.pop_front();
        }
        // the window's low end, kept from a few passes that run early (catching up)
        let mut v: Vec<f64> = self.base.iter().copied().collect();
        v.sort_by(f64::total_cmp);
        let low = v[v.len() / 10];
        let mut note = None;
        match self.base0 {
            None => {
                if self.base.len() >= 16 {
                    self.base0 = Some(low);
                    self.lat = Some(m - snap - low);
                    note = Some(format!("latency {:.2} ms", (m - snap - low) * 1e3));
                }
            }
            Some(b0) if self.base.len() == 64 => {
                if low - b0 > 0.001 {
                    // A step up: the device ran out of our sound, and every later frame is
                    // that much late.
                    self.mark = Some(m + (low - b0));
                    note = Some(format!("stream slipped {:+.2} ms", (low - b0) * 1e3));
                    self.base0 = Some(low);
                } else {
                    // Follow slow drift between the clocks (up to 200 ppm), not a passing
                    // dip from passes that ran early.
                    self.base0 = Some(b0 + (low - b0).clamp(-2e-6, 2e-6));
                }
            }
            _ => {}
        }
        (self.mark.unwrap() - snap + k, note)
    }

    fn drain(&mut self, line: &mut Line, ear: &mut Ear) -> Result<()> {
        unsafe {
            while self.capc.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                self.capc.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let dur = frames as f64 / self.fs;
                let mut ts = qpc as f64 * 1e-7 - self.cap_shift;
                let mut broke = false;
                if let (Some(next), Some((_, per))) = (self.cap_next, self.cap_grid) {
                    let d = ts - next;
                    if d.abs() > 5e-5 {
                        // A break (the player's stream stopped or started again): what
                        // follows may be stamped on a grid of another phase, but it still
                        // comes in the same mixing passes. Keep it on the first grid; how
                        // many whole passes it skipped is only a guess until the meter
                        // shows it (see `Ear`).
                        let r = d - per * (d / per).round();
                        self.cap_shift += r;
                        ts -= r;
                        broke = true;
                    }
                }
                if self.cap_grid.is_none() {
                    self.cap_grid = Some((ts, dur));
                }
                self.cap_next = Some(ts + dur);
                let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
                let d = if silent { None } else { Some(std::slice::from_raw_parts(data as *const f32, frames as usize * self.ch)) };
                if DIAG_ON.load(Relaxed) {
                    DIAG.lock().unwrap().0.put(ts, d, frames as usize, self.ch, self.fs);
                }
                ear.packet(ts, d, frames as usize, self.ch, line.gain, broke);
                line.push(ts, d, frames as usize);
                self.capc.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        unsafe {
            let _ = self.cap.Stop();
            let _ = self.out.Stop();
            if let Some((t, _)) = self.tap.as_ref() {
                let _ = t.Stop();
            }
        }
    }
}

/// The player's peak meters, matched against its captured sound (see the module doc): how
/// much later our sound is heard than the capture timestamps say, relative to the player's.
struct Ear {
    meters: Vec<IAudioMeterInformation>,
    fs: f64,
    /// frames per mixing pass (a packet of the player capture)
    pass: usize,
    /// the last reading: (level, how far the device had read our stream)
    last: Option<(f32, u64)>,
    /// rises waiting for their packets: (level, when the frames of ours mixed in that pass
    /// reach the capture point)
    rises: VecDeque<(f32, f64)>,
    /// recent player capture packets: (start, each frame's peak, in the line's units)
    packets: VecDeque<(f64, Vec<f32>)>,
    /// the start of the first packet after the latest break in the player capture
    broke: f64,
    /// meter level per line unit (other than 1 if the player's own volume is applied after
    /// the meter)
    gain: f64,
    /// recent rises that matched nothing: (offset, level ratio) of each candidate
    misses: VecDeque<Vec<(f64, f64)>>,
    /// the offset in effect, and the latest packet that showed it
    e: Option<f64>,
    seen: f64,
    /// another offset shown lately, and how many times in a row
    other: Option<(f64, u32)>,
}

impl Ear {
    fn new(fs: f64) -> Ear {
        Ear { meters: Vec::new(), fs, pass: 0, last: None, rises: VecDeque::new(), packets: VecDeque::new(), broke: f64::NEG_INFINITY, gain: 1.0, misses: VecDeque::new(), e: None, seen: f64::NEG_INFINITY, other: None }
    }

    /// Reads the meters right after a pass of the device. `read`: how far the device has
    /// read our stream; `start`: when the frames of ours it mixed in this pass reach the
    /// capture point.
    fn reading(&mut self, read: u64, start: Option<f64>) {
        if self.meters.is_empty() {
            self.last = None;
            return;
        }
        let v = self.meters.iter().filter_map(|m| unsafe { m.GetPeakValue() }.ok()).fold(0f32, f32::max);
        if let (Some((lv, lr)), Some(s)) = (self.last, start) {
            // The meter holds the highest peak of the last few passes: if it rose over
            // exactly one pass, it shows that pass's peak.
            if v > lv * (1.0 + 1e-6) && self.pass > 0 && read == lr + self.pass as u64 {
                if self.rises.len() >= 32 {
                    self.rises.pop_front();
                }
                self.rises.push_back((v, s));
            }
        }
        self.last = Some((v, read));
    }

    /// A packet of the player capture, starting at `t` (after a break if `broke`).
    fn packet(&mut self, t: f64, data: Option<&[f32]>, frames: usize, ch: usize, gain: f32, broke: bool) {
        if broke {
            self.broke = t;
        }
        self.pass = frames;
        let mut v = if self.packets.len() >= 24 { self.packets.pop_front().map(|p| p.1).unwrap_or_default() } else { Vec::new() };
        v.clear();
        match data {
            Some(d) => v.extend(d.chunks(ch).map(|f| f.iter().fold(0f32, |a, x| a.max(x.abs())) * gain)),
            None => v.resize(frames, 0.0),
        }
        self.packets.push_back((t, v));
    }

    /// Matches the rises whose packets have all come, given the device's `fifo`. Returns a
    /// note when the timing is found or moves.
    fn resolve(&mut self, fifo: Option<usize>) -> Option<String> {
        let (Some(fifo), Some(newest)) = (fifo, self.packets.back().map(|p| p.0)) else { return None };
        let per = self.pass as f64 / self.fs;
        let mut note = None;
        while let Some(&(v, s)) = self.rises.front() {
            if newest < s + SEARCH + per {
                break; // its packets haven't all come yet
            }
            self.rises.pop_front();
            // In the pass that mixed packet j, the device read packet j from frame `fifo`
            // on and the start of the next one: the meter shows the peak of those frames.
            let mut cands: Vec<(f64, f64, f32)> = Vec::new(); // (offset, packet start, peak)
            for j in 0..self.packets.len().saturating_sub(1) {
                let ((t, a), (t2, b)) = (&self.packets[j], &self.packets[j + 1]);
                let d = t - s;
                if d.abs() > SEARCH || fifo >= a.len() || ((t2 - t) * self.fs - a.len() as f64).abs() > 0.5 {
                    continue;
                }
                let pk = a[fifo..].iter().chain(&b[..fifo.min(b.len())]).fold(0f32, |m, x| m.max(*x));
                cands.push((d, *t, pk));
            }
            let hits: Vec<&(f64, f64, f32)> = cands.iter().filter(|c| (c.2 as f64 * self.gain - v as f64).abs() <= 1e-5 * v as f64).collect();
            match hits[..] {
                [&(d, t, _)] => {
                    // whole passes off the timestamps (and nothing else, within rounding)
                    let k = (d / per).round();
                    if (d - k * per).abs() < 0.001 {
                        note = self.vote(k * per, t).or(note);
                    }
                }
                [] if !cands.is_empty() => {
                    if self.misses.len() >= 8 {
                        self.misses.pop_front();
                    }
                    self.misses.push_back(cands.iter().filter(|c| c.2 > 0.0).map(|c| (c.0, v as f64 / c.2 as f64)).collect());
                    if let Some(g) = self.learn() {
                        self.gain = g;
                        self.misses.clear();
                        note = Some(format!("the player's meter reads {g:.4}x its captured sound"));
                    }
                }
                _ => {}
            }
        }
        note
    }

    /// A gain that has the same offset match in several of the recent rises (the player's
    /// own volume, applied after the meter).
    fn learn(&self) -> Option<f64> {
        let last = self.misses.back()?;
        last.iter().find(|&&(d, r)| self.misses.iter().filter(|m| m.iter().any(|&(d2, r2)| (d2 - d).abs() < 1e-4 && (r2 - r).abs() <= 1e-5 * r)).count() >= 3).map(|&(_, r)| r)
    }

    /// One match: the offset `e`, shown by the packet starting at `t`. The offset changes
    /// on two in a row, or at once on the first after a break in the player capture.
    fn vote(&mut self, e: f64, t: f64) -> Option<String> {
        let same = |a: f64, b: f64| (a - b).abs() < 1e-4;
        match self.e {
            None => {
                (self.e, self.seen) = (Some(e), t);
                Some(format!("timing held to the mixer ({:+.0} ms)", e * 1e3 + 0.0)) // + 0.0: no "-0"
            }
            Some(cur) if same(cur, e) => {
                self.seen = self.seen.max(t);
                self.other = None;
                None
            }
            Some(cur) => {
                let n = match self.other {
                    Some((o, n)) if same(o, e) => n + 1,
                    _ => 1,
                };
                if n >= 2 || (t >= self.broke && self.seen < self.broke) {
                    (self.e, self.seen, self.other) = (Some(e), t, None);
                    Some(format!("timing moved {:+.0} ms to the mixer", (e - cur) * 1e3))
                } else {
                    self.other = Some((e, n));
                    None
                }
            }
        }
    }
}

/// Turns the player down. Captured sound is played only from SETTLE after that (when
/// `always`, or if a session was newly turned down; from `since`).
fn turn_down(quiet: &mut Quiet, line: &mut Line, pids: &[u32], since: f64, always: bool) -> usize {
    let n = quiet.scan(pids);
    line.mute.retain(|m| m.1 != f64::INFINITY);
    if always || n > 0 {
        line.mute(since, now() + SETTLE);
    }
    n
}

/// Diagnostic log (EZSMOOTH_AUDIO_LOG=<file>).
struct Log(Option<std::fs::File>);
impl Log {
    fn open() -> Log {
        Log(std::env::var_os("EZSMOOTH_AUDIO_LOG").and_then(|p| std::fs::File::create(p).ok()))
    }
    fn on(&self) -> bool {
        self.0.is_some()
    }
    fn put(&mut self, s: std::fmt::Arguments) {
        if let Some(f) = self.0.as_mut() {
            use std::io::Write;
            let _ = writeln!(f, "{s}");
        }
    }
}

fn run(pid: u32, level: f32, ctl: &Ctl, status: &Mutex<AudioStatus>) -> Result<()> {
    let mut log = Log::open();
    let _com = Com::init();
    let mut task = 0u32;
    let mmcss = unsafe { AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) }.ok();
    let wake = HANDLE(ctl.flags.wake.load(Relaxed) as _);
    let mut quiet = Quiet::new(level, ctl.flags.clone());
    let mut pids = process_tree(pid);
    let mut device: Option<String> = None; // where the player was last heard playing
    let mut first = true;
    let (mut underruns, mut trips_before) = (0u32, 0u32);
    let result = 'setup: loop {
        let dev = match device.as_ref().and_then(|id| enumerator().ok().and_then(|en| unsafe { en.GetDevice(&HSTRING::from(id.as_str())) }.ok())) {
            Some(d) => d,
            None => default_device()?,
        };
        let mut p = Pipe::open(pid, &dev)?;
        let (ch, fs) = (p.ch, p.fs);
        let mut line = Line::new(ch, fs, 1.0 / level);
        line.trips = trips_before;
        // Nothing captured is played before the player is turned down: amplified, its
        // sound at full level would be deafening.
        line.mute(f64::NEG_INFINITY, f64::INFINITY);
        let t = now();
        let n = turn_down(&mut quiet, &mut line, &pids, f64::NEG_INFINITY, first);
        log.put(format_args!("setup {t:.4}: turned down {n}; period {:.2} ms, buffer {} frames", p.period * 1e3, p.frames));
        first = false;
        let mut ear = Ear::new(fs);
        ear.meters = quiet.meters(&p.dev);
        let mut last_scan = t;
        let mut last_check = t;
        let mut cursor: Option<i64> = None;
        let mut aligned = f64::NAN;
        let mut drift_since: Option<f64> = None;
        let mut fade = vec![0f32; FADE * ch];
        let (mut peak, mut last_status) = (0f32, 0.0);
        {
            let mut g = status.lock().unwrap();
            g.running = true;
            g.locked = false;
            g.note.clear();
            g.min_ms = p.min_delay() * 1000.0;
        }
        loop {
            if ctl.stop.load(Relaxed) {
                break 'setup Ok(());
            }
            let r = unsafe { WaitForMultipleObjects(&[p.out_ev.0, p.cap_ev.0, wake, p.tap_ev.0], false, 200) };
            let t = now();
            if ctl.flags.sessions.swap(false, Relaxed) || t - last_scan > 2.0 {
                pids = process_tree(pid);
                // a session of the player that played at full level until now is silenced
                turn_down(&mut quiet, &mut line, &pids, last_scan, false);
                ear.meters = quiet.meters(&p.dev);
                last_scan = t;
                let active = quiet.active_devices();
                if !active.is_empty() && !active.contains(&p.dev) {
                    // the player moved to another device: follow it
                    device = Some(active[0].clone());
                    trips_before = line.trips;
                    continue 'setup;
                }
            }
            if ctl.flags.volume.swap(false, Relaxed) || t - last_check > 0.5 {
                if quiet.check() > 0 {
                    line.mute(last_check.max(t - 0.5), now() + SETTLE);
                }
                last_check = t;
            }
            p.drain(&mut line, &mut ear)?;
            p.watch()?;
            if let Some(n) = ear.resolve(p.fifo) {
                log.put(format_args!("{n}"));
                let mut g = status.lock().unwrap();
                g.locked = ear.e.is_some();
                g.timing = format!("{}{}{n}", g.timing, if g.timing.is_empty() { "" } else { "; " });
            }
            if r != WAIT_OBJECT_0 && p.started {
                continue;
            }
            // Feed the device. The next frame written reaches the capture point at `w`; it
            // must be the one captured `target` earlier.
            let pad = unsafe { p.out.GetCurrentPadding()? } as usize;
            if r == WAIT_OBJECT_0 {
                // a pass of the device: our frames it mixed are the ones it read up to
                // `fifo` before the last it read
                let read = p.written - pad as u64;
                let back = (ear.pass + p.fifo.unwrap_or(0)) as u64;
                let start = if p.fifo.is_some() && read >= back { p.frame_time(read - back) } else { None };
                ear.reading(read, start);
            }
            let space = p.frames.saturating_sub(pad);
            if space == 0 {
                continue;
            }
            let learned = p.lat.is_none();
            let (w, note) = p.next_time(t + pad as f64 / fs);
            if let Some(n) = note {
                log.put(format_args!("{n}"));
                if learned {
                    aligned = f64::NAN; // re-align now, still in the silence at the start
                    status.lock().unwrap().min_ms = p.min_delay() * 1000.0;
                } else {
                    let mut g = status.lock().unwrap();
                    g.timing = format!("{}{}{n}", g.timing, if g.timing.is_empty() { "" } else { "; " });
                }
            }
            let e = ear.e.unwrap_or(0.0);
            let target = (f64::from_bits(ctl.delay.load(Relaxed)) / 1000.0 - e).max(p.min_delay());
            unsafe {
                let dst = std::slice::from_raw_parts_mut(p.outc.GetBuffer(space as u32)? as *mut f32, space * ch);
                match line.index(w - target) {
                    None => dst.fill(0.0),
                    Some(want) => {
                        let mut jump = false;
                        match cursor {
                            None => {
                                cursor = Some(want);
                                aligned = target;
                            }
                            Some(c) => {
                                let err = (c - want) as f64 / fs;
                                if !((target - aligned).abs() <= 0.0005) {
                                    jump = err.abs() > 0.0005; // a new delay: go there now
                                    aligned = target;
                                } else if err.abs() > 0.03 {
                                    jump = true;
                                } else if err.abs() > 0.001 {
                                    jump = t - *drift_since.get_or_insert(t) > 0.1;
                                } else {
                                    drift_since = None;
                                }
                            }
                        }
                        let c = cursor.unwrap();
                        if jump {
                            let f = FADE.min(space);
                            line.read(c, &mut fade[..f * ch]);
                            line.read(want, dst);
                            for i in 0..f {
                                let r = (i + 1) as f32 / (f + 1) as f32;
                                for k in 0..ch {
                                    dst[i * ch + k] = fade[i * ch + k] * (1.0 - r) + dst[i * ch + k] * r;
                                }
                            }
                            cursor = Some(want + space as i64);
                            drift_since = None;
                        } else {
                            line.read(c, dst);
                            cursor = Some(c + space as i64);
                        }
                        if cursor.unwrap() > line.end() && line.buf.iter().any(|v| *v != 0.0) {
                            underruns += 1;
                        }
                    }
                }
                let mut bp = 0f32;
                for v in dst.iter() {
                    bp = bp.max(v.abs());
                }
                peak = peak.max(bp);
                if !p.started {
                    dst[..ch].fill(MARK);
                }
                p.outc.ReleaseBuffer(space as u32, 0)?;
                p.written += space as u64;
                if !p.started {
                    p.out.Start()?;
                    p.started = true;
                }
            }
            if t - last_status > 0.25 {
                let mut g = status.lock().unwrap();
                g.delay_ms = (target + e) * 1000.0;
                g.level = peak;
                g.sessions = quiet.held.len();
                g.underruns = underruns;
                g.trips = line.trips;
                peak = 0.0;
                last_status = t;
            }
        }
    };
    drop(quiet);
    if let Some(h) = mmcss {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(h);
        }
    }
    status.lock().unwrap().running = false;
    result
}

// ------------------------------------------------------------------ test tools

/// `--tone [--beep-every S] [--amp A] [--start-after S]`: plays a quiet 440 Hz tone (or a
/// 50 ms beep every S seconds) on the default device until killed.
pub fn tone(args: &[String]) -> std::result::Result<(), String> {
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<f64>().ok());
    let every = arg("--beep-every");
    let noise_every = arg("--noise-every");
    let bed = arg("--bed").unwrap_or(0.0) as f32;
    let mut seed: u32 = 0x2545_F491;
    let start_after = arg("--start-after").unwrap_or(0.0);
    let amp = arg("--amp").unwrap_or(0.05) as f32;
    let mut restart_at = arg("--restart-at");
    let rate = arg("--rate");
    let master = arg("--master").unwrap_or(1.0) as f32;
    let channels = arg("--channels").unwrap_or(1.0) as f32;
    let first = std::cell::Cell::new(true);
    let e = |e: windows::core::Error| e.to_string();
    let _com = Com::init();
    unsafe {
        let open = || -> std::result::Result<(IAudioClient, IAudioRenderClient, Event, usize, usize, f64), String> {
            let out: IAudioClient = default_device().map_err(e)?.Activate(CLSCTX_ALL, None).map_err(e)?;
            let mut fmt = Format::of(&out).map_err(e)?;
            let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
            if let Some(r) = rate {
                // a rate the engine converts, as many players use
                fmt.ext.Format.nSamplesPerSec = r as u32;
                fmt.ext.Format.nAvgBytesPerSec = r as u32 * fmt.ext.Format.nBlockAlign as u32;
                flags |= AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            }
            out.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, fmt.ptr(), None).map_err(e)?;
            // the player's own volume slider, as VLC sets it
            let sv: ISimpleAudioVolume = out.GetService().map_err(e)?;
            sv.SetMasterVolume(master, std::ptr::null()).map_err(e)?;
            if first.replace(false) {
                let cv: IChannelAudioVolume = out.GetService().map_err(e)?;
                let n = cv.GetChannelCount().map_err(e)? as usize;
                cv.SetAllVolumes(&vec![channels; n], std::ptr::null()).map_err(e)?;
            }
            let ev = Event::new().map_err(e)?;
            out.SetEventHandle(ev.0).map_err(e)?;
            let rc: IAudioRenderClient = out.GetService().map_err(e)?;
            let size = out.GetBufferSize().map_err(e)? as usize;
            out.Start().map_err(e)?;
            Ok((out, rc, ev, size, fmt.channels(), fmt.rate()))
        };
        let (mut out, mut rc, mut ev, mut size, ch, fs) = open()?;
        // the same burst as at the device's rate, so it is found the same way
        let burst = if rate.is_some() { resample(&noise_burst(48000.0), 48000.0, fs) } else { noise_burst(fs) };
        println!("tone: pid {}, {} ch at {} Hz", std::process::id(), ch, fs);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let mut n: u64 = 0;
        loop {
            if restart_at.is_some_and(|r| n as f64 / fs >= r) {
                // as a player may on pause or seek: a new stream
                restart_at = None;
                let _ = out.Stop();
                drop((rc, out, ev));
                std::thread::sleep(std::time::Duration::from_millis(40));
                (out, rc, ev, size, _, _) = open()?;
            }
            WaitForSingleObject(ev.0, 200);
            let k = size - out.GetCurrentPadding().map_err(e)? as usize;
            if k == 0 {
                continue;
            }
            let dst = std::slice::from_raw_parts_mut(rc.GetBuffer(k as u32).map_err(e)? as *mut f32, k * ch);
            for f in 0..k {
                let t = (n + f as u64) as f64 / fs;
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let hiss = ((seed >> 8) as f32 / (1u32 << 23) as f32 - 1.0) * bed;
                let v = hiss + if let Some(s) = noise_every {
                    let i = ((n + f as u64) % (s * fs).round() as u64) as usize;
                    if t >= start_after && i < burst.len() { burst[i] * amp } else { 0.0 }
                } else {
                    let on = t >= start_after && every.is_none_or(|s| (t % s) < 0.05);
                    if on { (t * 440.0 * std::f64::consts::TAU).sin() as f32 * amp } else { 0.0 }
                };
                dst[f * ch..f * ch + ch].fill(v);
            }
            rc.ReleaseBuffer(k as u32, 0).map_err(e)?;
            n += k as u64;
        }
    }
}

/// Least-squares fit of a sine of frequency `f`: (amplitude, signal-to-residual in dB).
fn fit_sine(x: &[f32], f: f64, fs: f64) -> (f64, f64) {
    let w = std::f64::consts::TAU * f / fs;
    let (mut ss, mut cc, mut sc, mut xs, mut xc) = (0.0, 0.0, 0.0, 0.0, 0.0);
    for (n, &v) in x.iter().enumerate() {
        let (s, c) = (w * n as f64).sin_cos();
        ss += s * s;
        cc += c * c;
        sc += s * c;
        xs += v as f64 * s;
        xc += v as f64 * c;
    }
    let det = ss * cc - sc * sc;
    let (a, b) = ((xs * cc - xc * sc) / det, (xc * ss - xs * sc) / det);
    let (mut res, mut sig) = (0.0, 0.0);
    for (n, &v) in x.iter().enumerate() {
        let (s, c) = (w * n as f64).sin_cos();
        let m = a * s + b * c;
        res += (v as f64 - m).powi(2);
        sig += m * m;
    }
    ((a * a + b * b).sqrt(), 10.0 * (sig / res.max(1e-300)).log10())
}

/// `--audio-probe <pid>`: plays `pid`'s tone through the mixer at falling channel volumes
/// and checks the captured sound is the same sine, scaled exactly.
/// Lists every app's sound session on every output, with its volumes; changes nothing.
/// For checking that no player was left turned down.
pub fn sessions() -> std::result::Result<(), String> {
    let _com = Com::init();
    let en = enumerator().map_err(|e| e.to_string())?;
    unsafe {
        let devs = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).map_err(|e| e.to_string())?;
        for d in 0..devs.GetCount().unwrap_or(0) {
            let Ok(dev) = devs.Item(d) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
            let Ok(list) = mgr.GetSessionEnumerator() else { continue };
            println!("output {}:", d + 1);
            for i in 0..list.GetCount().unwrap_or(0) {
                let Ok(ctl) = list.GetSession(i) else { continue };
                let Ok(c2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                let pid = c2.GetProcessId().unwrap_or(0);
                let master = ctl.cast::<ISimpleAudioVolume>().ok().and_then(|v| v.GetMasterVolume().ok());
                let mut channels = Vec::new();
                if let Ok(vol) = ctl.cast::<IChannelAudioVolume>() {
                    channels = vec![0f32; vol.GetChannelCount().unwrap_or(0) as usize];
                    if vol.GetAllVolumes(&mut channels).is_err() {
                        channels.clear();
                    }
                }
                let low = master.is_some_and(|m| m < 0.01) || channels.iter().any(|&c| c < 0.01);
                let name = if pid == 0 { "system sounds".to_string() } else { exe_name(pid) };
                println!(
                    "  {name} (pid {pid}): volume {}, channels {:?}{}",
                    master.map_or("?".into(), |m| format!("{m:.3}")),
                    channels.iter().map(|c| format!("{c:.3}")).collect::<Vec<_>>(),
                    if low { "   <- turned down" } else { "" }
                );
            }
        }
    }
    Ok(())
}

pub fn probe(args: &[String]) -> std::result::Result<(), String> {
    let pid: u32 = args.first().and_then(|v| v.parse().ok()).ok_or("usage: --audio-probe <pid>")?;
    let e = |e: windows::core::Error| e.to_string();
    let _com = Com::init();
    unsafe {
        let out: IAudioClient = default_device().map_err(e)?.Activate(CLSCTX_ALL, None).map_err(e)?;
        let fmt = Format::of(&out).map_err(e)?;
        let (ch, fs) = (fmt.channels(), fmt.rate());
        let cap = process_loopback(pid).map_err(e)?;
        cap.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 2_000_000, 0, fmt.ptr(), None).map_err(e)?;
        let ev = Event::new().map_err(e)?;
        cap.SetEventHandle(ev.0).map_err(e)?;
        let cc: IAudioCaptureClient = cap.GetService().map_err(e)?;
        cap.Start().map_err(e)?;
        let mut quiet = Quiet::new(1.0, Arc::new(Flags::default()));
        let n = quiet.scan(&process_tree(pid));
        println!("holding {n} session(s)");
        for h in &quiet.held {
            let master = h.ctl.cast::<ISimpleAudioVolume>().ok().and_then(|v| v.GetMasterVolume().ok());
            println!("  session {}: channel volumes {:?}, master volume {master:?}", h.id, h.orig);
        }
        let take = |secs: f64, keep: bool| -> std::result::Result<Vec<f32>, String> {
            let mut v = Vec::new();
            let t0 = now();
            while now() - t0 < secs {
                WaitForSingleObject(ev.0, 50);
                while cc.GetNextPacketSize().map_err(e)? > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut flags) = (0u32, 0u32);
                    cc.GetBuffer(&mut data, &mut frames, &mut flags, None, None).map_err(e)?;
                    if keep {
                        if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                            v.extend(std::iter::repeat_n(0.0, frames as usize));
                        } else {
                            let s = std::slice::from_raw_parts(data as *const f32, frames as usize * ch);
                            v.extend(s.iter().step_by(ch).copied());
                        }
                    }
                    cc.ReleaseBuffer(frames).map_err(e)?;
                }
            }
            Ok(v)
        };
        let mut a1 = 0.0;
        println!("{:>8}  {:>10}  {:>14}  {:>10}", "level", "amplitude", "vs level 1", "SNR dB");
        for level in [1.0f32, 1e-2, 1e-4, 1e-5, 1e-6, 1e-7] {
            quiet.set_level(level);
            take(0.3, false)?;
            let x = take(0.4, true)?;
            let (amp, snr) = fit_sine(&x, 440.0, fs);
            if level == 1.0 {
                a1 = amp;
            }
            println!("{level:>8.0e}  {amp:>10.3e}  {:>14.8}  {snr:>10.1}", amp / (a1 * level as f64));
        }
        quiet.restore();
    }
    Ok(())
}

/// The test player: this program under another name, so the mixer volumes Windows keeps
/// for it (which the tests change) are not EZ-smooth's own.
fn test_player() -> std::result::Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let to = std::env::temp_dir().join("ez-smooth-test-player.exe");
    let fresh = |a: &std::path::Path, b: &std::path::Path| -> bool {
        let m = |p: &std::path::Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        m(b).is_some() && m(b) >= m(a) && std::fs::metadata(a).map(|m| m.len()).ok() == std::fs::metadata(b).map(|m| m.len()).ok()
    };
    if !fresh(&exe, &to) {
        std::fs::copy(&exe, &to).map_err(|e| format!("test player: {e}"))?;
    }
    Ok(to)
}

/// `x` at `from` Hz resampled to `to` Hz (windowed sinc).
fn resample(x: &[f32], from: f64, to: f64) -> Vec<f32> {
    let n = (x.len() as f64 * to / from).round() as usize;
    let fc = 0.97 * from.min(to) / 2.0 / from; // cutoff, cycles per input sample
    let half = 32i64;
    (0..n)
        .map(|i| {
            let c = i as f64 * from / to;
            let k0 = c.floor() as i64;
            let mut acc = 0.0;
            for k in k0 - half + 1..=k0 + half {
                if k < 0 || k >= x.len() as i64 {
                    continue;
                }
                let u = k as f64 - c;
                let sinc = if u.abs() < 1e-12 { 2.0 * fc } else { (std::f64::consts::TAU * fc * u).sin() / (std::f64::consts::PI * u) };
                let w = 0.5 + 0.5 * (std::f64::consts::PI * u / half as f64).cos();
                acc += x[k as usize] as f64 * sinc * w;
            }
            acc as f32
        })
        .collect()
}

/// 100 ms of white noise, the same every time: easy to find by correlation, even under
/// other sound.
fn noise_burst(fs: f64) -> Vec<f32> {
    let mut x: u32 = 0x9E37_79B9;
    (0..(0.1 * fs).round() as usize)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x >> 8) as f32 / (1u32 << 23) as f32 - 1.0
        })
        .collect()
}

/// Channel 0 of a capture client, placed on its timestamps.
#[derive(Default)]
struct Rec {
    x: Vec<f32>,
    origin: Option<f64>,
    /// packets: (timestamp, frames, arrival, peak)
    pk: Vec<(f64, usize, f64, f32)>,
}

/// Test only: the player capture and our own capture, recorded as the engine sees them.
static DIAG_ON: AtomicBool = AtomicBool::new(false);
static DIAG: Mutex<(Rec, Rec)> = Mutex::new((Rec::new(), Rec::new()));
impl Rec {
    const fn new() -> Rec {
        Rec { x: Vec::new(), origin: None, pk: Vec::new() }
    }

    fn put(&mut self, ts: f64, data: Option<&[f32]>, frames: usize, ch: usize, fs: f64) {
        let peak = data.map(|d| d.iter().fold(0f32, |a, v| a.max(v.abs()))).unwrap_or(-1.0);
        self.pk.push((ts, frames, now(), peak));
        let o = *self.origin.get_or_insert(ts);
        let at = ((ts - o) * fs).round().max(0.0) as usize;
        if at > self.x.len() + (0.004 * fs) as usize {
            self.x.extend(std::iter::repeat_n(0.0, at - self.x.len()));
        }
        match data {
            Some(s) => self.x.extend(s.iter().step_by(ch).copied()),
            None => self.x.extend(std::iter::repeat_n(0.0, frames)),
        }
    }

    unsafe fn poll(&mut self, cc: &IAudioCaptureClient, ch: usize, fs: f64) -> Result<()> {
        while cc.GetNextPacketSize()? > 0 {
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
            cc.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null();
            let d = if silent { None } else { Some(std::slice::from_raw_parts(data as *const f32, frames as usize * ch)) };
            self.put(qpc as f64 * 1e-7, d, frames as usize, ch, fs);
            cc.ReleaseBuffer(frames)?;
        }
        Ok(())
    }
}

/// Where `tpl` occurs in `x`, and at what scale: local maxima of the normalised
/// cross-correlation over `min` (frame, scale).
fn find(x: &[f32], tpl: &[f32], min: f32) -> Vec<(usize, f32)> {
    let e: f32 = tpl.iter().map(|v| v * v).sum();
    if x.len() < tpl.len() {
        return Vec::new();
    }
    let c: Vec<f32> = (0..x.len() - tpl.len()).map(|k| x[k..k + tpl.len()].iter().zip(tpl).map(|(a, b)| a * b).sum::<f32>() / e).collect();
    let w = tpl.len() / 2;
    let mut out = Vec::new();
    for k in 0..c.len() {
        if c[k] > min && (k.saturating_sub(w)..(k + w).min(c.len())).all(|j| c[j] <= c[k]) {
            out.push((k, c[k]));
        }
    }
    out
}

/// `--audio-test [--delay MS] [--level L]`: measures the delay actually added. A child
/// process plays a noise burst every half second; its sound is delayed, the original held
/// at `level` (default 0.3, so it can be seen). The device's whole mix (what is heard) and
/// this process tree's capture are recorded, the bursts found by correlation, and the time
/// from each original to its delayed copy measured.
pub fn test(args: &[String]) -> std::result::Result<(), String> {
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<f64>().ok());
    let delay_ms = arg("--delay").unwrap_or(100.0);
    let level = arg("--level").unwrap_or(0.3) as f32;
    let bed = arg("--bed").unwrap_or(0.02).to_string();
    let restart = arg("--restart-at").map(|v| v.to_string());
    let master = arg("--master");
    let amp = (0.2 / master.unwrap_or(1.0)).to_string();
    let mut extra: Vec<String> = Vec::new();
    for k in ["--rate", "--master"] {
        if let Some(v) = arg(k) {
            extra.extend([k.to_string(), v.to_string()]);
        }
    }
    let e = |e: windows::core::Error| e.to_string();
    let exe = test_player()?;
    let mut child = std::process::Command::new(exe).args(["--tone", "--noise-every", "0.5", "--amp", &amp, "--start-after", "1.5", "--bed", &bed]).args(restart.iter().flat_map(|r| ["--restart-at".to_string(), r.clone()])).args(&extra).stdout(std::process::Stdio::null()).spawn().map_err(|e| e.to_string())?;
    std::thread::sleep(std::time::Duration::from_millis(500));
    DIAG_ON.store(true, Relaxed);
    *DIAG.lock().unwrap() = (Rec::new(), Rec::new());
    let ad = AudioDelay::start_at(child.id(), delay_ms, level);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let _com = Com::init();
    let res = (|| -> Result<(Vec<(&'static str, Rec)>, f64)> {
        unsafe {
            let mix: IAudioClient = default_device()?.Activate(CLSCTX_ALL, None)?;
            let fmt = Format::of(&mix)?;
            let (ch, fs) = (fmt.channels(), fmt.rate());
            mix.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, 10_000_000, 0, fmt.ptr(), None)?;
            let mc: IAudioCaptureClient = mix.GetService()?;
            let tree = process_loopback(std::process::id())?;
            tree.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, 10_000_000, 0, fmt.ptr(), None)?;
            let tc: IAudioCaptureClient = tree.GetService()?;
            mix.Start()?;
            tree.Start()?;
            let (mut rm, mut rt) = (Rec::default(), Rec::default());
            let t0 = now();
            while now() - t0 < 4.0 {
                rm.poll(&mc, ch, fs)?;
                rt.poll(&tc, ch, fs)?;
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
            let _ = mix.Stop();
            let _ = tree.Stop();
            Ok((vec![("device mix", rm), ("process tree", rt)], fs))
        }
    })();
    let st = ad.status.lock().unwrap().clone();
    drop(ad);
    let _ = child.kill();
    DIAG_ON.store(false, Relaxed);
    let (diag_cap, diag_tap) = std::mem::take(&mut *DIAG.lock().unwrap());
    let (caps, fs) = res.map_err(e)?;
    println!("requested {delay_ms:.1} ms, in effect {:.1} ms (device minimum {:.1} ms); held {} session(s); underruns {}, safety trips {}", st.delay_ms, st.min_ms, st.sessions, st.underruns, st.trips);
    let tpl = noise_burst(fs);
    // When each original and each copy shows up, by each capture's own timestamps.
    let split = (0.2 * (level + 1.0) / 2.0, 0.2 * level * 0.5);
    let onsets = |r: &Rec, copies: bool| -> Vec<f64> {
        let o = r.origin.unwrap_or(0.0);
        find(&r.x, &tpl, split.1).into_iter().filter(|p| (p.1 >= split.0) == copies).map(|p| o + p.0 as f64 / fs).collect()
    };
    let rel = |a: &[f64], b: &[f64]| -> String {
        let d: Vec<f64> = a.iter().filter_map(|x| b.iter().map(|y| y - x).filter(|d| d.abs() < 0.06).min_by(|p, q| p.abs().total_cmp(&q.abs()))).map(|d| d * 1e3).collect();
        if d.is_empty() {
            return "-".into();
        }
        let m = d.iter().sum::<f64>() / d.len() as f64;
        let (lo, hi) = d.iter().fold((f64::MAX, f64::MIN), |a, &v| (a.0.min(v), a.1.max(v)));
        format!("{m:+7.2} ms ({lo:+.2}..{hi:+.2}, {} pairs)", d.len())
    };
    let (mix, tree) = (&caps[0].1, &caps[1].1);
    let (o_cap, c_tap) = (onsets(&diag_cap, false), onsets(&diag_tap, true));
    let (o_mix, c_mix) = (onsets(mix, false), onsets(mix, true));
    let (o_tree, c_tree) = (onsets(tree, false), onsets(tree, true));
    let shift = |v: &[f64], by: f64| -> Vec<f64> { v.iter().map(|x| x + by).collect() };
    println!("player's sound, mix minus player capture:   {}", rel(&o_cap, &o_mix));
    println!("our sound, mix minus own capture:           {}", rel(&c_tap, &c_mix));
    println!("player's sound, tree minus player capture:  {}", rel(&o_cap, &o_tree));
    println!("our sound, tree minus own capture:          {}", rel(&c_tap, &c_tree));
    println!("own capture copy minus (original + delay):  {}", rel(&shift(&o_cap, st.delay_ms / 1e3), &c_tap));
    // packet grids, relative to the player capture's first packet, folded into one period
    let p0 = diag_cap.pk.first().map(|p| p.0).unwrap_or(0.0);
    let per = 0.01;
    for (name, r) in [("player capture", &diag_cap), ("own capture", &diag_tap), ("device mix", mix), ("process tree", tree)] {
        let ph: Vec<f64> = r.pk.iter().skip(5).map(|p| ((p.0 - p0) / per).rem_euclid(1.0) * per * 1e3).collect();
        let sizes: std::collections::BTreeSet<usize> = r.pk.iter().map(|p| p.1).collect();
        let lag: Vec<f64> = r.pk.iter().skip(5).map(|p| (p.2 - p.0) * 1e3).collect();
        let (plo, phi) = ph.iter().fold((f64::MAX, f64::MIN), |a, &v| (a.0.min(v), a.1.max(v)));
        let (llo, lhi) = lag.iter().fold((f64::MAX, f64::MIN), |a, &v| (a.0.min(v), a.1.max(v)));
        println!("{name:>16}: {} packets, sizes {sizes:?}, phase {plo:.3}..{phi:.3} ms, arrival {llo:.2}..{lhi:.2} ms after ts", r.pk.len());
    }
    // discontinuities in the player capture: (time, frames, gap from the previous packet's end)
    for w in diag_cap.pk.windows(2) {
        let gap = w[1].0 - (w[0].0 + w[0].1 as f64 / fs);
        if gap.abs() > 1e-4 {
            let ph = |t: f64| ((t - p0) / per).rem_euclid(1.0) * per * 1e3;
            println!("player capture gap at {:.4}: {:+.3} ms, frames {} -> {}, phase {:.3} -> {:.3} ms", w[1].0 - p0, gap * 1e3, w[0].1, w[1].1, ph(w[0].0), ph(w[1].0));
        }
    }
    // the first packets of the captures (peak; -1 = flagged silent)
    let first = |r: &Rec, n: usize| -> String { r.pk.iter().take(n).map(|p| if p.3 < 0.0 { "S".to_string() } else { format!("{:.0e}", p.3) }).collect::<Vec<_>>().join(" ") };
    println!("player capture first packets: {}", first(&diag_cap, 6));
    // where our first frame (the mark) showed up
    let mut at = None;
    let mut n0 = 0usize;
    for (i, p) in diag_tap.pk.iter().enumerate() {
        if p.3 > 0.0 {
            let start = ((p.0 - diag_tap.origin.unwrap_or(0.0)) * fs).round() as usize;
            let k = diag_tap.x[start..(start + p.1).min(diag_tap.x.len())].iter().position(|v| *v != 0.0);
            at = Some((i, k));
            break;
        }
        n0 += 1;
    }
    println!("own capture: mark in packet {:?} (after {n0} packets)", at);
    let err_steady = {
        let d: Vec<f64> = o_mix.iter().filter_map(|&o| c_mix.iter().find(|&&c| c > o && c - o < 0.45).map(|&c| (c - o) * 1e3 - st.delay_ms)).collect();
        let mut v = d.clone();
        v.sort_by(|a, b| a.total_cmp(b));
        v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
    };
    let ph_tap = diag_tap.pk.get(5).map(|p| ((p.0 - p0) / per).rem_euclid(1.0) * per * 1e3).unwrap_or(f64::NAN);
    let ph_tap = if ph_tap > 5.0 { ph_tap - 10.0 } else { ph_tap };
    println!("median error {err_steady:+.2} ms; own capture phase {ph_tap:+.3} ms; period part {:+.2} ms", err_steady + ph_tap);
    let per_pair: Vec<String> = o_cap.iter().filter_map(|&o| c_tap.iter().map(|c| c - o - st.delay_ms / 1e3).filter(|d| d.abs() < 0.06).min_by(|p, q| p.abs().total_cmp(&q.abs())).map(|d| format!("{:.2}@{:.2}", d * 1e3, o - p0))).collect();
    println!("own capture copy errors: {}", per_pair.join(" "));
    for (name, r) in &caps {
        let x = &r.x;
        if let Some(path) = std::env::var_os("EZSMOOTH_AUDIO_DUMP") {
            let bytes: Vec<u8> = x.iter().flat_map(|v| v.to_le_bytes()).collect();
            let _ = std::fs::write(format!("{}.{}", path.to_string_lossy(), name.replace(' ', "_")), bytes);
        }
        // the bursts play at amplitude 0.2: originals at 0.2 x level, copies at 0.2
        let peaks = find(x, &tpl, 0.2 * level * 0.5);
        let orig: Vec<usize> = peaks.iter().filter(|p| p.1 < 0.2 * (level + 1.0) / 2.0).map(|p| p.0).collect();
        let copy: Vec<usize> = peaks.iter().filter(|p| p.1 >= 0.2 * (level + 1.0) / 2.0).map(|p| p.0).collect();
        let d: Vec<f64> = orig.iter().filter_map(|&o| copy.iter().find(|&&c| c > o && ((c - o) as f64) < 0.45 * fs).map(|&c| (c - o) as f64 / fs * 1000.0)).collect();
        print!("{name:>12}: {} originals, {} copies", orig.len(), copy.len());
        if d.is_empty() {
            println!();
            continue;
        }
        let mean = d.iter().sum::<f64>() / d.len() as f64;
        let (lo, hi) = d.iter().fold((f64::MAX, f64::MIN), |a, &v| (a.0.min(v), a.1.max(v)));
        println!("; delay mean {mean:.2} ms (min {lo:.2}, max {hi:.2}); error {:+.2} ms", mean - st.delay_ms);
        if lo != hi {
            println!("{name:>12}: delays {}", d.iter().map(|v| format!("{v:.2}")).collect::<Vec<_>>().join(" "));
        }
    }
    for n in [&st.note, &st.timing] {
        if !n.is_empty() {
            println!("{n}");
        }
    }
    Ok(())
}

/// `--audio-clocks`: do different captures agree on when a sound happened? A child beeps;
/// its own capture, this process tree's capture and the device's mix are recorded at once,
/// and the beep onsets' timestamps compared.
pub fn clocks(_args: &[String]) -> std::result::Result<(), String> {
    let e = |e: windows::core::Error| e.to_string();
    let exe = test_player()?;
    let mut child = std::process::Command::new(exe).args(["--tone", "--beep-every", "0.25", "--amp", "0.02"]).stdout(std::process::Stdio::null()).spawn().map_err(|e| e.to_string())?;
    std::thread::sleep(std::time::Duration::from_millis(400));
    let _com = Com::init();
    let res = (|| -> std::result::Result<Vec<(String, Vec<f64>, Vec<(f64, f64)>)>, String> {
        unsafe {
            let dev: IAudioClient = default_device().map_err(e)?.Activate(CLSCTX_ALL, None).map_err(e)?;
            let fmt = Format::of(&dev).map_err(e)?;
            let (ch, fs) = (fmt.channels(), fmt.rate());
            let mut caps: Vec<(String, IAudioClient, IAudioCaptureClient, Vec<f32>, Option<f64>, Vec<(f64, f64)>)> = Vec::new();
            let a = process_loopback(child.id()).map_err(e)?;
            let b = process_loopback(std::process::id()).map_err(e)?;
            let c: IAudioClient = default_device().map_err(e)?.Activate(CLSCTX_ALL, None).map_err(e)?;
            for (name, cl, flags) in [("child", a, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM), ("tree", b, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM), ("device", c, AUDCLNT_STREAMFLAGS_LOOPBACK)] {
                cl.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, fmt.ptr(), None).map_err(e)?;
                let cc: IAudioCaptureClient = cl.GetService().map_err(e)?;
                caps.push((name.to_string(), cl, cc, Vec::new(), None, Vec::new()));
            }
            for c in &caps {
                c.1.Start().map_err(e)?;
            }
            let t0 = now();
            while now() - t0 < 2.5 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                for c in caps.iter_mut() {
                    while c.2.GetNextPacketSize().map_err(e)? > 0 {
                        let mut data = std::ptr::null_mut();
                        let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                        c.2.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc)).map_err(e)?;
                        let ts = qpc as f64 * 1e-7;
                        c.5.push((now(), ts));
                        // keep the timeline continuous by timestamp
                        let o = *c.4.get_or_insert(ts);
                        let at = ((ts - o) * fs).round() as usize;
                        if at > c.3.len() + (0.004 * fs) as usize {
                            let n = at - c.3.len();
                            c.3.extend(std::iter::repeat_n(0.0, n));
                        }
                        if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                            c.3.extend(std::iter::repeat_n(0.0, frames as usize));
                        } else {
                            let s = std::slice::from_raw_parts(data as *const f32, frames as usize * ch);
                            c.3.extend(s.iter().step_by(ch).copied());
                        }
                        c.2.ReleaseBuffer(frames).map_err(e)?;
                    }
                }
            }
            let mut out = Vec::new();
            for c in caps {
                let _ = c.1.Stop();
                // onsets: first sample over 0.1 x 0.02 after 20 ms below 1e-6
                let x = &c.3;
                let mut on = Vec::new();
                let mut quiet = 0usize;
                for (i, v) in x.iter().enumerate() {
                    if v.abs() < 1e-6 {
                        quiet += 1;
                    } else {
                        if v.abs() > 0.002 && quiet > (0.02 * fs) as usize {
                            on.push(c.4.unwrap_or(0.0) + i as f64 / fs);
                        }
                        if v.abs() > 0.002 {
                            quiet = 0;
                        }
                    }
                }
                out.push((c.0, on, c.5));
            }
            Ok(out)
        }
    })();
    let _ = child.kill();
    let r = res?;
    for (name, on, pk) in &r {
        let lag: Vec<f64> = pk.iter().map(|(arr, ts)| (arr - ts) * 1e3).collect();
        let (lo, hi) = lag.iter().fold((f64::MAX, f64::MIN), |a, &v| (a.0.min(v), a.1.max(v)));
        println!("{name:>6}: {} onsets; packets arrive {lo:.1}..{hi:.1} ms after their timestamp", on.len());
    }
    let base = &r[0].1;
    for (name, on, _) in &r[1..] {
        let d: Vec<String> = base.iter().filter_map(|b| on.iter().find(|o| (*o - b).abs() < 0.1).map(|o| format!("{:+.3}", (o - b) * 1e3))).collect();
        println!("{name} onset minus child onset (ms): {}", d.join(" "));
    }
    Ok(())
}
