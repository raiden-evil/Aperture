//! Settings window (opened from the tray icon): capture tiles, output options,
//! and tabs for clipboard history, shortcuts, recording and theme. The gear in
//! the header opens Advanced settings: the capture toolbar's buttons and colors.
use crate::app::{self, app};
use crate::config::{self, SLOTS};
use crate::gfx::*;
use crate::glyphs;
use crate::hook;
use crate::icons::{self, Icon};
use crate::overlay::Dib;
use crate::theme::{self, Pal, pal};
use crate::util::*;
use crate::{clip, store, toast};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Graphics::GdiPlus::GpBitmap;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Close,
    Cap(usize),
    Copy,
    Save,
    Folder,
    OpenFolder,
    Override,
    Autostart,
    Thumb(usize),
    Clear,
    Uninstall,
    Tab(u8),
    Bind(usize, usize),
    /// the "more" button of an action: its full list of shortcuts
    More(usize),
    KeysBack,
    /// remove one shortcut in the full list
    Remove(usize, usize),
    ResetKeys,
    Replay,
    ClipMinus,
    ClipPlus,
    ClipEdit,
    RecFpsMinus,
    RecFpsPlus,
    RecFpsEdit,
    RecRes(u32),
    ReplayFpsMinus,
    ReplayFpsPlus,
    ReplayFpsEdit,
    ReplayRes(u32),
    WarnPlain,
    ConfirmYes,
    ConfirmNo,
    ConfirmNever,
    VideoFolder,
    OpenVideoFolder,
    Theme(u8),
    Gear,
    Back,
    /// capture toolbar row (position in `cfg.bar`) moved earlier / later
    BarUp(usize),
    BarDown(usize),
    /// annotation tool (id) switched on / off
    BarTool(u8),
    ResetBar,
    Swatch(usize),
    /// saturation / value square, hue strip, and the R, G, B sliders: dragged, not clicked
    Sv,
    Hue,
    Chan(u8),
    HexEdit,
    ResetColors,
    RedactTop,
}

/// A number being typed into one of the recording steppers.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Field {
    Clip,
    RecFps,
    ReplayFps,
    Hex,
}
struct Edit {
    field: Field,
    text: String,
    /// true until the first key: typing replaces the prefilled value
    fresh: bool,
}

struct Thumb {
    path: PathBuf,
    img: Img,
    bmp: *mut GpBitmap,
}
impl Drop for Thumb {
    fn drop(&mut self) {
        unsafe { dispose(self.bmp) };
    }
}

pub struct Settings {
    hwnd: HWND,
    s: f32,
    hover: Option<Hit>,
    items: Vec<(Hit, [f32; 4])>,
    thumbs: Vec<Thumb>,
    back: Option<Dib>,
    tracking: bool,
    autostart: bool,
    tab: u8,
    recording: Option<(usize, usize)>,
    /// Shortcuts tab showing every shortcut of this action
    expand: Option<usize>,
    /// controllers connected when the full list was opened or recording started
    devices: Vec<String>,
    edit: Option<Edit>,
    /// a single-key shortcut waiting for "Use anyway": (action, slot, shortcut, don't ask again)
    confirm: Option<(usize, usize, config::Bind, bool)>,
    /// 0 = main page, 1 = Advanced settings
    page: u8,
    /// the color preset being edited, and it as hue (0-360), saturation, value
    swatch: usize,
    hsv: (f32, f32, f32),
    /// the color control being dragged
    drag: Option<Hit>,
}

static SET: G<Settings> = G::new();
const CLASS: &str = "ApertureSettings";
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_NCMOUSELEAVE: u32 = 0x02A2;
const W: f32 = 760.0;
const H: f32 = 540.0;

// ---------- shared widgets (theme aware) ----------
pub fn pill(g: &Gfx, x: f32, y: f32, w: f32, h: f32, label: &str, primary: bool, hover: bool) {
    let p = pal();
    let path = Path::rrect(x, y, w, h, h / 2.0);
    g.fill(&Path::rrect(x, y + 1.2, w, h, h / 2.0), if p.dark { 0x40000000 } else { 0x16000000 });
    let tc = if primary {
        let (a, b) = if hover { (0xFF62A8FF, 0xFF2068E6) } else { (0xFF4D96FF, 0xFF1A59CC) };
        g.fill_v(&path, y, y + h, a, b);
        g.stroke(&path, 0x70002070, 1.0);
        g.stroke(&Path::rrect(x + 1.0, y + 1.0, w - 2.0, h - 2.0, h / 2.0 - 1.0), 0x55FFFFFF, 1.0);
        0xFFFFFFFF
    } else {
        g.fill_v(&path, y, y + h, p.btn0, if hover { p.btn_hover1 } else { p.btn1 });
        g.stroke(&path, p.btn_line, 1.0);
        p.btn_text
    };
    g.text(label, x, y, w, h, 12.5, tc, SEMI | CENTER);
}

pub fn toggle(g: &Gfx, x: f32, y: f32, on: bool) {
    let p = pal();
    let (w, h) = (44.0, 24.0);
    let tr = Path::rrect(x, y, w, h, h / 2.0);
    if on {
        g.fill_v(&tr, y, y + h, 0xFF27A145, 0xFF4CD964);
    } else {
        g.fill_v(&tr, y, y + h, p.off0, p.off1);
    }
    g.stroke(&Path::rrect(x + 1.0, y + 1.6, w - 2.0, h - 2.2, h / 2.0 - 1.0), 0x22000000, 1.6);
    g.stroke(&tr, 0x38000000, 1.0);
    let d = h - 4.0;
    let kx = if on { x + w - d - 2.0 } else { x + 2.0 };
    g.fill(&Path::ellipse(kx, y + 3.2, d, d), 0x40000000);
    let knob = Path::ellipse(kx, y + 2.0, d, d);
    g.fill_v(&knob, y + 2.0, y + 2.0 + d, 0xFFFFFFFF, p.knob1);
    g.stroke(&knob, 0x33000000, 0.8);
}

fn card(g: &Gfx, x: f32, y: f32, w: f32, h: f32) {
    let p = pal();
    g.fill(&Path::rrect(x, y + 1.5, w, h, 14.0), p.card_shadow);
    let c = Path::rrect(x, y, w, h, 14.0);
    g.fill(&c, p.card);
    g.stroke(&c, p.card_line, 1.0);
}

fn section(g: &Gfx, x: f32, y: f32, t: &str) {
    g.text(t, x + 2.0, y, 300.0, 16.0, 10.5, pal().text3, SEMI);
}

/// Skeuomorphic keyboard key showing a shortcut (controller buttons as glyphs).
/// state: 0 = set, 1 = empty, 2 = recording. `wide`: the longer texts of the full list.
fn keycap(g: &Gfx, x: f32, y: f32, w: f32, h: f32, b: &config::Bind, state: u8, hover: bool, wide: bool) {
    let p = pal();
    match state {
        2 => {
            let r = Path::rrect(x, y, w, h, 7.0);
            g.fill_v(&r, y, y + h, if p.dark { 0xFF1D3357 } else { 0xFFEAF2FF }, if p.dark { 0xFF16294A } else { 0xFFD3E4FF });
            g.stroke(&r, 0xFF2D7FF9, 1.6);
            let t = if wide { "Press a key, mouse button or controller button…" } else { "Press keys…" };
            g.text(t, x, y, w, h, 10.5, p.link, SEMI | CENTER);
        }
        1 => {
            let r = Path::rrect(x, y, w, h, 7.0);
            g.fill(&r, if hover { p.key_empty_hover } else { p.key_empty });
            g.stroke(&r, p.card_line, 1.0);
            g.text(if wide { "+ Add shortcut" } else { "+ Add" }, x, y, w, h, 11.0, if hover { p.text2 } else { p.text3 }, CENTER);
        }
        _ => {
            g.fill(&Path::rrect(x, y + 1.0, w, h, 7.0), p.key_side);
            let top = Path::rrect(x, y, w, h - 2.5, 7.0);
            g.fill_v(&top, y, y + h - 2.5, p.key0, if hover { p.key_hover1 } else { p.key1 });
            g.stroke(&Path::rrect(x, y, w, h + 1.0, 7.0), p.key_line, 0.8);
            glyphs::draw_bind(g, b, x + 3.0, y, w - 6.0, h - 2.5, 11.0, p.key_text);
        }
    }
}

/// The small button after an action's two shortcuts: "•••", or "+N" when it has more.
fn more_button(g: &Gfx, x: f32, y: f32, w: f32, h: f32, extra: usize, hover: bool) {
    let p = pal();
    let r = Path::rrect(x, y, w, h, 7.0);
    g.fill_v(&r, y, y + h, p.btn0, if hover { p.btn_hover1 } else { p.btn1 });
    g.stroke(&r, p.btn_line, 1.0);
    if extra > 0 {
        g.text(&format!("+{extra}"), x - 2.0, y, w + 4.0, h, 10.5, p.link, SEMI | CENTER);
    } else {
        let c = if hover { p.text } else { p.text2 };
        for i in -1..=1 {
            g.fill(&Path::circle(x + w / 2.0 + i as f32 * 4.5, y + h / 2.0, 1.5), c);
        }
    }
}

const KEY_ICONS: [Icon; 6] = [Icon::Region, Icon::Free, Icon::Full, Icon::Copy, Icon::Record, Icon::Undo];

fn segmented(g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, x: f32, y: f32, w: f32, h: f32, labels: &[(&str, Hit)], sel: usize, hv: Option<Hit>) {
    let p = pal();
    let path = Path::rrect(x, y, w, h, h / 2.0);
    g.fill_v(&path, y, y + h, p.seg0, p.seg1);
    g.stroke(&Path::rrect(x + 0.5, y + 1.0, w - 1.0, h - 1.0, h / 2.0 - 0.5), 0x16000000, 1.0);
    let sw = w / labels.len() as f32;
    for (i, (label, hit)) in labels.iter().enumerate() {
        let sx = x + i as f32 * sw;
        if i == sel {
            g.fill(&Path::rrect(sx + 2.0, y + 3.2, sw - 4.0, h - 4.0, (h - 4.0) / 2.0), 0x26000000);
            let k = Path::rrect(sx + 2.0, y + 2.0, sw - 4.0, h - 4.0, (h - 4.0) / 2.0);
            g.fill_v(&k, y + 2.0, y + h - 2.0, p.seg_on0, p.seg_on1);
            g.text(label, sx, y, sw, h, 11.5, p.text, SEMI | CENTER);
        } else {
            g.text(label, sx, y, sw, h, 11.5, if hv == Some(*hit) { p.text } else { p.text2 }, SEMI | CENTER);
            items.push((*hit, [sx, y, sw, h]));
        }
    }
}

