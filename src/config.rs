//! Settings shared by every platform: the values, their defaults and the
//! settings.ini format. Paths, autostart and global shortcuts come from the
//! platform backend (`config_sys`).
pub use crate::config_sys::*;

pub struct Config {
    pub copy: bool,
    pub save: bool,
    pub folder: String,
    pub override_keys: bool,
    /// [action][slot]; actions: 0 region, 1 freeform, 2 full screen, 3 instant capture, 4 record, 5 save clip.
    /// Set shortcuts come first in each row (see `tidy_binds`).
    pub binds: [[Bind; SLOTS]; 6],
    /// ask before accepting a shortcut without Ctrl, Alt or Win
    pub warn_plain: bool,
    pub theme: u8,
    pub replay: bool,
    pub replay_secs: u32,
    /// screen recordings: frame rate, and maximum video height in pixels (0 = native, never upscaled)
    pub rec_fps: u32,
    pub rec_res: u32,
    /// replay clips: the same, set separately (e.g. a lighter buffer that runs all the time)
    pub replay_fps: u32,
    pub replay_res: u32,
    pub video_folder: String,
    /// capture toolbar: button ids (see BAR_KEYS) in the order they are shown
    pub bar: Vec<u8>,
    /// annotation tools switched off in Advanced settings (bit per tool id)
    pub tools_off: u16,
    /// the colors the Color button cycles through (0xAARRGGBB)
    pub palette: [u32; 6],
    /// blur and black bars cover the arrows, text, images etc. drawn before
    /// them (in drawing order), instead of always sitting underneath
    pub redact_top: bool,
}

/// Capture toolbar buttons. Ids below BAR_TOOLS are annotation tools, which
/// can be switched off; the rest are always shown.
pub const BAR_KEYS: [&str; 13] = ["text", "blur", "censor", "arrow", "line", "circle", "pen", "image", "color", "undo", "save", "copy", "close"];
pub const BAR_NAMES: [&str; 13] = ["Text", "Blur", "Black bar", "Arrow", "Line", "Circle", "Pencil", "Image", "Color", "Undo", "Save", "Copy", "Close"];
pub const BAR_IMAGE: u8 = 7;
pub const BAR_TOOLS: u8 = 8;
pub const BAR_COLOR: u8 = 8;
pub const BAR_UNDO: u8 = 9;
pub const BAR_SAVE: u8 = 10;
pub const BAR_COPY: u8 = 11;
pub fn default_bar() -> Vec<u8> {
    (0..BAR_KEYS.len() as u8).collect()
}
/// Buttons are grouped (tools · color & undo · save, copy & close); a separator
/// goes wherever two neighbours belong to different groups.
pub fn bar_group(id: u8) -> u8 {
    match id {
        0..BAR_TOOLS => 0,
        BAR_COLOR | BAR_UNDO => 1,
        _ => 2,
    }
}
pub const DEFAULT_PALETTE: [u32; 6] = [0xFFFF3B30, 0xFFFFCC00, 0xFF34C759, 0xFF0A84FF, 0xFFFFFFFF, 0xFF111111];

fn parse_bar(v: &str) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    for k in v.split(',') {
        if let Some(i) = BAR_KEYS.iter().position(|b| *b == k.trim()).filter(|i| !out.contains(&(*i as u8))) {
            out.push(i as u8);
        }
    }
    // buttons added in a later version (or missing from a hand-edited file) go
    // next to their old neighbour, so an upgrade keeps the user's order
    for id in 0..BAR_KEYS.len() as u8 {
        if !out.contains(&id) {
            let at = id.checked_sub(1).and_then(|prev| out.iter().position(|b| *b == prev)).map_or(out.len(), |p| p + 1);
            out.insert(at, id);
        }
    }
    out
}

impl Config {
    pub fn tool_on(&self, id: u8) -> bool {
        id >= BAR_TOOLS || self.tools_off & (1 << id) == 0
    }
}

pub const CLIP_STEPS: [u32; 12] = [15, 30, 45, 60, 90, 120, 180, 300, 600, 900, 1200, 1800];
pub const CLIP_MIN: u32 = 5;
pub const CLIP_MAX: u32 = 3600;
pub const FPS_STEPS: [u32; 10] = [15, 24, 30, 48, 60, 90, 120, 144, 165, 240];
pub const FPS_MIN: u32 = 1;
pub const FPS_MAX: u32 = 240;
/// Resolution presets (max output height; 0 = native).
pub const RES_STEPS: [u32; 5] = [0, 1440, 1080, 720, 480];

