//! GPU capture via DXGI Desktop Duplication:
//!  * HDR-correct still capture (scRGB FP16 → tone-mapped sRGB)
//!  * H.264 screen recording through Media Foundation (hardware encoder when available)
//!  * an optional replay buffer that keeps the last N seconds as short MP4 segments on disk
//! Nothing here runs unless a recording / replay buffer is active.
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, Interface, PCSTR, s};

// ---------------------------------------------------------------- outputs

pub struct Out {
    adapter: IDXGIAdapter1,
    output: IDXGIOutput,
    pub rect: RECT,
    rotated: bool,
    pub hdr: bool,
    /// brightness of SDR white ("SDR content brightness" in Windows settings)
    pub sdr_nits: f32,
    /// brightest the panel shows (Windows HDR Calibration profile, else the monitor's report)
    pub max_nits: f32,
    /// where the two values came from, for `--hdr-info`
    pub source: String,
}

/// One active display path: its GDI name ("\\.\DISPLAY1"), SDR white level and ids.
struct PathInfo {
    name: Vec<u16>,
    white: Option<f32>,
    adapter: windows::Win32::Foundation::LUID,
    source_id: u32,
}

unsafe fn display_paths() -> Vec<PathInfo> {
    let (mut np, mut nm) = (0u32, 0u32);
    if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![std::mem::zeroed(); np as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![std::mem::zeroed(); nm as usize];
    if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS {
        return Vec::new();
    }
    let mut out = Vec::new();
    for p in &paths[..np as usize] {
        let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = std::mem::zeroed();
        src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        src.header.adapterId = p.sourceInfo.adapterId;
        src.header.id = p.sourceInfo.id;
        if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
            continue;
        }
        let mut wl: DISPLAYCONFIG_SDR_WHITE_LEVEL = std::mem::zeroed();
        wl.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
        wl.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
        wl.header.adapterId = p.targetInfo.adapterId;
        wl.header.id = p.targetInfo.id;
        // value is in thousandths of 80 nits
        let white = (DisplayConfigGetDeviceInfo(&mut wl.header) == 0 && wl.SDRWhiteLevel > 0).then(|| wl.SDRWhiteLevel as f32 / 1000.0 * 80.0);
        out.push(PathInfo { name: src.viewGdiDeviceName.iter().copied().take_while(|c| *c != 0).collect(), white, adapter: p.sourceInfo.adapterId, source_id: p.sourceInfo.id });
    }
    out
}

/// Peak and minimum luminance from the display's HDR color profile (the MHC2 tag
/// the Windows HDR Calibration app writes). None when there is no such profile.
unsafe fn calibrated_peak(adapter: windows::Win32::Foundation::LUID, source_id: u32) -> Option<(f32, String)> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    // ColorProfileGetDisplayDefault is Windows 11+, so look it up at run time
    type GetDefault = unsafe extern "system" fn(u32, windows::Win32::Foundation::LUID, u32, u32, u32, *mut *mut u16) -> i32;
    let lib = LoadLibraryW(crate::util::wz("mscms.dll").as_ptr());
    if lib.is_null() {
        return None;
    }
    let f = GetProcAddress(lib, c"ColorProfileGetDisplayDefault".as_ptr() as *const u8)?;
    let get: GetDefault = std::mem::transmute(f);
    let mut name: *mut u16 = std::ptr::null_mut();
    // scope: current user (1), then system (0); type ICC (0), subtype extended display (8 = HDR)
    let ok = [1u32, 0].iter().any(|scope| get(*scope, adapter, source_id, 0, 8, &mut name) >= 0 && !name.is_null());
    if !ok {
        return None;
    }
    let file = crate::util::from_wide(name);
    windows_sys::Win32::Foundation::LocalFree(name as *mut _);
    let dir = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let path = if file.contains('\\') { file.clone() } else { format!("{dir}\\System32\\spool\\drivers\\color\\{file}") };
    let icc = std::fs::read(&path).ok()?;
    let be32 = |o: usize| icc.get(o..o + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let count = be32(128)? as usize;
    for i in 0..count.min(256) {
        let e = 132 + i * 12;
        if icc.get(e..e + 4)? == b"MHC2" {
            let off = be32(e + 4)? as usize;
            // MHC2: sig, reserved, lut size, min luminance, peak luminance (s15Fixed16)
            let peak = be32(off + 16)? as i32 as f32 / 65536.0;
            return (peak > 1.0).then(|| (peak, file));
        }
    }
    None
}

pub fn outputs() -> Vec<Out> {
    let mut v = Vec::new();
    let mut paths: Option<Vec<PathInfo>> = None;
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return v };
        let mut ai = 0;
        while let Ok(a) = f.EnumAdapters1(ai) {
            ai += 1;
            let mut oi = 0;
            while let Ok(o) = a.EnumOutputs(oi) {
                oi += 1;
                if let Ok(d) = o.cast::<IDXGIOutput6>().and_then(|o6| o6.GetDesc1()) {
                    if !d.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    let hdr = d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    let (mut sdr, mut max, mut source) = (80.0, 80.0, String::from("SDR"));
                    if hdr {
                        let paths = paths.get_or_insert_with(|| display_paths());
                        let want: Vec<u16> = d.DeviceName.iter().copied().take_while(|c| *c != 0).collect();
                        // match by name; with a single display there's no doubt either way
                        let p = paths.iter().find(|p| p.name == want).or(if paths.len() == 1 { paths.first() } else { None });
                        let (white, from) = match p.and_then(|p| p.white) {
                            Some(w) => (w, "Windows SDR brightness setting"),
                            None => (200.0, "Windows default (setting not readable)"),
                        };
                        let calib = p.and_then(|p| calibrated_peak(p.adapter, p.source_id));
                        let (peak, pfrom) = match &calib {
                            Some((pk, file)) => (*pk, format!("HDR calibration profile {file}")),
                            None => (d.MaxLuminance, "monitor's reported peak".to_string()),
                        };
                        sdr = white.clamp(80.0, 1000.0);
                        max = peak.max(sdr * 1.25);
                        source = format!("SDR white {sdr:.0} nits ({from}), peak {max:.0} nits ({pfrom})");
                    }
                    v.push(Out {
                        adapter: a.clone(),
                        output: o,
                        rect: d.DesktopCoordinates,
                        rotated: d.Rotation != DXGI_MODE_ROTATION_IDENTITY && d.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED,
                        hdr,
                        sdr_nits: sdr,
                        max_nits: max,
                        source,
                    });
                } else if let Ok(d) = o.GetDesc() {
                    if !d.AttachedToDesktop.as_bool() {
                        continue;
                    }
                    v.push(Out {
                        adapter: a.clone(),
                        output: o,
                        rect: d.DesktopCoordinates,
                        rotated: d.Rotation != DXGI_MODE_ROTATION_IDENTITY && d.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED,
                        hdr: false,
                        sdr_nits: 80.0,
                        max_nits: 80.0,
                        source: "SDR".into(),
                    });
                }
            }
        }
    }
    v
}

unsafe fn device(adapter: &IDXGIAdapter1) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let (mut d, mut c) = (None, None);
    let r = D3D11CreateDevice(
        adapter,
        D3D_DRIVER_TYPE_UNKNOWN,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        None,
        D3D11_SDK_VERSION,
        Some(&mut d),
        None,
        Some(&mut c),
    );
    if r.is_err() {
        D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut d), None, Some(&mut c))?;
    }
    Ok((d.unwrap(), c.unwrap()))
}

unsafe fn duplicate(out: &IDXGIOutput, dev: &ID3D11Device) -> windows::core::Result<IDXGIOutputDuplication> {
    if let Ok(o5) = out.cast::<IDXGIOutput5>() {
        if let Ok(d) = o5.DuplicateOutput1(dev, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM]) {
            return Ok(d);
        }
    }
    out.cast::<IDXGIOutput1>()?.DuplicateOutput(dev)
}

/// `--hdr-info`: what Aperture detected for each monitor.
pub fn hdr_report() -> String {
    let mut s = String::from("Aperture HDR detection\r\n\r\n");
    for o in outputs() {
        let r = o.rect;
        s += &format!("Monitor at {},{} ({}x{}): {}\r\n  {}\r\n\r\n", r.left, r.top, r.right - r.left, r.bottom - r.top, if o.hdr { "HDR on" } else { "HDR off" }, o.source);
    }
    s += "Screenshots map SDR white to full white and roll HDR highlights off up to the peak.\r\n";
    s
}

// ---------------------------------------------------------------- HDR stills

fn half_lut() -> &'static [f32] {
    static L: OnceLock<Vec<f32>> = OnceLock::new();
    L.get_or_init(|| {
        (0..=u16::MAX)
            .map(|h| {
                let s = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
                let e = ((h >> 10) & 0x1F) as i32;
                let m = (h & 0x3FF) as f32;
                s * match e {
                    0 => m * 2f32.powi(-24),
                    31 => 65504.0,
                    _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
                }
            })
            .collect()
    })
}

fn srgb_lut() -> &'static [u8] {
    static L: OnceLock<Vec<u8>> = OnceLock::new();
    L.get_or_init(|| {
        (0..4096)
            .map(|i| {
                let c = i as f32 / 4095.0;
                let v = if c <= 0.003_130_8 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 };
                (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8
            })
            .collect()
    })
}

// ---- BT.2390 highlight roll-off (EETF) ----
// HDR is mapped into SDR by treating "SDR white" as the target peak: values well
// below white pass through unchanged, and everything between the knee and the
// brightest content is squeezed along a Hermite spline in PQ space, the
// perceptual scale HDR itself is encoded in. Applied to max(R,G,B) as one ratio
// for all three channels, so hues stay put.

const PQ_M1: f32 = 0.159_301_76;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 18.851_563;
const PQ_C3: f32 = 18.6875;

/// Nits → PQ signal (0..1, 10,000 nits = 1).
fn pq(nits: f32) -> f32 {
    let y = (nits / 10_000.0).max(0.0).powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * y) / (1.0 + PQ_C3 * y)).powf(PQ_M2)
}

/// PQ signal → nits.
fn pq_inv(e: f32) -> f32 {
    let p = e.clamp(0.0, 1.0).powf(1.0 / PQ_M2);
    ((p - PQ_C1).max(0.0) / (PQ_C2 - PQ_C3 * p)).powf(1.0 / PQ_M1) * 10_000.0
}

