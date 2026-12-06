//! EZ-smooth: live, cut-aware 2x frame generation over any video player window.
//!
//! With no arguments it opens the window (ui.rs). The arguments below are tools for
//! checking and diagnosing; their output goes to the console they are started from.

#![windows_subsystem = "windows"]

mod audio;
mod capture;
mod clock;
mod detect;
mod display;
mod engine;
mod gfx;
mod gpu;
mod icon;
mod present;
mod rife;
mod selftest;
mod testplayer;
mod ui;
mod update;

use engine::{Cmd, Engine, Flow, Settings};
use selftest::{err, R};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, IsWindowVisible};

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        ui::run();
        return;
    }
    // A tool: print to the console it was started from (unless its output is redirected).
    unsafe {
        use windows::Win32::System::Console::{AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE};
        if GetStdHandle(STD_OUTPUT_HANDLE).map_or(true, |h| h.is_invalid() || h.0.is_null()) {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
    let result = match args.first().map(|s| s.as_str()) {
        Some("--version") => {
            println!("EZ-smooth {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--licenses") => {
            println!("EZ-smooth {} carries the following, under their own licenses.
", env!("CARGO_PKG_VERSION"));
            println!("RIFE v4.6 flow network (weights from rife-ncnn-vulkan; RIFE by hzwer et al.):

{}", include_str!("../assets/rife-v4.6/LICENSE-rife-ncnn-vulkan.txt"));
            println!("
Geist and Geist Mono (Vercel):

{}", include_str!("../assets/fonts/OFL-Geist.txt"));
            println!("
Plus Jakarta Sans (Tokotype):

{}", include_str!("../assets/fonts/OFL-PlusJakartaSans.txt"));
            Ok(())
        }
        Some("--adapters") => {
            for (name, info) in gpu::adapter_details() {
                println!("{name}  ({info})");
            }
            Ok(())
        }
        Some("--rife") => selftest::rife(&args[1..]),
        Some("--attach") => attach(&args[1..]),
        Some("--test-player") => testplayer::run(&args[1..]),
        Some("--present-probe") => present::probe(&args[1..]),
        Some("--tone") => audio::tone(&args[1..]),
        Some("--audio-probe") => audio::probe(&args[1..]),
        Some("--audio-sessions") => audio::sessions(),
        Some("--check-update") => update::latest().map(|r| {
            println!("latest on GitHub: {} ({}){}", r.version, r.name, if update::newer(&r.version) { ", newer than this one" } else { "" });
        }),
        Some("--audio-test") => audio::test(&args[1..]),
        Some("--audio-guard") => audio::guard(&args[1..]),
        Some("--audio-clocks") => audio::clocks(&args[1..]),
        _ => Err("usage: EZ-smooth [--version | --licenses | --adapters | --rife ... | --attach <title> | --test-player | --audio-test | --audio-sessions]  (no arguments: the window)".to_string()),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// Top-level visible windows whose title contains `text` (case-insensitive).
fn find_windows(text: &str) -> Vec<(HWND, String)> {
    struct Ctx {
        want: String,
        found: Vec<(HWND, String)>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> windows::core::BOOL {
        let ctx = &mut *(lp.0 as *mut Ctx);
        if IsWindowVisible(hwnd).as_bool() {
            let title = engine::window_title(hwnd);
            if title.to_lowercase().contains(&ctx.want) {
                ctx.found.push((hwnd, title));
            }
        }
        true.into()
    }
    let mut ctx = Ctx { want: text.to_lowercase(), found: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.found
}

/// `--attach <title> [--seconds N] [--flow auto|full|half] [--lookahead MS] [--sound on|off]
/// [--sound-offset MS]`: runs the engine on a window without the interface, printing its
/// status every second.
fn attach(args: &[String]) -> R<()> {
    let title = args.first().ok_or("usage: --attach <window title text> [--seconds N] [--flow auto|full|half] [--lookahead MS] [--sound on|off] [--sound-offset MS]")?;
    let mut settings = Settings::default();
    let mut seconds = f64::INFINITY;
    let mut i = 1;
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--seconds" => seconds = v.parse().map_err(err)?,
            "--lookahead" => settings.lookahead_ms = v.parse().map_err(err)?,
            "--sound" => settings.sound = v != "off",
            "--sound-offset" => settings.sound_offset_ms = v.parse().map_err(err)?,
            "--flow" => {
                settings.flow = match v.as_str() {
                    "full" => Flow::Full,
                    "half" => Flow::Half,
                    _ => Flow::Auto,
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
        i += 2;
    }
    let found = find_windows(title);
    let (hwnd, name) = found.into_iter().find(|(_, t)| !t.starts_with("EZ-smooth output")).ok_or(format!("no visible window titled like \"{title}\""))?;
    println!("attaching to \"{name}\"");
    let engine = Engine::spawn(settings);
    engine.send(Cmd::Start(hwnd.0 as isize));
    let start = std::time::Instant::now();
    let mut seen_running = false;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(1000));
        let s = engine.status();
        if s.running {
            seen_running = true;
        }
        println!(
            "{} {}x{}{} | source {:.3} fps -> output {:.0} fps | refresh {:.1} Hz | RIFE {:.1} ms | made {} cut {} unsure {} late {} | off-slot {} unseen {} | picture +{:.1} ms | sound {:?}: {}{}",
            if s.visible { "showing" } else { "hidden " },
            s.size.0,
            s.size.1,
            if s.half { " (half-res flow)" } else { "" },
            s.src_fps,
            s.out_fps,
            s.refresh_hz,
            s.rife_ms,
            s.made,
            s.cuts,
            s.unsure,
            s.late,
            s.slips,
            s.dropped,
            s.delay_ms,
            s.sound,
            s.sound_text,
            if s.note.is_empty() { String::new() } else { format!(" | {}", s.note) }
        );
        if (seen_running && !s.running) || start.elapsed().as_secs_f64() > seconds {
            break;
        }
        if !seen_running && start.elapsed().as_secs_f64() > 5.0 {
            return Err(format!("engine didn't start: {}", s.note));
        }
    }
    engine.send(Cmd::Stop);
    Ok(())
}
