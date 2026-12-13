//! Settings shared by every platform: the values, their defaults and the
//! settings.ini format. Paths, autostart and global shortcuts come from the
//! platform backend (`config_sys`).
pub use crate::config_sys::*;

pub struct Config {
    pub copy: bool,
    pub save: bool,
    pub folder: String,
    pub override_keys: bool,
    /// [action][slot]; actions: 0 region, 1 freeform, 2 full screen, 3 instant capture, 4 record, 5 save clip
    pub binds: [[Bind; 2]; 6],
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

/// A global shortcut: modifier mask + virtual key (vk 0 = unset).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bind {
    pub mods: u8,
    pub vk: u16,
}

impl Bind {
    pub const NONE: Bind = Bind { mods: 0, vk: 0 };
    pub const fn new(mods: u8, vk: u16) -> Bind {
        Bind { mods, vk }
    }
    pub fn is_set(&self) -> bool {
        self.vk != 0
    }
    /// True when the shortcut can't get in the way of typing: it uses Ctrl, Alt or
    /// Win, or a key nobody types with (PrtSc, F-keys, Pause, ScrLk). Other keys are
    /// allowed too, after a warning.
    pub fn valid(&self) -> bool {
        let special = matches!(self.vk, 0x2C | 0x13 | 0x91 | 0x70..=0x87);
        self.vk != 0 && (special || self.mods & (M_WIN | M_CTRL | M_ALT) != 0)
    }
    pub fn name(&self) -> String {
        if !self.is_set() {
            return String::new();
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
        _ => return key_label(vk).unwrap_or_else(|| format!("Key {vk}")),
    };
    s.into()
}

pub const DEFAULT_BINDS: [[Bind; 2]; 6] = [
    [Bind::new(M_WIN | M_SHIFT, 0x53), Bind::new(0, 0x2C)], // Win+Shift+S, PrtSc
    [Bind::new(M_SHIFT, 0x2C), Bind::NONE],                 // Shift+PrtSc
    [Bind::NONE, Bind::NONE],                               // (unset)
    [Bind::new(M_CTRL, 0x2C), Bind::new(M_WIN, 0x2C)],      // Ctrl+PrtSc, Win+PrtSc
    [Bind::new(M_WIN | M_ALT, 0x52), Bind::NONE],          // Win+Alt+R (like Game Bar)
    [Bind::new(M_WIN | M_ALT, 0x47), Bind::NONE],          // Win+Alt+G (like Game Bar)
];

fn parse_binds(v: &str) -> [Bind; 2] {
    let mut out = [Bind::NONE; 2];
    for (i, part) in v.split(',').take(2).enumerate() {
        if let Some((m, k)) = part.trim().split_once(':') {
            let b = Bind::new(m.parse().unwrap_or(0), k.parse().unwrap_or(0));
            if b.is_set() {
                out[i] = b;
            }
        }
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
            let [a, c] = self.binds[i];
            s += &format!("{k}={}:{},{}:{}\n", a.mods, a.vk, c.mods, c.vk);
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