/// Parses a clip length: "90", "90s", "2m", "1:30", "1m30s", "1.5m".
pub fn parse_secs(t: &str) -> Option<u32> {
    let t = t.trim().to_ascii_lowercase().replace(' ', "");
    if t.is_empty() {
        return None;
    }
    if let Some((m, s)) = t.split_once(':') {
        let m: u32 = m.parse().ok()?;
        let s: u32 = s.parse().ok()?;
        return Some(m * 60 + s);
    }
    let t = t.trim_end_matches("ec").trim_end_matches("in");
    if let Some((m, rest)) = t.split_once('m') {
        let m: f32 = m.parse().ok()?;
        let s: f32 = if rest.is_empty() { 0.0 } else { rest.trim_end_matches('s').parse().ok()? };
        return Some((m * 60.0 + s).round() as u32);
    }
    let v: f32 = t.trim_end_matches('s').parse().ok()?;
    Some(v.round() as u32)
}

/// Step to the next/previous preset from an arbitrary current value.
pub fn step(steps: &[u32], cur: u32, up: bool) -> u32 {
    if up {
        steps.iter().copied().find(|s| *s > cur).unwrap_or(*steps.last().unwrap())
    } else {
        steps.iter().rev().copied().find(|s| *s < cur).unwrap_or(steps[0])
    }
}

pub fn fmt_secs(s: u32) -> String {
    if s < 60 {
        format!("{s} sec")
    } else if s % 60 == 0 {
        format!("{} min", s / 60)
    } else {
        format!("{}:{:02} min", s / 60, s % 60)
    }
}

pub const M_WIN: u8 = 1;
pub const M_CTRL: u8 = 2;
pub const M_SHIFT: u8 = 4;
pub const M_ALT: u8 = 8;

pub const ACTION_NAMES: [&str; 6] = ["Region", "Freeform", "Full screen", "Instant capture", "Record video", "Save replay clip"];
const ACTION_KEYS: [&str; 6] = ["keys_region", "keys_free", "keys_full", "keys_instant", "keys_record", "keys_clip"];

/// Shortcuts per action: two show in the list, the rest under "more".
pub const SLOTS: usize = 6;

/// Controller / button-device families a shortcut can come from (`Bind::dev`).
/// Any other value is a USB vendor and product id (`vid << 16 | pid`): one model of
/// a generic gamepad, joystick or button box.
pub const DEV_XBOX: u32 = 1; // anything XInput: Xbox pads, and pads Steam or DS4Windows present as one
pub const DEV_PS: u32 = 2; // Sony DualShock 4 / DualSense (any model, USB or Bluetooth)
pub const DEV_DECK: u32 = 3; // Elgato Stream Deck (any model)
pub const DEV_STEAM: u32 = 4; // Valve Steam Controller

/// Controller button codes: HID buttons are 1..=128; the d-pad (or hat switch) is these.
pub const PAD_UP: u8 = 0xF0;
pub const PAD_RIGHT: u8 = 0xF1;
pub const PAD_DOWN: u8 = 0xF2;
pub const PAD_LEFT: u8 = 0xF3;

/// A global shortcut. Keyboard (and mouse side buttons): modifier mask + virtual
/// key. Controllers and button boxes: the device family and up to three buttons
/// held together (sorted, 0 = unused). Unset when both vk and dev are 0.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bind {
    pub mods: u8,
    pub vk: u16,
    pub dev: u32,
    pub btn: [u8; 3],
}