/// ITU-R BT.2390 EETF: maps `nits` from content peaking at `src_peak` onto a
/// display peaking at `dst_peak` (both in nits).
pub fn bt2390(nits: f32, src_peak: f32, dst_peak: f32) -> f32 {
    if src_peak <= dst_peak {
        return nits.min(dst_peak);
    }
    let lw = pq(src_peak);
    let e1 = pq(nits.min(src_peak)) / lw;
    let max_lum = pq(dst_peak) / lw;
    let ks = (1.5 * max_lum - 0.5).max(0.0);
    let e2 = if e1 < ks {
        e1
    } else {
        let t = (e1 - ks) / (1.0 - ks);
        let (t2, t3) = (t * t, t * t * t);
        (2.0 * t3 - 3.0 * t2 + 1.0) * ks + (t3 - 2.0 * t2 + t) * (1.0 - ks) + (-2.0 * t3 + 3.0 * t2) * max_lum
    };
    pq_inv(e2 * lw)
}

/// Where the BT.2390 curve starts bending, in nits (below it nothing changes).
fn bt2390_knee(src_peak: f32, dst_peak: f32) -> f32 {
    let lw = pq(src_peak);
    pq_inv((1.5 * pq(dst_peak) / lw - 0.5).max(0.0) * lw)
}

/// The EETF for one screenshot, tabulated: `ratio(m)` scales a pixel whose
/// brightest channel is `m` (1.0 = SDR white) so it ends up ≤ 1.0.
struct Eetf {
    /// brightest value present, relative to SDR white
    peak: f32,
    /// output / input for m = peak * i / (N - 1)
    table: Vec<f32>,
}

impl Eetf {
    const N: usize = 4096;
    fn new(peak: f32, sdr_nits: f32) -> Eetf {
        let peak = peak.max(1.0);
        let table = (0..Self::N)
            .map(|i| {
                let m = peak * i as f32 / (Self::N - 1) as f32;
                if m <= 0.0 {
                    return 1.0;
                }
                bt2390(m * sdr_nits, peak * sdr_nits, sdr_nits) / sdr_nits / m
            })
            .collect();
        Eetf { peak, table }
    }
    #[inline]
    fn ratio(&self, m: f32) -> f32 {
        if self.peak <= 1.0 {
            return 1.0; // nothing brighter than SDR white on screen
        }
        let m = m.min(self.peak); // the panel can't show more than its peak either
        let f = m / self.peak * (Self::N - 1) as f32;
        let i = (f as usize).min(Self::N - 2);
        let t = f - i as f32;
        self.table[i] * (1.0 - t) + self.table[i + 1] * t
    }
}

/// Re-captures every HDR monitor through Desktop Duplication (FP16) and writes
/// tone-mapped sRGB pixels into `dst` (the virtual-screen image GDI already filled).
/// SDR monitors are left untouched, so this costs nothing when HDR is off.
pub fn patch_hdr(vx: i32, vy: i32, vw: i32, vh: i32, dst: &mut [u32]) {
    patch_hdr_report(vx, vy, vw, vh, dst);
}

/// Same as `patch_hdr`, plus one line per HDR monitor saying what happened.
pub fn patch_hdr_report(vx: i32, vy: i32, vw: i32, vh: i32, dst: &mut [u32]) -> Vec<String> {
    let outs = outputs();
    let mut log = Vec::new();
    for o in outs.iter().filter(|o| o.hdr) {
        let at = format!("Monitor at {},{}", o.rect.left, o.rect.top);
        if o.rotated {
            log.push(format!("{at}: skipped (rotated monitors aren't corrected yet)"));
            continue;
        }
        let r = unsafe { grab_hdr(o, vx, vy, vw, vh, dst) };
        log.push(match r {
            Ok(msg) => format!("{at}: {msg}"),
            Err(e) => format!("{at}: HDR capture failed ({}), the plain Windows capture was kept", e.message()),
        });
    }
    log
}

unsafe fn grab_hdr(o: &Out, vx: i32, vy: i32, vw: i32, vh: i32, dst: &mut [u32]) -> windows::core::Result<String> {
    let (dev, ctx) = device(&o.adapter)?;
    let dup = duplicate(&o.output, &dev)?;
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut res: Option<IDXGIResource> = None;
    let mut ok = false;
    for _ in 0..5 {
        if dup.AcquireNextFrame(250, &mut info, &mut res).is_ok() {
            ok = true;
            break;
        }
    }
    if !ok {
        return Err(windows::core::Error::from_hresult(DXGI_ERROR_WAIT_TIMEOUT));
    }
    let tex: ID3D11Texture2D = res.unwrap().cast()?;
    let mut d = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut d);
    let sd = D3D11_TEXTURE2D_DESC {
        Width: d.Width,
        Height: d.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: d.Format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut st = None;
    dev.CreateTexture2D(&sd, None, Some(&mut st))?;
    let st = st.unwrap();
    ctx.CopyResource(&st, &tex);
    drop(tex);
    let _ = dup.ReleaseFrame();
    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
    ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
    let (w, h) = (d.Width as usize, d.Height as usize);
    let pitch = m.RowPitch as usize;
    let base = m.pData as *const u8;
    let ox = o.rect.left - vx;
    let oy = o.rect.top - vy;
    let mut msg = format!("got an 8-bit image ({:?}), the plain Windows capture was kept", d.Format);
    if d.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
        let hl = half_lut();
        let sl = srgb_lut();
        let scale = 80.0 / o.sdr_nits.max(1.0);
        // brightest value actually on screen (sampled), capped at what the panel can show
        let mut lmax = 0f32;
        for y in (0..h).step_by(3) {
            let row = std::slice::from_raw_parts(base.add(y * pitch) as *const u16, w * 4);
            for x in (0..w).step_by(3) {
                let p = &row[x * 4..x * 4 + 3];
                let mm = hl[p[0] as usize].max(hl[p[1] as usize]).max(hl[p[2] as usize]) * scale;
                lmax = lmax.max(mm);
            }
        }
        let lw = lmax.min(o.max_nits / o.sdr_nits.max(1.0)).max(1.0);
        let eetf = Eetf::new(lw, o.sdr_nits.max(1.0));
        let eetf = &eetf;
        msg = if lw > 1.0 {
            format!(
                "corrected from HDR ({w}x{h}): SDR white {:.0} nits; HDR highlights up to {:.0} nits fitted in with the BT.2390 curve (unchanged below {:.0} nits)",
                o.sdr_nits,
                lw * o.sdr_nits,
                bt2390_knee(lw * o.sdr_nits, o.sdr_nits)
            )
        } else {
            format!("corrected from HDR ({w}x{h}): SDR white {:.0} nits mapped to full white; nothing brighter was on screen, so colors are unchanged", o.sdr_nits)
        };
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
        let rows_per = h.div_ceil(threads);
        let dst_ptr = dst.as_mut_ptr() as usize;
        let base_u = base as usize;
        std::thread::scope(|sc| {
            for t in 0..threads {
                sc.spawn(move || {
                    let dst = dst_ptr as *mut u32;
                    for y in t * rows_per..((t + 1) * rows_per).min(h) {
                        let gy = y as i32 + oy;
                        if gy < 0 || gy >= vh {
                            continue;
                        }
                        let row = std::slice::from_raw_parts((base_u as *const u8).add(y * pitch) as *const u16, w * 4);
                        for x in 0..w {
                            let gx = x as i32 + ox;
                            if gx < 0 || gx >= vw {
                                continue;
                            }
                            let p = &row[x * 4..x * 4 + 3];
                            let mut r = (hl[p[0] as usize] * scale).max(0.0);
                            let mut g = (hl[p[1] as usize] * scale).max(0.0);
                            let mut b = (hl[p[2] as usize] * scale).max(0.0);
                            let k = eetf.ratio(r.max(g).max(b));
                            r *= k;
                            g *= k;
                            b *= k;
                            let q = |c: f32| sl[(c.min(1.0) * 4095.0) as usize] as u32;
                            *dst.add(gy as usize * vw as usize + gx as usize) = 0xFF00_0000 | (q(r) << 16) | (q(g) << 8) | q(b);
                        }
                    }
                });
            }
        });
    }
    // an 8-bit duplication of an HDR desktop is clipped (too bright), so the GDI
    // capture already in `dst` is the better picture: leave it
    ctx.Unmap(&st, 0);
    Ok(msg)
}

// ---------------------------------------------------------------- video engine

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
cbuffer C : register(b0) { float2 off; float hdr; float scale; float lw; float2 k; float pad; };
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float3 enc(float3 c) {
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return lerp(hi, lo, step(c, 0.0031308));
}
float pq(float nits) {
    float y = pow(max(nits / 10000.0, 0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * y) / (1 + 18.6875 * y), 78.84375);
}
float pq_inv(float e) {
    float p = pow(saturate(e), 1.0 / 78.84375);
    return pow(max(p - 0.8359375, 0) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125) * 10000.0;
}
float4 ps(float4 p : SV_Position) : SV_Target {
    float4 c;
    if (k.x > 1.001 || k.y > 1.001) {
        // downscale: box-average an n x n grid over the source footprint of this pixel
        int nx = clamp((int)ceil(k.x), 1, 4);
        int ny = clamp((int)ceil(k.y), 1, 4);
        float2 o = off + (p.xy - 0.5) * k;
        c = 0;
        for (int j = 0; j < ny; j++)
            for (int i = 0; i < nx; i++)
                c += src.Load(int3(int2(o + (float2(i, j) + 0.5) * k / float2(nx, ny)), 0));
        c /= nx * ny;
    } else {
        c = src.Load(int3(int2(p.xy + off), 0));
    }
    if (hdr > 0.5) {
        // BT.2390 EETF on max(R,G,B): SDR white is the target peak, `lw` (relative
        // to SDR white) the source peak; same curve as the screenshot path
        float3 l = max(c.rgb * scale, 0);
        float m = min(max(max(l.r, l.g), l.b), lw);
        if (m > 0 && lw > 1.0) {
            float sdr = 80.0 / scale;
            float pw = pq(lw * sdr);
            float e1 = pq(m * sdr) / pw;
            float ml = pq(sdr) / pw;
            float ks = max(1.5 * ml - 0.5, 0);
            float e2 = e1;
            if (e1 >= ks) {
                float t = (e1 - ks) / (1 - ks);
                float t2 = t * t, t3 = t2 * t;
                e2 = (2 * t3 - 3 * t2 + 1) * ks + (t3 - 2 * t2 + t) * (1 - ks) + (-2 * t3 + 3 * t2) * ml;
            }
            float outm = pq_inv(e2 * pw) / sdr;
            l *= outm / max(max(max(l.r, l.g), l.b), 1e-6);
        }
        return float4(enc(l), 1);
    }
    return float4(c.rgb, 1);
}
// RGB -> NV12 (BT.709, limited range) so the encoder gets its native format straight from the GPU
float4 psY(float4 p : SV_Position) : SV_Target {
    float3 c = src.Load(int3(int2(p.xy), 0)).rgb;
    return float4(dot(c, float3(0.2126, 0.7152, 0.0722)) * (219.0 / 255.0) + 16.0 / 255.0, 0, 0, 1);
}
float4 psUV(float4 p : SV_Position) : SV_Target {
    int2 q = int2(p.xy) * 2;
    float3 c = (src.Load(int3(q, 0)).rgb + src.Load(int3(q + int2(1, 0), 0)).rgb + src.Load(int3(q + int2(0, 1), 0)).rgb + src.Load(int3(q + int2(1, 1), 0)).rgb) * 0.25;
    float y = dot(c, float3(0.2126, 0.7152, 0.0722));
    return float4((c.b - y) / 1.8556 * (224.0 / 255.0) + 128.0 / 255.0, (c.r - y) / 1.5748 * (224.0 / 255.0) + 128.0 / 255.0, 0, 1);
}
// straight copy (encoders that take RGB)
float4 psCopy(float4 p : SV_Position) : SV_Target {
    return float4(src.Load(int3(int2(p.xy), 0)).rgb, 1);
}
"#;

