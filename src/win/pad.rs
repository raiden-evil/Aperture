//! Controllers and other button devices as global shortcuts: Xbox pads (and any
//! pad Steam Input or DS4Windows presents as one) through XInput; PlayStation pads,
//! Stream Decks, the Steam Controller and any other HID device with buttons
//! (generic gamepads, joysticks, button boxes, pedals) through Raw Input.
//!
//! A shortcut is a chord of up to three buttons on one device family ("L1 + Cross").
//! It fires when its last button goes down while the others are held; the longest
//! matching chord wins, so "Cross" alone and "L1 + Cross" can both be bound.
//! Controller input can't be swallowed: the game or app still sees the press.
//!
//! Nothing here runs unless a controller shortcut is bound (with global shortcuts
//! on) or a shortcut is being recorded: no Raw Input registration, no polling.
use crate::app::{WM_ACTION, WM_BIND_RECORDED};
use crate::config::*;
use crate::hook::{OVERRIDE, RECORD};
use crate::util::wz;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Mutex, OnceLock, RwLock};
use windows_sys::Win32::Devices::HumanInterfaceDevice::*;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows_sys::Win32::UI::Input::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

static MAIN: AtomicUsize = AtomicUsize::new(0);
static WIN: AtomicUsize = AtomicUsize::new(0);
/// controller shortcuts: (chord, action 1..=6)
static BINDS: RwLock<Vec<(Bind, usize)>> = RwLock::new(Vec::new());
static ANY_BOUND: AtomicBool = AtomicBool::new(false);
/// the chord just recorded, picked up by Settings after WM_BIND_RECORDED
static RECORDED: Mutex<Option<Bind>> = Mutex::new(None);
/// lParam of WM_BIND_RECORDED when the shortcut came from here
pub const FROM_PAD: isize = 1;
const WM_PAD_REFRESH: u32 = WM_APP + 41;
const TIMER_XINPUT: usize = 1;
/// XInput is polled at ~60 Hz; empty slots are looked at every ~2 s (it's slow for them).
const XINPUT_MS: u32 = 16;
const XINPUT_RESCAN: u32 = 120;

const VID_SONY: u32 = 0x054C;
const VID_ELGATO: u32 = 0x0FD9;
const VID_VALVE: u32 = 0x28DE;
const DS5_PIDS: [u32; 2] = [0x0CE6, 0x0DF2];
const STEAM_CONTROLLER_PIDS: [u32; 2] = [0x1102, 0x1142];

pub fn set_binds(b: &[[Bind; SLOTS]; 6]) {
    let v: Vec<(Bind, usize)> = b.iter().enumerate().flat_map(|(i, row)| row.iter().filter(|s| s.is_pad()).map(move |s| (*s, i + 1))).collect();
    ANY_BOUND.store(!v.is_empty(), SeqCst);
    if let Ok(mut g) = BINDS.write() {
        *g = v;
    }
    refresh();
}

/// Listen or stop listening to match the shortcuts and the recording state.
pub fn refresh() {
    let w = WIN.load(SeqCst);
    if w != 0 {
        unsafe { PostMessageW(w as HWND, WM_PAD_REFRESH, 0, 0) };
    }
}

pub fn take_recorded() -> Option<Bind> {
    RECORDED.lock().ok()?.take()
}

fn wanted() -> bool {
    RECORD.load(SeqCst) || (ANY_BOUND.load(SeqCst) && OVERRIDE.load(SeqCst))
}

pub fn start(main: HWND) {
    MAIN.store(main as usize, SeqCst);
    std::thread::spawn(|| unsafe {
        let hinst = GetModuleHandleW(null());
        let cls = wz("AperturePad");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
        RegisterClassW(&wc);
        let h = CreateWindowExW(0, cls.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), hinst, null());
        if h.is_null() {
            return;
        }
        WIN.store(h as usize, SeqCst);
        refresh();
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    });
}

// ---------------------------------------------------------------- devices

