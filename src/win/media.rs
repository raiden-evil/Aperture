//! Screen video and HDR-correct screenshots, via DXGI Desktop Duplication:
//!  * HDR still capture (scRGB FP16 → tone-mapped sRGB)
//!  * screen recordings and the replay buffer ("clip the last N seconds"),
//!    encoded to H.264 on the graphics card (see `capture`, `encoder`, `sink`)
//! Nothing here runs unless a recording or the replay buffer is active.
use super::capture::{self, Cmd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_SUCCESS, HMODULE, HWND, LPARAM, LUID, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{GUID, HSTRING, Interface};

// ---------------------------------------------------------------- outputs

#[derive(Clone)]
pub struct Out {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) output: IDXGIOutput,
    /// GDI device name ("\\.\DISPLAY1"): stays the same across display changes
    pub name: String,
    /// the graphics adapter it's connected to, and its PCI vendor id
    pub luid: LUID,
    pub vendor: u32,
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
            let (luid, vendor) = a.GetDesc1().map(|d| (d.AdapterLuid, d.VendorId)).unwrap_or_default();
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
                        name: String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').to_string(),
                        luid,
                        vendor,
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
                        name: String::from_utf16_lossy(&d.DeviceName).trim_end_matches('\0').to_string(),
                        luid,
                        vendor,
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

pub(crate) unsafe fn device(adapter: &IDXGIAdapter1) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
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

pub(crate) unsafe fn duplicate(out: &IDXGIOutput, dev: &ID3D11Device) -> windows::core::Result<IDXGIOutputDuplication> {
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

// ---------------------------------------------------------------- video

pub const WM_MEDIA: u32 = 0x8000 + 7;

pub enum MediaEvent {
    Saved { path: PathBuf, secs: f64, clip: bool },
    /// a recording ended on its own (couldn't start, or broke off): the UI drops
    /// it. `saved`: the file with what was recorded until then, and its length
    RecordFailed { id: u64, msg: String, saved: Option<(PathBuf, f64)> },
    Error(String),
}

static NOTIFY: AtomicUsize = AtomicUsize::new(0);
pub fn set_notify(hwnd: usize) {
    NOTIFY.store(hwnd, SeqCst);
}
pub fn report(e: MediaEvent) {
    notify(e)
}
pub(crate) fn notify(e: MediaEvent) {
    let p = Box::into_raw(Box::new(e));
    unsafe {
        if PostMessageW(Some(HWND(NOTIFY.load(SeqCst) as *mut _)), WM_MEDIA, WPARAM(0), LPARAM(p as isize)).is_err() {
            drop(Box::from_raw(p));
        }
    }
}

fn mf_ready() -> bool {
    static M: OnceLock<bool> = OnceLock::new();
    *M.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() })
}

pub use crate::video::{bitrate, scaled_size};

/// Moves COM objects between threads (they are used by one thread at a time).
pub(crate) struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}

/// 100-ns timestamp of frame slot `slot` at `fps`.
pub(crate) fn ts(slot: u64, fps: u32) -> i64 {
    (slot as u128 * 10_000_000 / fps.max(1) as u128) as i64
}

/// The frame slot a 100-ns timestamp falls on.
pub(crate) fn slot_of(t: i64, fps: u32) -> u64 {
    ((t.max(0) as u128 * fps.max(1) as u128 + 5_000_000) / 10_000_000) as u64
}

/// Notes what the video engine does and what goes wrong, to
/// %TEMP%\\Aperture\\video.log (kept small) and to the console when there is one.
pub(crate) fn log(msg: impl AsRef<str>) {
    use std::io::Write;
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _g = LOCK.lock();
    let msg = msg.as_ref();
    let mut now: windows_sys::Win32::Foundation::SYSTEMTIME = unsafe { std::mem::zeroed() };
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now) };
    let line = format!("{:02}-{:02} {:02}:{:02}:{:02}.{:03} {msg}\r\n", now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond, now.wMilliseconds);
    let _ = std::io::stderr().write_all(line.as_bytes());
    let dir = std::env::temp_dir().join("Aperture");
    let path = dir.join("video.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024) {
        let _ = std::fs::rename(&path, dir.join("video.old.log"));
    }
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Work that must finish before the app quits (files being written).
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
pub(crate) struct Busy(());
impl Busy {
    pub(crate) fn new() -> Busy {
        ACTIVE.fetch_add(1, SeqCst);
        Busy(())
    }
}
impl Drop for Busy {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, SeqCst);
    }
}