pub const WM_MEDIA: u32 = 0x8000 + 7;

pub enum MediaEvent {
    Saved { path: PathBuf, secs: f64, clip: bool },
    Error(String),
}

static NOTIFY: AtomicUsize = AtomicUsize::new(0);
pub fn set_notify(hwnd: usize) {
    NOTIFY.store(hwnd, SeqCst);
}
pub fn report(e: MediaEvent) {
    notify(e)
}
fn notify(e: MediaEvent) {
    let p = Box::into_raw(Box::new(e)) as isize;
    unsafe {
        let _ = PostMessageW(Some(HWND(NOTIFY.load(SeqCst) as *mut _)), WM_MEDIA, WPARAM(0), LPARAM(p));
    }
}

fn mf_ready() -> bool {
    static M: OnceLock<bool> = OnceLock::new();
    *M.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() })
}

pub use crate::video::bitrate;

struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

struct Gpu {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    ps_copy: ID3D11PixelShader,
    cb: ID3D11Buffer,
    mgr: IMFDXGIDeviceManager,
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    let mut blob = None;
    D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), PCSTR::null(), None, None, entry, target, 0, 0, &mut blob, None)?;
    let b = blob.unwrap();
    Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
}

impl Gpu {
    unsafe fn new(adapter: &IDXGIAdapter1) -> windows::core::Result<Gpu> {
        let (dev, ctx) = device(adapter)?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let vsb = compile(s!("vs"), s!("vs_4_0"))?;
        let psb = compile(s!("ps"), s!("ps_4_0"))?;
        let pyb = compile(s!("psY"), s!("ps_4_0"))?;
        let puvb = compile(s!("psUV"), s!("ps_4_0"))?;
        let pcb = compile(s!("psCopy"), s!("ps_4_0"))?;
        let (mut vs, mut ps, mut cb, mut ps_y, mut ps_uv, mut ps_copy) = (None, None, None, None, None, None);
        dev.CreateVertexShader(&vsb, None, Some(&mut vs))?;
        dev.CreatePixelShader(&psb, None, Some(&mut ps))?;
        dev.CreatePixelShader(&pyb, None, Some(&mut ps_y))?;
        dev.CreatePixelShader(&puvb, None, Some(&mut ps_uv))?;
        dev.CreatePixelShader(&pcb, None, Some(&mut ps_copy))?;
        let bd = D3D11_BUFFER_DESC { ByteWidth: 32, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
        dev.CreateBuffer(&bd, None, Some(&mut cb))?;
        let mut token = 0u32;
        let mut mgr = None;
        MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
        let mgr = mgr.unwrap();
        mgr.ResetDevice(&dev, token)?;
        Ok(Gpu { dev, ctx, vs: vs.unwrap(), ps: ps.unwrap(), ps_y: ps_y.unwrap(), ps_uv: ps_uv.unwrap(), ps_copy: ps_copy.unwrap(), cb: cb.unwrap(), mgr })
    }
}

/// Says the video is BT.709 limited range, which is what the NV12 shader writes.
/// Without it players guess, and for small (SD-sized) recordings they guess
/// BT.601, which shifts reds and greens.
unsafe fn tag_color(t: &IMFMediaType) -> windows::core::Result<()> {
    t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
    t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
    t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
}

/// Encoder settings, best first. Variable bitrate: a still screen costs next to
/// nothing (the replay buffer runs all day, so this is most of its disk writes)
/// while motion may use up to twice the average. A keyframe every `key_secs`:
/// replay clips are cut at keyframes, so this is how close a clip's length is
/// to what was asked for. Encoders that refuse a setting get the next set; the
/// last one is empty (the encoder's own defaults).
unsafe fn encoder_settings(w: u32, h: u32, fps: u32, key_secs: u32) -> Vec<Option<IMFAttributes>> {
    let rate = bitrate(w, h, fps);
    let make = |vbr: bool| -> Option<IMFAttributes> {
        let mut a = None;
        MFCreateAttributes(&mut a, 4).ok()?;
        let a = a?;
        a.SetUINT32(&CODECAPI_AVEncMPVGOPSize, (fps * key_secs).max(1)).ok()?;
        if vbr {
            a.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32).ok()?;
            a.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, rate).ok()?;
            a.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, rate.saturating_mul(2)).ok()?;
        }
        Some(a)
    };
    vec![make(true), make(false), None]
}

unsafe fn make_writer(path: &Path, w: u32, h: u32, fps: u32, mgr: &IMFDXGIDeviceManager, nv12: bool, key_secs: u32) -> windows::core::Result<IMFSinkWriter> {
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 4)?;
    let attrs = attrs.unwrap();
    attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, mgr)?;
    attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
    attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_MPEG4)?;
    let wr = MFCreateSinkWriterFromURL(&HSTRING::from(path.as_os_str()), None, &attrs)?;
    let size = ((w as u64) << 32) | h as u64;
    let rate = ((fps as u64) << 32) | 1;
    let out = MFCreateMediaType()?;
    out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate(w, h, fps))?;
    out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    out.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
    out.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
    out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    let _ = tag_color(&out);
    let idx = wr.AddStream(&out)?;
    let inp = MFCreateMediaType()?;
    inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    inp.SetGUID(&MF_MT_SUBTYPE, if nv12 { &MFVideoFormat_NV12 } else { &MFVideoFormat_RGB32 })?;
    inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    inp.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
    inp.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
    inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    if nv12 {
        let _ = tag_color(&inp);
    }
    let mut set = Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
    for params in encoder_settings(w, h, fps, key_secs) {
        set = wr.SetInputMediaType(idx, &inp, params.as_ref());
        if set.is_ok() {
            break;
        }
    }
    set?;
    wr.BeginWriting()?;
    Ok(wr)
}

unsafe fn write_sample(wr: &IMFSinkWriter, s: &IMFSample, t: i64, dur: i64) -> windows::core::Result<()> {
    s.SetSampleTime(t)?;
    s.SetSampleDuration(dur)?;
    wr.WriteSample(0, s)
}

/// 100-ns timestamp of frame slot `tick` at `fps`. Computed from the slot number
/// each time (not by adding a rounded period), so long videos never drift.
fn ts(tick: u64, fps: u32) -> i64 {
    (tick as u128 * 10_000_000 / fps.max(1) as u128) as i64
}

static FINALIZING: AtomicUsize = AtomicUsize::new(0);

/// Outcome of an MP4 file being finished on another thread.
#[derive(Clone)]
struct Fin(Arc<(Mutex<Option<bool>>, std::sync::Condvar)>);

impl Fin {
    fn new() -> Fin {
        Fin(Arc::new((Mutex::new(None), std::sync::Condvar::new())))
    }
    fn set(&self, ok: bool) {
        *self.0.0.lock().unwrap() = Some(ok);
        self.0.1.notify_all();
    }
    fn done(&self) -> bool {
        self.0.0.lock().unwrap().is_some()
    }
    /// Waits (up to a minute) for the file to be finished; true if it worked.
    fn wait(&self) -> bool {
        let g = self.0.0.lock().unwrap();
        let (g, _) = self.0.1.wait_timeout_while(g, Duration::from_secs(60), |v| v.is_none()).unwrap();
        g.unwrap_or(false)
    }
}

fn spawn_finalize(wr: IMFSinkWriter, fin: Fin) {
    let b = SendBox(wr);
    std::thread::spawn(move || {
        let b = b;
        let ok = unsafe { b.0.Finalize().is_ok() };
        FINALIZING.fetch_sub(1, SeqCst);
        fin.set(ok);
    });
}

/// Work for an output's writer thread. Encoding happens there, never on the
/// capture thread, so a busy or just-started encoder can't hold up capture
/// (and through it every other recording on the same screen).
enum WMsg {
    Write(SendBox<(IMFSinkWriter, IMFSample)>, i64, i64),
    /// finish this writer once everything queued before it has been written
    Finalize(SendBox<IMFSinkWriter>, Fin),
}

fn writer_thread() -> Sender<WMsg> {
    let (tx, rx) = channel::<WMsg>();
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        for m in rx {
            match m {
                WMsg::Write(SendBox((wr, s)), t, d) => {
                    if unsafe { write_sample(&wr, &s, t, d) }.is_err() {
                        ST_ERR.fetch_add(1, SeqCst);
                    }
                }
                // (on its own thread: draining the encoder takes a while, and the
                // next segment's frames are already queued behind it)
                WMsg::Finalize(SendBox(wr), fin) => spawn_finalize(wr, fin),
            }
        }
    });
    tx
}

/// Finishes `wr` after the frames already queued for it.
fn finish(wq: &Sender<WMsg>, wr: IMFSinkWriter) -> Fin {
    let fin = Fin::new();
    FINALIZING.fetch_add(1, SeqCst);
    if let Err(std::sync::mpsc::SendError(WMsg::Finalize(SendBox(wr), f))) = wq.send(WMsg::Finalize(SendBox(wr), fin.clone())) {
        spawn_finalize(wr, f);
    }
    fin
}

/// On quit: stop every recording and replay buffer, and let in-flight MP4 files
/// finish writing (max ~6 s).
pub fn shutdown() {
    send_existing(|| Cmd::StopAll);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(6) {
        let engines_busy = ENGINES.lock().map(|g| g.iter().any(|e| !e.join.is_finished())).unwrap_or(false);
        if !engines_busy && FINALIZING.load(SeqCst) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("Aperture").join("replay"));
}