#[derive(Clone, Copy, PartialEq)]
enum Parser {
    /// descriptor driven: HID buttons (usage page 9) and the hat switch
    Hid,
    /// DualShock 4 / DualSense, incl. the Bluetooth reports Steam switches them to
    Sony { ds5: bool },
    /// Stream Deck: one byte per key from `offset`; the first model counts keys right to left
    Deck { offset: usize, mirror: bool, plus: bool },
    /// Steam Controller state reports
    Steam,
}

struct Dev {
    family: u32,
    parser: Parser,
    /// HID preparsed data (u64s for alignment)
    pp: Vec<u64>,
    /// hat switch logical range
    hat: Option<(i32, i32)>,
}

struct HidInfo {
    vid: u32,
    pid: u32,
    page: u16,
    usage: u16,
    path: String,
}

unsafe fn hid_info(h: HANDLE) -> Option<HidInfo> {
    let mut info: RID_DEVICE_INFO = std::mem::zeroed();
    info.cbSize = size_of::<RID_DEVICE_INFO>() as u32;
    let mut sz = info.cbSize;
    if GetRawInputDeviceInfoW(h, RIDI_DEVICEINFO, &mut info as *mut _ as *mut _, &mut sz) == u32::MAX || info.dwType != RIM_TYPEHID {
        return None;
    }
    let hid = info.Anonymous.hid;
    let mut n = 0u32;
    GetRawInputDeviceInfoW(h, RIDI_DEVICENAME, null_mut(), &mut n);
    let mut name = vec![0u16; n as usize + 1];
    GetRawInputDeviceInfoW(h, RIDI_DEVICENAME, name.as_mut_ptr() as *mut _, &mut n);
    let path = String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap_or(name.len())]);
    Some(HidInfo { vid: hid.dwVendorId, pid: hid.dwProductId, page: hid.usUsagePage, usage: hid.usUsage, path })
}

unsafe fn preparsed(h: HANDLE) -> Option<Vec<u64>> {
    let mut sz = 0u32;
    GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, null_mut(), &mut sz);
    if sz == 0 {
        return None;
    }
    let mut pp = vec![0u64; (sz as usize).div_ceil(8)];
    (GetRawInputDeviceInfoW(h, RIDI_PREPARSEDDATA, pp.as_mut_ptr() as *mut _, &mut sz) != u32::MAX).then_some(pp)
}

/// How (and whether) to read a HID device; None for devices that aren't ours:
/// keyboards, mice and pens (the hook has those), XInput pads (polled instead).
unsafe fn classify(h: HANDLE) -> Option<(HidInfo, Dev)> {
    let i = hid_info(h)?;
    if i.path.to_ascii_uppercase().contains("IG_") {
        return None; // an XInput pad's HID side: XInput reads it, with the triggers apart
    }
    let dev = |family, parser| Dev { family, parser, pp: Vec::new(), hat: None };
    if i.vid == VID_ELGATO {
        let small = matches!(i.pid, 0x0060 | 0x0063 | 0x0090 | 0x00B3); // original and Mini models: no report header
        let d = dev(DEV_DECK, Parser::Deck { offset: if small { 1 } else { 4 }, mirror: i.pid == 0x0060, plus: i.pid == 0x0084 });
        return Some((i, d));
    }
    if i.vid == VID_VALVE {
        return STEAM_CONTROLLER_PIDS.contains(&i.pid).then(|| dev(DEV_STEAM, Parser::Steam)).map(|d| (i, d));
    }
    if i.vid == VID_SONY && i.page == 1 && i.usage == 5 {
        let d = dev(DEV_PS, Parser::Sony { ds5: DS5_PIDS.contains(&i.pid) });
        return Some((i, d));
    }
    // anything else with buttons: not pointers, mice, keyboards, keypads or pens
    if (i.page == 1 && matches!(i.usage, 1 | 2 | 6 | 7 | 0x80)) || i.page == 0x0D || i.page == 0x0C {
        return None;
    }
    let pp = preparsed(h)?;
    let ptr = pp.as_ptr() as PHIDP_PREPARSED_DATA;
    let mut caps: HIDP_CAPS = std::mem::zeroed();
    if HidP_GetCaps(ptr, &mut caps) != HIDP_STATUS_SUCCESS {
        return None;
    }
    let mut buttons = false;
    if caps.NumberInputButtonCaps > 0 {
        let mut n = caps.NumberInputButtonCaps;
        let mut bc: Vec<HIDP_BUTTON_CAPS> = vec![std::mem::zeroed(); n as usize];
        if HidP_GetButtonCaps(HidP_Input, bc.as_mut_ptr(), &mut n, ptr) == HIDP_STATUS_SUCCESS {
            buttons = bc[..n as usize].iter().any(|c| c.UsagePage == 9);
        }
    }
    let mut hat = None;
    if caps.NumberInputValueCaps > 0 {
        let mut n = caps.NumberInputValueCaps;
        let mut vc: Vec<HIDP_VALUE_CAPS> = vec![std::mem::zeroed(); n as usize];
        if HidP_GetValueCaps(HidP_Input, vc.as_mut_ptr(), &mut n, ptr) == HIDP_STATUS_SUCCESS {
            hat = vc[..n as usize]
                .iter()
                .find(|c| c.UsagePage == 1 && if c.IsRange { (c.Anonymous.Range.UsageMin..=c.Anonymous.Range.UsageMax).contains(&0x39) } else { c.Anonymous.NotRange.Usage == 0x39 })
                .map(|c| (c.LogicalMin, c.LogicalMax));
        }
    }
    if !buttons && hat.is_none() {
        return None;
    }
    let family = (i.vid << 16) | (i.pid & 0xFFFF);
    Some((i, Dev { family, parser: Parser::Hid, pp, hat }))
}