impl Bind {
    pub const NONE: Bind = Bind { mods: 0, vk: 0, dev: 0, btn: [0; 3] };
    pub const fn new(mods: u8, vk: u16) -> Bind {
        Bind { mods, vk, dev: 0, btn: [0; 3] }
    }
    /// A controller chord; `None` without buttons.
    pub fn pad(dev: u32, buttons: &[u8]) -> Option<Bind> {
        let mut btn = [0u8; 3];
        let mut n = 0;
        for &b in buttons {
            if b != 0 && n < 3 && !btn[..n].contains(&b) {
                btn[n] = b;
                n += 1;
            }
        }
        btn[..n].sort_unstable();
        (n > 0 && dev != 0).then_some(Bind { mods: 0, vk: 0, dev, btn })
    }
    pub fn is_set(&self) -> bool {
        self.vk != 0 || self.is_pad()
    }
    pub fn is_pad(&self) -> bool {
        self.dev != 0 && self.btn[0] != 0
    }
    /// Mouse side buttons are bound like keys (with their virtual-key codes).
    pub fn is_mouse(&self) -> bool {
        !self.is_pad() && matches!(self.vk, 0x05 | 0x06)
    }
    /// The controller buttons in the chord.
    pub fn buttons(&self) -> impl Iterator<Item = u8> + '_ {
        self.btn.iter().copied().filter(|b| *b != 0)
    }
    /// The buttons in reading order: on known pads the ones you hold (shoulders,
    /// menu buttons) before the d-pad and the face buttons, as in "L1+Cross".
    pub fn buttons_shown(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self.buttons().collect();
        if matches!(self.dev, DEV_XBOX | DEV_PS | DEV_STEAM) {
            v.sort_by_key(|b| match b {
                1..=4 => 2,
                PAD_UP..=PAD_LEFT => 1,
                _ => 0,
            });
        }
        v
    }
    /// True when the shortcut can't get in the way of typing: it uses Ctrl, Alt or
    /// Win, or a key nobody types with (PrtSc, F-keys, Pause, ScrLk, media keys,
    /// mouse side buttons), or it's on a controller. Other keys are allowed too,
    /// after a warning.
    pub fn valid(&self) -> bool {
        if self.is_pad() || self.is_mouse() {
            return true;
        }
        let special = matches!(self.vk, 0x2C | 0x13 | 0x91 | 0x70..=0x87 | 0xA6..=0xB7);
        self.vk != 0 && (special || self.mods & (M_WIN | M_CTRL | M_ALT) != 0)
    }
    pub fn name(&self) -> String {
        if !self.is_set() {
            return String::new();
        }
        if self.is_pad() {
            let names: Vec<String> = self.buttons_shown().into_iter().map(|b| pad_button_name(self.dev, b)).collect();
            let joined = names.join("+");
            return match self.dev {
                DEV_DECK => format!("Stream Deck {joined}"),
                DEV_XBOX | DEV_PS | DEV_STEAM => joined,
                _ => format!("Controller {joined}"),
            };
        }
        let mut parts: Vec<String> = Vec::new();
        for (m, n) in [(M_WIN, SUPER_NAME), (M_CTRL, "Ctrl"), (M_ALT, "Alt"), (M_SHIFT, "Shift")] {
            if self.mods & m != 0 {
                parts.push(n.into());
            }
        }
        parts.push(key_name(self.vk));
        parts.join("+")
    }
    /// "pad:<dev hex>:<button>+<button>" for controllers, "mods:vk" for keys.
    fn to_ini(self) -> String {
        if self.is_pad() {
            let b: Vec<String> = self.buttons().map(|b| b.to_string()).collect();
            format!("pad:{:x}:{}", self.dev, b.join("+"))
        } else {
            format!("{}:{}", self.mods, self.vk)
        }
    }
    fn from_ini(t: &str) -> Bind {
        let t = t.trim();
        if let Some(rest) = t.strip_prefix("pad:") {
            let Some((dev, btns)) = rest.split_once(':') else { return Bind::NONE };
            let Ok(dev) = u32::from_str_radix(dev, 16) else { return Bind::NONE };
            let b: Vec<u8> = btns.split('+').filter_map(|x| x.parse().ok()).collect();
            return Bind::pad(dev, &b).unwrap_or(Bind::NONE);
        }
        match t.split_once(':') {
            Some((m, k)) => Bind::new(m.parse().unwrap_or(0), k.parse().unwrap_or(0)),
            None => Bind::NONE,
        }
    }
}

