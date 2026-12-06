//! Direct3D 11 device and small helpers: buffers, textures, the shaders (compiled at build
//! time and embedded), and GPU timing.

use windows::core::{Interface, Result};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub struct Gpu {
    pub dev: ID3D11Device5,
    pub ctx: ID3D11DeviceContext4,
    pub adapter: IDXGIAdapter1,
    pub name: String,
}

/// A GPU buffer with its views.
pub struct Buf {
    pub buf: ID3D11Buffer,
    pub srv: Option<ID3D11ShaderResourceView>,
    pub uav: Option<ID3D11UnorderedAccessView>,
    pub bytes: u32,
}

/// The graphics cards, fastest first, each named once (a card can be listed twice by DXGI;
/// a card is chosen by its name).
pub fn adapters() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (name, _) in adapter_details() {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Every hardware adapter DXGI lists, fastest first, with its LUID and memory (for `--adapters`).
pub fn adapter_details() -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        if let Ok(f) = CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) {
            let mut i = 0;
            while let Ok(a) = f.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) {
                if let Ok(d) = a.GetDesc1() {
                    if d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) == 0 {
                        let info = format!(
                            "LUID {:08x}:{:08x}, {} MB own memory, {} MB shared",
                            d.AdapterLuid.HighPart,
                            d.AdapterLuid.LowPart,
                            d.DedicatedVideoMemory >> 20,
                            d.SharedSystemMemory >> 20
                        );
                        out.push((wstr(&d.Description), info));
                    }
                }
                i += 1;
            }
        }
    }
    out
}

pub fn wstr(w: &[u16]) -> String {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..n])
}