/// Hat switch / d-pad position (0 = up, clockwise, `steps` positions) to directions.
fn hat_dirs(pos: i32, steps: i32, out: &mut Vec<u8>) {
    if !(0..steps).contains(&pos) {
        return; // centered
    }
    let eighth = if steps == 4 { pos * 2 } else { pos };
    let dirs: &[u8] = match eighth {
        0 => &[PAD_UP],
        1 => &[PAD_UP, PAD_RIGHT],
        2 => &[PAD_RIGHT],
        3 => &[PAD_DOWN, PAD_RIGHT],
        4 => &[PAD_DOWN],
        5 => &[PAD_DOWN, PAD_LEFT],
        6 => &[PAD_LEFT],
        _ => &[PAD_UP, PAD_LEFT],
    };
    out.extend_from_slice(dirs);
}

fn bits(byte: u8, first: u8, out: &mut Vec<u8>) {
    for b in 0..8 {
        if byte & (1 << b) != 0 {
            out.push(first + b);
        }
    }
}

impl Dev {
    /// The buttons held in one input report; None for reports without button state.
    unsafe fn read(&self, r: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        match self.parser {
            Parser::Sony { ds5 } => {
                // [report id, ...]: the three button bytes (hat + face, shoulders + sticks + menus, PS + touchpad)
                let at = match (r.first()?, ds5) {
                    (0x01, true) if r.len() >= 64 => 8, // DualSense USB
                    (0x01, _) => 5,                    // DualShock 4 USB, either pad's basic Bluetooth report
                    (0x11, false) => 7,                // DualShock 4 Bluetooth, full report
                    (0x31, true) => 9,                 // DualSense Bluetooth, full report
                    _ => return None,
                };
                let b = r.get(at..at + 3)?;
                hat_dirs((b[0] & 0x0F) as i32, 8, &mut out);
                bits(b[0] >> 4, 1, &mut out); // Square, Cross, Circle, Triangle
                bits(b[1], 5, &mut out); // L1 R1 L2 R2 Share Options L3 R3
                bits(b[2] & if ds5 { 0x07 } else { 0x03 }, 13, &mut out); // PS, touchpad (, mute); the rest is a counter
            }
            Parser::Deck { offset, mirror, plus } => {
                if *r.first()? != 0x01 || (plus && r.get(1) != Some(&0)) {
                    return None; // not a key report (Stream Deck +: dials and touch strip)
                }
                for (k, v) in r.get(offset..)?.iter().take(64).enumerate() {
                    if *v != 0 {
                        let k = if mirror { k / 5 * 5 + (4 - k % 5) } else { k };
                        out.push(k as u8 + 1);
                    }
                }
            }
            Parser::Steam => {
                // [report id 0?] version 0x0001, type 1 = controller state, length, packet number, buttons (u64)
                let off = [0, 1].into_iter().find(|&o| r.get(o..o + 3) == Some(&[0x01, 0x00, 0x01]))?;
                let b = r.get(off + 8..off + 11)?;
                let v = b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
                const MAP: [(u32, u8); 20] = [
                    (0x80, 1), (0x20, 2), (0x40, 3), (0x10, 4), (0x08, 5), (0x04, 6), (0x02, 7), (0x01, 8),
                    (0x1000, 9), (0x4000, 10), (0x2000, 11), (0x8000, 12), (0x10000, 13), (0x20000, 14), (0x40000, 15), (0x400000, 16),
                    (0x100, PAD_UP), (0x200, PAD_RIGHT), (0x400, PAD_LEFT), (0x800, PAD_DOWN),
                ];
                out.extend(MAP.iter().filter(|(m, _)| v & m != 0).map(|(_, c)| *c));
            }
            Parser::Hid => {
                let pp = self.pp.as_ptr() as PHIDP_PREPARSED_DATA;
                let mut any = false;
                let mut list = [0u16; 128];
                let mut n = list.len() as u32;
                if HidP_GetUsages(HidP_Input, 9, 0, list.as_mut_ptr(), &mut n, pp, r.as_ptr() as *mut u8, r.len() as u32) == HIDP_STATUS_SUCCESS {
                    any = true;
                    out.extend(list[..n as usize].iter().filter(|u| (1..PAD_UP as u16).contains(*u)).map(|u| *u as u8));
                }
                if let Some((lo, hi)) = self.hat {
                    let mut v = 0u32;
                    if HidP_GetUsageValue(HidP_Input, 1, 0, 0x39, &mut v, pp, r.as_ptr(), r.len() as u32) == HIDP_STATUS_SUCCESS {
                        any = true;
                        hat_dirs(v as i32 - lo, hi - lo + 1, &mut out);
                    }
                }
                if !any {
                    return None; // another report of this device (no buttons in it)
                }
            }
        }
        Some(out)
    }
}