// ---- counters for the self-test
static ST_FRAMES: AtomicUsize = AtomicUsize::new(0);
static ST_BUSY: AtomicUsize = AtomicUsize::new(0);
static ST_LATE: AtomicUsize = AtomicUsize::new(0);
static ST_SLOW: AtomicUsize = AtomicUsize::new(0);
static ST_ERR: AtomicUsize = AtomicUsize::new(0);

pub fn stats() -> String {
    format!(
        "frames queued {}, skipped (encoder busy) {}, slots skipped (capture late) {}, write errors {}, slowest capture step {:.1} ms",
        ST_FRAMES.load(SeqCst),
        ST_BUSY.load(SeqCst),
        ST_LATE.load(SeqCst),
        ST_ERR.load(SeqCst),
        ST_SLOW.load(SeqCst) as f64 / 1000.0
    )
}

/// Replay segment length; clips are cut at segment/keyframe boundaries.
const SEG_SECS: u64 = 4;

struct Seg {
    path: PathBuf,
    /// first frame slot of the segment (in the replay's own fps)
    start: u64,
    frames: u64,
    fin: Option<Fin>,
}

struct Replay {
    secs: u32,
    res: u32,
    /// this buffer's own folder (a retuned buffer gets a new one, so cleaning up
    /// the old buffer never touches the new one's files)
    dir: PathBuf,
    seq: u64,
    cur: Option<(IMFSinkWriter, Seg)>,
    /// the next segment's writer, opened ahead of time on another thread
    next: Option<WriterRx>,
    done: VecDeque<Seg>,
    busy: Arc<AtomicUsize>,
    nv12: bool,
    /// the owning output's writer thread
    wq: Sender<WMsg>,
}

type WriterRx = Receiver<SendBox<windows::core::Result<IMFSinkWriter>>>;

enum Kind {
    /// waiting for its encoder, which starts on another thread so capture (and
    /// any recording or replay already running) never pauses for it
    Opening {
        rx: WriterRx,
        then: Box<dyn FnOnce(IMFSinkWriter, Sender<WMsg>) -> Kind>,
        reply: Sender<Result<(), String>>,
        replay: bool,
        /// the file being created, and for a replay buffer its folder (cleaned up if abandoned)
        path: PathBuf,
        dir: Option<PathBuf>,
    },
    Record { id: u64, path: PathBuf, wr: IMFSinkWriter },
    Replay(Replay),
}

impl Kind {
    fn is_replay(&self) -> bool {
        matches!(self, Kind::Replay(_) | Kind::Opening { replay: true, .. })
    }
}

/// Opens an encoder + MP4 writer on another thread.
/// Keyframe spacing: replay segments 1 s (clip cuts land within a second of the
/// asked length), recordings 2 s (quick seeking, a little smaller).
const KEY_SECS_REPLAY: u32 = 1;
const KEY_SECS_RECORD: u32 = 2;

unsafe fn open_async(path: &Path, w: u32, h: u32, fps: u32, g: &Gpu, nv12: bool, key_secs: u32) -> WriterRx {
    let path = path.to_path_buf();
    let mgr = SendBox(g.mgr.clone());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mgr = mgr;
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let r = unsafe { make_writer(&path, w, h, fps, &mgr.0, nv12, key_secs) };
        let _ = tx.send(SendBox(r));
    });
    rx
}

type Views = (ID3D11RenderTargetView, Option<ID3D11RenderTargetView>);
type Pool = Vec<(ID3D11Texture2D, ID3D11RenderTargetView, Option<ID3D11RenderTargetView>)>;

/// Where encoder input frames come from.
enum Surfaces {
    /// Media Foundation's sample allocator: a surface is handed out again only
    /// once the encoder has let go of it, so a frame still waiting in the
    /// encoder's queue is never painted over (that showed up as frames jumping
    /// back and forth).
    Alloc { alloc: IMFVideoSampleAllocatorEx, views: Vec<((usize, u32), Views)> },
    /// fallback when the allocator isn't available: a fixed ring of textures
    Ring { pool: Pool, i: usize },
}

struct Consumer {
    kind: Kind,
    /// this output's own frame rate and clock: a recording and the replay buffer
    /// can run at different rates on the same capture
    fps: u32,
    t0: Instant,
    /// next frame slot; slot n is due at t0 + n / fps
    tick: u64,
    /// slot of the last encoded frame (unchanged screens are skipped: variable frame rate)
    last: Option<u64>,
    /// desktop update counter when the last frame was encoded
    seen: u64,
    off: (f32, f32),
    origin: (i32, i32), // screen coords of top-left
    /// source pixels per output pixel (1.0 = native resolution)
    k: (f32, f32),
    w: u32,
    h: u32,
    nv12: bool,
    surf: Surfaces,
    /// frames are composed here first (cursor drawn via GDI), then converted
    stage: (ID3D11Texture2D, ID3D11RenderTargetView, ID3D11ShaderResourceView),
    /// this output's writer thread
    wq: Sender<WMsg>,
}

impl Consumer {
    fn due(&self) -> Instant {
        self.t0 + Duration::from_nanos((self.tick as u128 * 1_000_000_000 / self.fps.max(1) as u128) as u64)
    }
}

enum Cmd {
    Record { id: u64, rect: RECT, path: PathBuf, fps: u32, res: u32, reply: Sender<Result<(), String>> },
    Stop { id: u64 },
    Replay { secs: u32, fps: u32, res: u32, dir: PathBuf, reply: Sender<Result<(), String>> },
    StopReplay,
    SaveClip { path: PathBuf },
    StopAll,
}

struct EngineHandle {
    tx: Sender<Cmd>,
    rect: RECT,
    id: u64,
    join: JoinHandle<()>,
}

/// One capture engine per monitor; every recording and the replay buffer on that
/// monitor share its screen capture.
static ENGINES: Mutex<Vec<EngineHandle>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

fn monitor_for(rect: &RECT) -> Option<RECT> {
    let (cx, cy) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    outputs()
        .into_iter()
        .find(|o| cx >= o.rect.left && cx < o.rect.right && cy >= o.rect.top && cy < o.rect.bottom)
        .map(|o| o.rect)
}

fn send(mon: RECT, mut cmd: Cmd) {
    let mut g = ENGINES.lock().unwrap();
    g.retain(|e| !e.join.is_finished());
    if let Some(e) = g.iter().find(|e| e.rect == mon) {
        match e.tx.send(cmd) {
            Ok(()) => return,
            Err(std::sync::mpsc::SendError(c)) => cmd = c,
        }
    }
    g.retain(|e| e.rect != mon);
    let (tx, rx) = channel();
    let _ = tx.send(cmd);
    let id = NEXT_ID.fetch_add(1, SeqCst) as u64;
    let join = std::thread::spawn(move || engine(id, mon, rx));
    g.push(EngineHandle { tx, rect: mon, id, join });
}

fn send_existing(cmd: impl Fn() -> Cmd) {
    let g = ENGINES.lock().unwrap();
    for e in g.iter() {
        let _ = e.tx.send(cmd());
    }
}

/// An engine about to exit takes itself off the list first (under the lock, so
/// no command can slip in afterwards) and hands back whatever arrived meanwhile.
fn retire(id: u64, rx: &Receiver<Cmd>) -> Vec<Cmd> {
    ENGINES.lock().unwrap().retain(|e| e.id != id);
    rx.try_iter().collect()
}

pub fn primary_rect() -> RECT {
    outputs().into_iter().find(|o| o.rect.left == 0 && o.rect.top == 0).map(|o| o.rect).unwrap_or_default()
}

// ---- public API (called from the UI thread) ----

/// Starts recording `rect` (screen coords, clamped to one monitor). Returns a recording id.
/// `res` caps the video height in pixels (0 = native); it never upscales.
pub fn start_record(rect: RECT, path: PathBuf, fps: u32, res: u32) -> Result<u64, String> {
    let mon = monitor_for(&rect).ok_or("No monitor found for that area")?;
    let id = NEXT_ID.fetch_add(1, SeqCst) as u64;
    let (rtx, rrx) = channel();
    send(mon, Cmd::Record { id, rect, path, fps: fps.clamp(1, 240), res, reply: rtx });
    rrx.recv_timeout(Duration::from_secs(10)).map_err(|_| "The video encoder didn't start".to_string())??;
    Ok(id)
}

pub fn stop_record(id: u64) {
    send_existing(|| Cmd::Stop { id });
}

/// Starts the replay buffer, or retunes the running one (a new frame rate or
/// resolution swaps in a fresh buffer). Returns at once; the answer arrives on
/// the receiver. Calls are applied in the order they are made.
pub fn request_replay(secs: u32, fps: u32, res: u32, dir: PathBuf) -> Receiver<Result<(), String>> {
    // leftovers from a previous run that didn't shut down cleanly
    static CLEAN: std::sync::Once = std::sync::Once::new();
    CLEAN.call_once(|| {
        let _ = std::fs::remove_dir_all(&dir);
    });
    let (rtx, rrx) = channel();
    send(primary_rect(), Cmd::Replay { secs, fps: fps.clamp(1, 240), res, dir, reply: rtx });
    rrx
}

pub fn start_replay(secs: u32, fps: u32, res: u32, dir: PathBuf) -> Result<(), String> {
    request_replay(secs, fps, res, dir).recv_timeout(Duration::from_secs(10)).map_err(|_| "The video encoder didn't start".to_string())?
}

pub fn stop_replay() {
    send_existing(|| Cmd::StopReplay);
}

pub fn save_clip(path: PathBuf) {
    send_existing(|| Cmd::SaveClip { path: path.clone() });
}

// ---- engine thread ----

pub use crate::video::scaled_size;

unsafe fn make_consumer(g: &Gpu, out_rect: &RECT, rect: RECT, res: u32, fps: u32, kind_fn: impl FnOnce(u32, u32, bool) -> Kind) -> Result<Consumer, String> {
    let ow = out_rect.right - out_rect.left;
    let oh = out_rect.bottom - out_rect.top;
    let mut l = (rect.left - out_rect.left).clamp(0, ow);
    let mut t = (rect.top - out_rect.top).clamp(0, oh);
    let mut r = (rect.right - out_rect.left).clamp(0, ow);
    let mut b = (rect.bottom - out_rect.top).clamp(0, oh);
    // encoders want even sizes and a sane minimum
    for (a, z, max) in [(&mut l, &mut r, ow), (&mut t, &mut b, oh)] {
        if *z - *a < 64 {
            *z = (*a + 64).min(max);
            *a = (*z - 64).max(0);
        }
        if (*z - *a) % 2 == 1 {
            if *z < max { *z += 1 } else { *a -= 1 }
        }
    }
    let (sw, sh) = ((r - l) as u32, (b - t) as u32);
    let (w, h) = scaled_size(sw, sh, res);
    let k = (sw as f32 / w as f32, sh as f32 / h as f32);
    let stage = stage_target(g, w, h).map_err(|e| e.message())?;
    let nv12 = nv12_ok(g, w, h);
    let surf = match allocator(g, w, h, nv12) {
        Some(s) => s,
        None => Surfaces::Ring { pool: ring(g, w, h, nv12).map_err(|e| e.message())?, i: 0 },
    };
    let kind = kind_fn(w, h, nv12);
    Ok(Consumer {
        kind,
        fps,
        t0: Instant::now(),
        tick: 0,
        last: None,
        seen: 0,
        off: (l as f32, t as f32),
        origin: (out_rect.left + l, out_rect.top + t),
        k,
        w,
        h,
        nv12,
        surf,
        stage,
        wq: writer_thread(),
    })
}

