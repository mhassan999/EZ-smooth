//! The output window and timed presentation.
//!
//! The window is borderless, topmost, click-through and never activated, and sits exactly
//! over the player's client area. Frames reach it through the Composition Swapchain API:
//! each frame is queued ahead of time with the moment it must appear, and the compositor
//! shows it at that refresh. So pacing doesn't hinge on waking up at every vblank, and a
//! busy CPU or GPU can't make a frame miss its refresh. Present statistics report when each
//! frame actually reached the screen. Frames are copied 1:1 (no scaling, no colour
//! conversion), so real frames keep exactly the player's pixels.

use crate::display::{now, qpf};
use crate::gpu::Gpu;
use std::collections::VecDeque;
use windows::core::{w, Interface, Result};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::CompositionSwapchain::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const COMPOSITIONOBJECT_ALL_ACCESS: u32 = 3;
const MAX_BUFFERS: usize = 32;
/// Frames queued and not yet reported on, at most (about 5 s at 48 fps).
const MAX_WAITING: usize = 240;

struct Slot {
    tex: ID3D11Texture2D,
    buf: IPresentationBuffer,
}

struct Sent {
    id: u64,
    tag: u64,
    target: f64,
}

/// A small picture over the frames (the frame-rate counter), in a layer of its own: the
/// frames themselves are never drawn on.
struct Label {
    visual: IDCompositionVisual,
    surface: IDCompositionSurface,
    size: (u32, u32),
}

/// A queued frame that reached the screen (or was replaced before it could).
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub tag: u64,
    /// when it was meant to appear (QPC seconds)
    pub target: f64,
    /// the refresh it appeared at (QPC seconds); None if it never did
    pub at: Option<f64>,
}

pub struct Presenter {
    pub hwnd: HWND,
    pub size: (u32, u32),
    pub visible: bool,
    pos: (i32, i32),
    dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    label: Option<Label>,
    handle: HANDLE,
    manager: IPresentationManager,
    surface: IPresentationSurface,
    slots: Vec<Slot>,
    /// set when statistics are waiting to be read
    pub stats_event: HANDLE,
    /// the compositor's refresh period (seconds; 0 until the first statistics)
    pub period: f64,
    sent: VecDeque<Sent>,
    /// raw statistics log (probe)
    pub log: Vec<String>,
    topmost: bool,
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

impl Presenter {
    /// The window plus `buffers` frame buffers of `w`x`h`.
    pub fn new(g: &Gpu, w: u32, h: u32, buffers: usize) -> Result<Presenter> {
        unsafe {
            let factory: IPresentationFactory = CreatePresentationFactory(&g.dev)?;
            if factory.IsPresentationSupported() == 0 {
                return Err(windows::core::Error::new(E_NOTIMPL, "timed presentation (Composition Swapchain) isn't supported by this GPU driver"));
            }
            let manager = factory.CreatePresentationManager()?;
            let handle = DCompositionCreateSurfaceHandle(COMPOSITIONOBJECT_ALL_ACCESS, None)?;
            let surface = manager.CreatePresentationSurface(handle)?;

            let inst = GetModuleHandleW(None)?;
            let class = w!("EZ-smoothOutput");
            RegisterClassExW(&WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(proc),
                hInstance: inst.into(),
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                class,
                w!("EZ-smooth output"),
                WS_POPUP,
                0,
                0,
                w as i32,
                h as i32,
                None,
                None,
                Some(inst.into()),
                None,
            )?;
            // A layered window needs its attributes set to be shown; fully opaque.
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
            let dxgi: IDXGIDevice = g.dev.cast()?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            let content = dcomp.CreateSurfaceFromHandle(handle)?;
            visual.SetContent(&content)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;

            surface.SetAlphaMode(DXGI_ALPHA_MODE_IGNORE)?;
            surface.SetColorSpace(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
            surface.SetSourceRect(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 })?;
            manager.EnablePresentStatisticsKind(PresentStatisticsKind_PresentStatus, 1)?;
            manager.EnablePresentStatisticsKind(PresentStatisticsKind_CompositionFrame, 1)?;
            manager.EnablePresentStatisticsKind(PresentStatisticsKind_IndependentFlipFrame, 1)?;
            let stats_event = manager.GetPresentStatisticsAvailableEvent()?;

            let mut p = Presenter {
                hwnd,
                size: (w, h),
                visible: false,
                pos: (i32::MIN, i32::MIN),
                dcomp,
                _target: target,
                visual,
                label: None,
                handle,
                manager,
                surface,
                stats_event,
                period: 0.0,
                sent: VecDeque::new(),
                log: Vec::new(),
                slots: Vec::new(),
                topmost: false,
            };
            for _ in 0..buffers {
                p.add_buffer(g)?;
            }
            Ok(p)
        }
    }