// ---------------------------------------------------------------- XInput

#[repr(C)]
#[derive(Default)]
struct XState {
    packet: u32,
    buttons: u16,
    lt: u8,
    rt: u8,
    sticks: [i16; 4],
    _ex: u32, // XInputGetStateEx writes one more field
}
type XGetState = unsafe extern "system" fn(u32, *mut XState) -> u32;

/// XInputGetStateEx (ordinal 100, which also reports the Xbox button), or XInputGetState.
fn xinput() -> Option<XGetState> {
    static X: OnceLock<Option<XGetState>> = OnceLock::new();
    *X.get_or_init(|| unsafe {
        let lib = LoadLibraryExW(wz("xinput1_4.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if lib.is_null() {
            return None;
        }
        let f = GetProcAddress(lib, 100 as *const u8).or_else(|| GetProcAddress(lib, c"XInputGetState".as_ptr() as *const u8))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, XGetState>(f))
    })
}

fn xinput_buttons(s: &XState) -> Vec<u8> {
    const MAP: [(u16, u8); 15] = [
        (0x1000, 1), (0x2000, 2), (0x4000, 3), (0x8000, 4), (0x0100, 5), (0x0200, 6), (0x0020, 9), (0x0010, 10),
        (0x0040, 11), (0x0080, 12), (0x0400, 13), (0x0001, PAD_UP), (0x0008, PAD_RIGHT), (0x0002, PAD_DOWN), (0x0004, PAD_LEFT),
    ];
    let mut out: Vec<u8> = MAP.iter().filter(|(m, _)| s.buttons & m != 0).map(|(_, c)| *c).collect();
    if s.lt > 100 {
        out.push(7);
    }
    if s.rt > 100 {
        out.push(8);
    }
    out
}

// ---------------------------------------------------------------- listening

#[derive(Default)]
struct Rec {
    /// the source being recorded (the first that pressed something)
    src: Option<(isize, u32)>,
    held: Vec<u8>,
    peak: Vec<u8>,
}