fn tex_desc(w: u32, h: u32, format: DXGI_FORMAT, bind: u32, misc: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    }
}

/// The BGRA canvas a frame is composed on (GDI-compatible for the mouse pointer).
unsafe fn stage_target(g: &Gpu, w: u32, h: u32) -> windows::core::Result<(ID3D11Texture2D, ID3D11RenderTargetView, ID3D11ShaderResourceView)> {
    let d = tex_desc(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32);
    let mut st = None;
    g.dev.CreateTexture2D(&d, None, Some(&mut st))?;
    let st = st.unwrap();
    let (mut rtv, mut srv) = (None, None);
    g.dev.CreateRenderTargetView(&st, None, Some(&mut rtv))?;
    g.dev.CreateShaderResourceView(&st, None, Some(&mut srv))?;
    Ok((st, rtv.unwrap(), srv.unwrap()))
}

/// Render-target views for an encoder surface: luma + chroma planes for NV12,
/// one view otherwise. `slice` is the array slice for texture arrays.
unsafe fn views(g: &Gpu, tex: &ID3D11Texture2D, nv12: bool, slice: u32) -> Option<Views> {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    tex.GetDesc(&mut d);
    let desc = |f: DXGI_FORMAT| {
        if d.ArraySize > 1 {
            D3D11_RENDER_TARGET_VIEW_DESC {
                Format: f,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2DArray: D3D11_TEX2D_ARRAY_RTV { MipSlice: 0, FirstArraySlice: slice, ArraySize: 1 } },
            }
        } else {
            D3D11_RENDER_TARGET_VIEW_DESC {
                Format: f,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } },
            }
        }
    };
    if nv12 {
        let (mut y, mut uv) = (None, None);
        g.dev.CreateRenderTargetView(tex, Some(&desc(DXGI_FORMAT_R8_UNORM)), Some(&mut y)).ok()?;
        g.dev.CreateRenderTargetView(tex, Some(&desc(DXGI_FORMAT_R8G8_UNORM)), Some(&mut uv)).ok()?;
        Some((y?, uv))
    } else {
        let mut v = None;
        g.dev.CreateRenderTargetView(tex, Some(&desc(d.Format)), Some(&mut v)).ok()?;
        Some((v?, None))
    }
}

/// Can this GPU render straight into NV12 (the encoder's native format)?
unsafe fn nv12_ok(g: &Gpu, w: u32, h: u32) -> bool {
    let mut tex = None;
    if g.dev.CreateTexture2D(&tex_desc(w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET.0 as u32, 0), None, Some(&mut tex)).is_err() {
        return false;
    }
    tex.is_some_and(|t| views(g, &t, true, 0).is_some())
}

unsafe fn allocator(g: &Gpu, w: u32, h: u32, nv12: bool) -> Option<Surfaces> {
    let mut p = std::ptr::null_mut();
    MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p).ok()?;
    let alloc = IMFVideoSampleAllocatorEx::from_raw(p);
    alloc.SetDirectXManager(&g.mgr).ok()?;
    let mut attrs = None;
    MFCreateAttributes(&mut attrs, 1).ok()?;
    let attrs = attrs?;
    attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32).ok()?;
    let mt = MFCreateMediaType().ok()?;
    mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
    mt.SetGUID(&MF_MT_SUBTYPE, if nv12 { &MFVideoFormat_NV12 } else { &MFVideoFormat_RGB32 }).ok()?;
    mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok()?;
    mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64).ok()?;
    // grows on demand while the encoder holds frames, up to the maximum
    alloc.InitializeSampleAllocatorEx(4, 16, &attrs, &mt).ok()?;
    let mut s = Surfaces::Alloc { alloc, views: Vec::new() };
    // make sure its surfaces can actually be drawn into
    surface(g, &mut s, nv12)?;
    Some(s)
}

unsafe fn ring(g: &Gpu, w: u32, h: u32, nv12: bool) -> windows::core::Result<Pool> {
    let fmt = if nv12 { DXGI_FORMAT_NV12 } else { DXGI_FORMAT_B8G8R8A8_UNORM };
    let mut pool = Vec::new();
    for _ in 0..8 {
        let mut tex = None;
        g.dev.CreateTexture2D(&tex_desc(w, h, fmt, D3D11_BIND_RENDER_TARGET.0 as u32, 0), None, Some(&mut tex))?;
        let tex = tex.unwrap();
        let (a, b) = views(g, &tex, nv12, 0).ok_or_else(|| windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))?;
        pool.push((tex, a, b));
    }
    Ok(pool)
}

/// A free encoder surface, wrapped in a sample. None while every surface is
/// still queued in the encoder (that frame is skipped rather than stalling capture).
unsafe fn surface(g: &Gpu, s: &mut Surfaces, nv12: bool) -> Option<(IMFSample, Views)> {
    match s {
        Surfaces::Alloc { alloc, views: cache } => {
            let sample = alloc.AllocateSample().ok()?;
            let buf = sample.GetBufferByIndex(0).ok()?;
            let db: IMFDXGIBuffer = buf.cast().ok()?;
            let mut p = std::ptr::null_mut();
            db.GetResource(&ID3D11Texture2D::IID, &mut p).ok()?;
            let tex = ID3D11Texture2D::from_raw(p);
            let slice = db.GetSubresourceIndex().unwrap_or(0);
            let key = (tex.as_raw() as usize, slice);
            let v = match cache.iter().find(|c| c.0 == key) {
                Some(c) => c.1.clone(),
                None => {
                    let v = views(g, &tex, nv12, slice)?;
                    cache.push((key, v.clone()));
                    v
                }
            };
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                if let Ok(l) = b2.GetContiguousLength() {
                    let _ = buf.SetCurrentLength(l);
                }
            }
            Some((sample, v))
        }
        Surfaces::Ring { pool, i } => {
            let (tex, a, b) = pool[*i].clone();
            *i = (*i + 1) % pool.len();
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &tex, 0, false).ok()?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
                if let Ok(l) = b2.GetContiguousLength() {
                    let _ = buf.SetCurrentLength(l);
                }
            }
            let sample = MFCreateSample().ok()?;
            sample.AddBuffer(&buf).ok()?;
            Some((sample, (a, b)))
        }
    }
}

struct CursorCache {
    h: isize,
    hot: (i32, i32),
    size: (i32, i32),
}

unsafe fn viewport(w: u32, h: u32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }
}

/// Draws the current desktop (scaled, HDR tone-mapped, with the mouse pointer)
/// into a free encoder surface. None when the encoder has no free surface.
unsafe fn render(g: &Gpu, srv: &ID3D11ShaderResourceView, hdr: (bool, f32, f32), c: &mut Consumer, cur: &mut CursorCache) -> Option<IMFSample> {
    let (sample, (out_rtv, uv_rtv)) = surface(g, &mut c.surf, c.nv12)?;
    let (canvas, rtv, ssrv) = c.stage.clone();
    let cb: [f32; 8] = [c.off.0, c.off.1, if hdr.0 { 1.0 } else { 0.0 }, hdr.1, hdr.2, c.k.0, c.k.1, 0.0];
    g.ctx.UpdateSubresource(&g.cb, 0, None, cb.as_ptr() as *const _, 0, 0);
    g.ctx.OMSetRenderTargets(Some(&[Some(rtv)]), None);
    g.ctx.RSSetViewports(Some(&[viewport(c.w, c.h)]));
    g.ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    g.ctx.IASetInputLayout(None);
    g.ctx.VSSetShader(&g.vs, None);
    g.ctx.PSSetShader(&g.ps, None);
    g.ctx.PSSetShaderResources(0, Some(&[Some(srv.clone())]));
    g.ctx.PSSetConstantBuffers(0, Some(&[Some(g.cb.clone())]));
    g.ctx.Draw(3, 0);
    g.ctx.OMSetRenderTargets(None, None);
    g.ctx.PSSetShaderResources(0, Some(&[None]));
    // mouse pointer (Desktop Duplication frames don't contain it)
    let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    if GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & CURSOR_SHOWING.0 != 0 && !ci.hCursor.is_invalid() {
        if cur.h != ci.hCursor.0 as isize {
            let mut ii = ICONINFO::default();
            if GetIconInfo(HICON(ci.hCursor.0), &mut ii).is_ok() {
                cur.hot = (ii.xHotspot as i32, ii.yHotspot as i32);
                cur.size = (GetSystemMetrics(SM_CXCURSOR), GetSystemMetrics(SM_CYCURSOR));
                let mut bm = BITMAP::default();
                let (hb, tall) = if !ii.hbmColor.is_invalid() { (ii.hbmColor, false) } else { (ii.hbmMask, true) };
                if !hb.is_invalid() && GetObjectW(hb.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut _)) != 0 {
                    // a monochrome cursor stacks its AND and XOR masks in one bitmap
                    cur.size = (bm.bmWidth, if tall { bm.bmHeight / 2 } else { bm.bmHeight });
                }
                if !ii.hbmMask.is_invalid() {
                    let _ = DeleteObject(ii.hbmMask.into());
                }
                if !ii.hbmColor.is_invalid() {
                    let _ = DeleteObject(ii.hbmColor.into());
                }
            }
            cur.h = ci.hCursor.0 as isize;
        }
        // positions and size follow the output scale so the pointer keeps its on-screen proportions
        let x = ((ci.ptScreenPos.x - cur.hot.0 - c.origin.0) as f32 / c.k.0).round() as i32;
        let y = ((ci.ptScreenPos.y - cur.hot.1 - c.origin.1) as f32 / c.k.1).round() as i32;
        let (cw, chh) = (((cur.size.0 as f32 / c.k.0).round() as i32).max(1), ((cur.size.1 as f32 / c.k.1).round() as i32).max(1));
        if x > -64 && y > -64 && x < c.w as i32 && y < c.h as i32 {
            if let Ok(s1) = canvas.cast::<IDXGISurface1>() {
                if let Ok(hdc) = s1.GetDC(false) {
                    let scaled = c.k.0 > 1.001 || c.k.1 > 1.001;
                    let _ = DrawIconEx(hdc, x, y, HICON(ci.hCursor.0), if scaled { cw } else { 0 }, if scaled { chh } else { 0 }, 0, None, DI_NORMAL);
                    let _ = s1.ReleaseDC(None);
                }
            }
        }
    }
    // canvas -> encoder surface (RGB -> NV12 on the GPU when supported)
    g.ctx.PSSetShaderResources(0, Some(&[Some(ssrv)]));
    g.ctx.OMSetRenderTargets(Some(&[Some(out_rtv)]), None);
    g.ctx.RSSetViewports(Some(&[viewport(c.w, c.h)]));
    match uv_rtv {
        Some(uv) => {
            g.ctx.PSSetShader(&g.ps_y, None);
            g.ctx.Draw(3, 0);
            g.ctx.OMSetRenderTargets(Some(&[Some(uv)]), None);
            g.ctx.RSSetViewports(Some(&[viewport(c.w / 2, c.h / 2)]));
            g.ctx.PSSetShader(&g.ps_uv, None);
            g.ctx.Draw(3, 0);
        }
        None => {
            g.ctx.PSSetShader(&g.ps_copy, None);
            g.ctx.Draw(3, 0);
        }
    }
    g.ctx.OMSetRenderTargets(None, None);
    g.ctx.PSSetShaderResources(0, Some(&[None]));
    Some(sample)
}