/// `− value +` control. Clicking the value turns it into a text field (`edit`).
#[allow(clippy::too_many_arguments)]
fn stepper(g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, right: f32, y: f32, value: &str, edit: Option<&Edit>, hits: (Hit, Hit, Hit), hv: Option<Hit>) {
    let (minus_h, val_h, plus_h) = hits;
    let plus = [right - 28.0, y, 28.0, 28.0];
    let val = [plus[0] - 82.0, y, 78.0, 28.0];
    let minus = [val[0] - 32.0, y, 28.0, 28.0];
    pill(g, minus[0], minus[1], minus[2], minus[3], "−", false, hv == Some(minus_h));
    pill(g, plus[0], plus[1], plus[2], plus[3], "+", false, hv == Some(plus_h));
    text_field(g, val, value, edit, hv == Some(val_h));
    items.push((minus_h, minus));
    items.push((val_h, val));
    items.push((plus_h, plus));
}

/// A value that turns into a text field when clicked (`edit` while typing).
fn text_field(g: &Gfx, val: [f32; 4], value: &str, edit: Option<&Edit>, hover: bool) {
    let p = pal();
    let field = Path::rrect(val[0], val[1], val[2], val[3], 7.0);
    if let Some(e) = edit {
        g.fill_v(&field, val[1], val[1] + val[3], if p.dark { 0xFF1D3357 } else { 0xFFF4F8FF }, if p.dark { 0xFF16294A } else { 0xFFE6EFFF });
        g.stroke(&field, 0xFF2D7FF9, 1.6);
        let (tw, _) = if e.text.is_empty() { (0.0, 0.0) } else { g.measure_at(&e.text, 12.5, SEMI) };
        let cx = val[0] + val[2] / 2.0;
        if e.fresh && !e.text.is_empty() {
            g.fill(&Path::rrect(cx - tw / 2.0 - 2.0, val[1] + 6.0, tw + 4.0, val[3] - 12.0, 3.0), 0x552D7FF9);
        }
        g.text(&e.text, val[0], val[1], val[2], val[3], 12.5, p.text, SEMI | CENTER);
        let caret = cx + tw / 2.0 + 1.5;
        g.line(caret, val[1] + 7.0, caret, val[1] + val[3] - 7.0, p.link, 1.4);
    } else {
        if hover {
            g.fill(&field, p.hover);
            g.stroke(&field, p.btn_line, 1.0);
        }
        g.text(value, val[0], val[1], val[2], val[3], 12.5, p.text, SEMI | CENTER);
    }
}

/// Small text link (e.g. "Reset") right-aligned to `right`.
fn link(g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, label: &str, right: f32, y: f32, hit: Hit, hv: Option<Hit>) {
    let p = pal();
    let r = [right - 70.0, y - 2.0, 70.0, 20.0];
    g.text(label, r[0], r[1], r[2], r[3], 11.0, if hv == Some(hit) { p.link_hover } else { p.link }, SEMI | RIGHT);
    items.push((hit, r));
}

/// Dark hover bubble with the full text, above `r` (or below it near the top).
fn tooltip(g: &Gfx, text: &str, r: [f32; 4]) {
    let (tw, _) = g.measure_at(text, 11.5, SEMI);
    let (bw, bh) = (tw + 20.0, 26.0);
    let bx = (r[0] + r[2] / 2.0 - bw / 2.0).clamp(8.0, W - 8.0 - bw);
    let above = r[1] - bh - 6.0;
    let by = if above >= 8.0 { above } else { r[1] + r[3] + 6.0 };
    g.fill(&Path::rrect(bx, by + 1.5, bw, bh, bh / 2.0), 0x30000000);
    let bubble = Path::rrect(bx, by, bw, bh, bh / 2.0);
    g.fill(&bubble, 0xEE141518);
    if pal().dark {
        g.stroke(&bubble, 0x30FFFFFF, 1.0); // stays visible on dark / black themes
    }
    g.text(text, bx, by, bw, bh, 11.5, 0xFFFFFFFF, SEMI | CENTER);
}

fn tip(h: Hit, page: u8) -> Option<&'static str> {
    Some(match h {
        Hit::WarnPlain => "Warn about single keys: ask before using a shortcut without Ctrl, Alt or Win",
        Hit::More(_) => "All shortcuts for this action: up to 6, incl. controllers",
        Hit::Remove(_, _) => "Remove this shortcut",
        Hit::KeysBack => "Back to all actions",
        Hit::Gear if page == 0 => "Advanced settings",
        Hit::Gear => "Back to settings",
        Hit::BarUp(_) => "Move earlier (left) in the toolbar",
        Hit::BarDown(_) => "Move later (right) in the toolbar",
        Hit::HexEdit => "Click to type a color, e.g. #FF8800",
        Hit::ResetBar => "Default order, every tool shown",
        Hit::ResetColors => "Back to the original six colors",
        Hit::Swatch(_) => "Click to edit · press C while capturing to step through the colors",
        _ => return None,
    })
}

// ---------- colors ----------
fn to_hsv(c: u32) -> (f32, f32, f32) {
    let (r, g, b) = (((c >> 16) & 255) as f32 / 255.0, ((c >> 8) & 255) as f32 / 255.0, (c & 255) as f32 / 255.0);
    let max = r.max(g).max(b);
    let d = max - r.min(g).min(b);
    let h = if d <= 0.0 {
        0.0
    } else if max == r {
        60.0 * ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / d + 2.0)
    } else {
        60.0 * ((r - g) / d + 4.0)
    };
    (h, if max > 0.0 { d / max } else { 0.0 }, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> u32 {
    let c = v * s;
    let hp = (h.rem_euclid(360.0)) / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let ch = |f: f32| ((f + m) * 255.0).round().clamp(0.0, 255.0) as u32;
    0xFF00_0000 | ch(r) << 16 | ch(g) << 8 | ch(b)
}

fn chevron(g: &Gfx, cx: f32, cy: f32, up: bool, c: u32) {
    let d = if up { -1.0 } else { 1.0 };
    g.polyline(&[(cx - 4.5, cy - d * 2.2), (cx, cy + d * 2.3), (cx + 4.5, cy - d * 2.2)], c, 1.7);
}

fn bar_icon(id: u8) -> Icon {
    match id {
        0 => Icon::Text,
        1 => Icon::Blur,
        2 => Icon::Censor,
        3 => Icon::Arrow,
        4 => Icon::Line,
        5 => Icon::Circle,
        6 => Icon::Pen,
        config::BAR_IMAGE => Icon::Image,
        config::BAR_COLOR => Icon::Color(app().cfg.palette[0]),
        config::BAR_UNDO => Icon::Undo,
        config::BAR_SAVE => Icon::Save,
        config::BAR_COPY => Icon::Copy,
        _ => Icon::Close,
    }
}

/// Miniature of the settings window in a given palette (theme picker).
fn theme_preview(g: &Gfx, p: &Pal, x: f32, y: f32, w: f32, h: f32) {
    let win = Path::rrect(x, y, w, h, 9.0);
    g.fill(&win, p.bg);
    g.clip(&win);
    g.fill_v(&Path::rect(x, y, w, 20.0), y, y + 20.0, p.head0, p.head1);
    icons::camera(g, x + 6.0, y + 4.0, 12.0);
    g.fill(&Path::rrect(x + 22.0, y + 8.0, 30.0, 4.0, 2.0), p.title);
    let c = Path::rrect(x + 6.0, y + 26.0, w - 12.0, h - 32.0, 6.0);
    g.fill(&c, p.card);
    g.stroke(&c, p.card_line, 0.8);
    for (i, on) in [true, false].iter().enumerate() {
        let ry = y + 34.0 + i as f32 * 18.0;
        g.fill(&Path::rrect(x + 12.0, ry + 2.0, w * 0.38, 4.0, 2.0), p.text2);
        let t = Path::rrect(x + w - 32.0, ry, 18.0, 9.0, 4.5);
        if *on {
            g.fill(&t, 0xFF34C759);
        } else {
            g.fill(&t, p.off0);
        }
        g.fill(&Path::circle(if *on { x + w - 18.5 } else { x + w - 27.5 }, ry + 4.5, 3.5), 0xFFFFFFFF);
    }
    g.unclip();
    g.stroke(&win, if p.dark { 0x40FFFFFF } else { 0x30000000 }, 1.0);
}

// ---------- window ----------
pub unsafe fn show() {
    if SET.try_get().is_none() {
        let cls = wz(CLASS);
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: app().hinst,
            hIcon: app().icon,
            hIconSm: app().icon_sm,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        SET.set(Settings {
            hwnd: null_mut(),
            s: 1.0,
            hover: None,
            items: Vec::new(),
            thumbs: Vec::new(),
            back: None,
            tracking: false,
            autostart: false,
            tab: 0,
            recording: None,
            expand: None,
            devices: Vec::new(),
            edit: None,
            confirm: None,
            page: 0,
            swatch: 0,
            hsv: (0.0, 0.0, 0.0),
            drag: None,
        });
    }
    let st = SET.get();
    if !st.hwnd.is_null() {
        ShowWindow(st.hwnd, SW_RESTORE);
        force_foreground(st.hwnd);
        return;
    }
    let c = cursor();
    let (_, work, s) = monitor_at(c.x, c.y);
    let (w, h) = ((W * s) as i32, (H * s) as i32);
    let x = work.left + ((work.right - work.left) - w) / 2;
    let y = (work.top + ((work.bottom - work.top) - h) / 2).max(work.top);
    st.s = s;
    st.autostart = config::autostart();
    st.hover = None;
    st.edit = None;
    st.confirm = None;
    st.page = 0;
    st.expand = None;
    st.drag = None;
    st.hsv = to_hsv(app().cfg.palette[st.swatch]);
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW,
        wz(CLASS).as_ptr(),
        wz("Aperture").as_ptr(),
        WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        x,
        y,
        w,
        h,
        null_mut(),
        null_mut(),
        app().hinst,
        null(),
    );
    st.hwnd = hwnd;
    round_corners(hwnd);
    theme::apply_window(hwnd);
    SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
    st.load_thumbs();
    ShowWindow(hwnd, SW_SHOW);
    force_foreground(hwnd);
}