/// What a controller button is called on the device it came from.
pub fn pad_button_name(dev: u32, b: u8) -> String {
    match b {
        PAD_UP => return "Up".into(),
        PAD_RIGHT => return "Right".into(),
        PAD_DOWN => return "Down".into(),
        PAD_LEFT => return "Left".into(),
        _ => {}
    }
    let named: &[&str] = match dev {
        DEV_XBOX => &["A", "B", "X", "Y", "LB", "RB", "LT", "RT", "View", "Menu", "LS", "RS", "Xbox"],
        DEV_PS => &["Square", "Cross", "Circle", "Triangle", "L1", "R1", "L2", "R2", "Share", "Options", "L3", "R3", "PS", "Touchpad", "Mute"],
        DEV_STEAM => &["A", "B", "X", "Y", "LB", "RB", "LT", "RT", "Back", "Start", "Steam", "L grip", "R grip", "L pad", "R pad", "Stick"],
        DEV_DECK => return format!("Key {b}"),
        _ => &[],
    };
    named.get(b as usize - 1).map(|s| s.to_string()).unwrap_or_else(|| format!("Button {b}"))
}

/// Keeps every action's set shortcuts first, in order, with the empty slots after.
pub fn tidy_binds(binds: &mut [[Bind; SLOTS]; 6]) {
    for row in binds.iter_mut() {
        let set: Vec<Bind> = row.iter().copied().filter(Bind::is_set).collect();
        *row = [Bind::NONE; SLOTS];
        row[..set.len()].copy_from_slice(&set);
    }
}

/// Number of shortcuts an action has.
pub fn bind_count(row: &[Bind; SLOTS]) -> usize {
    row.iter().filter(|b| b.is_set()).count()
}

pub fn key_name(vk: u16) -> String {
    let s = match vk {
        0x30..=0x39 | 0x41..=0x5A => return (vk as u8 as char).to_string(),
        0x70..=0x87 => return format!("F{}", vk - 0x6F),
        0x60..=0x69 => return format!("Num{}", vk - 0x60),
        0x2C => "PrtSc",
        0x13 => "Pause",
        0x91 => "ScrLk",
        0x2D => "Ins",
        0x2E => "Del",
        0x24 => "Home",
        0x23 => "End",
        0x21 => "PgUp",
        0x22 => "PgDn",
        0x25 => "Left",
        0x26 => "Up",
        0x27 => "Right",
        0x28 => "Down",
        0x20 => "Space",
        0x09 => "Tab",
        0x0D => "Enter",
        0x1B => "Esc",
        0x08 => "Backspace",
        0x6A => "Num*",
        0x6B => "Num+",
        0x6D => "Num-",
        0x6E => "Num.",
        0x6F => "Num/",
        0x05 => "Mouse 4",
        0x06 => "Mouse 5",
        0xA6 => "Browser Back",
        0xA7 => "Browser Fwd",
        0xAD => "Mute",
        0xAE => "Vol-",
        0xAF => "Vol+",
        0xB0 => "Next track",
        0xB1 => "Prev track",
        0xB2 => "Stop media",
        0xB3 => "Play/Pause",
        0xB4 => "Mail key",
        0xB5 => "Media key",
        0xB6 => "App 1",
        0xB7 => "App 2",
        _ => return key_label(vk).unwrap_or_else(|| format!("Key {vk}")),
    };
    s.into()
}

const fn row(a: Bind, b: Bind) -> [Bind; SLOTS] {
    let mut r = [Bind::NONE; SLOTS];
    r[0] = a;
    r[1] = b;
    r
}
pub const DEFAULT_BINDS: [[Bind; SLOTS]; 6] = [
    row(Bind::new(M_WIN | M_SHIFT, 0x53), Bind::new(0, 0x2C)), // Win+Shift+S, PrtSc
    row(Bind::new(M_SHIFT, 0x2C), Bind::NONE),                 // Shift+PrtSc
    row(Bind::NONE, Bind::NONE),                               // (unset)
    row(Bind::new(M_CTRL, 0x2C), Bind::new(M_WIN, 0x2C)),      // Ctrl+PrtSc, Win+PrtSc
    row(Bind::new(M_WIN | M_ALT, 0x52), Bind::NONE),          // Win+Alt+R (like Game Bar)
    row(Bind::new(M_WIN | M_ALT, 0x47), Bind::NONE),          // Win+Alt+G (like Game Bar)
];

fn parse_binds(v: &str) -> [Bind; SLOTS] {
    let mut out = [Bind::NONE; SLOTS];
    let set = v.split(',').map(Bind::from_ini).filter(Bind::is_set);
    for (slot, b) in out.iter_mut().zip(set) {
        *slot = b;
    }
    out
}

