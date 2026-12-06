//! The monitor a window is on: its DXGI output (for vblank timing), refresh rate and
//! colour mode, and a thread that signals every vertical blank.

use crate::gpu::{wstr, Gpu};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use windows::core::Interface;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::SetEvent;

/// Seconds on the QPC clock (the clock capture timestamps use).
pub fn now() -> f64 {
    let mut c = 0i64;
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
    }
    c as f64 / qpf()
}

pub fn qpf() -> f64 {
    static F: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f as f64
    })
}

pub struct Display {
    pub output: Option<IDXGIOutput>,
    pub monitor: HMONITOR,
    pub name: String,
    pub hdr: bool,
    pub bits: u32,
}

impl Display {
    /// The output showing `hwnd` (None if it hangs off another adapter).
    pub fn for_window(g: &Gpu, hwnd: HWND) -> Display {
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut d = Display { output: None, monitor, name: String::new(), hdr: false, bits: 8 };
        unsafe {
            let mut i = 0;
            while let Ok(o) = g.adapter.EnumOutputs(i) {
                i += 1;
                let Ok(desc) = o.GetDesc() else { continue };
                if desc.Monitor != monitor {
                    continue;
                }
                d.name = wstr(&desc.DeviceName);
                if let Ok(o6) = o.cast::<IDXGIOutput6>() {
                    if let Ok(d1) = o6.GetDesc1() {
                        d.hdr = d1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                        d.bits = d1.BitsPerColor;
                    }
                }
                d.output = Some(o);
                break;
            }
        }
        d
    }
}

/// Signals `event` right after every vertical blank of a monitor and keeps the time of
/// the last one and the measured refresh period.
pub struct VBlank {
    stop: Arc<AtomicBool>,
    last: Arc<AtomicI64>,
    period: Arc<AtomicU64>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl VBlank {
    pub fn start(output: Option<IDXGIOutput>, event: HANDLE) -> VBlank {
        let stop = Arc::new(AtomicBool::new(false));
        let last = Arc::new(AtomicI64::new(0));
        let period = Arc::new(AtomicU64::new((1.0f64 / 60.0).to_bits()));
        let (s, l, p) = (stop.clone(), last.clone(), period.clone());
        let ev = event.0 as isize;
        let thread = std::thread::Builder::new()
            .name("vblank".into())
            .spawn(move || {
                let mut deltas: Vec<f64> = Vec::with_capacity(64);
                let mut prev = 0.0;
                while !s.load(Ordering::Relaxed) {
                    // DwmFlush (next composition) if this adapter doesn't drive the monitor.
                    let ok = match &output {
                        Some(o) => unsafe { o.WaitForVBlank().is_ok() },
                        None => false,
                    };
                    if !ok {
                        unsafe {
                            let _ = DwmFlush();
                        }
                    }
                    let t = now();
                    if prev > 0.0 {
                        let d = t - prev;
                        if d > 0.002 && d < 0.05 {
                            if deltas.len() == 64 {
                                deltas.remove(0);
                            }
                            deltas.push(d);
                            let mut v = deltas.clone();
                            v.sort_by(|a, b| a.total_cmp(b));
                            p.store(v[v.len() / 2].to_bits(), Ordering::Relaxed);
                        }
                    }
                    prev = t;
                    l.store((t * 1e7) as i64, Ordering::Relaxed);
                    unsafe {
                        let _ = SetEvent(HANDLE(ev as _));
                    }
                }
            })
            .unwrap();
        VBlank { stop, last, period, thread: Some(thread) }
    }

    /// Time of the last vertical blank (QPC seconds).
    pub fn last(&self) -> f64 {
        self.last.load(Ordering::Relaxed) as f64 * 1e-7
    }

    /// Measured refresh period (seconds).
    pub fn period(&self) -> f64 {
        f64::from_bits(self.period.load(Ordering::Relaxed))
    }
}

impl Drop for VBlank {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
