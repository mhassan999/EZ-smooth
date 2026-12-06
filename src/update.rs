//! "Check for updates": only when the user asks, and nothing is downloaded without their
//! yes. Asks GitHub for the latest release, and if it is newer, can download its exe next
//! to this one (the current version stays as it is).

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

pub const REPO: &str = "mhassan999/EZ-smooth";

pub struct Release {
    pub version: String,
    pub url: String,
    pub name: String,
}

/// The latest release on GitHub.
pub fn latest() -> Result<Release, String> {
    let body = get(&format!("https://api.github.com/repos/{REPO}/releases/latest"))?;
    let text = String::from_utf8_lossy(&body);
    let tag = field(&text, "tag_name").ok_or("no release found")?;
    let version = tag.trim_start_matches('v').to_string();
    // the first .exe among the files
    let mut url = None;
    let mut rest = text.as_ref();
    while let Some(i) = rest.find("\"browser_download_url\"") {
        rest = &rest[i..];
        if let Some(u) = field(rest, "browser_download_url") {
            if u.to_ascii_lowercase().ends_with(".exe") {
                url = Some(u);
                break;
            }
        }
        rest = &rest[1..];
    }
    let url = url.ok_or("the release has no exe")?;
    let name = url.rsplit('/').next().unwrap_or("EZ-smooth.exe").to_string();
    Ok(Release { version, url, name })
}

/// Whether `v` is a later version than this one.
pub fn newer(v: &str) -> bool {
    let parse = |s: &str| s.split('.').map(|p| p.trim().parse::<u32>().unwrap_or(0)).collect::<Vec<_>>();
    parse(v) > parse(env!("CARGO_PKG_VERSION"))
}

/// Downloads the release's exe next to this exe; returns where it went.
pub fn download(r: &Release) -> Result<std::path::PathBuf, String> {
    let bytes = get(&r.url)?;
    if bytes.len() < 1_000_000 || &bytes[..2] != b"MZ" {
        return Err("the download wasn't a program".into());
    }
    let dir = std::env::current_exe().map_err(|e| e.to_string())?.parent().map(|p| p.to_path_buf()).ok_or("no folder")?;
    let safe: String = r.name.chars().filter(|c| c.is_ascii_alphanumeric() || "-._".contains(*c)).collect();
    let path = dir.join(if safe.is_empty() { "EZ-smooth-new.exe".into() } else { safe });
    let part = path.with_extension("part");
    std::fs::write(&part, &bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&part, &path).map_err(|e| e.to_string())?;
    Ok(path)
}

/// `"key": "value"` in a JSON text (the first one).
fn field(text: &str, key: &str) -> Option<String> {
    let i = text.find(&format!("\"{key}\""))?;
    let rest = &text[i + key.len() + 2..];
    let rest = &rest[rest.find(':')? + 1..];
    let rest = &rest[rest.find('"')? + 1..];
    Some(rest[..rest.find('"')?].replace("\\/", "/"))
}

/// An HTTPS GET (WinHTTP follows GitHub's redirects to its file servers).
fn get(url: &str) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("https only")?;
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let err = |what: &str| format!("{what} failed ({})", windows::core::Error::from_thread().message());
    unsafe {
        let agent = HSTRING::from(format!("EZ-smooth/{}", env!("CARGO_PKG_VERSION")));
        let s = WinHttpOpen(&agent, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if s.is_null() {
            return Err(err("connecting"));
        }
        let close = |h: *mut core::ffi::c_void| {
            let _ = WinHttpCloseHandle(h);
        };
        let c = WinHttpConnect(s, &HSTRING::from(host), INTERNET_DEFAULT_HTTPS_PORT, 0);
        if c.is_null() {
            close(s);
            return Err(err("connecting"));
        }
        let accept = HSTRING::from("*/*");
        let types = [PCWSTR(accept.as_ptr()), PCWSTR::null()];
        let r = WinHttpOpenRequest(c, &HSTRING::from("GET"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), types.as_ptr(), WINHTTP_FLAG_SECURE);
        let done = |r: *mut core::ffi::c_void| {
            close(r);
            close(c);
            close(s);
        };
        if r.is_null() {
            done(r);
            return Err(err("the request"));
        }
        if WinHttpSendRequest(r, None, None, 0, 0, 0).is_err() || WinHttpReceiveResponse(r, std::ptr::null_mut()).is_err() {
            let e = err("the request");
            done(r);
            return Err(e);
        }
        let mut code = 0u32;
        let mut len = 4u32;
        let _ = WinHttpQueryHeaders(r, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut code as *mut u32 as _), &mut len, std::ptr::null_mut());
        let mut out = Vec::new();
        loop {
            let mut avail = 0u32;
            if WinHttpQueryDataAvailable(r, &mut avail).is_err() || avail == 0 {
                break;
            }
            let start = out.len();
            out.resize(start + avail as usize, 0);
            let mut read = 0u32;
            if WinHttpReadData(r, out[start..].as_mut_ptr() as _, avail, &mut read).is_err() {
                break;
            }
            out.truncate(start + read as usize);
        }
        done(r);
        match code {
            200 => Ok(out),
            404 => Err("no release found".into()),
            c => Err(format!("GitHub answered {c}")),
        }
    }
}