impl Config {
    /// Where settings.ini lives.
    pub fn dir() -> String {
        config_dir()
    }
    /// Where the capture history lives.
    pub fn data_dir() -> String {
        data_dir()
    }
    pub fn default_video_folder() -> String {
        join(&videos_dir(), "Aperture")
    }
    pub fn replay_dir() -> std::path::PathBuf {
        std::env::temp_dir().join("Aperture").join("replay")
    }
    pub fn default_folder() -> String {
        join(&pictures_dir(), "Aperture")
    }
    pub fn load() -> Config {
        let mut c = Config { copy: true, save: true, folder: Self::default_folder(), override_keys: true,
            binds: DEFAULT_BINDS,
            warn_plain: true,
            theme: 0,
            replay: false,
            replay_secs: 60,
            rec_fps: 30,
            rec_res: 0,
            replay_fps: 30,
            replay_res: 0,
            video_folder: Self::default_video_folder(),
            bar: default_bar(),
            tools_off: 0,
            palette: DEFAULT_PALETTE,
            redact_top: false,
        };
        // older versions had one frame rate / resolution for both
        let (mut old_fps, mut old_res) = (None, None);
        let (mut has_fps, mut has_res) = ([false; 2], [false; 2]);
        let fps = |v: &str| v.parse::<u32>().unwrap_or(30).clamp(FPS_MIN, FPS_MAX);
        let res = |v: &str| v.parse::<u32>().unwrap_or(0).min(4320);
        if let Ok(s) = std::fs::read_to_string(std::path::Path::new(&Self::dir()).join("settings.ini")) {
            for line in s.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    let v = v.trim();
                    match k.trim() {
                        "copy" => c.copy = v == "1",
                        "save" => c.save = v == "1",
                        "override" => c.override_keys = v == "1",
                        "warn_plain_keys" => c.warn_plain = v == "1",
                        "folder" if !v.is_empty() => c.folder = v.to_string(),
                        "video_folder" if !v.is_empty() => c.video_folder = v.to_string(),
                        "theme" => c.theme = v.parse::<u8>().unwrap_or(0).min(2),
                        "replay" => c.replay = v == "1",
                        "replay_secs" => c.replay_secs = v.parse::<u32>().unwrap_or(60).clamp(CLIP_MIN, CLIP_MAX),
                        "fps" => old_fps = Some(fps(v)),
                        "res" => old_res = Some(res(v)),
                        "rec_fps" => (c.rec_fps, has_fps[0]) = (fps(v), true),
                        "rec_res" => (c.rec_res, has_res[0]) = (res(v), true),
                        "replay_fps" => (c.replay_fps, has_fps[1]) = (fps(v), true),
                        "replay_res" => (c.replay_res, has_res[1]) = (res(v), true),
                        "toolbar" => c.bar = parse_bar(v),
                        "redact_over_all" => c.redact_top = v == "1",
                        "tools_off" => {
                            c.tools_off = 0;
                            for k in v.split(',') {
                                if let Some(i) = BAR_KEYS[..BAR_TOOLS as usize].iter().position(|b| *b == k.trim()) {
                                    c.tools_off |= 1 << i;
                                }
                            }
                        }
                        "colors" => {
                            for (i, h) in v.split(',').take(6).enumerate() {
                                if let Some(col) = parse_hex(h) {
                                    c.palette[i] = col;
                                }
                            }
                        }
                        k => {
                            if let Some(i) = ACTION_KEYS.iter().position(|a| *a == k) {
                                c.binds[i] = parse_binds(v);
                            }
                        }
                    }
                }
            }
        }
        if let Some(f) = old_fps {
            c.rec_fps = if has_fps[0] { c.rec_fps } else { f };
            c.replay_fps = if has_fps[1] { c.replay_fps } else { f };
        }
        if let Some(r) = old_res {
            c.rec_res = if has_res[0] { c.rec_res } else { r };
            c.replay_res = if has_res[1] { c.replay_res } else { r };
        }
        c
    }
    pub fn save(&self) {
        let d = Self::dir();
        let _ = std::fs::create_dir_all(&d);
        let b = |v: bool| if v { "1" } else { "0" };
        let mut s = format!(
            "copy={}\nsave={}\noverride={}\nfolder={}\nvideo_folder={}\ntheme={}\nreplay={}\nreplay_secs={}\nrec_fps={}\nrec_res={}\nreplay_fps={}\nreplay_res={}\nwarn_plain_keys={}\n",
            b(self.copy),
            b(self.save),
            b(self.override_keys),
            self.folder,
            self.video_folder,
            self.theme,
            b(self.replay),
            self.replay_secs,
            self.rec_fps,
            self.rec_res,
            self.replay_fps,
            self.replay_res,
            b(self.warn_plain)
        );
        for (i, k) in ACTION_KEYS.iter().enumerate() {
            // always at least two entries ("0:0" = empty), as older versions expect
            let row = &self.binds[i];
            let n = bind_count(row).max(2);
            let parts: Vec<String> = row[..n].iter().map(|b| b.to_ini()).collect();
            s += &format!("{k}={}\n", parts.join(","));
        }
        let bar: Vec<&str> = self.bar.iter().map(|i| BAR_KEYS[*i as usize]).collect();
        let off: Vec<&str> = (0..BAR_TOOLS).filter(|i| !self.tool_on(*i)).map(|i| BAR_KEYS[i as usize]).collect();
        let colors: Vec<String> = self.palette.iter().map(|c| hex(*c)).collect();
        s += &format!("toolbar={}\ntools_off={}\ncolors={}\nredact_over_all={}\n", bar.join(","), off.join(","), colors.join(","), b(self.redact_top));
        let _ = std::fs::write(std::path::Path::new(&d).join("settings.ini"), s);
    }
}

