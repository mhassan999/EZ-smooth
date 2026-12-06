//! `--test-player`: a stand-in video player for end-to-end checks. It shows the synthetic
//! video of testplayer.hlsl at an exact rate (default 23.976 fps) with a shot change every
//! `--cut-every` frames, presenting each frame once right after the refresh it is due at,
//! as players do. Frame N is a pure function of N, so recordings can be checked exactly.
//! `--sound A` also plays quiet noise bursts (peak A) twice a second, for the sound sync.

use crate::display::{now, Display};
use crate::gpu::Gpu;
use crate::selftest::{err, R};
use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

#[repr(C)]
#[derive(Clone, Copy)]
struct P {
    w: u32,
    h: u32,
    n: u32,
    scene: u32,
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run(args: &[String]) -> R<()> {
    let mut fps = 24000.0 / 1001.0;
    let mut cut_every = 48u32;
    let (mut w, mut h) = (1280u32, 720u32);
    let mut fullscreen = false;
    let mut i = 0;
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--fullscreen" => {
                fullscreen = true;
                i += 1;
                continue;
            }
            "--fps" => fps = v.parse().map_err(err)?,
            "--sound" => {
                let amp: f64 = v.parse().map_err(err)?;
                let a = vec!["--noise-every".to_string(), "0.5".into(), "--amp".into(), amp.to_string(), "--bed".into(), (amp / 10.0).to_string()];
                std::thread::spawn(move || crate::audio::tone(&a));
            }
            "--cut-every" => cut_every = v.parse().map_err(err)?,
            "--size" => {
                let (a, b) = v.split_once('x').ok_or("--size WxH")?;
                (w, h) = (a.parse().map_err(err)?, b.parse().map_err(err)?);
            }
            other => return Err(format!("unknown option {other}")),
        }
        i += 2;
    }
    let g = Gpu::new(None).map_err(err)?;
    unsafe {
        let inst = GetModuleHandleW(None).map_err(err)?;
        let class = w!("EZ-smoothTestPlayer");
        RegisterClassExW(&WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(proc),
            hInstance: inst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        // Windowed at (120, 120), or borderless over the whole primary monitor like a
        // full-screen player. Topmost, so screen recordings of the check always see it.
        let (style, x, y, ww, wh) = if fullscreen {
            use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
            let mon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let r = mi.rcMonitor;
            (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
            (WS_POPUP | WS_VISIBLE, r.left, r.top, w as i32, h as i32)
        } else {
            let mut rc = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            let _ = AdjustWindowRectEx(&mut rc, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0));
            (WS_OVERLAPPEDWINDOW & !WS_THICKFRAME & !WS_MAXIMIZEBOX | WS_VISIBLE, 120, 120, rc.right - rc.left, rc.bottom - rc.top)
        };
        let hwnd = CreateWindowExW(WS_EX_TOPMOST, class, w!("EZ-smooth test player"), style, x, y, ww, wh, None, None, Some(inst.into()), None).map_err(err)?;
        let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(err)?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swap = factory.CreateSwapChainForHwnd(&g.dev, hwnd, &desc, None, None).map_err(err)?;
        let vs = g.vertex_shader("vs_test").map_err(err)?;
        let ps = g.pixel_shader("ps_test").map_err(err)?;
        let display = Display::for_window(&g, hwnd);
        let mut origin = POINT::default();
        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin);
        println!("test player: {w}x{h} at {fps:.3} fps, shot change every {cut_every} frames, client at {},{}", origin.x, origin.y);
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let start = now() + 0.2;
        let mut n = 0u32;
        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(());
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            match &display.output {
                Some(o) => {
                    let _ = o.WaitForVBlank();
                }
                None => std::thread::sleep(std::time::Duration::from_millis(2)),
            }
            let due = start + n as f64 / fps;
            if now() < due {
                continue;
            }
            // skip ahead if we fell behind (as a player drops frames)
            while now() > start + (n + 1) as f64 / fps {
                n += 1;
            }
            let cb = g.constants(&P { w, h, n, scene: n / cut_every.max(1) }).map_err(err)?;
            let bb: ID3D11Texture2D = swap.GetBuffer(0).map_err(err)?;
            let rtv = g.rtv(&bb).map_err(err)?;
            let ctx = &g.ctx;
            ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: w as f32, Height: h as f32, MaxDepth: 1.0, ..Default::default() }]));
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&vs, None);
            ctx.PSSetShader(&ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(cb)]));
            ctx.Draw(3, 0);
            ctx.OMSetRenderTargets(None, None);
            let _ = swap.Present(0, DXGI_PRESENT(0));
            n += 1;
        }
    }
}
