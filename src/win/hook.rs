//! Low-level keyboard hook for Aperture's global shortcuts (incl. taking over
//! Win+Shift+S / Print Screen) and for recording new shortcuts in Settings, plus
//! a mouse hook for the side buttons (Mouse 4 / 5), installed only while one is
//! bound or a shortcut is being recorded. Controllers live in `pad`.
//! Runs on its own high-priority thread so captures never delay the system's input.
//!
//! Keys sent by software (Steam Input's desktop layout, Stream Deck and Streamlabs
//! Deck "hotkey" buttons, macro tools, AutoHotkey) arrive "injected": they count
//! like real keys. Only the key Aperture injects itself (see `mask`) is skipped.
use crate::app::{WM_ACTION, WM_BIND_RECORDED};
use crate::config::{Bind, M_ALT, M_CTRL, M_SHIFT, M_WIN, SLOTS};
use std::ptr::null_mut;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub static OVERRIDE: AtomicBool = AtomicBool::new(true);
/// When set, the next key combination (or controller chord) is captured for the
/// shortcut editor instead of triggering. Change it with `set_recording`.
pub static RECORD: AtomicBool = AtomicBool::new(false);
static MAIN: AtomicUsize = AtomicUsize::new(0);
static THREAD: AtomicU32 = AtomicU32::new(0);
/// Key we swallowed on key-down; its repeats and key-up are swallowed too.
static EATEN: AtomicU32 = AtomicU32::new(0);
/// Mouse button (vk) we swallowed on button-down; its button-up is swallowed too.
static EATEN_MOUSE: AtomicU32 = AtomicU32::new(0);
static BINDS: RwLock<Vec<(u8, u32, usize)>> = RwLock::new(Vec::new());
/// a mouse side button is bound
static MOUSE_BOUND: AtomicBool = AtomicBool::new(false);
/// Tags the keys `mask` injects, so the hook can tell them from other software's.
const OWN_INPUT: usize = 0x4150_4552; // "APER"
/// Thread message: install or remove the mouse hook to match MOUSE_BOUND / RECORD.
const WM_HOOK_REFRESH: u32 = WM_APP + 40;

pub const ACT_REGION: usize = 1;
pub const ACT_FREE: usize = 2;
pub const ACT_FULL: usize = 3;
pub const ACT_INSTANT_FULL: usize = 4;
pub const ACT_RECORD: usize = 5;
pub const ACT_CLIP: usize = 6;

pub fn set_binds(b: &[[Bind; SLOTS]; 6]) {
    let v: Vec<(u8, u32, usize)> = b
        .iter()
        .enumerate()
        .flat_map(|(i, slots)| slots.iter().filter(|s| s.is_set() && !s.is_pad()).map(move |s| (s.mods, s.vk as u32, i + 1)))
        .collect();
    MOUSE_BOUND.store(v.iter().any(|(_, vk, _)| matches!(vk, 0x05 | 0x06)), SeqCst);
    if let Ok(mut g) = BINDS.write() {
        *g = v;
    }
    crate::pad::set_binds(b);
    refresh_mouse();
}

/// Start or stop recording a shortcut (keyboard, mouse side button or controller).
pub fn set_recording(on: bool) {
    RECORD.store(on, SeqCst);
    refresh_mouse();
    crate::pad::refresh();
}

fn refresh_mouse() {
    let t = THREAD.load(SeqCst);
    if t != 0 {
        unsafe { PostThreadMessageW(t, WM_HOOK_REFRESH, 0, 0) };
    }
}

pub fn start(main: HWND) {
    MAIN.store(main as usize, SeqCst);
    std::thread::spawn(|| unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let module = GetModuleHandleW(std::ptr::null());
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), module, 0);
        let mut msg: MSG = std::mem::zeroed();
        PeekMessageW(&mut msg, null_mut(), 0, 0, PM_NOREMOVE); // the thread's queue exists from here
        THREAD.store(GetCurrentThreadId(), SeqCst);
        let mut mouse: HHOOK = null_mut();
        let sync = |mouse: &mut HHOOK| {
            let want = MOUSE_BOUND.load(SeqCst) || RECORD.load(SeqCst);
            if want && mouse.is_null() {
                *mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
            } else if !want && !mouse.is_null() {
                UnhookWindowsHookEx(*mouse);
                *mouse = null_mut();
                EATEN_MOUSE.store(0, Relaxed);
            }
        };
        sync(&mut mouse);
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.hwnd.is_null() && msg.message == WM_HOOK_REFRESH {
                sync(&mut mouse);
            }
        }
    });
    crate::pad::start(main);
}

