//! Build steps:
//! 1. Every HLSL shader variant (src/shaders/variants.rs) compiled to DXBC, in parallel,
//!    and embedded: the app never runs the HLSL compiler, so it starts instantly.
//! 2. The exe's resources, written straight to a .res file the linker takes: the icon
//!    (from src/icon.rs, at every size Windows asks for) and the version information.

#[path = "src/icon.rs"]
#[allow(dead_code)]
mod icon;

use std::path::{Path, PathBuf};
use windows::core::PCSTR;
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, ID3DInclude, D3D_SHADER_MACRO};

include!("src/shaders/variants.rs");

fn main() {
    println!("cargo:rerun-if-changed=src/shaders");
    println!("cargo:rerun-if-changed=src/icon.rs");
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res = out.join("ez-smooth.res");
    resources(&res);
    println!("cargo:rustc-link-arg-bins={}", res.display());
    let jobs: Vec<_> = VARIANTS
        .iter()
        .map(|&(name, file, entry, target, defines)| std::thread::spawn(move || (name, compile(file, entry, target, defines))))
        .collect();
    let mut rs = String::from("pub static SHADERS: &[(&str, &[u8])] = &[\n");
    for j in jobs {
        let (name, code) = j.join().unwrap();
        let path = out.join(format!("{name}.cso"));
        std::fs::write(&path, &code).unwrap();
        rs += &format!("    ({name:?}, include_bytes!({:?})),\n", path.display().to_string());
    }
    rs += "];\n";
    std::fs::write(out.join("shaders.rs"), rs).unwrap();
}

fn compile(file: &str, entry: &str, target: &str, defines: &[(&str, &str)]) -> Vec<u8> {
    let src = std::fs::read_to_string(format!("src/shaders/{file}")).unwrap();
    let cs = |s: &str| std::ffi::CString::new(s).unwrap();
    let keep: Vec<(std::ffi::CString, std::ffi::CString)> = defines.iter().map(|(k, v)| (cs(k), cs(v))).collect();
    let mut macros: Vec<D3D_SHADER_MACRO> = keep.iter().map(|(k, v)| D3D_SHADER_MACRO { Name: PCSTR(k.as_ptr() as _), Definition: PCSTR(v.as_ptr() as _) }).collect();
    macros.push(D3D_SHADER_MACRO::default());
    let (name, entry_c, target_c) = (cs(file), cs(entry), cs(target));
    let mut code: Option<ID3DBlob> = None;
    let mut errs: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            src.as_ptr() as _,
            src.len(),
            PCSTR(name.as_ptr() as _),
            Some(macros.as_ptr()),
            None::<&ID3DInclude>,
            PCSTR(entry_c.as_ptr() as _),
            PCSTR(target_c.as_ptr() as _),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errs),
        )
    };
    let blob = |b: &ID3DBlob| unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec() };
    if let Err(e) = r {
        let msg = errs.as_ref().map(|b| String::from_utf8_lossy(&blob(b)).into_owned()).unwrap_or_default();
        panic!("shader {file}:{entry} {defines:?} failed ({e}):\n{msg}");
    }
    if let Some(w) = errs.as_ref().map(|b| String::from_utf8_lossy(&blob(b)).into_owned()) {
        for line in w.lines().filter(|l| !l.trim().is_empty()) {
            println!("cargo:warning={entry} {defines:?}: {line}");
        }
    }
    blob(code.as_ref().unwrap())
}

// ------------------------------------------------------------------ resources

/// One resource of a .res file (32-bit format): header, data, padding to 4 bytes.
fn entry(res: &mut Vec<u8>, ty: u16, name: u16, flags: u16, data: &[u8]) {
    res.extend((data.len() as u32).to_le_bytes());
    res.extend(32u32.to_le_bytes());
    res.extend([0xFF, 0xFF]);
    res.extend(ty.to_le_bytes());
    res.extend([0xFF, 0xFF]);
    res.extend(name.to_le_bytes());
    res.extend(0u32.to_le_bytes());
    res.extend(flags.to_le_bytes());
    res.extend((if ty == 0 { 0u16 } else { 0x0409 }).to_le_bytes());
    res.extend(0u32.to_le_bytes());
    res.extend(0u32.to_le_bytes());
    res.extend(data);
    while res.len() % 4 != 0 {
        res.push(0);
    }
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain(std::iter::once(0)).flat_map(|c| c.to_le_bytes()).collect()
}