impl Gpu {
    /// The device on the adapter named `prefer` (or the high-performance one).
    pub fn new(prefer: Option<&str>) -> Result<Gpu> {
        unsafe {
            let f: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let mut chosen: Option<IDXGIAdapter1> = None;
            if let Some(want) = prefer.filter(|s| !s.is_empty()) {
                let mut i = 0;
                while let Ok(a) = f.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) {
                    if a.GetDesc1().map(|d| wstr(&d.Description) == want).unwrap_or(false) {
                        chosen = Some(a);
                        break;
                    }
                    i += 1;
                }
            }
            let adapter = match chosen {
                Some(a) => a,
                None => f.EnumAdapterByGpuPreference::<IDXGIAdapter1>(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE)?,
            };
            let name = wstr(&adapter.GetDesc1()?.Description);
            let mut dev = None;
            let mut ctx = None;
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
            if std::env::var_os("EZSMOOTH_D3D_DEBUG").is_some() {
                flags |= D3D11_CREATE_DEVICE_DEBUG;
            }
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )?;
            let dev: ID3D11Device5 = dev.unwrap().cast()?;
            let ctx: ID3D11DeviceContext4 = ctx.unwrap().cast()?;
            // Capture callbacks arrive on other threads; WGC also uses the device.
            let mt: ID3D11Multithread = ctx.cast()?;
            let _ = mt.SetMultithreadProtected(true);
            Ok(Gpu { dev, ctx, adapter, name })
        }
    }

    pub fn structured(&self, elems: u32, stride: u32, data: Option<&[u8]>, uav: bool) -> Result<Buf> {
        let bytes = elems.max(1) * stride;
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: bytes,
            Usage: if uav || data.is_none() { D3D11_USAGE_DEFAULT } else { D3D11_USAGE_IMMUTABLE },
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | if uav { D3D11_BIND_UNORDERED_ACCESS.0 } else { 0 }) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: stride,
        };
        unsafe {
            let mut buf = None;
            let init = data.map(|d| D3D11_SUBRESOURCE_DATA { pSysMem: d.as_ptr() as _, SysMemPitch: 0, SysMemSlicePitch: 0 });
            self.dev.CreateBuffer(&desc, init.as_ref().map(|i| i as *const _), Some(&mut buf))?;
            let buf = buf.unwrap();
            let mut srv = None;
            self.dev.CreateShaderResourceView(&buf, None, Some(&mut srv))?;
            let mut u = None;
            if uav {
                self.dev.CreateUnorderedAccessView(&buf, None, Some(&mut u))?;
            }
            Ok(Buf { buf, srv, uav: u, bytes })
        }
    }

    /// A raw (ByteAddress) buffer of `words` u32s with a UAV and an SRV.
    pub fn raw(&self, words: u32) -> Result<Buf> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: words * 4,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
            StructureByteStride: 0,
        };
        unsafe {
            let mut buf = None;
            self.dev.CreateBuffer(&desc, None, Some(&mut buf))?;
            let buf = buf.unwrap();
            let vd = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D11_BUFFER_UAV { FirstElement: 0, NumElements: words, Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32 },
                },
            };
            let mut u = None;
            self.dev.CreateUnorderedAccessView(&buf, Some(&vd), Some(&mut u))?;
            let sd = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
                Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                    BufferEx: D3D11_BUFFEREX_SRV { FirstElement: 0, NumElements: words, Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32 },
                },
            };
            let mut v = None;
            self.dev.CreateShaderResourceView(&buf, Some(&sd), Some(&mut v))?;
            Ok(Buf { buf, srv: v, uav: u, bytes: words * 4 })
        }
    }

    /// A CPU-readable copy target of `bytes`.
    pub fn staging(&self, bytes: u32) -> Result<ID3D11Buffer> {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: bytes,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        unsafe {
            let mut buf = None;
            self.dev.CreateBuffer(&desc, None, Some(&mut buf))?;
            Ok(buf.unwrap())
        }
    }

    pub fn constants<T: Copy>(&self, v: &T) -> Result<ID3D11Buffer> {
        let size = (std::mem::size_of::<T>() as u32).div_ceil(16) * 16;
        let mut bytes = vec![0u8; size as usize];
        unsafe { std::ptr::copy_nonoverlapping(v as *const T as *const u8, bytes.as_mut_ptr(), std::mem::size_of::<T>()) };
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA { pSysMem: bytes.as_ptr() as _, SysMemPitch: 0, SysMemSlicePitch: 0 };
        unsafe {
            let mut buf = None;
            self.dev.CreateBuffer(&desc, Some(&init), Some(&mut buf))?;
            Ok(buf.unwrap())
        }
    }

    /// A BGRA8 texture usable as shader input, render target and copy source/target.
    pub fn texture(&self, w: u32, h: u32, data: Option<&[u8]>) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            let mut t = None;
            let init = data.map(|d| D3D11_SUBRESOURCE_DATA { pSysMem: d.as_ptr() as _, SysMemPitch: w * 4, SysMemSlicePitch: 0 });
            self.dev.CreateTexture2D(&desc, init.as_ref().map(|i| i as *const _), Some(&mut t))?;
            Ok(t.unwrap())
        }
    }

    pub fn srv(&self, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
        unsafe {
            let mut v = None;
            self.dev.CreateShaderResourceView(t, None, Some(&mut v))?;
            Ok(v.unwrap())
        }
    }

    pub fn rtv(&self, t: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
        unsafe {
            let mut v = None;
            self.dev.CreateRenderTargetView(t, None, Some(&mut v))?;
            Ok(v.unwrap())
        }
    }

    /// Reads a BGRA8 texture back (blocking): `w * h * 4` bytes, rows packed.
    pub fn read_texture(&self, t: &ID3D11Texture2D) -> Result<Vec<u8>> {
        unsafe {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            t.GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            desc.MiscFlags = 0;
            let mut st = None;
            self.dev.CreateTexture2D(&desc, None, Some(&mut st))?;
            let st = st.unwrap();
            self.ctx.CopyResource(&st, t);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let (w, h) = (desc.Width as usize, desc.Height as usize);
            let mut out = vec![0u8; w * h * 4];
            for y in 0..h {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), w * 4);
                out[y * w * 4..(y + 1) * w * 4].copy_from_slice(src);
            }
            self.ctx.Unmap(&st, 0);
            Ok(out)
        }
    }

    pub fn compute_shader(&self, name: &str) -> Result<ID3D11ComputeShader> {
        unsafe {
            let mut s = None;
            self.dev.CreateComputeShader(shader(name), None, Some(&mut s))?;
            Ok(s.unwrap())
        }
    }

    /// Polls a query: true once its data is in `out`. (The generated GetData wrapper maps
    /// S_FALSE, "not ready yet", to Ok, so this calls the vtable for the raw HRESULT.)
    pub fn poll(&self, q: &ID3D11Asynchronous, out: *mut core::ffi::c_void, size: u32) -> bool {
        let c: &ID3D11DeviceContext = &self.ctx;
        unsafe { (Interface::vtable(c).GetData)(Interface::as_raw(c), Interface::as_raw(q), out, size, 0).0 == 0 }
    }

    /// Submits queued work and blocks until the GPU has finished it.
    pub fn wait(&self) -> Result<()> {
        unsafe {
            let mut q = None;
            self.dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q))?;
            let q = q.unwrap();
            self.ctx.End(&q);
            self.ctx.Flush();
            let mut done = 0i32;
            while !self.poll(&q, &mut done as *mut _ as _, 4) {
                std::thread::yield_now();
            }
            Ok(())
        }
    }

    pub fn vertex_shader(&self, name: &str) -> Result<ID3D11VertexShader> {
        unsafe {
            let mut s = None;
            self.dev.CreateVertexShader(shader(name), None, Some(&mut s))?;
            Ok(s.unwrap())
        }
    }

    pub fn pixel_shader(&self, name: &str) -> Result<ID3D11PixelShader> {
        unsafe {
            let mut s = None;
            self.dev.CreatePixelShader(shader(name), None, Some(&mut s))?;
            Ok(s.unwrap())
        }
    }
}