fn seg_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("seg_{seq:08}.mp4"))
}

/// Opens the next segment's writer on another thread (encoder start-up takes a
/// while and must not hold up capture).
unsafe fn prepare_next(rp: &mut Replay, g: &Gpu, w: u32, h: u32, fps: u32) {
    if rp.next.is_none() {
        rp.next = Some(open_async(&seg_path(&rp.dir, rp.seq + 1), w, h, fps, g, rp.nv12, KEY_SECS_REPLAY));
    }
}

/// Swap to the next segment writer. `force` waits for it if it isn't ready yet.
unsafe fn rotate(rp: &mut Replay, g: &Gpu, w: u32, h: u32, fps: u32, next_tick: u64, force: bool) {
    prepare_next(rp, g, w, h, fps);
    let ready = match &rp.next {
        Some(rx) => {
            if force {
                rx.recv_timeout(Duration::from_secs(5)).ok()
            } else {
                rx.try_recv().ok()
            }
        }
        None => None,
    };
    let Some(SendBox(res)) = ready else { return };
    rp.next = None;
    let Ok(wr) = res else { return };
    rp.seq += 1;
    let seg = Seg { path: seg_path(&rp.dir, rp.seq), start: next_tick, frames: 0, fin: None };
    if let Some((old, mut s)) = rp.cur.replace((wr, seg)) {
        s.fin = Some(finish(&rp.wq, old));
        rp.done.push_back(s);
    }
    // keep a writer standing by, so the next swap (or a clip save) is instant
    prepare_next(rp, g, w, h, fps);
    // drop segments that are older than the buffer needs
    let keep_ticks = (rp.secs as u64 + SEG_SECS) * fps as u64;
    let mut old = Vec::new();
    while let Some(f) = rp.done.front() {
        let finished = f.fin.as_ref().is_none_or(|f| f.done());
        if next_tick.saturating_sub(f.start + f.frames) > keep_ticks && rp.busy.load(SeqCst) == 0 && finished {
            old.push(rp.done.pop_front().unwrap().path);
        } else {
            break;
        }
    }
    if !old.is_empty() {
        // (deleting can block for a while, e.g. while antivirus looks at the file)
        std::thread::spawn(move || {
            for p in old {
                let _ = std::fs::remove_file(p);
            }
        });
    }
}

/// Stops a replay buffer: its writers finish on other threads, then its folder goes.
unsafe fn retire_replay(mut rp: Replay) {
    let mut fins = Vec::new();
    if let Some((wr, _)) = rp.cur.take() {
        fins.push(finish(&rp.wq, wr));
    }
    // a writer still being opened: wait for it and close it too
    let next = rp.next.take().map(SendBox);
    for s in rp.done.iter_mut() {
        if let Some(f) = s.fin.take() {
            fins.push(f);
        }
    }
    let dir = rp.dir.clone();
    let busy = rp.busy.clone();
    std::thread::spawn(move || {
        let next = next;
        if let Some(SendBox(rx)) = next {
            if let Ok(SendBox(Ok(wr))) = rx.recv_timeout(Duration::from_secs(5)) {
                let _ = unsafe { wr.Finalize() };
            }
        }
        for f in fins {
            f.wait();
        }
        let t = Instant::now();
        while busy.load(SeqCst) > 0 && t.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_dir_all(dir);
    });
}

/// Ends a consumer. A recording finishes writing on another thread, then the UI
/// hears about it; a replay buffer is cleaned up; one still opening is abandoned.
unsafe fn end(c: Consumer) {
    let secs = c.tick as f64 / c.fps as f64;
    match c.kind {
        Kind::Record { path, wr, .. } => {
            let fin = finish(&c.wq, wr);
            std::thread::spawn(move || {
                if fin.wait() {
                    notify(MediaEvent::Saved { path, secs, clip: false });
                } else {
                    notify(MediaEvent::Error("The recording couldn't be finished".into()));
                }
            });
        }
        Kind::Replay(rp) => retire_replay(rp),
        Kind::Opening { rx, reply, path, dir, replay, .. } => {
            // a replay buffer replaced while starting isn't an error: the newer one takes over
            let _ = reply.send(if replay { Ok(()) } else { Err("Stopped before it started".into()) });
            let rx = SendBox(rx);
            std::thread::spawn(move || {
                let rx = rx;
                if let Ok(SendBox(Ok(wr))) = rx.0.recv_timeout(Duration::from_secs(10)) {
                    let _ = unsafe { wr.Finalize() };
                }
                let _ = match dir {
                    Some(d) => std::fs::remove_dir_all(d),
                    None => std::fs::remove_file(path),
                };
            });
        }
    }
}

fn hdr_of(o: &Out) -> (bool, f32, f32) {
    (o.hdr, 80.0 / o.sdr_nits.max(1.0), o.max_nits / o.sdr_nits.max(1.0))
}

fn engine(id: u64, mon: RECT, rx: Receiver<Cmd>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // 1 ms timer resolution while capturing: frame waits would otherwise be
        // rounded to the 15.6 ms system tick, which makes frame pacing uneven
        windows::Win32::Media::timeBeginPeriod(1);
        run_engine(id, mon, &rx);
        windows::Win32::Media::timeEndPeriod(1);
        // whatever arrived while shutting down goes to a fresh engine
        for c in retire(id, &rx) {
            match c {
                Cmd::Record { .. } | Cmd::Replay { .. } => send(mon, c),
                _ => {}
            }
        }
    }
}