unsafe fn down(vk: i32) -> bool {
    (GetAsyncKeyState(vk) as u16 & 0x8000) != 0
}

unsafe fn mods() -> u8 {
    let mut m = 0;
    if down(0x5B) || down(0x5C) {
        m |= M_WIN;
    }
    if down(0x11) {
        m |= M_CTRL;
    }
    if down(0x10) {
        m |= M_SHIFT;
    }
    if down(0x12) {
        m |= M_ALT;
    }
    m
}

fn is_modifier(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn find(m: u8, vk: u32) -> Option<usize> {
    BINDS.try_read().ok()?.iter().find(|(bm, bv, _)| *bm == m && *bv == vk).map(|(_, _, a)| *a)
}

/// Inject an unassigned key so releasing Win/Alt doesn't pop the Start menu / menu bar.
unsafe fn mask(m: u8) {
    if m & (M_WIN | M_ALT) == 0 {
        return;
    }
    let mut inp: [INPUT; 2] = std::mem::zeroed();
    for (i, e) in inp.iter_mut().enumerate() {
        e.r#type = INPUT_KEYBOARD;
        e.Anonymous.ki.wVk = 0xE8;
        e.Anonymous.ki.dwExtraInfo = OWN_INPUT;
        if i == 1 {
            e.Anonymous.ki.dwFlags = KEYEVENTF_KEYUP;
        }
    }
    SendInput(2, inp.as_ptr(), size_of::<INPUT>() as i32);
}

fn post(msg: u32, wp: usize) {
    unsafe { PostMessageW(MAIN.load(SeqCst) as HWND, msg, wp, 0) };
}

/// Claims the pending recording (only one source — keyboard, mouse or a
/// controller — gets it) and hands the combination to Settings.
fn record(m: u8, vk: u32) -> bool {
    if RECORD.compare_exchange(true, false, SeqCst, Relaxed).is_err() {
        return false;
    }
    post(WM_BIND_RECORDED, ((m as usize) << 16) | vk as usize);
    true
}

unsafe extern "system" fn proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let k = &*(lp as *const KBDLLHOOKSTRUCT);
        let vk = k.vkCode;
        let ours = k.flags & LLKHF_INJECTED != 0 && k.dwExtraInfo == OWN_INPUT;
        if !ours && !is_modifier(vk) {
            let is_down = wp == WM_KEYDOWN as usize || wp == WM_SYSKEYDOWN as usize;
            let recording = RECORD.load(Relaxed);
            let active = OVERRIDE.load(Relaxed);
            if !is_down {
                if EATEN.load(Relaxed) == vk {
                    EATEN.store(0, Relaxed);
                    return 1;
                }
                // some keyboards only ever send key-up for Print Screen
                if vk == 0x2C && active && !recording {
                    if let Some(a) = find(mods(), vk) {
                        post(WM_ACTION, a);
                        return 1;
                    }
                }
            } else {
                if EATEN.load(Relaxed) == vk {
                    return 1; // auto-repeat of a swallowed key
                }
                let m = mods();
                if recording && record(m, vk) {
                    mask(m);
                    EATEN.store(vk, Relaxed);
                    return 1;
                }
                if active {
                    if let Some(a) = find(m, vk) {
                        mask(m);
                        EATEN.store(vk, Relaxed);
                        post(WM_ACTION, a);
                        return 1;
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && matches!(wp as u32, WM_XBUTTONDOWN | WM_XBUTTONUP) {
        let ms = &*(lp as *const MSLLHOOKSTRUCT);
        let vk = match (ms.mouseData >> 16) as u16 {
            1 => 0x05, // XBUTTON1: Mouse 4 (Back)
            2 => 0x06, // XBUTTON2: Mouse 5 (Forward)
            _ => 0,
        };
        if vk != 0 {
            if wp as u32 == WM_XBUTTONUP {
                if EATEN_MOUSE.load(Relaxed) == vk {
                    EATEN_MOUSE.store(0, Relaxed);
                    return 1;
                }
            } else {
                let m = mods();
                if RECORD.load(Relaxed) && record(m, vk) {
                    mask(m);
                    EATEN_MOUSE.store(vk, Relaxed);
                    return 1;
                }
                if OVERRIDE.load(Relaxed) {
                    if let Some(a) = find(m, vk) {
                        mask(m);
                        EATEN_MOUSE.store(vk, Relaxed);
                        post(WM_ACTION, a);
                        return 1;
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}