/// Dev helper (`--render-settings <out.png> [tab] [hover]`): paints the settings
/// window off-screen at 100 % scale, optionally with a number field being edited
/// (hover "edit"), the replay row hovered (hover "replay"), the single-key
/// warning hovered (hover "warn"), Advanced settings open (hover "advanced"), an
/// action's full shortcut list open (hover "more") and/or sample controller
/// shortcuts (hover "pads", "pads-more"; only in the picture, nothing is saved).
pub unsafe fn render_png(out: &str, tab: u8, hover: &str) {
    if hover.starts_with("pads") {
        use config::*;
        let b = &mut app().cfg.binds;
        b[0][1] = Bind::pad(DEV_PS, &[5, 2]).unwrap();
        b[0][2] = Bind::pad(DEV_XBOX, &[5, 1]).unwrap();
        b[0][3] = Bind::pad(DEV_DECK, &[3]).unwrap();
        b[0][4] = Bind::pad(0x0F0D_00C1, &[5, PAD_UP]).unwrap();
        b[0][5] = Bind::new(M_CTRL, 0x05);
        b[1][0] = Bind::pad(DEV_PS, &[9, 4]).unwrap();
        b[2][0] = Bind::pad(DEV_XBOX, &[9, 3]).unwrap();
        b[4][1] = Bind::pad(DEV_STEAM, &[12, PAD_DOWN]).unwrap();
        b[5][0] = Bind::pad(DEV_PS, &[1, 3, 13]).unwrap();
    }
    let cls = wz("AperturePreview");
    let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: app().hinst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(0, cls.as_ptr(), null(), WS_POPUP, 0, 0, W as i32, H as i32, null_mut(), null_mut(), app().hinst, null());
    let mut st = Settings {
        hwnd,
        s: 1.0,
        hover: match hover {
            "replay" => Some(Hit::Replay),
            "warn" => Some(Hit::WarnPlain),
            "advanced" => Some(Hit::BarUp(3)),
            _ => None,
        },
        items: Vec::new(),
        thumbs: Vec::new(),
        back: None,
        tracking: false,
        autostart: false,
        tab,
        recording: None,
        expand: hover.ends_with("more").then_some(0),
        devices: vec!["DualSense Wireless Controller".into(), "Stream Deck MK.2".into()],
        edit: (hover == "edit").then(|| Edit { field: Field::ReplayFps, text: "75".into(), fresh: false }),
        confirm: None,
        page: (hover == "advanced") as u8,
        swatch: 0,
        hsv: to_hsv(app().cfg.palette[0]),
        drag: None,
    };
    let Some(target) = Dib::new(W as i32, H as i32) else { return };
    st.paint(target.dc);
    let px = std::slice::from_raw_parts(target.bits, (W * H) as usize).iter().map(|p| p | 0xFF00_0000).collect();
    let img = Img { w: W as i32, h: H as i32, px, alpha: false };
    let _ = std::fs::write(out, encode_png(&img));
    DestroyWindow(hwnd);
}

pub unsafe fn refresh() {
    if let Some(st) = SET.try_get() {
        if !st.hwnd.is_null() {
            st.load_thumbs();
            InvalidateRect(st.hwnd, null(), 0);
        }
    }
}

/// The keyboard / mouse hook or a controller captured a shortcut for the slot being edited.
pub unsafe fn on_recorded(b: config::Bind) {
    let Some(st) = SET.try_get() else { return };
    hook::set_recording(false);
    let Some((a, s)) = st.recording.take() else { return };
    let cfg = &mut app().cfg;
    let mut changed = false;
    if b.is_pad() {
        set_bind(a, s, b);
    } else if b.mods == 0 && b.vk == 0x1B {
        // Esc: cancel
    } else if b.mods == 0 && (b.vk == 0x08 || b.vk == 0x2E) {
        cfg.binds[a][s] = config::Bind::NONE;
        changed = true;
    } else if !b.valid() && cfg.warn_plain {
        st.confirm = Some((a, s, b, false)); // ask first
    } else {
        set_bind(a, s, b);
    }
    if changed {
        save_binds();
    }
    if !st.hwnd.is_null() {
        InvalidateRect(st.hwnd, null(), 0);
    }
}

/// Stores a shortcut (taking it away from any other action that had it).
unsafe fn set_bind(a: usize, s: usize, b: config::Bind) {
    let cfg = &mut app().cfg;
    for slot in cfg.binds.iter_mut().flatten() {
        if *slot == b {
            *slot = config::Bind::NONE; // a shortcut can only do one thing
        }
    }
    cfg.binds[a][s] = b;
    save_binds();
}

unsafe fn save_binds() {
    let cfg = &mut app().cfg;
    config::tidy_binds(&mut cfg.binds);
    cfg.save();
    config::apply_binds(cfg);
    app::refresh_tray();
}

/// Little square checkbox.
fn checkbox(g: &Gfx, x: f32, y: f32, on: bool, hover: bool) {
    let p = pal();
    let r = Path::rrect(x, y, 18.0, 18.0, 5.0);
    if on {
        g.fill_v(&r, y, y + 18.0, 0xFF4D96FF, 0xFF1A59CC);
        g.polyline(&[(x + 4.5, y + 9.5), (x + 7.8, y + 12.8), (x + 13.5, y + 5.8)], 0xFFFFFFFF, 2.0);
    } else {
        g.fill_v(&r, y, y + 18.0, p.btn0, if hover { p.btn_hover1 } else { p.btn1 });
        g.stroke(&r, p.btn_line, 1.0);
    }
}

pub unsafe fn close() {
    if let Some(st) = SET.try_get() {
        if !st.hwnd.is_null() {
            DestroyWindow(st.hwnd);
        }
    }
}

fn key_name(i: usize) -> String {
    app().cfg.binds[i].iter().find(|b| b.is_set()).map(|b| b.name()).unwrap_or_else(|| "No shortcut".into())
}