/// "#RRGGBB" (or "RRGGBB", "#RGB") to an opaque color.
pub fn parse_hex(t: &str) -> Option<u32> {
    let t = t.trim().trim_start_matches('#');
    let v = u32::from_str_radix(t, 16).ok()?;
    match t.len() {
        6 => Some(0xFF00_0000 | v),
        3 => {
            let (r, g, b) = ((v >> 8) & 15, (v >> 4) & 15, v & 15);
            Some(0xFF00_0000 | ((r * 17) << 16) | ((g * 17) << 8) | (b * 17))
        }
        _ => None,
    }
}

/// An opaque color as "#RRGGBB".
pub fn hex(c: u32) -> String {
    format!("#{:06X}", c & 0x00FF_FFFF)
}

fn join(dir: &str, name: &str) -> String {
    std::path::Path::new(dir).join(name).to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binds_round_trip_through_settings_ini() {
        let row = [
            Bind::new(M_WIN | M_SHIFT, 0x53),
            Bind::pad(DEV_PS, &[2, 5]).unwrap(),
            Bind::pad(0x0F0D_00C1, &[PAD_UP, 7, 7]).unwrap(),
            Bind::new(M_CTRL, 0x05),
            Bind::NONE,
            Bind::NONE,
        ];
        let text: Vec<String> = row[..4].iter().map(|b| b.to_ini()).collect();
        assert_eq!(text[1], "pad:2:2+5");
        assert_eq!(parse_binds(&text.join(",")), row);
        // a duplicate button is dropped and the chord is sorted
        assert_eq!(row[2].btn, [7, PAD_UP, 0]);
    }

    #[test]
    fn old_and_foreign_entries() {
        // what older versions wrote: two "mods:vk" slots, "0:0" when empty
        let b = parse_binds("0:0,12:83");
        assert_eq!(b[0], Bind::new(12, 83));
        assert!(!b[1].is_set());
        // garbage and unknown entries are skipped, not misread
        let b = parse_binds("pad:zz:1,pad:2:,hello,8:71");
        assert_eq!(b[0], Bind::new(8, 71));
        assert!(!b[1].is_set());
    }

    #[test]
    fn names_and_validity() {
        let ps = Bind::pad(DEV_PS, &[2, 5]).unwrap();
        assert_eq!(ps.name(), "L1+Cross");
        assert!(ps.valid());
        assert_eq!(Bind::pad(DEV_DECK, &[3]).unwrap().name(), "Stream Deck Key 3");
        assert_eq!(Bind::new(0, 0x06).name(), "Mouse 5");
        assert!(Bind::new(0, 0x06).valid());
        assert!(!Bind::new(0, 0x41).valid());
        let mut binds = DEFAULT_BINDS;
        binds[2][4] = ps;
        tidy_binds(&mut binds);
        assert_eq!(binds[2][0], ps);
        assert_eq!(bind_count(&binds[2]), 1);
    }
}
