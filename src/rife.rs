//! RIFE v4.6 on the GPU (Direct3D 11 compute), from rife-ncnn-vulkan's flownet weights.
//! Frames stay on the GPU: the two inputs are BGRA8 textures (captured frames) and the
//! result is rendered straight into a BGRA8 texture that can be copied to the screen.
//!
//! The work is a fixed list of passes (52 dispatches). They can be issued in slices so a
//! frame can be presented between them without waiting for the whole network.

use crate::gpu::{Buf, Gpu};
use windows::core::Result;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;

const MODEL: &[u8] = include_bytes!("../assets/rife-v4.6/flownet.bin");
/// Bytes per feature-map element (4 channels as halves).
const FEAT: u32 = 8;
/// (input channels, width) of the four IFBlocks.
const BLOCKS: [(usize, usize); 4] = [(7, 192), (12, 128), (12, 96), (12, 64)];

struct Layer {
    oc: usize,
    ic: usize,
    w: Vec<f32>,
    b: Vec<f32>,
}

fn half(h: u16) -> f32 {
    let s = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f32;
    match e {
        0 => s * m * (1.0 / 16_777_216.0),
        31 => s * f32::INFINITY,
        _ => s * (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

/// The 44 weight layers in flownet.bin order: per block conv0a, conv0b, 8 residual convs,
/// deconv. Each weight blob starts with ncnn's 4-byte tag (fp16 here); biases are raw f32.
fn load() -> Vec<Layer> {
    let mut at = 0usize;
    let u32_at = |at: usize| u32::from_le_bytes(MODEL[at..at + 4].try_into().unwrap());
    let mut out = Vec::new();
    for (inc, c) in BLOCKS {
        let mut spec = vec![(inc, c / 2, 3usize), (c / 2, c, 3)];
        spec.extend(std::iter::repeat((c, c, 3)).take(8));
        spec.push((c, 24, 4));
        for (ic, oc, k) in spec {
            let n = oc * ic * k * k;
            let tag = u32_at(at);
            at += 4;
            let w: Vec<f32> = match tag {
                0x0130_6B47 => {
                    let v = (0..n).map(|i| half(u16::from_le_bytes([MODEL[at + 2 * i], MODEL[at + 2 * i + 1]]))).collect();
                    at += 2 * n;
                    v
                }
                0 => {
                    let v = (0..n).map(|i| f32::from_le_bytes(MODEL[at + 4 * i..at + 4 * i + 4].try_into().unwrap())).collect();
                    at += 4 * n;
                    v
                }
                t => panic!("unexpected weight tag {t:#x}"),
            };
            let b = (0..oc).map(|i| f32::from_le_bytes(MODEL[at + 4 * i..at + 4 * i + 4].try_into().unwrap())).collect();
            at += 4 * oc;
            out.push(Layer { oc, ic, w, b });
        }
    }
    assert_eq!(at, MODEL.len(), "flownet.bin layout");
    out
}

/// Fewest thread groups a pass should launch: below this, layers split their output
/// channels over more groups (EZSMOOTH_MINGROUPS overrides, for experiments).
fn min_groups() -> u32 {
    std::env::var("EZSMOOTH_MINGROUPS").ok().and_then(|v| v.parse().ok()).unwrap_or(512)
}

/// Output float4 groups per conv thread group for a layer with `tiles` 16x16 tiles.
fn pick_oct(tiles: u32, ocg: u32) -> u32 {
    let min = min_groups();
    [4, 2].into_iter().find(|&o| ocg % o == 0 && tiles * (ocg / o) >= min).unwrap_or(1)
}

/// Conv weights as float4s: [icg][tap][ic][og] over the 4 output channels of group og
/// (the same layout serves every OCT; see conv()).
fn pack_conv(l: &Layer, icp: usize) -> Vec<f32> {
    let (icg, ocg) = (icp / 4, l.oc / 4);
    let mut out = vec![0f32; icg * 9 * 4 * ocg * 4];
    for g in 0..icg {
        for t in 0..9 {
            for ic in 0..4 {
                let ia = g * 4 + ic;
                if ia >= l.ic {
                    continue;
                }
                for og in 0..ocg {
                    for lane in 0..4 {
                        let oc = og * 4 + lane;
                        out[(((g * 9 + t) * 4 + ic) * ocg + og) * 4 + lane] = l.w[(oc * l.ic + ia) * 9 + t];
                    }
                }
            }
        }
    }
    out
}

/// Deconv weights as float4s: [icg][tap 16][ic][plane 5] over the plane's 4 channels.
fn pack_deconv(l: &Layer) -> Vec<f32> {
    let icg = l.ic / 4;
    let mut out = vec![0f32; icg * 16 * 4 * 5 * 4];
    for g in 0..icg {
        for tap in 0..16 {
            for ic in 0..4 {
                for p in 0..5 {
                    for lane in 0..4 {
                        let oc = 4 * p + lane;
                        out[((((g * 16 + tap) * 4 + ic) * 5 + p) * 4) + lane] = l.w[(oc * l.ic + g * 4 + ic) * 16 + tap];
                    }
                }
            }
        }
    }
    out
}

fn bytes(v: &[f32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Params {
    ow: u32,
    oh: u32,
    iw: u32,
    ih: u32,
    icg: u32,
    ocg: u32,
    scale: u32,
    first: u32,
    fw: u32,
    fh: u32,
    rw: u32,
    rh: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// compute; binds the two images at t0, t1
    Images,
    /// compute; plain
    Plain,
    /// the final pixel shader into the output target
    Final,
}

struct Pass {
    name: String,
    kind: Kind,
    cs: Option<ID3D11ComputeShader>,
    srv: [Option<ID3D11ShaderResourceView>; 4],
    uav: [Option<ID3D11UnorderedAccessView>; 2],
    cb: ID3D11Buffer,
    groups: [u32; 3],
    clear: Option<ID3D11UnorderedAccessView>,
}

pub struct Shaders {
    prep0: ID3D11ComputeShader,
    prep: ID3D11ComputeShader,
    /// (stride, residual, oct) variants
    conv: Vec<((u32, bool, u32), ID3D11ComputeShader)>,
    /// planes per group: 5, 1
    deconv: [ID3D11ComputeShader; 2],
    head: ID3D11ComputeShader,
    stats: ID3D11ComputeShader,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    pub analyze: ID3D11ComputeShader,
}

impl Shaders {
    pub fn new(g: &Gpu) -> Result<Shaders> {
        let cs = |n: &str| g.compute_shader(n);
        let mut conv = vec![((2, false, 4), cs("conv_s2")?)];
        for oct in [4u32, 2, 1] {
            conv.push(((1, true, oct), cs(&format!("conv_r{oct}"))?));
        }
        Ok(Shaders {
            prep0: cs("prep0")?,
            prep: cs("prep")?,
            conv,
            deconv: [cs("deconv5")?, cs("deconv1")?],
            head: cs("head")?,
            stats: cs("stats")?,
            analyze: cs("analyze")?,
            vs: g.vertex_shader("vs_full")?,
            ps: g.pixel_shader("ps_final")?,
        })
    }
}

impl Shaders {
    fn conv(&self, stride: u32, res: bool, oct: u32) -> ID3D11ComputeShader {
        self.conv.iter().find(|(k, _)| *k == (stride, res, oct)).map(|(_, s)| s.clone()).expect("conv variant")
    }
}

/// Weights on the GPU, shared by every frame size.
pub struct Weights {
    conv: Vec<(Buf, Buf)>,
    deconv: Vec<(Buf, Buf)>,
}

impl Weights {
    pub fn new(g: &Gpu) -> Result<Weights> {
        let layers = load();
        let mut conv = Vec::new();
        let mut deconv = Vec::new();
        for (bi, chunk) in layers.chunks(11).enumerate() {
            for (li, l) in chunk.iter().enumerate() {
                if li < 10 {
                    let icp = if bi == 0 && li == 0 { 8 } else { l.ic };
                    let w = pack_conv(l, icp);
                    conv.push((g.structured((w.len() / 4) as u32, 16, Some(bytes(&w)), false)?, g.structured((l.oc / 4) as u32, 16, Some(bytes(&l.b)), false)?));
                } else {
                    let w = pack_deconv(l);
                    deconv.push((g.structured((w.len() / 4) as u32, 16, Some(bytes(&w)), false)?, g.structured(5, 16, Some(bytes(&l.b[..20])), false)?));
                }
            }
        }
        Ok(Weights { conv, deconv })
    }
}

/// The network laid out for one frame size.
pub struct Rife {
    pub w: u32,
    pub h: u32,
    pub fw: u32,
    pub fh: u32,
    pub half: bool,
    passes: Vec<Pass>,
    _bufs: Vec<Buf>,
    stats: Buf,
    stats_read: ID3D11Buffer,
}

impl Rife {
    /// `half`: run the flow network at half resolution (RIFE's "UHD mode", 4x cheaper).
    pub fn new(g: &Gpu, sh: &Shaders, wt: &Weights, w: u32, h: u32, half: bool) -> Result<Rife> {
        let mult = if half { 64 } else { 32 };
        let (fw, fh) = (w.div_ceil(mult) * mult, h.div_ceil(mult) * mult);
        let scales: [u32; 4] = if half { [16, 8, 4, 2] } else { [8, 4, 2, 1] };
        let mut maxp = 0;
        let mut maxa = 0;
        let mut maxb = 0;
        let mut maxs = 0;
        for (b, s) in scales.iter().enumerate() {
            let (rw, rh) = (fw / s, fh / s);
            let c = BLOCKS[b].1 as u32;
            maxp = maxp.max((if b == 0 { 2 } else { 3 }) * rw * rh);
            maxa = maxa.max(c / 2 / 4 * (rw / 2) * (rh / 2));
            maxb = maxb.max(c / 4 * (rw / 4) * (rh / 4));
            maxs = maxs.max(rw * rh);
        }
        let p = g.structured(maxp, FEAT, None, true)?;
        let a = g.structured(maxa, FEAT, None, true)?;
        let fb = g.structured(maxb, FEAT, None, true)?;
        let fc = g.structured(maxb, FEAT, None, true)?;
        let shuf_a = g.raw(maxs * 4)?;
        let shuf_b = g.structured(maxs, 4, None, true)?;
        let flow = g.structured(fw * fh, 16, None, true)?;
        let mask = g.structured(fw * fh, 4, None, true)?;
        let stats = g.raw(4)?;
        let stats_read = g.staging(16)?;

        let mut passes = Vec::new();
        let base = Params { fw, fh, rw: w, rh: h, ..Default::default() };
        let grid = |w: u32, h: u32, n: u32| [w.div_ceil(n), h.div_ceil(n), 1];
        let srv = |b: &Buf| b.srv.clone();
        let uav = |b: &Buf| b.uav.clone();
        for (bi, &s) in scales.iter().enumerate() {
            let (rw, rh) = (fw / s, fh / s);
            let c = BLOCKS[bi].1 as u32;
            let icg_in = if bi == 0 { 2 } else { 3 };
            // prep
            passes.push(Pass {
                name: format!("b{bi} prep"),
                kind: Kind::Images,
                cs: Some(if bi == 0 { sh.prep0.clone() } else { sh.prep.clone() }),
                srv: [None, None, srv(&flow), srv(&mask)],
                uav: [uav(&p), None],
                cb: g.constants(&Params { ow: rw, oh: rh, scale: s, ..base })?,
                groups: grid(rw, rh, 16),
                clear: None,
            });
            // conv0a, conv0b (stride 2)
            let (aw, ah) = (rw / 2, rh / 2);
            let (cw, ch) = (rw / 4, rh / 4);
            let (w0, b0) = &wt.conv[bi * 10];
            // stride-2 convs keep 16 channels per group: input reuse matters more there
            let oct = 4;
            passes.push(Pass {
                name: format!("b{bi} conv0a"),
                kind: Kind::Plain,
                cs: Some(sh.conv(2, false, oct)),
                srv: [srv(&p), w0.srv.clone(), b0.srv.clone(), None],
                uav: [uav(&a), None],
                cb: g.constants(&Params { ow: aw, oh: ah, iw: rw, ih: rh, icg: icg_in, ocg: c / 8, ..base })?,
                groups: [aw.div_ceil(16), ah.div_ceil(16), c / 8 / oct],
                clear: None,
            });
            let (w1, b1) = &wt.conv[bi * 10 + 1];
            passes.push(Pass {
                name: format!("b{bi} conv0b"),
                kind: Kind::Plain,
                cs: Some(sh.conv(2, false, oct)),
                srv: [srv(&a), w1.srv.clone(), b1.srv.clone(), None],
                uav: [uav(&fb), None],
                cb: g.constants(&Params { ow: cw, oh: ch, iw: aw, ih: ah, icg: c / 8, ocg: c / 4, ..base })?,
                groups: [cw.div_ceil(16), ch.div_ceil(16), c / 4 / oct],
                clear: None,
            });
            // 8 residual convs, ping-pong B <-> C (ends in B)
            let oct = pick_oct(cw.div_ceil(16) * ch.div_ceil(16), c / 4);
            for r in 0..8 {
                let (src, dst) = if r % 2 == 0 { (&fb, &fc) } else { (&fc, &fb) };
                let (wr, br) = &wt.conv[bi * 10 + 2 + r];
                passes.push(Pass {
                    name: format!("b{bi} res{r}"),
                    kind: Kind::Plain,
                    cs: Some(sh.conv(1, true, oct)),
                    srv: [srv(src), wr.srv.clone(), br.srv.clone(), srv(src)],
                    uav: [uav(dst), None],
                    cb: g.constants(&Params { ow: cw, oh: ch, iw: cw, ih: ch, icg: c / 4, ocg: c / 4, ..base })?,
                    groups: [cw.div_ceil(16), ch.div_ceil(16), c / 4 / oct],
                    clear: None,
                });
            }
            // deconv -> shuffled flow / mask deltas at (rw, rh)
            let (wd, bd) = &wt.deconv[bi];
            let dgroups = cw.div_ceil(8) * ch.div_ceil(8);
            let split = dgroups < min_groups();
            passes.push(Pass {
                name: format!("b{bi} deconv"),
                kind: Kind::Plain,
                cs: Some(sh.deconv[split as usize].clone()),
                srv: [srv(&fb), wd.srv.clone(), bd.srv.clone(), None],
                uav: [uav(&shuf_a), uav(&shuf_b)],
                cb: g.constants(&Params { ow: rw, oh: rh, iw: cw, ih: ch, icg: c / 4, ..base })?,
                groups: [cw.div_ceil(8), ch.div_ceil(8), if split { 5 } else { 1 }],
                clear: None,
            });
            // head: accumulate into the full-resolution flow and mask
            passes.push(Pass {
                name: format!("b{bi} head"),
                kind: Kind::Plain,
                cs: Some(sh.head.clone()),
                srv: [srv(&shuf_a), srv(&shuf_b), None, None],
                uav: [uav(&flow), uav(&mask)],
                cb: g.constants(&Params { ow: fw, oh: fh, iw: rw, ih: rh, scale: s, first: (bi == 0) as u32, ..base })?,
                groups: grid(fw, fh, 16),
                clear: None,
            });
        }
        passes.push(Pass {
            name: "final".into(),
            kind: Kind::Final,
            cs: None,
            srv: [None, None, srv(&flow), srv(&mask)],
            uav: [None, None],
            cb: g.constants(&Params { ow: w, oh: h, ..base })?,
            groups: [0; 3],
            clear: None,
        });
        passes.push(Pass {
            name: "stats".into(),
            kind: Kind::Images,
            cs: Some(sh.stats.clone()),
            srv: [None, None, srv(&flow), None],
            uav: [uav(&stats), None],
            cb: g.constants(&Params { ow: w, oh: h, ..base })?,
            groups: grid(w.div_ceil(4), h.div_ceil(4), 16),
            clear: stats.uav.clone(),
        });
        let bufs = vec![p, a, fb, fc, shuf_a, shuf_b, flow, mask];
        Ok(Rife { w, h, fw, fh, half, passes, _bufs: bufs, stats, stats_read })
    }

    pub fn pass_count(&self) -> usize {
        self.passes.len()
    }

    pub fn pass_name(&self, i: usize) -> &str {
        &self.passes[i].name
    }

    /// Issues passes `range` for the pair (img0, img1), rendering into `out` (w x h).
    pub fn encode(&self, g: &Gpu, sh: &Shaders, range: std::ops::Range<usize>, img0: &ID3D11ShaderResourceView, img1: &ID3D11ShaderResourceView, out: &ID3D11RenderTargetView) {
        let ctx = &g.ctx;
        let none_uav: [Option<ID3D11UnorderedAccessView>; 2] = [None, None];
        unsafe {
            for p in &self.passes[range] {
                ctx.CSSetUnorderedAccessViews(0, 2, Some(none_uav.as_ptr()), None);
                let mut srv = p.srv.clone();
                if p.kind != Kind::Plain {
                    srv[0] = Some(img0.clone());
                    srv[1] = Some(img1.clone());
                }
                if let Some(c) = &p.clear {
                    ctx.ClearUnorderedAccessViewUint(c, &[0; 4]);
                }
                match p.kind {
                    Kind::Final => {
                        ctx.OMSetRenderTargets(Some(&[Some(out.clone())]), None);
                        let vp = D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: self.w as f32, Height: self.h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
                        ctx.RSSetViewports(Some(&[vp]));
                        ctx.IASetInputLayout(None);
                        ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                        ctx.VSSetShader(&sh.vs, None);
                        ctx.PSSetShader(&sh.ps, None);
                        ctx.PSSetConstantBuffers(0, Some(&[Some(p.cb.clone())]));
                        ctx.PSSetShaderResources(0, Some(&srv));
                        ctx.Draw(3, 0);
                        ctx.PSSetShaderResources(0, Some(&[None, None, None, None]));
                        ctx.OMSetRenderTargets(None, None);
                    }
                    _ => {
                        ctx.CSSetShader(p.cs.as_ref(), None);
                        ctx.CSSetConstantBuffers(0, Some(&[Some(p.cb.clone())]));
                        ctx.CSSetShaderResources(0, Some(&srv));
                        ctx.CSSetUnorderedAccessViews(0, 2, Some(p.uav.as_ptr()), None);
                        ctx.Dispatch(p.groups[0], p.groups[1], p.groups[2]);
                    }
                }
            }
            ctx.CSSetUnorderedAccessViews(0, 2, Some(none_uav.as_ptr()), None);
            ctx.CSSetShaderResources(0, Some(&[None, None, None, None]));
        }
    }

    /// Queues a copy of the disagreement counter (read with `read_stats` once done).
    pub fn copy_stats(&self, g: &Gpu) {
        unsafe { g.ctx.CopyResource(&self.stats_read, &self.stats.buf) };
    }

    /// Mean |warp0 - warp1| luma (0..1) over the frame, or None if not ready.
    pub fn read_stats(&self, g: &Gpu, wait: bool) -> Option<f32> {
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            let flags = if wait { 0 } else { D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32 };
            g.ctx.Map(&self.stats_read, 0, D3D11_MAP_READ, flags, Some(&mut m)).ok()?;
            let sum = *(m.pData as *const u32);
            g.ctx.Unmap(&self.stats_read, 0);
            let n = (self.w.div_ceil(4) * self.h.div_ceil(4)) as f32;
            Some(sum as f32 / 1024.0 / n)
        }
    }
}