impl Settings {
    unsafe fn load_thumbs(&mut self) {
        self.thumbs.clear();
        for p in store::list() {
            let tp = store::thumb_of(&p);
            let img = match decode_file(&tp.to_string_lossy()) {
                Some(i) => i,
                None => match decode_file(&p.to_string_lossy()) {
                    Some(i) => i.fit(320, 240),
                    None => continue,
                },
            };
            let mut t = Thumb { path: p, img, bmp: null_mut() };
            t.bmp = bitmap_over(t.img.w, t.img.h, t.img.px.as_mut_ptr(), PF_ARGB);
            self.thumbs.push(t);
        }
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        self.items.iter().rev().find(|(_, r)| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]).map(|(h, _)| *h)
    }

    unsafe fn stop_recording(&mut self) {
        if self.recording.take().is_some() {
            hook::set_recording(false);
        }
    }

    unsafe fn paint(&mut self, hdc: HDC) {
        let mut rc: RECT = std::mem::zeroed();
        GetClientRect(self.hwnd, &mut rc);
        let (cw, ch) = (rc.right.max(1), rc.bottom.max(1));
        if self.back.as_ref().is_none_or(|b| b.w != cw || b.h != ch) {
            self.back = Dib::new(cw, ch);
        }
        let Some(back) = &self.back else { return };
        let dc = back.dc;
        let mut items: Vec<(Hit, [f32; 4])> = Vec::new();
        let hv = self.hover;
        let cfg = &app().cfg;
        let p = pal();
        {
            let g = Gfx::from_hdc(dc);
            g.scale(self.s);
            g.rect(0.0, 0.0, W + 2.0, H + 2.0, p.bg);
            g.fill_v(&Path::rect(0.0, 0.0, W + 2.0, 76.0), 0.0, 76.0, p.head0, p.head1);

            // header
            icons::camera(&g, 22.0, 14.0, 46.0);
            g.text("Aperture", 78.0, 16.0, 300.0, 28.0, 22.0, p.title, SEMI);
            let sub = if self.page == 1 { "Advanced settings" } else { "Screenshots at the speed of light" };
            g.text(sub, 79.0, 44.0, 300.0, 18.0, 12.5, p.text2, 0);
            let cr = [W - 50.0, 22.0, 28.0, 28.0];
            if hv == Some(Hit::Close) {
                icons::draw(&g, Icon::Close, cr[0], cr[1], cr[2]);
            } else {
                let c = Path::circle(cr[0] + 14.0, cr[1] + 14.0, 11.0);
                g.fill_v(&c, cr[1] + 3.0, cr[1] + 25.0, p.close0, p.close1);
                g.stroke(&c, p.card_line, 1.0);
                g.line(cr[0] + 10.0, cr[1] + 10.0, cr[0] + 18.0, cr[1] + 18.0, p.close_x, 1.6);
                g.line(cr[0] + 18.0, cr[1] + 10.0, cr[0] + 10.0, cr[1] + 18.0, p.close_x, 1.6);
            }
            items.push((Hit::Close, cr));
            // gear: Advanced settings (lit while open)
            let gr = [W - 86.0, 22.0, 28.0, 28.0];
            if hv == Some(Hit::Gear) {
                icons::draw(&g, Icon::Gear, gr[0], gr[1], gr[2]);
            } else {
                let (cx, cy) = (gr[0] + 14.0, gr[1] + 14.0);
                let c = Path::circle(cx, cy, 11.0);
                let open = self.page == 1;
                g.fill_v(&c, gr[1] + 3.0, gr[1] + 25.0, if open { 0xFF4D96FF } else { p.close0 }, if open { 0xFF1A59CC } else { p.close1 });
                g.stroke(&c, p.card_line, 1.0);
                g.fill(&Path::poly(&icons::gear_points(cx, cy, 6.6, 4.9, 8)), if open { 0xFFFFFFFF } else { p.close_x });
                g.fill(&Path::circle(cx, cy, 2.0), if open { 0xFF2A6FE0 } else { p.close0 });
            }
            items.push((Hit::Gear, gr));
            if self.page == 1 {
                let br = [W - 162.0, 22.0, 66.0, 28.0];
                pill(&g, br[0], br[1], br[2], br[3], "‹  Back", false, hv == Some(Hit::Back));
                items.push((Hit::Back, br));
            }

            if self.page == 1 {
                self.paint_advanced(&g, &mut items);
            } else {
                // ---- left column ----
                let lx = 22.0;
                let lw = 360.0;
                section(&g, lx, 86.0, "CAPTURE");
                let tw = (lw - 30.0) / 4.0;
                let tiles = [(Icon::Region, "Region", 0), (Icon::Free, "Freeform", 1), (Icon::Full, "Full screen", 2), (Icon::Record, "Record", 4)];
                for (i, (ic, name, bind)) in tiles.iter().enumerate() {
                    let x = lx + i as f32 * (tw + 10.0);
                    let on = hv == Some(Hit::Cap(i));
                    let y = if on { 103.0 } else { 104.0 };
                    let th = 86.0;
                    g.fill(&Path::rrect(x, y + 2.0, tw, th, 14.0), if on { 0x1A1F6FEB } else { p.card_shadow });
                    let path = Path::rrect(x, y, tw, th, 14.0);
                    g.fill_v(&path, y, y + th, p.tile0, if on { p.tile_hover1 } else { p.tile1 });
                    g.stroke(&path, if on { 0x902D7FF9 } else { p.tile_line }, 1.0);
                    g.stroke(&Path::rrect(x + 1.0, y + 1.0, tw - 2.0, th - 2.0, 13.0), p.tile_hi, 1.0);
                    icons::draw(&g, *ic, x + (tw - 32.0) / 2.0, y + 11.0, 32.0);
                    g.text(name, x, y + 48.0, tw, 18.0, 12.5, p.text, SEMI | CENTER);
                    g.text(&key_name(*bind), x + 2.0, y + 66.0, tw - 4.0, 14.0, 10.0, p.text3, CENTER);
                    items.push((Hit::Cap(i), [x, 104.0, tw, th]));
                }

                section(&g, lx, 206.0, "OUTPUT");
                let cy = 224.0;
                card(&g, lx, cy, lw, 138.0);
                let rows = [(Hit::Copy, "Copy to clipboard", cfg.copy), (Hit::Save, "Save to folder", cfg.save)];
                for (i, (hit, label, on)) in rows.iter().enumerate() {
                    let y = cy + i as f32 * 46.0;
                    if hv == Some(*hit) {
                        g.fill(&Path::rrect4(lx + 1.0, y + 1.0, lw - 2.0, 45.0, if i == 0 { 13.0 } else { 0.0 }, if i == 0 { 13.0 } else { 0.0 }, 0.0, 0.0), p.hover);
                    }
                    g.text(label, lx + 16.0, y, 250.0, 46.0, 13.5, p.text, 0);
                    toggle(&g, lx + lw - 60.0, y + 11.0, *on);
                    g.line(lx + 16.0, y + 46.0, lx + lw - 16.0, y + 46.0, p.divider, 1.0);
                    items.push((*hit, [lx, y, lw, 46.0]));
                }
                let fy = cy + 92.0;
                icons::draw(&g, Icon::Folder, lx + 14.0, fy + 12.0, 22.0);
                g.text(&cfg.folder, lx + 44.0, fy, lw - 44.0 - 138.0, 46.0, 12.0, p.text2, PATH_TRIM);
                let b1 = [lx + lw - 136.0, fy + 9.0, 66.0, 28.0];
                let b2 = [lx + lw - 64.0, fy + 9.0, 50.0, 28.0];
                pill(&g, b1[0], b1[1], b1[2], b1[3], "Change", false, hv == Some(Hit::Folder));
                pill(&g, b2[0], b2[1], b2[2], b2[3], "Open", false, hv == Some(Hit::OpenFolder));
                items.push((Hit::Folder, b1));
                items.push((Hit::OpenFolder, b2));

                section(&g, lx, 378.0, "SHORTCUTS");
                let sy = 396.0;
                card(&g, lx, sy, lw, 104.0);
                let rows2 = [
                    (Hit::Override, "Global shortcuts", "Take over Windows' snipping keys · edit in Shortcuts", cfg.override_keys),
                    (Hit::Autostart, "Start with Windows", "Waits quietly in the system tray", self.autostart),
                ];
                for (i, (hit, label, sub, on)) in rows2.iter().enumerate() {
                    let y = sy + i as f32 * 52.0;
                    g.text(label, lx + 16.0, y + 9.0, 280.0, 18.0, 13.5, p.text, 0);
                    g.text(sub, lx + 16.0, y + 28.0, 280.0, 16.0, 11.0, p.text3, 0);
                    toggle(&g, lx + lw - 60.0, y + 14.0, *on);
                    if i == 0 {
                        g.line(lx + 16.0, y + 52.0, lx + lw - 16.0, y + 52.0, p.divider, 1.0);
                    }
                    items.push((*hit, [lx, y, lw, 52.0]));
                }

                // ---- right column: tabs ----
                let rx = 402.0;
                let rwid = W - rx - 22.0;
                let tabs = [("History", Hit::Tab(0)), ("Shortcuts", Hit::Tab(1)), ("Recording", Hit::Tab(2)), ("Theme", Hit::Tab(3))];
                segmented(&g, &mut items, rx, 80.0, rwid, 26.0, &tabs, self.tab as usize, hv);
                let py = 114.0;
                let ph = 386.0;
                card(&g, rx, py, rwid, ph);
                match self.tab {
                    1 => self.paint_keys(&g, &mut items, rx, py, rwid, ph),
                    2 => self.paint_recording(&g, &mut items, rx, py, rwid),
                    3 => self.paint_theme(&g, &mut items, rx, py, rwid),
                    _ => self.paint_history(&g, &mut items, rx, py, rwid, ph),
                }
            }

            if self.confirm.is_none() {
                if let Some((t, r)) = hv.and_then(|h| Some((tip(h, self.page)?, items.iter().find(|(i, _)| *i == h)?.1))) {
                    tooltip(&g, t, r);
                }
            }

            // "use a single key?" confirmation on top of everything
            if let Some((_, _, b, never)) = self.confirm {
                items.clear();
                g.rect(0.0, 0.0, W + 2.0, H + 2.0, if p.dark { 0xA0000000 } else { 0x70000000 });
                let (mw, mh) = (400.0, 196.0);
                let (mx, my) = ((W - mw) / 2.0, (H - mh) / 2.0);
                g.fill(&Path::rrect(mx, my + 4.0, mw, mh, 16.0), 0x40000000);
                let m = Path::rrect(mx, my, mw, mh, 16.0);
                g.fill(&m, p.card);
                g.stroke(&m, p.card_line, 1.0);
                let name = b.name();
                g.text(&format!("Use {name} on its own?"), mx + 24.0, my + 20.0, mw - 48.0, 24.0, 16.0, p.text, SEMI);
                g.text(
                    &format!("A shortcut without Ctrl, Alt or Win is caught everywhere, so pressing {name} while typing in other apps will start Aperture instead."),
                    mx + 24.0,
                    my + 52.0,
                    mw - 48.0,
                    54.0,
                    12.0,
                    p.text2,
                    WRAP,
                );
                let cb = [mx + 24.0, my + 112.0, 200.0, 22.0];
                checkbox(&g, cb[0], cb[1] + 2.0, never, hv == Some(Hit::ConfirmNever));
                g.text("Don't ask again", cb[0] + 28.0, cb[1], 170.0, 22.0, 12.0, p.text, 0);
                items.push((Hit::ConfirmNever, cb));
                let yes = [mx + mw - 24.0 - 120.0, my + mh - 50.0, 120.0, 30.0];
                let no = [yes[0] - 10.0 - 90.0, yes[1], 90.0, 30.0];
                pill(&g, no[0], no[1], no[2], no[3], "Cancel", false, hv == Some(Hit::ConfirmNo));
                pill(&g, yes[0], yes[1], yes[2], yes[3], "Use anyway", true, hv == Some(Hit::ConfirmYes));
                items.push((Hit::ConfirmNo, no));
                items.push((Hit::ConfirmYes, yes));
            }
        }
        self.items = items;
        BitBlt(hdc, 0, 0, cw, ch, dc, 0, 0, SRCCOPY);
    }

    fn paint_history(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, rx: f32, py: f32, rwid: f32, ph: f32) {
        let p = pal();
        let hv = self.hover;
        let pad = 12.0;
        let gap = 10.0;
        let cwid = (rwid - pad * 2.0 - gap) / 2.0;
        let chgt = (ph - pad * 2.0 - gap * 4.0) / 5.0;
        for i in 0..store::MAX {
            let (col, row) = (i % 2, i / 2);
            let x = rx + pad + col as f32 * (cwid + gap);
            let y = py + pad + row as f32 * (chgt + gap);
            let cell = Path::rrect(x, y, cwid, chgt, 10.0);
            if let Some(t) = self.thumbs.get(i) {
                let on = hv == Some(Hit::Thumb(i));
                g.fill(&cell, p.cell);
                g.clip(&cell);
                g.image_cover(t.bmp, t.img.w as f32, t.img.h as f32, x, y, cwid, chgt);
                if on {
                    g.rect(x, y, cwid, chgt, 0x401F6FEB);
                }
                g.unclip();
                g.stroke(&cell, if on { 0xFF2D7FF9 } else { p.card_line }, if on { 2.0 } else { 1.0 });
                if on {
                    pill(g, x + cwid / 2.0 - 30.0, y + chgt / 2.0 - 12.0, 60.0, 24.0, "Copy", true, false);
                }
                items.push((Hit::Thumb(i), [x, y, cwid, chgt]));
            } else {
                g.fill(&cell, p.cell);
                g.stroke(&cell, p.divider, 1.0);
            }
        }
        if self.thumbs.is_empty() {
            g.fill(&Path::rrect(rx + 40.0, py + ph / 2.0 - 34.0, rwid - 80.0, 68.0, 14.0), (p.card & 0x00FF_FFFF) | 0xF000_0000);
            g.text("No captures yet", rx, py + ph / 2.0 - 26.0, rwid, 22.0, 14.0, p.text, SEMI | CENTER);
            g.text("Your last 10 screenshots will appear here", rx, py + ph / 2.0 - 2.0, rwid, 18.0, 11.5, p.text3, CENTER);
        } else {
            let clr = [rx + rwid - 60.0, H - 30.0, 60.0, 20.0];
            g.text("Clear all", clr[0], clr[1], clr[2], clr[3], 11.5, if hv == Some(Hit::Clear) { p.link_hover } else { p.link }, SEMI | RIGHT);
            items.push((Hit::Clear, clr));
        }
        g.text("Click a capture to copy it again  ·  right-click to open", rx, H - 30.0, rwid - 70.0, 20.0, 11.0, p.text3, 0);
    }

    fn slot_state(&self, a: usize, s: usize) -> u8 {
        if self.recording == Some((a, s)) {
            2
        } else if app().cfg.binds[a][s].is_set() {
            0
        } else {
            1
        }
    }

    fn paint_keys(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, rx: f32, py: f32, rwid: f32, ph: f32) {
        if let Some(a) = self.expand {
            return self.paint_keys_all(g, items, a, rx, py, rwid, ph);
        }
        let cfg = &app().cfg;
        let p = pal();
        let hv = self.hover;
        let clip_sub = format!("Last {}", config::fmt_secs(cfg.replay_secs));
        let subs = ["Drag a box", "Draw any shape", "One monitor", "All screens, instantly", "Start / stop", clip_sub.as_str()];
        let (kw, kh, mw, gap) = (77.0, 28.0, 20.0, 4.0);
        let more_x = rx + rwid - 10.0 - mw;
        let slot_x = [more_x - gap * 2.0 - kw * 2.0, more_x - gap - kw];
        let tx = rx + 40.0;
        let name_w = slot_x[0] - tx - 3.0;
        for a in 0..6 {
            let y = py + 6.0 + a as f32 * 46.0;
            icons::draw(g, KEY_ICONS[a], rx + 10.0, y + 12.0, 22.0);
            g.text(config::ACTION_NAMES[a], tx, y + 6.0, name_w, 18.0, 12.5, p.text, SEMI);
            g.text(subs[a], tx, y + 24.0, name_w, 15.0, 10.5, p.text3, 0);
            for (s, x) in slot_x.into_iter().enumerate() {
                keycap(g, x, y + 9.0, kw, kh, &cfg.binds[a][s], self.slot_state(a, s), hv == Some(Hit::Bind(a, s)), false);
                items.push((Hit::Bind(a, s), [x, y + 9.0, kw, kh]));
            }
            let extra = config::bind_count(&cfg.binds[a]).saturating_sub(2);
            more_button(g, more_x, y + 9.0, mw, kh, extra, hv == Some(Hit::More(a)));
            items.push((Hit::More(a), [more_x, y + 9.0, mw, kh]));
            if a < 5 {
                g.line(rx + 14.0, y + 46.0, rx + rwid - 14.0, y + 46.0, p.divider, 1.0);
            }
        }
        let ty = py + 6.0 + 6.0 * 46.0 + 6.0;
        if cfg.override_keys {
            g.text(
                "Click a key, then press a shortcut: keys, mouse side buttons or controller buttons. Backspace removes it, Esc cancels. ••• holds up to 6 per action.",
                rx + 16.0,
                ty,
                rwid - 32.0,
                48.0,
                10.5,
                p.text3,
                WRAP,
            );
        } else {
            g.text("Global shortcuts are turned off. Switch them on under Shortcuts on the left.", rx + 16.0, ty, rwid - 32.0, 48.0, 11.0, p.warn, WRAP | SEMI);
        }
        let rr = [rx + rwid - 14.0 - 132.0, py + ph - 40.0, 132.0, 28.0];
        pill(g, rr[0], rr[1], rr[2], rr[3], "Reset to defaults", false, hv == Some(Hit::ResetKeys));
        items.push((Hit::ResetKeys, rr));
        let wr = [rx + 8.0, py + ph - 42.0, rr[0] - rx - 16.0, 32.0];
        if hv == Some(Hit::WarnPlain) {
            g.fill(&Path::rrect(wr[0], wr[1], wr[2], wr[3], 8.0), p.hover);
        }
        toggle(g, rx + 14.0, py + ph - 38.0, cfg.warn_plain);
        g.text("Warn about single keys", rx + 66.0, py + ph - 40.0, wr[2] - 60.0, 28.0, 11.5, p.text, 0);
        items.push((Hit::WarnPlain, wr));
    }

    /// Every shortcut of one action (opened with its ••• button), with room to add more.
    fn paint_keys_all(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, a: usize, rx: f32, py: f32, rwid: f32, ph: f32) {
        let cfg = &app().cfg;
        let p = pal();
        let hv = self.hover;
        let back = [rx + 12.0, py + 12.0, 28.0, 28.0];
        pill(g, back[0], back[1], back[2], back[3], "‹", false, hv == Some(Hit::KeysBack));
        items.push((Hit::KeysBack, back));
        icons::draw(g, KEY_ICONS[a], rx + 50.0, py + 15.0, 22.0);
        g.text(config::ACTION_NAMES[a], rx + 82.0, py + 9.0, rwid - 96.0, 18.0, 13.5, p.text, SEMI);
        let n = config::bind_count(&cfg.binds[a]);
        let sub = match n {
            0 => "No shortcuts yet".to_string(),
            1 => "1 shortcut".to_string(),
            _ => format!("{n} shortcuts · any of them works"),
        };
        g.text(&sub, rx + 82.0, py + 28.0, rwid - 96.0, 15.0, 10.5, p.text3, 0);
        g.line(rx + 14.0, py + 52.0, rx + rwid - 14.0, py + 52.0, p.divider, 1.0);

        const ROW: f32 = 36.0;
        let (kx, kh) = (rx + 36.0, 30.0);
        let kw = rwid - (kx - rx) - 14.0 - 34.0;
        for s in 0..(n + 1).min(SLOTS) {
            let y = py + 62.0 + s as f32 * ROW;
            g.text(&(s + 1).to_string(), rx + 12.0, y, 20.0, kh, 11.0, p.text3, SEMI | CENTER);
            let b = cfg.binds[a][s];
            keycap(g, kx, y, kw, kh, &b, self.slot_state(a, s), hv == Some(Hit::Bind(a, s)), true);
            items.push((Hit::Bind(a, s), [kx, y, kw, kh]));
            if b.is_set() {
                let r = [kx + kw + 6.0, y + 1.0, 28.0, 28.0];
                pill(g, r[0], r[1], r[2], r[3], "×", false, hv == Some(Hit::Remove(a, s)));
                items.push((Hit::Remove(a, s), r));
            }
        }
        if n >= SLOTS {
            g.text(&format!("That's the most an action can have ({SLOTS})."), kx, py + 62.0 + SLOTS as f32 * ROW - 2.0, kw, 16.0, 10.5, p.text3, 0);
        }

        let fy = py + 62.0 + SLOTS as f32 * ROW + 20.0;
        g.text(
            "Keys, mouse side buttons, Xbox and PlayStation pads, Stream Deck keys and other gamepads. For a combo, hold one controller button and press another (games still see the press).",
            rx + 16.0,
            fy,
            rwid - 32.0,
            44.0,
            10.0,
            p.text3,
            WRAP,
        );
        let list = if self.devices.is_empty() { "No controllers found. Plug one in, then add a shortcut.".to_string() } else { format!("Connected: {}", self.devices.join("  ·  ")) };
        g.text(&list, rx + 16.0, py + ph - 30.0, rwid - 32.0, 20.0, 10.5, if self.devices.is_empty() { p.text3 } else { p.text2 }, SEMI);
    }

    fn paint_recording(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, rx: f32, py: f32, rwid: f32) {
        let cfg = &app().cfg;
        let p = pal();
        let hv = self.hover;
        let right = rx + rwid - 14.0;
        let edit = self.edit.as_ref();
        const ROW: f32 = 42.0;
        let divider = |y: f32| g.line(rx + 14.0, y, right, y, p.divider, 1.0);
        // label on the left of a row; while its number is being typed, a hint goes under it
        let label = |y: f32, text: &str, hint: Option<String>| match hint {
            Some(hint) => {
                g.text(text, rx + 16.0, y + 4.0, 160.0, 20.0, 13.0, p.text, 0);
                g.text(&hint, rx + 16.0, y + 24.0, 140.0, 14.0, 10.0, p.text3, 0);
            }
            None => g.text(text, rx + 16.0, y, 160.0, ROW, 13.0, p.text, 0),
        };
        let fps_hint = || format!("{} to {}", config::FPS_MIN, config::FPS_MAX);
        let res_row = |items: &mut Vec<(Hit, [f32; 4])>, y: f32, cur: u32, hit: fn(u32) -> Hit| {
            label(y, "Resolution", None);
            let labels: Vec<(String, Hit)> = config::RES_STEPS.iter().map(|r| (if *r == 0 { "Native".to_string() } else { format!("{r}p") }, hit(*r))).collect();
            let refs: Vec<(&str, Hit)> = labels.iter().map(|(l, h)| (l.as_str(), *h)).collect();
            let sel = config::RES_STEPS.iter().position(|r| *r == cur).unwrap_or(usize::MAX);
            let sw = 226.0;
            segmented(g, items, right - sw, y + 8.0, sw, 26.0, &refs, sel, hv);
        };

        // ---- screen recording
        let mut y = py + 10.0;
        section(g, rx + 14.0, y, "SCREEN RECORDING");
        y += 18.0;
        let e = edit.filter(|e| e.field == Field::RecFps);
        label(y, "Frame rate", e.map(|_| fps_hint()));
        stepper(g, items, right, y + 7.0, &format!("{} fps", cfg.rec_fps), e, (Hit::RecFpsMinus, Hit::RecFpsEdit, Hit::RecFpsPlus), hv);
        y += ROW;
        divider(y);
        res_row(items, y, cfg.rec_res, Hit::RecRes);
        y += ROW;

        // ---- replay clips
        y += 8.0;
        section(g, rx + 14.0, y, "REPLAY CLIPS");
        y += 18.0;
        if hv == Some(Hit::Replay) {
            g.fill(&Path::rrect(rx + 6.0, y, rwid - 12.0, 50.0, 8.0), p.hover);
        }
        icons::draw(g, Icon::Record, rx + 14.0, y + 13.0, 24.0);
        g.text("Replay clips", rx + 48.0, y + 7.0, 220.0, 18.0, 13.5, p.text, SEMI);
        let sub = if cfg.replay {
            let r = crate::media::primary_rect();
            let (w, h) = crate::media::scaled_size((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32, cfg.replay_res);
            let mb = crate::media::bitrate(w, h, cfg.replay_fps) as u64 * (cfg.replay_secs as u64 + 8) / 8 / 1_000_000;
            // variable bitrate: this is the most it can take (a busy screen); a still one takes far less
            format!("Keeps the last {} · up to {mb} MB of disk", config::fmt_secs(cfg.replay_secs))
        } else {
            format!("Keeps the last {} ready to save", config::fmt_secs(cfg.replay_secs))
        };
        g.text(&sub, rx + 48.0, y + 26.0, right - 60.0 - rx - 48.0, 16.0, 11.0, p.text3, 0);
        toggle(g, right - 44.0, y + 13.0, cfg.replay);
        items.push((Hit::Replay, [rx, y, rwid, 50.0]));
        y += 50.0;
        divider(y);
        let e = edit.filter(|e| e.field == Field::Clip);
        label(y, "Clip length", e.map(|_| "e.g. 90, 2m, 1:30".to_string()));
        stepper(g, items, right, y + 7.0, &config::fmt_secs(cfg.replay_secs), e, (Hit::ClipMinus, Hit::ClipEdit, Hit::ClipPlus), hv);
        y += ROW;
        divider(y);
        let e = edit.filter(|e| e.field == Field::ReplayFps);
        label(y, "Frame rate", e.map(|_| fps_hint()));
        stepper(g, items, right, y + 7.0, &format!("{} fps", cfg.replay_fps), e, (Hit::ReplayFpsMinus, Hit::ReplayFpsEdit, Hit::ReplayFpsPlus), hv);
        y += ROW;
        divider(y);
        res_row(items, y, cfg.replay_res, Hit::ReplayRes);
        y += ROW;
        divider(y);

        // ---- video folder
        g.text("Save videos to", rx + 16.0, y + 7.0, 180.0, 18.0, 13.0, p.text, 0);
        g.text(&cfg.video_folder, rx + 16.0, y + 27.0, rwid - 32.0 - 130.0, 18.0, 11.5, p.text2, PATH_TRIM);
        let b1 = [right - 122.0, y + 13.0, 66.0, 28.0];
        let b2 = [right - 50.0, y + 13.0, 50.0, 28.0];
        pill(g, b1[0], b1[1], b1[2], b1[3], "Change", false, hv == Some(Hit::VideoFolder));
        pill(g, b2[0], b2[1], b2[2], b2[3], "Open", false, hv == Some(Hit::OpenVideoFolder));
        items.push((Hit::VideoFolder, b1));
        items.push((Hit::OpenVideoFolder, b2));
    }

    fn paint_theme(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>, rx: f32, py: f32, rwid: f32) {
        let p = pal();
        let hv = self.hover;
        let gap = 10.0;
        let cw = (rwid - 28.0 - gap * 2.0) / 3.0;
        for t in 0..3u8 {
            let x = rx + 14.0 + t as f32 * (cw + gap);
            let y = py + 14.0;
            let sel = theme::current() == t;
            let on = hv == Some(Hit::Theme(t));
            let frame = Path::rrect(x, y, cw, 148.0, 12.0);
            g.fill(&frame, if on && !sel { p.hover } else { 0 });
            theme_preview(g, theme::get(t), x + 8.0, y + 8.0, cw - 16.0, 96.0);
            g.text(theme::NAMES[t as usize], x, y + 110.0, cw, 18.0, 12.5, p.text, SEMI | CENTER);
            let sub = ["Default", "Easy on the eyes", "Pure black · OLED"][t as usize];
            g.text(sub, x, y + 128.0, cw, 14.0, 10.0, p.text3, CENTER);
            if sel {
                g.stroke(&frame, 0xFF2D7FF9, 2.0);
                let (bx, by) = (x + cw - 12.0, y + 12.0);
                let badge = Path::circle(bx, by, 9.0);
                g.fill_v(&badge, by - 9.0, by + 9.0, 0xFF5AA2FF, 0xFF1A59CC);
                g.polyline(&[(bx - 4.0, by), (bx - 1.0, by + 3.0), (bx + 4.0, by - 3.0)], 0xFFFFFFFF, 1.8);
            } else {
                g.stroke(&frame, if on { p.btn_line } else { p.divider }, 1.0);
            }
            items.push((Hit::Theme(t), [x, y, cw, 148.0]));
        }
        g.text(
            "Applies to this window, the capture toolbar and notifications. Charcoal uses true black, so OLED pixels switch off.",
            rx + 16.0,
            py + 178.0,
            rwid - 32.0,
            40.0,
            11.0,
            p.text3,
            WRAP,
        );
    }

    /// Advanced settings: the capture toolbar (order, which tools) and its colors.
    fn paint_advanced(&self, g: &Gfx, items: &mut Vec<(Hit, [f32; 4])>) {
        let cfg = &app().cfg;
        let p = pal();
        let hv = self.hover;

        // ---- left: capture toolbar
        let (lx, lw) = (22.0, 360.0);
        section(g, lx, 86.0, "CAPTURE TOOLBAR");
        link(g, items, "Reset", lx + lw - 4.0, 86.0, Hit::ResetBar, hv);
        let cy = 104.0;
        card(g, lx, cy, lw, 396.0);
        const RH: f32 = 26.0;
        let n = cfg.bar.len();
        let fade = (p.card & 0x00FF_FFFF) | 0xA800_0000;
        for (i, &id) in cfg.bar.iter().enumerate() {
            let y = cy + 6.0 + i as f32 * RH;
            let on = cfg.tool_on(id);
            let row = [lx + 6.0, y, lw - 12.0 - 66.0, RH];
            if id < config::BAR_TOOLS {
                let h = hv == Some(Hit::BarTool(id));
                if h {
                    g.fill(&Path::rrect(row[0], row[1] + 1.0, row[2], row[3] - 2.0, 7.0), p.hover);
                }
                checkbox(g, lx + 14.0, y + 4.0, on, h);
                items.push((Hit::BarTool(id), row));
            } else {
                g.text("always shown", lx + 190.0, y, 96.0, RH, 10.5, p.text3, RIGHT);
            }
            icons::draw(g, bar_icon(id), lx + 44.0, y + 3.0, 20.0);
            if !on {
                g.rect(lx + 43.0, y + 2.0, 22.0, 22.0, fade);
            }
            g.text(config::BAR_NAMES[id as usize], lx + 74.0, y, 140.0, RH, 12.5, if on { p.text } else { p.text3 }, if on { SEMI } else { 0 });
            // move earlier / later
            for (k, up) in [(0, true), (1, false)] {
                let r = [lx + lw - 14.0 - 52.0 + k as f32 * 28.0, y + 3.0, 24.0, 20.0];
                let can = if up { i > 0 } else { i + 1 < n };
                let hit = if up { Hit::BarUp(i) } else { Hit::BarDown(i) };
                let rr = Path::rrect(r[0], r[1], r[2], r[3], 6.0);
                if can {
                    g.fill_v(&rr, r[1], r[1] + r[3], p.btn0, if hv == Some(hit) { p.btn_hover1 } else { p.btn1 });
                    g.stroke(&rr, p.btn_line, 1.0);
                    items.push((hit, r));
                }
                chevron(g, r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, up, if can { p.btn_text } else { p.divider });
            }
            // a separator in the toolbar shows up as a line here
            if i + 1 < n && config::bar_group(id) != config::bar_group(cfg.bar[i + 1]) {
                g.line(lx + 14.0, y + RH, lx + lw - 14.0, y + RH, p.divider, 1.0);
            }
        }

        // live preview of the toolbar
        let py = cy + 6.0 + n as f32 * RH + 4.0;
        let shown: Vec<u8> = cfg.bar.iter().copied().filter(|id| cfg.tool_on(*id)).collect();
        let (bs, gap, sep, pad) = (22.0, 2.0, 9.0, 6.0);
        let seps = shown.windows(2).filter(|w| config::bar_group(w[0]) != config::bar_group(w[1])).count() as f32;
        let bw = pad * 2.0 + shown.len() as f32 * bs + seps * sep + (shown.len() as f32 + seps - 1.0).max(0.0) * gap;
        let bh = bs + pad * 2.0;
        let (bx, by) = (lx + (lw - bw) / 2.0, py + (cy + 396.0 - py - bh) / 2.0);
        let bar = Path::rrect(bx, by, bw, bh, bh / 2.0);
        g.fill(&Path::rrect(bx, by + 1.5, bw, bh, bh / 2.0), 0x18000000);
        g.fill_v(&bar, by, by + bh, p.bar0, p.bar1);
        g.stroke(&bar, p.bar_line, 1.0);
        let mut x = bx + pad;
        for (k, &id) in shown.iter().enumerate() {
            if k > 0 && config::bar_group(shown[k - 1]) != config::bar_group(id) {
                let mx = x + sep / 2.0 - 0.5;
                g.line(mx, by + 9.0, mx, by + bh - 9.0, p.sep_a, 1.0);
                g.line(mx + 1.0, by + 9.0, mx + 1.0, by + bh - 9.0, p.sep_b, 1.0);
                x += sep + gap;
            }
            icons::draw(g, bar_icon(id), x + 2.0, by + pad + 2.0, bs - 4.0);
            x += bs + gap;
        }

        // footer
        let un = [lx, H - 30.0, 130.0, 20.0];
        g.text("Uninstall Aperture", un[0], un[1], un[2], un[3], 11.5, if hv == Some(Hit::Uninstall) { 0xFFE0453A } else { p.text3 }, 0);
        items.push((Hit::Uninstall, un));

        // ---- right: color presets
        let rx = 402.0;
        let rwid = W - rx - 22.0;
        section(g, rx, 86.0, "COLOR PRESETS");
        link(g, items, "Reset", rx + rwid - 4.0, 86.0, Hit::ResetColors, hv);
        card(g, rx, cy, rwid, 298.0);
        let cell = (rwid - 28.0) / 6.0;
        for (i, &c) in cfg.palette.iter().enumerate() {
            let (cx, sy) = (rx + 14.0 + cell * (i as f32 + 0.5), cy + 30.0);
            let sel = i == self.swatch;
            if sel {
                g.stroke(&Path::circle(cx, sy, 19.5), 0xFF2D7FF9, 2.4);
            } else if hv == Some(Hit::Swatch(i)) {
                g.stroke(&Path::circle(cx, sy, 19.5), p.btn_line, 1.6);
            }
            g.fill(&Path::circle(cx, sy + 1.0, 15.0), 0x30000000);
            let dot = Path::circle(cx, sy, 15.0);
            g.fill(&dot, c);
            g.stroke(&dot, if p.dark { 0x50FFFFFF } else { 0x38000000 }, 1.0);
            g.fill(&Path::ellipse(cx - 9.0, sy - 12.0, 18.0, 8.0), 0x38FFFFFF);
            items.push((Hit::Swatch(i), [cx - 21.0, sy - 21.0, 42.0, 42.0]));
        }

        let cur = cfg.palette[self.swatch];
        let (h, sat, val) = self.hsv;
        // saturation / value square
        let sq = [rx + 14.0, cy + 62.0, rwid - 28.0 - 32.0, 96.0];
        let sqp = Path::rrect(sq[0], sq[1], sq[2], sq[3], 8.0);
        g.clip(&sqp);
        g.rect(sq[0], sq[1], sq[2], sq[3], from_hsv(h, 1.0, 1.0));
        g.fill_lin(&Path::rect(sq[0], sq[1], sq[2], sq[3]), (sq[0] - 1.0, 0.0), (sq[0] + sq[2] + 1.0, 0.0), 0xFFFFFFFF, 0x00FFFFFF);
        g.fill_lin(&Path::rect(sq[0], sq[1], sq[2], sq[3]), (0.0, sq[1] - 1.0), (0.0, sq[1] + sq[3] + 1.0), 0x00000000, 0xFF000000);
        g.unclip();
        g.stroke(&sqp, p.card_line, 1.0);
        let (mx, my) = (sq[0] + sat * sq[2], sq[1] + (1.0 - val) * sq[3]);
        g.stroke(&Path::circle(mx, my, 7.0), 0x90000000, 3.2);
        g.stroke(&Path::circle(mx, my, 7.0), 0xFFFFFFFF, 2.0);
        items.push((Hit::Sv, sq));
        // hue strip
        let hu = [rx + rwid - 14.0 - 22.0, sq[1], 22.0, sq[3]];
        let hup = Path::rrect(hu[0], hu[1], hu[2], hu[3], 8.0);
        g.clip(&hup);
        for k in 0..6 {
            let seg = hu[3] / 6.0;
            let y0 = hu[1] + k as f32 * seg;
            g.fill_lin(&Path::rect(hu[0], y0, hu[2], seg + 0.6), (0.0, y0 - 0.3), (0.0, y0 + seg + 0.3), from_hsv(k as f32 * 60.0, 1.0, 1.0), from_hsv((k + 1) as f32 * 60.0, 1.0, 1.0));
        }
        g.unclip();
        g.stroke(&hup, p.card_line, 1.0);
        let hy = hu[1] + h / 360.0 * hu[3];
        let knob = Path::rrect(hu[0] - 3.0, hy - 3.5, hu[2] + 6.0, 7.0, 3.5);
        g.fill(&knob, 0xFFFFFFFF);
        g.stroke(&knob, 0x90000000, 1.2);
        items.push((Hit::Hue, hu));

        // R, G, B sliders
        let mut y = sq[1] + sq[3] + 6.0;
        for (k, name) in ["R", "G", "B"].iter().enumerate() {
            let shift = 16 - k as u32 * 8;
            let v = (cur >> shift) & 255;
            g.text(name, rx + 16.0, y, 20.0, 28.0, 12.0, p.text2, SEMI);
            let tr = [rx + 40.0, y + 9.0, rwid - 40.0 - 14.0 - 48.0, 10.0];
            let track = Path::rrect(tr[0], tr[1], tr[2], tr[3], 5.0);
            let lo = (cur & !(255 << shift)) | 0xFF00_0000;
            g.fill_lin(&track, (tr[0] - 1.0, 0.0), (tr[0] + tr[2] + 1.0, 0.0), lo, lo | (255 << shift));
            g.stroke(&track, p.card_line, 1.0);
            let kx = tr[0] + v as f32 / 255.0 * tr[2];
            let kn = Path::circle(kx, tr[1] + 5.0, 8.0);
            g.fill(&Path::circle(kx, tr[1] + 6.0, 8.0), 0x30000000);
            g.fill_v(&kn, tr[1] - 3.0, tr[1] + 13.0, 0xFFFFFFFF, p.knob1);
            g.stroke(&kn, if hv == Some(Hit::Chan(k as u8)) || self.drag == Some(Hit::Chan(k as u8)) { 0xFF2D7FF9 } else { 0x40000000 }, 1.0);
            g.text(&v.to_string(), rx + rwid - 14.0 - 40.0, y, 40.0, 28.0, 12.0, p.text, SEMI | RIGHT);
            items.push((Hit::Chan(k as u8), [tr[0], y, tr[2], 28.0]));
            y += 28.0;
        }

        // hex value + preview
        y += 2.0;
        let pv = Path::rrect(rx + 14.0, y, 58.0, 28.0, 7.0);
        g.fill(&pv, cur);
        g.stroke(&pv, if p.dark { 0x50FFFFFF } else { 0x38000000 }, 1.0);
        let hx = [rx + 80.0, y, 92.0, 28.0];
        let e = self.edit.as_ref().filter(|e| e.field == Field::Hex);
        if e.is_none() && hv != Some(Hit::HexEdit) {
            g.stroke(&Path::rrect(hx[0], hx[1], hx[2], hx[3], 7.0), p.divider, 1.0);
        }
        text_field(g, hx, &config::hex(cur), e, hv == Some(Hit::HexEdit));
        items.push((Hit::HexEdit, hx));
        g.text(&format!("Color {} of 6", self.swatch + 1), rx + 180.0, y, rwid - 194.0, 28.0, 11.5, p.text3, RIGHT);

        // ---- right, below: blur & black bar
        let sy = cy + 298.0 + 14.0;
        section(g, rx, sy, "BLUR & BLACK BAR");
        let ry = sy + 18.0;
        let rh = 500.0 - ry;
        card(g, rx, ry, rwid, rh);
        if hv == Some(Hit::RedactTop) {
            g.fill(&Path::rrect(rx + 1.0, ry + 1.0, rwid - 2.0, rh - 2.0, 13.0), p.hover);
        }
        g.text("Cover everything drawn before", rx + 16.0, ry + 10.0, rwid - 90.0, 18.0, 13.0, p.text, 0);
        let sub = if cfg.redact_top { "Hides arrows, text and images under them too" } else { "Off: arrows, text and images stay on top" };
        g.text(sub, rx + 16.0, ry + 30.0, rwid - 90.0, 16.0, 10.5, p.text3, 0);
        toggle(g, rx + rwid - 60.0, ry + (rh - 24.0) / 2.0, cfg.redact_top);
        items.push((Hit::RedactTop, [rx, ry, rwid, rh]));
    }

    /// The preset being edited, set to `c`. Hue (and saturation) are kept where
    /// the color can't say them, e.g. dragging a grey or black.
    fn set_color(&mut self, c: u32) {
        app().cfg.palette[self.swatch] = c;
        let (h, s, v) = to_hsv(c);
        let (oh, os, _) = self.hsv;
        self.hsv = if v <= 0.0 { (oh, os, 0.0) } else if s <= 0.0 { (oh, 0.0, v) } else { (h, s, v) };
    }

    /// Drags the color square, hue strip or an R/G/B slider to (x, y).
    unsafe fn drag_to(&mut self, x: f32, y: f32) {
        let Some(hit) = self.drag else { return };
        let Some(&(_, r)) = self.items.iter().find(|(i, _)| *i == hit) else { return };
        let fx = ((x - r[0]) / r[2]).clamp(0.0, 1.0);
        let fy = ((y - r[1]) / r[3]).clamp(0.0, 1.0);
        let cfg = &mut app().cfg;
        match hit {
            Hit::Sv => {
                self.hsv.1 = fx;
                self.hsv.2 = 1.0 - fy;
                cfg.palette[self.swatch] = from_hsv(self.hsv.0, self.hsv.1, self.hsv.2);
            }
            Hit::Hue => {
                self.hsv.0 = fy * 360.0;
                cfg.palette[self.swatch] = from_hsv(self.hsv.0, self.hsv.1, self.hsv.2);
            }
            Hit::Chan(k) => {
                let shift = 16 - k as u32 * 8;
                let v = (fx * 255.0).round() as u32;
                let c = (cfg.palette[self.swatch] & !(255 << shift)) | (v << shift);
                self.set_color(c);
            }
            _ => return,
        }
        InvalidateRect(self.hwnd, null(), 0);
    }

    /// Apply (or, if it doesn't parse, drop) the number being typed.
    unsafe fn commit_edit(&mut self) {
        let Some(e) = self.edit.take() else { return };
        let a = app();
        match e.field {
            Field::Clip => {
                if let Some(v) = config::parse_secs(&e.text) {
                    set_clip(v.clamp(config::CLIP_MIN, config::CLIP_MAX));
                }
            }
            Field::Hex => {
                if let Some(c) = config::parse_hex(&e.text) {
                    self.set_color(c);
                }
            }
            Field::RecFps | Field::ReplayFps => {
                let t = e.text.trim().to_ascii_lowercase();
                if let Ok(v) = t.trim_end_matches("fps").trim().parse::<f32>() {
                    set_fps(e.field == Field::ReplayFps, (v.round() as u32).clamp(config::FPS_MIN, config::FPS_MAX));
                }
            }
        }
        a.cfg.save();
        InvalidateRect(self.hwnd, null(), 0);
    }

    unsafe fn on_char(&mut self, ch: u32) {
        let Some(e) = &mut self.edit else { return };
        match ch {
            8 => {
                if e.fresh {
                    e.text.clear();
                } else {
                    e.text.pop();
                }
                e.fresh = false;
            }
            13 => return self.commit_edit(),
            27 => self.edit = None,
            c => {
                let Some(c) = char::from_u32(c) else { return };
                let ok = match e.field {
                    Field::Clip => c.is_ascii_digit() || matches!(c, ':' | '.' | ' ' | 'm' | 'M' | 's' | 'S' | 'i' | 'n' | 'e' | 'c'),
                    Field::RecFps | Field::ReplayFps => c.is_ascii_digit() || c == '.',
                    Field::Hex => c.is_ascii_hexdigit() || c == '#',
                };
                if !ok {
                    return;
                }
                if e.fresh {
                    e.text.clear();
                    e.fresh = false;
                }
                if e.text.chars().count() < 8 {
                    e.text.push(if e.field == Field::Hex { c.to_ascii_uppercase() } else { c });
                }
            }
        }
        InvalidateRect(self.hwnd, null(), 0);
    }

    unsafe fn click(&mut self, hit: Hit) {
        let a = app();
        let was = self.recording;
        self.stop_recording();
        let editing = self.edit.as_ref().map(|e| e.field);
        let own = matches!(
            (editing, hit),
            (Some(Field::Clip), Hit::ClipEdit) | (Some(Field::RecFps), Hit::RecFpsEdit) | (Some(Field::ReplayFps), Hit::ReplayFpsEdit) | (Some(Field::Hex), Hit::HexEdit)
        );
        if !own {
            self.commit_edit();
        }
        match hit {
            Hit::Tab(t) => {
                self.tab = t;
                self.expand = None;
            }
            Hit::More(i) => {
                self.expand = Some(i);
                self.devices = crate::pad::connected();
            }
            Hit::KeysBack => self.expand = None,
            Hit::Remove(i, s) => {
                a.cfg.binds[i][s] = config::Bind::NONE;
                save_binds();
            }
            Hit::Gear => self.page = 1 - self.page,
            Hit::Back => self.page = 0,
            Hit::BarUp(i) if i > 0 => a.cfg.bar.swap(i, i - 1),
            Hit::BarDown(i) if i + 1 < a.cfg.bar.len() => a.cfg.bar.swap(i, i + 1),
            Hit::BarUp(_) | Hit::BarDown(_) => {}
            Hit::BarTool(id) => a.cfg.tools_off ^= 1 << id,
            Hit::ResetBar => {
                a.cfg.bar = config::default_bar();
                a.cfg.tools_off = 0;
            }
            Hit::Swatch(i) => {
                self.swatch = i;
                self.hsv = to_hsv(a.cfg.palette[i]);
            }
            Hit::HexEdit => {
                if !own {
                    self.edit = Some(Edit { field: Field::Hex, text: config::hex(a.cfg.palette[self.swatch]), fresh: true });
                }
            }
            Hit::RedactTop => a.cfg.redact_top = !a.cfg.redact_top,
            Hit::ResetColors => {
                a.cfg.palette = config::DEFAULT_PALETTE;
                self.hsv = to_hsv(a.cfg.palette[self.swatch]);
            }
            // dragged (WM_LBUTTONDOWN / WM_MOUSEMOVE), not clicked
            Hit::Sv | Hit::Hue | Hit::Chan(_) => {}
            Hit::Bind(i, s) => {
                if was != Some((i, s)) {
                    self.recording = Some((i, s));
                    hook::set_recording(true);
                    if self.expand.is_some() {
                        self.devices = crate::pad::connected();
                    }
                }
            }
            Hit::WarnPlain => a.cfg.warn_plain = !a.cfg.warn_plain,
            Hit::ConfirmNever => {
                if let Some(c) = &mut self.confirm {
                    c.3 = !c.3;
                }
            }
            Hit::ConfirmNo => self.confirm = None,
            Hit::ConfirmYes => {
                if let Some((act, slot, b, never)) = self.confirm.take() {
                    if never {
                        a.cfg.warn_plain = false;
                    }
                    set_bind(act, slot, b);
                }
            }
            Hit::ResetKeys => {
                a.cfg.binds = config::DEFAULT_BINDS;
                config::apply_binds(&a.cfg);
                app::refresh_tray();
            }
            Hit::Close => {
                DestroyWindow(self.hwnd);
                return;
            }
            Hit::Cap(i) => {
                DestroyWindow(self.hwnd);
                app::delayed_action([1, 2, 3, 5][i]);
                return;
            }
            Hit::Copy => a.cfg.copy = !a.cfg.copy,
            Hit::Save => a.cfg.save = !a.cfg.save,
            Hit::Folder => {
                if let Some(f) = pick_folder(self.hwnd, &a.cfg.folder, "Choose where Aperture saves screenshots") {
                    a.cfg.folder = f;
                    a.cfg.save = true;
                }
            }
            Hit::OpenFolder => {
                let _ = std::fs::create_dir_all(&a.cfg.folder);
                open_path(&a.cfg.folder);
            }
            Hit::VideoFolder => {
                if let Some(f) = pick_folder(self.hwnd, &a.cfg.video_folder, "Choose where Aperture saves videos") {
                    a.cfg.video_folder = f;
                }
            }
            Hit::OpenVideoFolder => {
                let _ = std::fs::create_dir_all(&a.cfg.video_folder);
                open_path(&a.cfg.video_folder);
            }
            Hit::Override => {
                a.cfg.override_keys = !a.cfg.override_keys;
                config::apply_binds(&a.cfg);
            }
            Hit::Autostart => {
                self.autostart = !self.autostart;
                config::set_autostart(self.autostart);
            }
            Hit::Replay => {
                a.cfg.replay = !a.cfg.replay;
                a.cfg.save();
                app::replay_apply();
                app::refresh_tray();
            }
            Hit::ClipMinus | Hit::ClipPlus => set_clip(config::step(&config::CLIP_STEPS, a.cfg.replay_secs, hit == Hit::ClipPlus)),
            Hit::RecFpsMinus | Hit::RecFpsPlus => set_fps(false, config::step(&config::FPS_STEPS, a.cfg.rec_fps, hit == Hit::RecFpsPlus)),
            Hit::ReplayFpsMinus | Hit::ReplayFpsPlus => set_fps(true, config::step(&config::FPS_STEPS, a.cfg.replay_fps, hit == Hit::ReplayFpsPlus)),
            Hit::ClipEdit | Hit::RecFpsEdit | Hit::ReplayFpsEdit => {
                if !own {
                    let (field, text) = match hit {
                        Hit::ClipEdit => (Field::Clip, a.cfg.replay_secs.to_string()),
                        Hit::RecFpsEdit => (Field::RecFps, a.cfg.rec_fps.to_string()),
                        _ => (Field::ReplayFps, a.cfg.replay_fps.to_string()),
                    };
                    self.edit = Some(Edit { field, text, fresh: true });
                }
            }
            // applies to the next recording
            Hit::RecRes(r) => a.cfg.rec_res = r,
            Hit::ReplayRes(r) => {
                if a.cfg.replay_res != r {
                    a.cfg.replay_res = r;
                    if a.cfg.replay {
                        app::replay_apply();
                    }
                }
            }
            Hit::Theme(t) => {
                a.cfg.theme = t;
                theme::set(t);
                theme::apply_window(self.hwnd);
            }
            Hit::Thumb(i) => {
                if let Some(t) = self.thumbs.get(i) {
                    let p = t.path.to_string_lossy().into_owned();
                    if let Some(img) = decode_file(&p) {
                        let bytes = std::fs::read(&t.path).ok();
                        clip::set_image(a.main, &img, bytes.as_deref());
                        toast::show(Some(&img), "Copied from history", &format!("{} × {}  ·  Paste with Ctrl+V", img.w, img.h), Some(p));
                    }
                }
            }
            Hit::Clear => {
                self.thumbs.clear();
                store::clear();
            }
            Hit::Uninstall => {
                let _ = std::process::Command::new(exe_path()).arg("--uninstall").spawn();
            }
        }
        a.cfg.save();
        InvalidateRect(self.hwnd, null(), 0);
    }
}