include!(concat!(env!("OUT_DIR"), "/shaders.rs"));

/// The embedded bytecode of a shader listed in src/shaders/variants.rs.
pub fn shader(name: &str) -> &'static [u8] {
    SHADERS.iter().find(|(n, _)| *n == name).map(|(_, c)| *c).unwrap_or_else(|| panic!("no shader {name}"))
}

/// GPU timestamps around named spans (for benchmarks).
pub struct Timer {
    disjoint: ID3D11Query,
    marks: Vec<(ID3D11Query, String)>,
}

impl Timer {
    pub fn new(g: &Gpu) -> Result<Timer> {
        unsafe {
            let mut q = None;
            g.dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_TIMESTAMP_DISJOINT, MiscFlags: 0 }, Some(&mut q))?;
            Ok(Timer { disjoint: q.unwrap(), marks: Vec::new() })
        }
    }
    pub fn begin(&mut self, g: &Gpu) {
        self.marks.clear();
        unsafe { g.ctx.Begin(&self.disjoint) };
    }
    pub fn mark(&mut self, g: &Gpu, name: &str) {
        unsafe {
            let mut q = None;
            if g.dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_TIMESTAMP, MiscFlags: 0 }, Some(&mut q)).is_ok() {
                let q = q.unwrap();
                g.ctx.End(&q);
                self.marks.push((q, name.to_string()));
            }
        }
    }
    /// Waits for the GPU and returns (name, ms since the previous mark).
    pub fn end(&mut self, g: &Gpu) -> Vec<(String, f64)> {
        unsafe {
            g.ctx.End(&self.disjoint);
            let mut dj = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
            while !g.poll(&self.disjoint, &mut dj as *mut _ as _, std::mem::size_of_val(&dj) as u32) {
                std::thread::yield_now();
            }
            let mut ts = Vec::new();
            for (q, _) in &self.marks {
                let mut t = 0u64;
                while !g.poll(q, &mut t as *mut _ as _, 8) {
                    std::thread::yield_now();
                }
                ts.push(t);
            }
            let mut out = Vec::new();
            for i in 1..ts.len() {
                out.push((self.marks[i].1.clone(), (ts[i] - ts[i - 1]) as f64 * 1000.0 / dj.Frequency as f64));
            }
            out
        }
    }
}