impl Rec {
    /// One source's new state while recording. Returns the chord once it's done:
    /// when one of its buttons comes up, or it's three buttons long.
    fn feed(&mut self, src: (isize, u32), now: &[u8], pressed: &[u8], released: bool) -> Option<Vec<u8>> {
        if self.src.is_none() && !pressed.is_empty() {
            self.src = Some(src);
        }
        if self.src != Some(src) {
            return None;
        }
        self.held.retain(|b| now.contains(b));
        for &b in pressed {
            if self.held.len() < 3 {
                self.held.push(b);
            }
        }
        if self.held.len() > self.peak.len() {
            self.peak = self.held.clone();
        }
        if (released || self.peak.len() == 3) && !self.peak.is_empty() {
            let chord = std::mem::take(&mut self.peak);
            *self = Rec::default();
            return Some(chord);
        }
        None
    }
}

/// The action whose chord is fully held now and was completed by this press; the
/// longest chord wins ("L1 + Cross" over "Cross").
fn best_match(binds: &[(Bind, usize)], family: u32, now: &[u8], pressed: &[u8]) -> Option<usize> {
    binds
        .iter()
        .filter(|(b, _)| b.dev == family && b.buttons().all(|x| now.contains(&x)) && b.buttons().any(|x| pressed.contains(&x)))
        .max_by_key(|(b, _)| b.buttons().count())
        .map(|(_, a)| *a)
}

#[derive(Default)]
struct State {
    listening: bool,
    registered: Vec<(u16, u16)>,
    /// HID devices by Raw Input handle; None = not one of ours
    devs: HashMap<isize, Option<Dev>>,
    /// buttons held per source (HID handle, or -1 - XInput slot)
    held: HashMap<isize, Vec<u8>>,
    xconnected: [bool; 4],
    xtick: u32,
    rec: Rec,
    was_recording: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Usage pages / usages always registered while listening, so new pads are seen when plugged in.
const BASE_USAGES: [(u16, u16); 3] = [(1, 4), (1, 5), (1, 8)];

impl State {
    unsafe fn sync(&mut self, h: HWND) {
        let want = wanted();
        let recording = RECORD.load(SeqCst);
        if recording != self.was_recording {
            self.was_recording = recording;
            self.rec = Rec::default();
        }
        if want == self.listening {
            return;
        }
        self.listening = want;
        self.held.clear();
        self.rec = Rec::default();
        if want {
            self.register_all(h);
            if xinput().is_some() {
                self.xtick = 0;
                self.xconnected = [true; 4]; // look at every slot on the first tick
                SetTimer(h, TIMER_XINPUT, XINPUT_MS, None);
            }
        } else {
            KillTimer(h, TIMER_XINPUT);
            let rid: Vec<RAWINPUTDEVICE> =
                self.registered.drain(..).map(|(p, u)| RAWINPUTDEVICE { usUsagePage: p, usUsage: u, dwFlags: RIDEV_REMOVE, hwndTarget: null_mut() }).collect();
            if !rid.is_empty() {
                RegisterRawInputDevices(rid.as_ptr(), rid.len() as u32, size_of::<RAWINPUTDEVICE>() as u32);
            }
            self.devs.clear();
        }
    }

    /// Register the controller usages plus those of every connected device we can read.
    unsafe fn register_all(&mut self, h: HWND) {
        let mut want: Vec<(u16, u16)> = BASE_USAGES.to_vec();
        for (info, _) in hid_devices().into_iter().filter_map(|d| classify(d)) {
            if !want.contains(&(info.page, info.usage)) {
                want.push((info.page, info.usage));
            }
        }
        self.register(h, want);
    }