unsafe fn set_clip(v: u32) {
    let a = app();
    if a.cfg.replay_secs != v {
        a.cfg.replay_secs = v;
        if a.cfg.replay {
            app::replay_apply();
        }
    }
}

/// Recording frame rate applies to the next recording; the replay frame rate
/// retunes the running buffer.
unsafe fn set_fps(replay: bool, f: u32) {
    let a = app();
    if !replay {
        a.cfg.rec_fps = f;
    } else if a.cfg.replay_fps != f {
        a.cfg.replay_fps = f;
        if a.cfg.replay {
            app::replay_apply();
        }
    }
}

unsafe fn pick_folder(owner: HWND, start: &str, title: &str) -> Option<String> {
    file_dialog(owner, start, title, None)
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_NCCALCSIZE if wp == 1 => return 0,
        WM_NCACTIVATE => return DefWindowProcW(h, m, wp, -1),
        _ => {}
    }
    let Some(st) = SET.try_get() else { return DefWindowProcW(h, m, wp, lp) };
    if st.hwnd != h {
        return DefWindowProcW(h, m, wp, lp);
    }
    let s = st.s;
    match m {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(h, &mut ps);
            st.paint(hdc);
            EndPaint(h, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_NCHITTEST => {
            let (sx, sy) = lparam_xy(lp);
            let mut pt = POINT { x: sx, y: sy };
            ScreenToClient(h, &mut pt);
            let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
            if y < 76.0 && st.hit(x, y).is_none() { HTCAPTION as isize } else { HTCLIENT as isize }
        }
        WM_MOUSEMOVE if st.drag.is_some() => {
            let (x, y) = lparam_xy(lp);
            st.drag_to(x as f32 / s, y as f32 / s);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = lparam_xy(lp);
            if let Some(hit @ (Hit::Sv | Hit::Hue | Hit::Chan(_))) = st.hit(x as f32 / s, y as f32 / s) {
                st.commit_edit();
                st.drag = Some(hit);
                SetCapture(h);
                st.drag_to(x as f32 / s, y as f32 / s);
            }
            0
        }
        WM_CAPTURECHANGED if st.drag.is_some() => {
            st.drag = None;
            app().cfg.save();
            InvalidateRect(h, null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            if !st.tracking {
                let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                TrackMouseEvent(&mut t);
                st.tracking = true;
            }
            let (x, y) = lparam_xy(lp);
            let hv = st.hit(x as f32 / s, y as f32 / s);
            if hv != st.hover {
                st.hover = hv;
                InvalidateRect(h, null(), 0);
            }
            0
        }
        // Leaving a button into the draggable header (non-client) area or out of the
        // window must clear the hover state too.
        WM_MOUSELEAVE | WM_NCMOUSEMOVE | WM_NCMOUSELEAVE => {
            st.tracking = false;
            if st.hover.is_some() {
                st.hover = None;
                InvalidateRect(h, null(), 0);
            }
            if m == WM_NCMOUSEMOVE { DefWindowProcW(h, m, wp, lp) } else { 0 }
        }
        WM_SETCURSOR => {
            if (lp & 0xFFFF) as u32 == HTCLIENT {
                SetCursor(LoadCursorW(null_mut(), if st.hover.is_some() { IDC_HAND } else { IDC_ARROW }));
                return 1;
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_LBUTTONUP => {
            if st.drag.is_some() {
                ReleaseCapture(); // WM_CAPTURECHANGED saves the color
                return 0;
            }
            let (x, y) = lparam_xy(lp);
            if let Some(hit) = st.hit(x as f32 / s, y as f32 / s) {
                st.click(hit);
            } else {
                st.commit_edit();
            }
            0
        }
        WM_CHAR => {
            st.on_char(wp as u32);
            0
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_xy(lp);
            if let Some(Hit::Thumb(i)) = st.hit(x as f32 / s, y as f32 / s) {
                if let Some(t) = st.thumbs.get(i) {
                    open_path(&t.path.to_string_lossy());
                }
            }
            0
        }
        WM_KEYDOWN => {
            if st.edit.is_some() {
                return 0; // Enter / Esc / text arrive as WM_CHAR
            }
            if wp == 0x1B {
                if st.confirm.take().is_some() {
                    InvalidateRect(h, null(), 0); // Esc answers the question, not the window
                } else if st.page == 1 {
                    st.page = 0; // and leaves Advanced settings before closing
                    InvalidateRect(h, null(), 0);
                } else if st.expand.take().is_some() {
                    InvalidateRect(h, null(), 0); // and a full shortcut list
                } else {
                    DestroyWindow(h);
                }
            } else if wp == 0x0D {
                if st.confirm.is_some() {
                    st.click(Hit::ConfirmYes);
                }
            }
            0
        }
        WM_DPICHANGED => {
            st.s = ((wp >> 16) & 0xFFFF) as f32 / 96.0;
            let r = &*(lp as *const RECT);
            SetWindowPos(h, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            InvalidateRect(h, null(), 0);
            0
        }
        WM_ACTIVATE => {
            if wp & 0xFFFF == 0 && st.recording.is_some() {
                st.stop_recording();
                InvalidateRect(h, null(), 0);
            }
            if wp & 0xFFFF == 0 {
                st.commit_edit();
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_DESTROY => {
            st.edit = None;
            if st.drag.take().is_some() {
                app().cfg.save();
            }
            st.stop_recording();
            st.hwnd = null_mut();
            st.thumbs.clear();
            st.back = None;
            st.items.clear();
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
