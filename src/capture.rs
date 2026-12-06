//! Window capture with Windows.Graphics.Capture: every frame the target window presents,
//! with the compositor's timestamp, as a texture on our device. No cursor (the real one is
//! drawn on top of everything anyway) and no yellow capture border.

use crate::gpu::Gpu;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use windows::core::{Interface, Result};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::SetEvent;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

const BUFFERS: i32 = 4;

pub struct Frame {
    pub tex: ID3D11Texture2D,
    /// compositor time of the frame (QPC seconds)
    pub time: f64,
    /// window content size (the texture can be larger)
    pub size: (u32, u32),
    _frame: Direct3D11CaptureFrame,
}

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    device: IDirect3DDevice,
    queue: Arc<Mutex<VecDeque<Frame>>>,
    token: i64,
    pub pool_size: (u32, u32),
}

/// Asks once for borderless capture (Windows 11; granted without a prompt to desktop apps).
fn request_borderless() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Ok(op) = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless) {
            let _ = op.join();
        }
    });
}

pub fn supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

impl Capture {
    /// Starts capturing `hwnd`; `event` is set whenever frames arrive.
    pub fn new(g: &Gpu, hwnd: HWND, event: HANDLE) -> Result<Capture> {
        request_borderless();
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd)? };
        let dxgi: IDXGIDevice = g.dev.cast()?;
        let device: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?;
        let size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&device, DirectXPixelFormat::B8G8R8A8UIntNormalized, BUFFERS, size)?;
        let queue: Arc<Mutex<VecDeque<Frame>>> = Arc::new(Mutex::new(VecDeque::new()));
        let q = queue.clone();
        let ev = event.0 as isize;
        let token = pool.FrameArrived(&TypedEventHandler::new(move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
            if let Some(pool) = pool.as_ref() {
                while let Ok(frame) = pool.TryGetNextFrame() {
                    let time = frame.SystemRelativeTime()?.Duration as f64 * 1e-7;
                    let tex: ID3D11Texture2D = unsafe { frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
                    let cs = frame.ContentSize()?;
                    let mut q = q.lock().unwrap();
                    q.push_back(Frame { tex, time, size: (cs.Width.max(0) as u32, cs.Height.max(0) as u32), _frame: frame });
                    // The engine takes frames within a refresh; if it ever falls behind,
                    // keep the newest so the pool never runs dry.
                    while q.len() > (BUFFERS as usize - 2) {
                        q.pop_front();
                    }
                }
                unsafe {
                    let _ = SetEvent(HANDLE(ev as _));
                }
            }
            Ok(())
        }))?;
        let session = pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        // Windows 11 24H2+: don't let the capture rate be throttled.
        let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
        session.StartCapture()?;
        Ok(Capture { pool, session, device, queue, token, pool_size: (size.Width as u32, size.Height as u32) })
    }

    /// Frames that arrived since the last call, oldest first.
    pub fn take(&self) -> Vec<Frame> {
        self.queue.lock().unwrap().drain(..).collect()
    }

    /// Resizes the frame buffers (after the window changed size).
    pub fn resize(&mut self, w: u32, h: u32) -> Result<()> {
        self.queue.lock().unwrap().clear();
        self.pool.Recreate(&self.device, DirectXPixelFormat::B8G8R8A8UIntNormalized, BUFFERS, SizeInt32 { Width: w as i32, Height: h as i32 })?;
        self.pool_size = (w, h);
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.token);
        self.queue.lock().unwrap().clear();
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