    /// Shows `img` (premultiplied BGRA, w x h) at (x, y) over the frames; None takes it away.
    pub fn label(&mut self, g: &Gpu, img: Option<(&[u8], u32, u32)>, x: f32, y: f32) -> Result<()> {
        unsafe {
            let Some((px, w, h)) = img else {
                if let Some(l) = self.label.take() {
                    self.visual.RemoveVisual(&l.visual)?;
                    self.dcomp.Commit()?;
                }
                return Ok(());
            };
            if self.label.as_ref().is_some_and(|l| l.size != (w, h)) {
                let l = self.label.take().unwrap();
                self.visual.RemoveVisual(&l.visual)?;
            }
            if self.label.is_none() {
                let visual = self.dcomp.CreateVisual()?;
                let surface = self.dcomp.CreateSurface(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_ALPHA_MODE_PREMULTIPLIED)?;
                visual.SetContent(&surface)?;
                self.visual.AddVisual(&visual, true, None::<&IDCompositionVisual>)?;
                self.label = Some(Label { visual, surface, size: (w, h) });
            }
            let l = self.label.as_ref().unwrap();
            l.visual.SetOffsetX2(x)?;
            l.visual.SetOffsetY2(y)?;
            let mut off = POINT::default();
            let tex: ID3D11Texture2D = l.surface.BeginDraw(None, &mut off)?;
            let bx = D3D11_BOX { left: off.x as u32, top: off.y as u32, front: 0, right: off.x as u32 + w, bottom: off.y as u32 + h, back: 1 };
            g.ctx.UpdateSubresource(&tex, 0, Some(&bx), px.as_ptr() as _, w * 4, 0);
            l.surface.EndDraw()?;
            self.dcomp.Commit()?;
        }
        Ok(())
    }