    unsafe fn register(&mut self, h: HWND, usages: Vec<(u16, u16)>) {
        let new: Vec<RAWINPUTDEVICE> = usages
            .into_iter()
            .filter(|u| !self.registered.contains(u))
            .map(|(p, u)| RAWINPUTDEVICE { usUsagePage: p, usUsage: u, dwFlags: RIDEV_INPUTSINK | RIDEV_DEVNOTIFY, hwndTarget: h })
            .collect();
        for r in &new {
            // one at a time: a usage the system refuses mustn't take the others down with it
            if RegisterRawInputDevices(r, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 {
                self.registered.push((r.usUsagePage, r.usUsage));
            }
        }
    }

    unsafe fn on_input(&mut self, lp: LPARAM) {
        let mut sz = 0u32;
        let hdr = size_of::<RAWINPUTHEADER>() as u32;
        GetRawInputData(lp as HRAWINPUT, RID_INPUT, null_mut(), &mut sz, hdr);
        if sz == 0 {
            return;
        }
        let mut buf = vec![0u64; (sz as usize).div_ceil(8)];
        if GetRawInputData(lp as HRAWINPUT, RID_INPUT, buf.as_mut_ptr() as *mut _, &mut sz, hdr) == u32::MAX {
            return;
        }
        let raw = &*(buf.as_ptr() as *const RAWINPUT);
        if raw.header.dwType != RIM_TYPEHID {
            return;
        }
        let key = raw.header.hDevice as isize;
        let dev = self.devs.entry(key).or_insert_with(|| classify(raw.header.hDevice).map(|(_, d)| d));
        let Some(dev) = dev.as_ref() else { return };
        let (size, count) = (raw.data.hid.dwSizeHid as usize, raw.data.hid.dwCount as usize);
        let base = (&raw.data.hid.bRawData as *const u8).offset_from(buf.as_ptr() as *const u8) as usize;
        if size == 0 || base + size * count > sz as usize {
            return;
        }
        let all = std::slice::from_raw_parts(raw.data.hid.bRawData.as_ptr(), size * count);
        let family = dev.family;
        let reports: Vec<Vec<u8>> = all.chunks_exact(size).filter_map(|r| dev.read(r)).collect();
        for now in reports {
            self.update(key, family, now);
        }
    }

    unsafe fn poll_xinput(&mut self) {
        let Some(get) = xinput() else { return };
        self.xtick = self.xtick.wrapping_add(1);
        let rescan = self.xtick % XINPUT_RESCAN == 1;
        for slot in 0..4u32 {
            if !self.xconnected[slot as usize] && !rescan {
                continue;
            }
            let mut s = XState::default();
            let ok = get(slot, &mut s) == 0;
            self.xconnected[slot as usize] = ok;
            let key = -1 - slot as isize;
            if ok {
                self.update(key, DEV_XBOX, xinput_buttons(&s));
            } else {
                self.held.remove(&key);
            }
        }
    }

    /// New button state of one source: record a chord, or fire a shortcut.
    fn update(&mut self, src: isize, family: u32, now: Vec<u8>) {
        let Some(before) = self.held.insert(src, now.clone()) else {
            return; // first report since listening started: buttons already held don't count
        };
        let pressed: Vec<u8> = now.iter().copied().filter(|b| !before.contains(b)).collect();
        let released = before.iter().any(|b| !now.contains(b));
        if RECORD.load(Relaxed) {
            let chord = self.rec.feed((src, family), &now, &pressed, released);
            if let Some(b) = chord.and_then(|c| Bind::pad(family, &c)) {
                // only one source (keyboard, mouse or a controller) gets the recording
                if RECORD.compare_exchange(true, false, SeqCst, Relaxed).is_ok() {
                    if let Ok(mut g) = RECORDED.lock() {
                        *g = Some(b);
                    }
                    unsafe { PostMessageW(MAIN.load(SeqCst) as HWND, WM_BIND_RECORDED, 0, FROM_PAD) };
                }
            }
            return;
        }
        if pressed.is_empty() || !OVERRIDE.load(Relaxed) {
            return;
        }
        let Ok(binds) = BINDS.try_read() else { return };
        if let Some(action) = best_match(&binds, family, &now, &pressed) {
            unsafe { PostMessageW(MAIN.load(SeqCst) as HWND, WM_ACTION, action, 0) };
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_PAD_REFRESH => {
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    s.sync(h);
                }
            });
            0
        }
        WM_TIMER if wp == TIMER_XINPUT => {
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    s.poll_xinput();
                }
            });
            0
        }
        WM_INPUT => {
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    if s.listening {
                        s.on_input(lp);
                    }
                }
            });
            DefWindowProcW(h, m, wp, lp) // lets the system free the input
        }
        WM_INPUT_DEVICE_CHANGE => {
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut() {
                    if wp as u32 == GIDC_ARRIVAL {
                        // a newly plugged-in device may use a usage we aren't registered for yet
                        if let Some((i, _)) = s.listening.then(|| classify(lp as HANDLE)).flatten() {
                            s.register(h, vec![(i.page, i.usage)]);
                        }
                        s.xconnected = [true; 4];
                    } else {
                        s.devs.remove(&lp);
                        s.held.remove(&lp);
                    }
                }
            });
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