unsafe fn run_engine(id: u64, mon: RECT, rx: &Receiver<Cmd>) {
    let fail_all = |msg: &str| {
        for c in retire(id, rx) {
            if let Cmd::Record { reply, .. } | Cmd::Replay { reply, .. } = c {
                let _ = reply.send(Err(msg.to_string()));
            }
        }
    };
    let Some(out) = outputs().into_iter().find(|o| o.rect == mon) else {
        return fail_all("Monitor not found");
    };
    if !mf_ready() {
        return fail_all("Media Foundation isn't available (Windows N edition?)");
    }
    let g = match Gpu::new(&out.adapter) {
        Ok(g) => g,
        Err(e) => return fail_all(&format!("GPU setup failed: {}", e.message())),
    };
    let mut dup = match duplicate(&out.output, &g.dev) {
        Ok(d) => Some(d),
        Err(e) => return fail_all(&format!("Screen capture unavailable: {}", e.message())),
    };
    let mut out = out;
    let mut hdr = hdr_of(&out);
    let mut consumers: Vec<Consumer> = Vec::new();
    let mut desk: Option<(ID3D11Texture2D, ID3D11ShaderResourceView, DXGI_FORMAT)> = None;
    let mut cur = CursorCache { h: 0, hot: (0, 0), size: (32, 32) };
    // counts desktop updates (picture or pointer); a frame is encoded only when it moved on
    let mut serial: u64 = 1;
    let mut idle_since: Option<Instant> = None;
    // Display changes (HDR on/off, resolution, monitors) make DXGI's view stale;
    // a stale duplication can go silent, which used to freeze replay clips on an
    // old picture. Watch for both.
    let mut factory = CreateDXGIFactory1::<IDXGIFactory1>().ok();
    let mut last_check = Instant::now();
    let mut last_frame = Instant::now();
    loop {
        // ---- commands
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Cmd::Record { id, rect, path, fps, res, reply } => {
                    let mut reply = Some(reply);
                    let r = make_consumer(&g, &out.rect, rect, res, fps, |w, h, nv12| Kind::Opening {
                        rx: open_async(&path, w, h, fps, &g, nv12, KEY_SECS_RECORD),
                        then: Box::new({
                            let path = path.clone();
                            move |wr, _| Kind::Record { id, path, wr }
                        }),
                        reply: reply.take().unwrap(),
                        replay: false,
                        path: path.clone(),
                        dir: None,
                    });
                    match r {
                        Ok(c) => consumers.push(c),
                        Err(e) => {
                            if let Some(rp) = reply {
                                let _ = rp.send(Err(e));
                            }
                        }
                    }
                }
                Cmd::Stop { id } => {
                    if let Some(i) = consumers.iter().position(|c| matches!(&c.kind, Kind::Record { id: x, .. } if *x == id)) {
                        end(consumers.remove(i));
                    }
                }
                Cmd::Replay { secs, fps, res, dir, reply } => {
                    if let Some(i) = consumers.iter().position(|c| c.kind.is_replay()) {
                        if consumers[i].fps == fps {
                            if let Kind::Replay(rp) = &mut consumers[i].kind {
                                if rp.res == res {
                                    rp.secs = secs; // only the length changed: keep what's buffered
                                    let _ = reply.send(Ok(()));
                                    continue;
                                }
                            }
                        }
                        // new frame rate or resolution (or still starting): swap in a fresh buffer
                        end(consumers.remove(i));
                    }
                    let sdir = dir.join(format!("b{}", NEXT_ID.fetch_add(1, SeqCst)));
                    let _ = std::fs::create_dir_all(&sdir);
                    let p = seg_path(&sdir, 0);
                    let mut reply = Some(reply);
                    let r = make_consumer(&g, &out.rect, out.rect, res, fps, |w, h, nv12| Kind::Opening {
                        rx: open_async(&p, w, h, fps, &g, nv12, KEY_SECS_REPLAY),
                        then: Box::new({
                            let (p, sdir) = (p.clone(), sdir.clone());
                            move |wr, wq| {
                                Kind::Replay(Replay {
                                    secs,
                                    res,
                                    dir: sdir,
                                    seq: 0,
                                    cur: Some((wr, Seg { path: p, start: 0, frames: 0, fin: None })),
                                    next: None,
                                    done: VecDeque::new(),
                                    busy: Arc::new(AtomicUsize::new(0)),
                                    nv12,
                                    wq,
                                })
                            }
                        }),
                        reply: reply.take().unwrap(),
                        replay: true,
                        path: p.clone(),
                        dir: Some(sdir.clone()),
                    });
                    match r {
                        Ok(c) => consumers.push(c),
                        Err(e) => {
                            let _ = std::fs::remove_dir_all(&sdir);
                            if let Some(rp) = reply {
                                let _ = rp.send(Err(e));
                            }
                        }
                    }
                }
                Cmd::StopReplay => {
                    if let Some(i) = consumers.iter().position(|c| c.kind.is_replay()) {
                        end(consumers.remove(i));
                    }
                }
                Cmd::StopAll => {
                    for c in consumers.drain(..) {
                        end(c);
                    }
                }
                Cmd::SaveClip { path } => {
                    let Some(c) = consumers.iter_mut().find(|c| matches!(c.kind, Kind::Replay(_))) else {
                        if consumers.iter().any(|c| c.kind.is_replay()) {
                            notify(MediaEvent::Error("Replay clips are still starting, try again in a moment".into()));
                        }
                        continue;
                    };
                    let (w, h, fps, tick) = (c.w, c.h, c.fps, c.tick);
                    let Kind::Replay(rp) = &mut c.kind else { continue };
                    // close the segment being written so it can be read back
                    rotate(rp, &g, w, h, fps, tick, true);
                    let cutoff = tick.saturating_sub(rp.secs as u64 * fps as u64);
                    let mut segs = Vec::new();
                    for s in rp.done.iter_mut() {
                        if s.start + s.frames > cutoff && s.frames > 0 {
                            segs.push((s.path.clone(), s.start, s.fin.clone()));
                        }
                    }
                    let busy = rp.busy.clone();
                    busy.fetch_add(1, SeqCst);
                    std::thread::spawn(move || {
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                        let mut list = Vec::new();
                        for (p, st, fin) in segs {
                            if let Some(f) = fin {
                                f.wait();
                            }
                            list.push((p, st));
                        }
                        let r = merge(&list, cutoff, fps, &path);
                        busy.fetch_sub(1, SeqCst);
                        match r {
                            Ok(secs) => notify(MediaEvent::Saved { path, secs, clip: true }),
                            Err(e) => notify(MediaEvent::Error(format!("Couldn't save the clip: {}", e.message()))),
                        }
                    });
                }
            }
        }
        // ---- encoders that finished starting up
        let mut i = 0;
        while i < consumers.len() {
            let ready = match &consumers[i].kind {
                Kind::Opening { rx, .. } => match rx.try_recv() {
                    Ok(SendBox(r)) => Some(r),
                    Err(std::sync::mpsc::TryRecvError::Empty) => None,
                    Err(_) => Some(Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL))),
                },
                _ => None,
            };
            let Some(r) = ready else {
                i += 1;
                continue;
            };
            let mut c = consumers.remove(i);
            let Kind::Opening { then, reply, path, dir, .. } = c.kind else { unreachable!() };
            match r {
                Ok(wr) => {
                    c.kind = then(wr, c.wq.clone());
                    // the clock starts with the first frame the encoder can take
                    c.t0 = Instant::now();
                    let _ = reply.send(Ok(()));
                    consumers.insert(i, c);
                    i += 1;
                }
                Err(e) => {
                    let _ = match dir {
                        Some(d) => std::fs::remove_dir_all(d),
                        None => std::fs::remove_file(path),
                    };
                    let _ = reply.send(Err(e.message()));
                }
            }
        }
        if consumers.is_empty() {
            // linger briefly so back-to-back commands reuse the engine
            let since = *idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() > Duration::from_millis(400) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }
        idle_since = None;

        // ---- keep the capture healthy
        if last_check.elapsed() > Duration::from_millis(500) {
            last_check = Instant::now();
            if factory.as_ref().is_some_and(|f| !f.IsCurrent().as_bool()) {
                // the display setup changed: find this monitor again and re-read its HDR values
                factory = CreateDXGIFactory1::<IDXGIFactory1>().ok();
                let (cx, cy) = ((out.rect.left + out.rect.right) / 2, (out.rect.top + out.rect.bottom) / 2);
                let all = outputs();
                let fresh = all.iter().position(|o| o.rect == out.rect).or_else(|| all.iter().position(|o| cx >= o.rect.left && cx < o.rect.right && cy >= o.rect.top && cy < o.rect.bottom));
                if let Some(i) = fresh {
                    out = all.into_iter().nth(i).unwrap();
                    hdr = hdr_of(&out);
                }
                dup = None;
            }
            // No new picture for a long while: reconnect, in case the duplication
            // silently died. (Not sooner: re-creating it costs a visible hitch,
            // and a still screen legitimately sends nothing.)
            if dup.is_some() && last_frame.elapsed() > Duration::from_secs(10) {
                dup = duplicate(&out.output, &g.dev).ok();
                last_frame = Instant::now();
            }
        }

        // ---- grab desktop updates until the next frame is due
        let opening = |c: &Consumer| matches!(c.kind, Kind::Opening { .. });
        // (only encoders still starting: keep the desktop picture fresh meanwhile)
        let due = consumers.iter().filter(|c| !opening(c)).map(|c| c.due()).min().unwrap_or_else(|| Instant::now() + Duration::from_millis(5));
        let left = due.saturating_duration_since(Instant::now());
        let wait = left.as_micros().div_ceil(1000) as u32;
        let Some(d) = &dup else {
            dup = duplicate(&out.output, &g.dev).ok();
            if dup.is_none() {
                std::thread::sleep(Duration::from_millis(100));
                // still failing: the output object itself may be stale
                if let Some(o) = outputs().into_iter().find(|o| o.rect == out.rect) {
                    hdr = hdr_of(&o);
                    out = o;
                }
            }
            last_frame = Instant::now();
            continue;
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match d.AcquireNextFrame(wait, &mut info, &mut res) {
            Ok(()) => {
                if let Some(Ok(t)) = res.map(|r| r.cast::<ID3D11Texture2D>()) {
                    let mut td = D3D11_TEXTURE2D_DESC::default();
                    t.GetDesc(&mut td);
                    let need_new = match &desk {
                        Some((dt, _, f)) => {
                            let mut dd = D3D11_TEXTURE2D_DESC::default();
                            dt.GetDesc(&mut dd);
                            *f != td.Format || dd.Width != td.Width || dd.Height != td.Height
                        }
                        None => true,
                    };
                    if need_new {
                        let nd = tex_desc(td.Width, td.Height, td.Format, D3D11_BIND_SHADER_RESOURCE.0 as u32, 0);
                        let mut nt = None;
                        if g.dev.CreateTexture2D(&nd, None, Some(&mut nt)).is_ok() {
                            let nt = nt.unwrap();
                            let mut srv = None;
                            if g.dev.CreateShaderResourceView(&nt, None, Some(&mut srv)).is_ok() {
                                desk = Some((nt, srv.unwrap(), td.Format));
                            }
                        }
                    }
                    if info.LastPresentTime != 0 || need_new {
                        if let Some((dt, _, _)) = &desk {
                            g.ctx.CopyResource(dt, &t);
                        }
                    }
                }
                if info.LastPresentTime != 0 || info.LastMouseUpdateTime != 0 {
                    serial += 1;
                }
                if info.LastPresentTime != 0 {
                    last_frame = Instant::now();
                }
                let _ = d.ReleaseFrame();
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
            Err(_) => {
                // access lost (UAC, lock screen, mode change) or anything else: reconnect
                dup = None;
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        }
        let now = Instant::now();
        if now < due {
            continue;
        }
        let Some((_, srv, fmt)) = &desk else { continue };
        let is_hdr = *fmt == DXGI_FORMAT_R16G16B16A16_FLOAT;
        for c in consumers.iter_mut() {
            if opening(c) || c.due() > now {
                continue;
            }
            let started = Instant::now();
            let (slot, fps, w, h) = (c.tick, c.fps, c.w, c.h);
            let dur = ts(slot + 1, fps) - ts(slot, fps);
            // encode only when something changed (plus a heartbeat twice a second)
            let want = c.last.is_none_or(|l| serial != c.seen || slot >= l + (fps as u64 / 2).max(1));
            if want {
                match render(&g, srv, (is_hdr, hdr.1, hdr.2), c, &mut cur) {
                    Some(sample) => {
                        let target = match &c.kind {
                            Kind::Record { wr, .. } => Some((wr.clone(), ts(slot, fps))),
                            Kind::Replay(rp) => rp.cur.as_ref().map(|(wr, seg)| (wr.clone(), ts(slot, fps) - ts(seg.start, fps))),
                            Kind::Opening { .. } => None,
                        };
                        // hand the frame to the writer thread; the timestamp is the
                        // capture time, however long the encoder takes
                        let ok = target.is_some_and(|(wr, t)| c.wq.send(WMsg::Write(SendBox((wr, sample)), t, dur)).is_ok());
                        if ok {
                            c.last = Some(slot);
                            c.seen = serial;
                            ST_FRAMES.fetch_add(1, SeqCst);
                        }
                    }
                    // every surface is still in the encoder: skip, the next slot retries
                    None => {
                        ST_BUSY.fetch_add(1, SeqCst);
                    }
                }
            }
            if let Kind::Replay(rp) = &mut c.kind {
                let mut full = false;
                if let Some((_, seg)) = &mut rp.cur {
                    seg.frames = slot + 1 - seg.start;
                    full = seg.frames >= SEG_SECS * fps as u64;
                }
                prepare_next(rp, &g, w, h, fps);
                if full {
                    rotate(rp, &g, w, h, fps, slot + 1, false);
                }
            }
            c.tick += 1;
            // fell behind (e.g. a stall)? skip ahead instead of bursting frames
            let now_tick = (c.t0.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64;
            if now_tick > c.tick + 2 {
                ST_LATE.fetch_add((now_tick - c.tick) as usize, SeqCst);
                c.tick = now_tick;
            }
            ST_SLOW.fetch_max(started.elapsed().as_micros() as usize, SeqCst);
        }
    }
}

/// Joins replay segments into one MP4 without re-encoding, starting at the last
/// keyframe before `cutoff_tick`.
unsafe fn merge(segs: &[(PathBuf, u64)], cutoff_tick: u64, fps: u32, out: &Path) -> windows::core::Result<f64> {
    let period = ts(1, fps);
    let cutoff = ts(cutoff_tick, fps);
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut wr: Option<IMFSinkWriter> = None;
    let mut base: Option<i64> = None;
    let mut pending: Vec<(IMFSample, i64)> = Vec::new();
    let mut last = 0i64;
    if let Some(dir) = out.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    for (path, start) in segs {
        let Ok(reader) = MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None) else { continue };
        if wr.is_none() {
            let ty = reader.GetNativeMediaType(stream, 0)?;
            let w = MFCreateSinkWriterFromURL(&HSTRING::from(out.as_os_str()), None, None)?;
            w.AddStream(&ty)?;
            w.SetInputMediaType(0, &ty, None)?;
            w.BeginWriting()?;
            wr = Some(w);
        }
        let w = wr.as_ref().unwrap();
        let off = ts(*start, fps);
        loop {
            let mut flags = 0u32;
            let mut sample: Option<IMFSample> = None;
            if reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)).is_err() {
                break;
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(s) = sample else { continue };
            let gt = off + s.GetSampleTime().unwrap_or(0);
            let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            if base.is_none() {
                if gt < cutoff {
                    if key {
                        pending.clear();
                    }
                    if key || !pending.is_empty() {
                        pending.push((s, gt));
                    }
                    continue;
                }
                if pending.is_empty() && !key {
                    continue;
                }
                let b = pending.first().map(|p| p.1).unwrap_or(gt);
                base = Some(b);
                for (ps, pt) in pending.drain(..) {
                    ps.SetSampleTime(pt - b)?;
                    w.WriteSample(0, &ps)?;
                }
            }
            let b = base.unwrap();
            s.SetSampleTime(gt - b)?;
            w.WriteSample(0, &s)?;
            last = gt - b;
        }
    }
    let Some(w) = wr else { return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)) };
    if base.is_none() {
        let b = pending.first().map(|p| p.1).unwrap_or(0);
        for (ps, pt) in pending.drain(..) {
            ps.SetSampleTime(pt - b)?;
            w.WriteSample(0, &ps)?;
            last = pt - b;
        }
    }
    w.Finalize()?;
    Ok((last + period) as f64 / 1e7)
}