fn pad4(v: &mut Vec<u8>) {
    while v.len() % 4 != 0 {
        v.push(0);
    }
}

/// A node of the version information: `text` values count WCHARs, binary ones bytes.
fn node(key: &str, value: &[u8], text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut v = vec![0u8; 6];
    v.extend(utf16z(key));
    pad4(&mut v);
    v.extend(value);
    for c in children {
        pad4(&mut v);
        v.extend(c);
    }
    let len = v.len() as u16;
    let vlen = if text { (value.len() / 2) as u16 } else { value.len() as u16 };
    v[0..2].copy_from_slice(&len.to_le_bytes());
    v[2..4].copy_from_slice(&vlen.to_le_bytes());
    v[4..6].copy_from_slice(&(text as u16).to_le_bytes());
    v
}

fn resources(path: &Path) {
    let mut res = Vec::new();
    entry(&mut res, 0, 0, 0, &[]);
    // the icon: each size a PNG, and the group that lists them
    let sizes = [16u32, 20, 24, 32, 40, 48, 64, 128, 256];
    let pngs: Vec<Vec<u8>> = sizes.iter().map(|&n| icon::draw(n).encode_png().unwrap()).collect();
    let mut group = Vec::new();
    group.extend(0u16.to_le_bytes());
    group.extend(1u16.to_le_bytes());
    group.extend((sizes.len() as u16).to_le_bytes());
    for (i, (n, png)) in sizes.iter().zip(&pngs).enumerate() {
        entry(&mut res, 3, i as u16 + 1, 0x1010, png);
        let b = if *n >= 256 { 0 } else { *n as u8 };
        group.extend([b, b, 0, 0]);
        group.extend(1u16.to_le_bytes());
        group.extend(32u16.to_le_bytes());
        group.extend((png.len() as u32).to_le_bytes());
        group.extend((i as u16 + 1).to_le_bytes());
    }
    entry(&mut res, 14, 1, 0x1030, &group);
    // the version information
    let ver = |k: &str| std::env::var(k).unwrap().parse::<u32>().unwrap();
    let (ma, mi, pa) = (ver("CARGO_PKG_VERSION_MAJOR"), ver("CARGO_PKG_VERSION_MINOR"), ver("CARGO_PKG_VERSION_PATCH"));
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut fixed = Vec::new();
    for d in [0xFEEF04BDu32, 0x0001_0000, ma << 16 | mi, pa << 16, ma << 16 | mi, pa << 16, 0x3F, 0, 0x0004_0004, 1, 0, 0, 0] {
        fixed.extend(d.to_le_bytes());
    }
    let strings: Vec<Vec<u8>> = [
        ("FileDescription", "EZ-smooth"),
        ("FileVersion", version.as_str()),
        ("ProductName", "EZ-smooth"),
        ("ProductVersion", version.as_str()),
        ("OriginalFilename", "EZ-smooth.exe"),
        ("Comments", "Live, cut-aware 2x frame generation for video players"),
    ]
    .iter()
    .map(|(k, v)| node(k, &utf16z(v), true, &[]))
    .collect();
    let table = node("040904B0", &[], true, &strings);
    let sfi = node("StringFileInfo", &[], true, &[table]);
    let mut tr = Vec::new();
    tr.extend(0x0409u16.to_le_bytes());
    tr.extend(0x04B0u16.to_le_bytes());
    let vfi = node("VarFileInfo", &[], true, &[node("Translation", &tr, false, &[])]);
    let vi = node("VS_VERSION_INFO", &fixed, false, &[sfi, vfi]);
    entry(&mut res, 16, 1, 0x0030, &vi);
    // the manifest: made for Windows 10 and 11, sharp at every display scale, never elevated
    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="EZ-smooth" version="{ma}.{mi}.{pa}.0"/>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#
    );
    entry(&mut res, 24, 1, 0x0030, manifest.as_bytes());
    std::fs::write(path, res).unwrap();
}