unsafe fn hid_devices() -> Vec<HANDLE> {
    let mut n = 0u32;
    let sz = size_of::<RAWINPUTDEVICELIST>() as u32;
    GetRawInputDeviceList(null_mut(), &mut n, sz);
    let mut list: Vec<RAWINPUTDEVICELIST> = vec![std::mem::zeroed(); n as usize];
    let got = GetRawInputDeviceList(list.as_mut_ptr(), &mut n, sz);
    if got == u32::MAX {
        return Vec::new();
    }
    list.truncate(got as usize);
    list.into_iter().filter(|d| d.dwType == RIM_TYPEHID).map(|d| d.hDevice).collect()
}

/// The device's own name ("DualSense Wireless Controller").
unsafe fn product_name(path: &str) -> Option<String> {
    let f = CreateFileW(wz(path).as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, null(), OPEN_EXISTING, 0, null_mut());
    if f == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut buf = [0u16; 128];
    let ok = HidD_GetProductString(f, buf.as_mut_ptr() as *mut _, (buf.len() * 2) as u32);
    CloseHandle(f);
    let s = String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(buf.len())]);
    (ok && !s.trim().is_empty()).then(|| s.trim().to_string())
}

/// Controllers and button devices connected right now that shortcuts can use, by name.
pub fn connected() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    unsafe {
        if let Some(get) = xinput() {
            for slot in 0..4 {
                let mut s = XState::default();
                if get(slot, &mut s) == 0 {
                    out.push("Xbox controller".into());
                }
            }
        }
        for h in hid_devices() {
            if let Some((i, d)) = classify(h) {
                let fallback = match d.family {
                    DEV_PS => "PlayStation controller",
                    DEV_DECK => "Stream Deck",
                    DEV_STEAM => "Steam Controller",
                    _ => "Game controller",
                };
                out.push(product_name(&i.path).unwrap_or_else(|| fallback.into()));
            }
        }
    }
    // one entry per device (a pad with several HID collections shows up once), with a count
    let mut counted: Vec<(String, usize)> = Vec::new();
    for n in out {
        match counted.iter_mut().find(|(c, _)| *c == n) {
            Some(e) => e.1 += 1,
            None => counted.push((n, 1)),
        }
    }
    counted.into_iter().map(|(n, c)| if c > 1 { format!("{n} ×{c}") } else { n }).collect()
}


#[cfg(test)]
mod tests {
    use super::*;

    fn dev(family: u32, parser: Parser) -> Dev {
        Dev { family, parser, pp: Vec::new(), hat: None }
    }
    fn read(d: &Dev, r: &[u8]) -> Option<Vec<u8>> {
        unsafe { d.read(r) }.map(|mut v| {
            v.sort_unstable();
            v
        })
    }

    #[test]
    fn sony_reports() {
        let ds4 = dev(DEV_PS, Parser::Sony { ds5: false });
        // USB: id, 4 sticks, hat E (2) + Cross (0x20), L1, PS + touchpad + counter bits
        let mut r = vec![0x01, 128, 128, 128, 128, 0x22, 0x01, 0xFF];
        r.resize(64, 0);
        assert_eq!(read(&ds4, &r), Some(vec![2, 5, 13, 14, PAD_RIGHT]));
        // Bluetooth full report: the same bytes two further in; hat 8 = centered
        let mut bt = vec![0x11, 0xC0, 0x00, 128, 128, 128, 128, 0x88, 0x00, 0x00];
        bt.resize(78, 0);
        assert_eq!(read(&ds4, &bt), Some(vec![4]));
        let ds5 = dev(DEV_PS, Parser::Sony { ds5: true });
        // USB: sticks, triggers, counter, then hat NW (7) + Square, R3, mute
        let mut u = vec![0x01, 128, 128, 128, 128, 0, 0, 0, 0x17, 0x80, 0x04];
        u.resize(64, 0);
        assert_eq!(read(&ds5, &u), Some(vec![1, 12, 15, PAD_UP, PAD_LEFT]));
        let mut b = vec![0x31, 0x00, 128, 128, 128, 128, 0, 0, 0, 0x08, 0x02, 0x00];
        b.resize(78, 0);
        assert_eq!(read(&ds5, &b), Some(vec![6]));
        assert_eq!(read(&ds5, &[0x05, 1, 2]), None); // not a state report
    }