/// Dev helper (`--probe in.mp4 out.png`): decodes the middle frame of a video and
/// writes it as PNG plus `out.png.txt` with "frames WxH".
pub fn probe(input: &str, out: &str) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if !mf_ready() {
            return;
        }
        let mut attrs = None;
        let _ = MFCreateAttributes(&mut attrs, 1);
        let attrs = attrs.unwrap();
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let Ok(r) = MFCreateSourceReaderFromURL(&HSTRING::from(input), &attrs) else { return };
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let t = MFCreateMediaType().unwrap();
        let _ = t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32);
        if r.SetCurrentMediaType(stream, None, &t).is_err() {
            return;
        }
        let cur = r.GetCurrentMediaType(stream).unwrap();
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let (w, h) = ((size >> 32) as i32, (size & 0xFFFF_FFFF) as i32);
        let mut frames: Vec<IMFSample> = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut s = None;
            if r.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut s)).is_err() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if let Some(s) = s {
                frames.push(s);
                if frames.len() > 400 {
                    frames.remove(0);
                }
            }
        }
        let n = frames.len();
        let _ = std::fs::write(format!("{out}.txt"), format!("{n} {w}x{h}"));
        let Some(s) = frames.get(n / 2) else { return };
        let Ok(buf) = s.ConvertToContiguousBuffer() else { return };
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        if buf.Lock(&mut p, None, Some(&mut len)).is_err() {
            return;
        }
        let (aw, ah) = ((w + 15) & !15, (h + 15) & !15);
        let pitch = if len as i32 == aw * ah * 4 { aw * 4 } else { (len as i32 / h.max(1)).max(w * 4) } as isize;
        let mut px = Vec::with_capacity((w * h) as usize);
        for y in 0..h as isize {
            let row = p.offset(y * pitch) as *const u32;
            px.extend(std::slice::from_raw_parts(row, w as usize).iter().map(|v| v | 0xFF00_0000));
        }
        let _ = std::fs::write(format!("{out}.txt"), format!("{n} {w}x{h} pitch={pitch} len={len}"));
        let _ = buf.Unlock();
        let img = crate::util::Img { w, h, px, alpha: false };
        let _ = std::fs::write(out, crate::gfx::encode_png(&img));
    }
}

/// Dev helper for the self-test: decodes every frame of `input` and follows the
/// test window's moving bar (screen 40,40; bar moves 7 px per drawn frame, wraps
/// at 300) to find frames that go backwards (flicker), repeats and stalls. `ox, oy`
/// is the video's top-left on screen.
pub fn analyze(input: &str, ox: i32, oy: i32) -> String {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if !mf_ready() {
            return "Media Foundation unavailable".into();
        }
        let mut attrs = None;
        let _ = MFCreateAttributes(&mut attrs, 1);
        let attrs = attrs.unwrap();
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let Ok(r) = MFCreateSourceReaderFromURL(&HSTRING::from(input), &attrs) else { return format!("can't open {input}") };
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let t = MFCreateMediaType().unwrap();
        let _ = t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32);
        if r.SetCurrentMediaType(stream, None, &t).is_err() {
            return "can't decode to RGB32".into();
        }
        let cur = r.GetCurrentMediaType(stream).unwrap();
        let size = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        let (w, h) = ((size >> 32) as i32, (size & 0xFFFF_FFFF) as i32);
        let (mut n, mut first_t, mut last_t) = (0u64, None::<i64>, 0i64);
        let mut gaps: Vec<i64> = Vec::new();
        let mut prev_x: Option<i32> = None;
        let (mut back, mut same, mut stall, mut seen) = (0u32, 0u32, 0u32, 0u32);
        let mut back_at: Vec<f64> = Vec::new();
        let mut stall_at: Vec<(f64, i32)> = Vec::new();
        loop {
            let mut flags = 0u32;
            let mut s = None;
            let mut ts = 0i64;
            if r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut s)).is_err() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            let Some(s) = s else { continue };
            n += 1;
            if first_t.is_some() {
                gaps.push(ts - last_t);
            } else {
                first_t = Some(ts);
            }
            last_t = ts;
            let Ok(buf) = s.ConvertToContiguousBuffer() else { continue };
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            if buf.Lock(&mut p, None, Some(&mut len)).is_err() {
                continue;
            }
            let pitch = (len as i32 / h.max(1)).max(w * 4) as isize;
            // middle of the bar's height, inside the test window
            let y = 140 - oy;
            let mut x_found = None;
            if y >= 0 && y < h {
                let row = p.offset(y as isize * pitch) as *const u32;
                for x in 0..300 {
                    let vx = 40 + x - ox;
                    if vx < 0 || vx >= w {
                        continue;
                    }
                    let px = *row.add(vx as usize);
                    let (rr, gg, bb) = ((px >> 16) & 255, (px >> 8) & 255, px & 255);
                    let d = (rr as i32 - 0x20).abs() + (gg as i32 - 0x20).abs() + (bb as i32 - 0x20).abs();
                    if d > 60 {
                        x_found = Some(x);
                        break;
                    }
                }
            }
            let _ = buf.Unlock();
            if let Some(x) = x_found {
                seen += 1;
                if let Some(px) = prev_x {
                    let dx = (x - px).rem_euclid(294);
                    if dx == 0 {
                        same += 1;
                    } else if dx > 150 {
                        back += 1;
                        if back_at.len() < 12 {
                            back_at.push(ts as f64 / 1e7);
                        }
                    } else if dx > 7 * 6 && px < 230 && x > 60 {
                        // (frames next to the wrap-around are ambiguous: ignored)
                        stall += 1;
                        if stall_at.len() < 40 {
                            stall_at.push(((ts as f64 / 1e5).round() / 100.0, dx / 7));
                        }
                    }
                }
                prev_x = Some(x);
            }
        }
        gaps.sort();
        let dur = (last_t - first_t.unwrap_or(0)) as f64 / 1e7;
        let med = gaps.get(gaps.len() / 2).copied().unwrap_or(0) as f64 / 1e4;
        let maxg = gaps.last().copied().unwrap_or(0) as f64 / 1e4;
        let p99 = gaps.get(gaps.len() * 99 / 100).copied().unwrap_or(0) as f64 / 1e4;
        let neg = gaps.iter().filter(|g| **g <= 0).count();
        let mb = std::fs::metadata(input).map(|m| m.len() as f64 / 1e6).unwrap_or(0.0);
        format!(
            "{input}\n  {n} frames {w}x{h}, {dur:.2}s, {mb:.2} MB ({:.1} Mbit/s); frame gap median {med:.1}ms p99 {p99:.1}ms max {maxg:.1}ms; non-increasing timestamps {neg}\n  {}\n  bar seen in {seen} frames: backwards {back} {back_at:?}, repeated {same}, jumps >6 steps {stall} (at s, steps) {stall_at:?}",
            mb * 8.0 / dur.max(0.001),
            keyframes(input)
        )
    }
}

/// Keyframes in the compressed stream (how far a clip cut can land from where it was asked for).
unsafe fn keyframes(input: &str) -> String {
    let Ok(r) = MFCreateSourceReaderFromURL(&HSTRING::from(input), None) else { return "keyframes: can't open".into() };
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut keys: Vec<i64> = Vec::new();
    loop {
        let mut flags = 0u32;
        let mut s: Option<IMFSample> = None;
        let mut t = 0i64;
        if r.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut t), Some(&mut s)).is_err() || flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        if s.is_some_and(|s| s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0) {
            keys.push(t);
        }
    }
    let gap = keys.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(0) as f64 / 1e7;
    let ty = r.GetNativeMediaType(stream, 0).ok();
    let get = |k: &GUID| ty.as_ref().and_then(|t| t.GetUINT32(k).ok());
    format!(
        "keyframes {} (longest gap {gap:.2}s); color: matrix {:?} range {:?} primaries {:?}",
        keys.len(),
        get(&MF_MT_YUV_MATRIX),
        get(&MF_MT_VIDEO_NOMINAL_RANGE),
        get(&MF_MT_VIDEO_PRIMARIES)
    )
}

#[allow(dead_code)]
fn _guid_used(_: GUID) {}