// ---- counters for the self-test
pub(crate) static ST_FRAMES: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ST_BUSY: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ST_LATE: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ST_SLOW: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ST_ERR: AtomicUsize = AtomicUsize::new(0);
pub(crate) static ST_ENC_ERR: AtomicUsize = AtomicUsize::new(0);

pub fn stats() -> String {
    format!(
        "frames encoded {}, skipped (encoder busy) {}, slots skipped (capture late) {}, capture reconnects {}, encoder failures {}, slowest frame step {:.1} ms",
        ST_FRAMES.load(SeqCst),
        ST_BUSY.load(SeqCst),
        ST_LATE.load(SeqCst),
        ST_ERR.load(SeqCst),
        ST_ENC_ERR.load(SeqCst),
        ST_SLOW.load(SeqCst) as f64 / 1000.0
    )
}

pub fn primary_rect() -> RECT {
    outputs().into_iter().find(|o| o.rect.left == 0 && o.rect.top == 0).map(|o| o.rect).unwrap_or_default()
}

fn primary_name() -> String {
    let all = outputs();
    all.iter().find(|o| o.rect.left == 0 && o.rect.top == 0).or(all.first()).map(|o| o.name.clone()).unwrap_or_default()
}

// ---- public API (called from the UI thread; nothing here waits)

/// Starts recording `rect` (screen coordinates, kept to one monitor) and
/// returns its id at once. `res` caps the video height (0 = native; never
/// upscales). If it can't start, `MediaEvent::RecordFailed` follows.
pub fn start_record(rect: RECT, path: PathBuf, fps: u32, res: u32) -> Result<u64, String> {
    if !mf_ready() {
        return Err("Media Foundation isn't available (Windows N edition without the Media Feature Pack?)".into());
    }
    let (cx, cy) = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    let mon = outputs().into_iter().find(|o| cx >= o.rect.left && cx < o.rect.right && cy >= o.rect.top && cy < o.rect.bottom).ok_or("No monitor found for that area")?;
    let id = capture::next_id();
    capture::send(&mon.name, Cmd::Record { id, rect, path, fps: fps.clamp(1, 240), res });
    Ok(id)
}

/// Stops a recording; `MediaEvent::Saved` follows once the file is complete.
pub fn stop_record(id: u64) {
    capture::send_all(|| Cmd::Stop { id });
}

/// Starts the replay buffer, or retunes the running one (a new frame rate or
/// resolution starts a fresh buffer; a new length keeps what's buffered).
/// Returns at once; the answer arrives on the receiver. If it can't start, it
/// keeps trying in the background (e.g. at sign-in, or after a driver update).
pub fn request_replay(secs: u32, fps: u32, res: u32, dir: PathBuf) -> Receiver<Result<(), String>> {
    // leftovers from a run that ended abruptly (buffer files delete themselves,
    // except after power loss)
    static CLEAN: std::sync::Once = std::sync::Once::new();
    CLEAN.call_once(|| {
        let _ = std::fs::remove_dir_all(&dir);
    });
    let (rtx, rrx) = channel();
    if !mf_ready() {
        let _ = rtx.send(Err("Media Foundation isn't available (Windows N edition without the Media Feature Pack?)".into()));
        return rrx;
    }
    capture::send(&primary_name(), Cmd::Replay { secs, fps: fps.clamp(1, 240), res, dir, reply: rtx });
    rrx
}

pub fn start_replay(secs: u32, fps: u32, res: u32, dir: PathBuf) -> Result<(), String> {
    request_replay(secs, fps, res, dir).recv_timeout(Duration::from_secs(12)).map_err(|_| "The video encoder didn't start".to_string())?
}

pub fn stop_replay() {
    capture::stop_replay();
}

/// Saves the replay buffer's last seconds to `path` (or "path (2)" etc. when
/// taken). `MediaEvent::Saved` or `Error` follows.
pub fn save_clip(path: PathBuf) {
    if !capture::save_clip(path) {
        notify(MediaEvent::Error("Replay clips aren't running".into()));
    }
}

/// Gets the hardware encoder ready in the background (its first start in a
/// process is slow), so the first recording begins the moment it's asked for.
pub fn warm_up() {
    std::thread::spawn(|| unsafe {
        use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_LOWEST};
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        if !mf_ready() {
            return;
        }
        let all = outputs();
        if let Some(o) = all.iter().find(|o| o.rect.left == 0 && o.rect.top == 0).or(all.first()) {
            super::encoder::warm_up(o.luid, o.vendor);
        }
    });
}

/// On quit: stops everything and lets files being written finish (max ~8 s).
pub fn shutdown() {
    capture::send_all(|| Cmd::StopAll);
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(8) {
        if !capture::running() && ACTIVE.load(SeqCst) == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("Aperture").join("replay"));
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