    #[test]
    fn deck_reports() {
        let mk2 = dev(DEV_DECK, Parser::Deck { offset: 4, mirror: false, plus: false });
        let mut r = vec![0x01, 0x00, 0x0F, 0x00];
        r.extend([0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert_eq!(read(&mk2, &r), Some(vec![3, 15]));
        let original = dev(DEV_DECK, Parser::Deck { offset: 1, mirror: true, plus: false });
        let mut o = vec![0x01, 1];
        o.resize(16, 0);
        assert_eq!(read(&original, &o), Some(vec![5])); // its first byte is the top right key
        let plus = dev(DEV_DECK, Parser::Deck { offset: 4, mirror: false, plus: true });
        assert_eq!(read(&plus, &[0x01, 0x03, 0x05, 0x00, 1, 1]), None); // a dial turned
    }

    #[test]
    fn steam_controller_report() {
        let sc = dev(DEV_STEAM, Parser::Steam);
        // report id 0, version 1, type 1 (state), length, packet number, buttons: A + L bumper + dpad up
        let mut r = vec![0x00, 0x01, 0x00, 0x01, 0x3C, 0, 0, 0, 0, 0x88, 0x01, 0x00];
        r.resize(65, 0);
        assert_eq!(read(&sc, &r), Some(vec![1, 5, PAD_UP]));
        let mut other = r.clone();
        other[3] = 0x04; // another kind of report
        assert_eq!(read(&sc, &other), None);
    }

    #[test]
    fn hat_positions() {
        let mut v = Vec::new();
        hat_dirs(3, 8, &mut v);
        assert_eq!(v, [PAD_DOWN, PAD_RIGHT]);
        v.clear();
        hat_dirs(3, 4, &mut v);
        assert_eq!(v, [PAD_LEFT]);
        v.clear();
        hat_dirs(8, 8, &mut v);
        hat_dirs(-1, 8, &mut v);
        assert!(v.is_empty());
    }

    #[test]
    fn longest_chord_wins() {
        let binds = vec![(Bind::pad(DEV_PS, &[2]).unwrap(), 1), (Bind::pad(DEV_PS, &[5, 2]).unwrap(), 4), (Bind::pad(DEV_XBOX, &[1]).unwrap(), 3)];
        assert_eq!(best_match(&binds, DEV_PS, &[2], &[2]), Some(1));
        assert_eq!(best_match(&binds, DEV_PS, &[2, 5], &[2]), Some(4));
        // holding the chord and pressing something else doesn't fire it again
        assert_eq!(best_match(&binds, DEV_PS, &[2, 5, 6], &[6]), None);
        assert_eq!(best_match(&binds, DEV_XBOX, &[2], &[2]), None);
    }

    #[test]
    fn recording_a_chord() {
        let src = (7, DEV_PS);
        let mut r = Rec::default();
        assert_eq!(r.feed(src, &[5], &[5], false), None); // hold L1
        assert_eq!(r.feed((9, DEV_XBOX), &[1], &[1], false), None); // another pad is ignored
        assert_eq!(r.feed(src, &[5, 2], &[2], false), None); // press Cross
        assert_eq!(r.feed(src, &[5], &[], true), Some(vec![5, 2])); // let go: done
        let mut r = Rec::default();
        assert_eq!(r.feed(src, &[3], &[3], false), None);
        assert_eq!(r.feed(src, &[], &[], true), Some(vec![3]));
    }
}