    fn add_buffer(&mut self, g: &Gpu) -> Result<()> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.size.0,
            Height: self.size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_DISPLAYABLE.0) as u32,
        };
        unsafe {
            let mut tex = None;
            g.dev.CreateTexture2D(&desc, None, Some(&mut tex))?;
            let tex = tex.unwrap();
            let buf = self.manager.AddBufferFromResource(&tex)?;
            self.slots.push(Slot { tex, buf });
        }
        Ok(())
    }

    /// Keeps the window over the player's client area (screen pixels) and directly above
    /// the player in the stacking order, so windows in front of the player stay in front
    /// of both, and the output doesn't depend on which window has focus.
    pub fn follow(&mut self, player: HWND, x: i32, y: i32) {
        unsafe {
            let topmost = (GetWindowLongW(player, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0) != 0;
            let above = GetWindow(player, GW_HWNDPREV).unwrap_or_default();
            if above == self.hwnd && topmost == self.topmost && (x, y) == self.pos {
                return;
            }
            if topmost != self.topmost {
                let _ = SetWindowPos(self.hwnd, Some(if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST }), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE);
                self.topmost = topmost;
            }
            let above = GetWindow(player, GW_HWNDPREV).unwrap_or_default();
            if above == self.hwnd {
                let _ = SetWindowPos(self.hwnd, None, x, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER);
            } else {
                // insert below the window that is above the player, i.e. right above it
                let after = if above.is_invalid() { HWND_TOP } else { above };
                let _ = SetWindowPos(self.hwnd, Some(after), x, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
            }
            self.pos = (x, y);
        }
    }

    /// Moves the window to (x, y) on top of everything (the probe).
    pub fn place(&mut self, x: i32, y: i32) {
        if (x, y) != self.pos {
            unsafe {
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE);
            }
            self.pos = (x, y);
            self.topmost = true;
        }
    }

    pub fn show(&mut self, on: bool) {
        if on != self.visible {
            unsafe {
                if on {
                    let _ = SetWindowPos(self.hwnd, None, self.pos.0, self.pos.1, self.size.0 as i32, self.size.1 as i32, SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW);
                } else {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            self.visible = on;
        }
    }

    /// Frames queued and not yet on screen or retired.
    pub fn queued(&self) -> usize {
        self.sent.len()
    }

    /// Whether a buffer is free to take the next frame.
    pub fn free(&self) -> Option<usize> {
        self.slots.iter().position(|s| unsafe { s.buf.IsAvailable() }.is_ok_and(|a| a != 0))
    }

    /// Copies `src` (same size, BGRA8) into a free buffer and queues it to appear at the
    /// first refresh at or after `target` (QPC seconds). False if no buffer is free.
    pub fn queue(&mut self, g: &Gpu, src: &ID3D11Texture2D, target: f64, tag: u64) -> Result<bool> {
        let i = match self.free() {
            Some(i) => i,
            // A fast source with a long look-ahead keeps many frames queued: add buffers.
            None if self.slots.len() < MAX_BUFFERS => {
                self.add_buffer(g)?;
                self.slots.len() - 1
            }
            None => return Ok(false),
        };
        unsafe {
            let s = &self.slots[i];
            g.ctx.CopyResource(&s.tex, src);
            self.surface.SetBuffer(&s.buf)?;
            self.surface.SetTag(tag as usize);
            // On the QPC clock, in QPC ticks, like the composition statistics. (Despite the
            // type's name, interrupt time is taken as long past: measured.)
            self.manager.SetTargetTime(SystemInterruptTime { value: (target * qpf()).max(0.0) as u64 })?;
            let id = self.manager.GetNextPresentId();
            self.manager.Present()?;
            self.sent.push_back(Sent { id, tag, target });
            // Nothing comes back for frames the compositor never draws (the player is
            // covered by another window): forget the oldest rather than keep a list that
            // only grows. Normally a handful are waiting.
            while self.sent.len() > MAX_WAITING {
                self.sent.pop_front();
            }
        }
        Ok(true)
    }

    /// Withdraws every frame not yet shown.
    pub fn cancel(&mut self) {
        if let Some(first) = self.sent.front() {
            unsafe {
                let _ = self.manager.CancelPresentsFrom(first.id);
            }
        }
    }

    /// What happened to queued frames since the last call, in queue order.
    pub fn feedback(&mut self) -> Vec<Shown> {
        let mut out = Vec::new();
        let dump = std::env::var_os("EZSMOOTH_PROBE_DUMP").is_some();
        loop {
            let Ok(st) = (unsafe { self.manager.GetNextPresentStatistics() }) else { break };
            let id = unsafe { st.GetPresentId() };
            let kind = unsafe { st.GetKind() };
            // When the frame went up: an independent flip (hardware plane) reports it
            // directly; a composed frame goes up with its composition frame. A frame on a
            // plane is also composed into the desktop image a refresh later; by then its
            // entry is gone, so that report is ignored.
            let mut at = None;
            let mut gone = false;
            unsafe {
                if kind == PresentStatisticsKind_IndependentFlipFrame {
                    if let Ok(s) = st.cast::<IIndependentFlipFramePresentStatistics>() {
                        at = Some(s.GetDisplayedTime().value as f64 / qpf());
                    }
                } else if kind == PresentStatisticsKind_CompositionFrame {
                    if let Ok(s) = st.cast::<ICompositionFramePresentStatistics>() {
                        let mut fs = COMPOSITION_FRAME_STATS::default();
                        if DCompositionGetStatistics(s.GetCompositionFrameId(), &mut fs, 0, None, None).is_ok() && fs.targetTime > 0 {
                            if fs.framePeriod > 0 {
                                self.period = fs.framePeriod as f64 / qpf();
                            }
                            at = Some(fs.targetTime as f64 / qpf());
                        }
                    }
                } else if let Ok(s) = st.cast::<IPresentStatusPresentStatistics>() {
                    gone = s.GetPresentStatus() != PresentStatus_Queued;
                }
            }
            if dump {
                let tgt = self.sent.iter().find(|s| s.id == id).map_or(0.0, |s| s.target);
                self.log.push(format!("present {id} kind {} target {tgt:.6} at {at:?} gone {gone} now {:.6}", kind.0, now()));
            }
            let Some(pos) = self.sent.iter().position(|s| s.id == id) else { continue };
            if at.is_none() && !gone {
                continue;
            }
            // Frames queued before this one that never reported were replaced unseen.
            for _ in 0..pos {
                let s = self.sent.pop_front().unwrap();
                out.push(Shown { tag: s.tag, target: s.target, at: None });
            }
            let s = self.sent.pop_front().unwrap();
            out.push(Shown { tag: s.tag, target: s.target, at });
        }
        out
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        self.cancel();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// `--present-probe`: shows 2 s of coloured frames at 47.952 fps with timed presents and
/// prints when each reached the screen relative to its target.
pub fn probe(args: &[String]) -> std::result::Result<(), String> {
    if args.iter().any(|a| a == "--phase") {
        return probe_phase();
    }
    let fps: f64 = args.iter().position(|a| a == "--fps").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(48000.0 / 1001.0);
    let lead: f64 = args.iter().position(|a| a == "--lead").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(0.1);
    let e = |e: windows::core::Error| e.to_string();
    let g = Gpu::new(None).map_err(e)?;
    let (w, h) = (480u32, 270u32);
    let mut p = Presenter::new(&g, w, h, 10).map_err(e)?;
    p.place(300, 300);
    p.show(true);
    let colours: Vec<ID3D11Texture2D> = (0..6)
        .map(|i| {
            let c = [[40u8, 40, 220, 255], [40, 220, 40, 255], [220, 40, 40, 255], [220, 220, 40, 255], [220, 40, 220, 255], [40, 220, 220, 255]][i];
            let data: Vec<u8> = (0..w * h).flat_map(|_| c).collect();
            g.texture(w, h, Some(&data))
        })
        .collect::<Result<_>>()
        .map_err(e)?;
    let n = (fps * 2.0) as u64;
    let start = now() + 0.05;
    let mut next = 0u64;
    let mut results = Vec::new();
    let t0 = now();
    while (results.len() as u64) < n && now() - t0 < 5.0 {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // keep frames queued up to `lead` seconds ahead
        while next < n {
            let target = start + next as f64 / fps;
            if target > now() + lead {
                break;
            }
            if !p.queue(&g, &colours[(next % 6) as usize], target, next).map_err(e)? {
                break;
            }
            next += 1;
        }
        unsafe {
            g.ctx.Flush();
            windows::Win32::System::Threading::WaitForSingleObject(p.stats_event, 2);
        }
        results.extend(p.feedback());
    }
    let period = if p.period > 0.0 { p.period } else { 1.0 / 60.0 };
    let mut late: Vec<f64> = Vec::new();
    let mut missing = 0;
    let mut holds = std::collections::BTreeMap::new();
    let mut prev: Option<f64> = None;
    for r in &results {
        match r.at {
            Some(at) => {
                late.push((at - r.target) * 1000.0);
                if let Some(p0) = prev {
                    *holds.entry(((at - p0) / period).round() as i64).or_insert(0) += 1;
                }
                prev = Some(at);
            }
            None => missing += 1,
        }
    }
    if std::env::var_os("EZSMOOTH_PROBE_DUMP").is_some() {
        let v0 = results.iter().find_map(|r| r.at).unwrap_or(0.0);
        for r in &results {
            if let Some(at) = r.at {
                let ph = ((r.target - v0) / period).rem_euclid(1.0);
                println!("tag {:3} target phase {:.2}  shown-target {:+.2} refreshes", r.tag, ph, (at - r.target) / period);
            }
        }
    }
    for l in p.log.iter().take(60) {
        println!("{l}");
    }
    late.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |q: f64| late.get(((late.len() as f64 - 1.0) * q) as usize).copied().unwrap_or(f64::NAN);
    println!("{} frames at {fps:.3} fps, refresh {:.2} Hz, queued up to {:.0} ms ahead", results.len(), 1.0 / period, lead * 1000.0);
    println!("shown - target (ms): min {:.2}  p50 {:.2}  p99 {:.2}  max {:.2}  (one refresh = {:.2})", pct(0.0), pct(0.5), pct(0.99), pct(1.0), period * 1000.0);
    println!("never shown: {missing}");
    println!("refreshes between frames: {holds:?}");
    Ok(())
}

/// `--present-probe --phase`: which refresh does a target time `delta` refreshes after a
/// refresh land on?
fn probe_phase() -> std::result::Result<(), String> {
    let e = |e: windows::core::Error| e.to_string();
    let g = Gpu::new(None).map_err(e)?;
    let (w, h) = (320u32, 180u32);
    let mut p = Presenter::new(&g, w, h, 10).map_err(e)?;
    p.place(300, 300);
    p.show(true);
    let texs: Vec<ID3D11Texture2D> = (0..2)
        .map(|i| {
            let c = if i == 0 { [40u8, 40, 200, 255] } else { [200, 200, 40, 255] };
            let data: Vec<u8> = (0..w * h).flat_map(|_| c).collect();
            g.texture(w, h, Some(&data))
        })
        .collect::<Result<_>>()
        .map_err(e)?;
    let pump = || unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    };
    // learn the refresh grid
    let mut grid: Option<f64> = None;
    let mut tag = 0u64;
    let t0 = now();
    while grid.is_none() && now() - t0 < 2.0 {
        pump();
        if p.queued() < 2 {
            p.queue(&g, &texs[(tag % 2) as usize], now() + 0.03, tag).map_err(e)?;
            tag += 1;
        }
        unsafe {
            g.ctx.Flush();
            windows::Win32::System::Threading::WaitForSingleObject(p.stats_event, 5);
        }
        for s in p.feedback() {
            if let Some(at) = s.at {
                if p.period > 0.0 {
                    grid = Some(at);
                }
            }
        }
    }
    let (v0, per) = (grid.ok_or("no statistics")?, p.period);
    println!("grid: refresh at {v0:.6}, period {:.4} ms", per * 1000.0);
    // targets at V + k*6 refreshes + delta, delta in -1.0 ..= 1.0 refreshes
    let deltas: Vec<f64> = (-10..=10).map(|i| i as f64 / 10.0).collect();
    let reps = 6;
    let mut plan = Vec::new();
    let base = ((now() + 0.1 - v0) / per).ceil();
    for r in 0..reps {
        for (di, d) in deltas.iter().enumerate() {
            let k = base + ((r * deltas.len() + di) * 6) as f64;
            plan.push((v0 + k * per, *d));
        }
    }
    let mut res: Vec<Vec<i64>> = vec![Vec::new(); deltas.len()];
    let mut next = 0;
    let mut tags = std::collections::HashMap::new();
    let t1 = now();
    while (next < plan.len() || p.queued() > 0) && now() - t1 < 20.0 {
        pump();
        while next < plan.len() && plan[next].0 < now() + 0.06 {
            let (v, d) = plan[next];
            if !p.queue(&g, &texs[next % 2], v + d * per, 1000 + next as u64).map_err(e)? {
                break;
            }
            tags.insert(1000 + next as u64, (v, d));
            next += 1;
        }
        unsafe {
            g.ctx.Flush();
            windows::Win32::System::Threading::WaitForSingleObject(p.stats_event, 3);
        }
        for s in p.feedback() {
            if let (Some(at), Some(&(v, d))) = (s.at, tags.get(&s.tag)) {
                let di = deltas.iter().position(|x| *x == d).unwrap();
                res[di].push(((at - v) / per).round() as i64);
            }
        }
    }
    println!("target = refresh V + delta; shown at V + n refreshes:");
    for (di, d) in deltas.iter().enumerate() {
        let mut c = std::collections::BTreeMap::new();
        for n in &res[di] {
            *c.entry(*n).or_insert(0) += 1;
        }
        println!("  delta {d:+.1}: {c:?}");
    }
    Ok(())
}
