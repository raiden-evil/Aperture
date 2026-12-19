//! Screen recording and the replay buffer on Linux, done by a GStreamer
//! pipeline in a child process (`gst-launch-1.0`), so nothing has to be linked
//! at build time and a crash in a driver can't take Aperture down.
//! - X11: `ximagesrc` grabs the area directly.
//! - Wayland: the ScreenCast portal hands over a PipeWire stream of a monitor
//!   (the desktop asks which one the first time and remembers the choice).
//!
//! H.264 is encoded on the graphics card through VA-API when possible, else with
//! x264 / OpenH264. Recordings are fragmented MP4, so everything up to a lost
//! screen share or a crash stays playable. Replay clips are a ring of short
//! MPEG-TS segments on disk; saving a clip joins the newest ones (without
//! re-encoding) into an MP4.
use super::{post, UserEvent};
use crate::video::{bitrate, scaled_size};
use std::io::{Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// Replay segment length. Segments start on a keyframe (one every second), and
/// a saved clip runs at most this much longer than asked.
const SEG_SECS: u32 = 2;

pub enum MediaEvent {
    Started(Result<Recording, String>),
    ReplayStarted(Result<Replay, String>),
    Saved { path: PathBuf, secs: f64, clip: bool },
    Error(String),
}

fn report(e: MediaEvent) {
    post(UserEvent::Media(e));
}

// ---------------------------------------------------------------- tools

fn has(cmd: &str) -> bool {
    super::output::has_cmd(cmd)
}

/// None when recording can work, otherwise what to install.
pub fn missing() -> Option<&'static str> {
    if !has("gst-launch-1.0") || !has("gst-inspect-1.0") {
        return Some("GStreamer isn't installed. Run: sudo apt install gstreamer1.0-tools gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-pipewire");
    }
    None
}

fn element_exists(name: &str) -> bool {
    Command::new("gst-inspect-1.0").args(["--exists", name]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// Whether an element has a property (they come and go between versions, and
/// gst-launch refuses a pipeline that names one it doesn't know).
fn has_prop(element: &str, prop: &str) -> bool {
    let Ok(out) = Command::new("gst-inspect-1.0").arg(element).stdin(Stdio::null()).stderr(Stdio::null()).output() else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).lines().any(|l| l.trim_start().strip_prefix(prop).is_some_and(|rest| rest.starts_with([' ', ':'])))
}

/// Optional properties this GStreamer has (checked once).
struct Extras {
    /// pipewiresrc can repeat the last frame while the screen is still
    keepalive: bool,
    /// videoconvert / videoscale can use several threads
    threads: bool,
}

fn extras() -> &'static Extras {
    static X: OnceLock<Extras> = OnceLock::new();
    X.get_or_init(|| Extras {
        keepalive: has_prop("pipewiresrc", "keepalive-time"),
        threads: has_prop("videoconvert", "n-threads") && has_prop("videoscale", "n-threads"),
    })
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Encoder {
    Va,
    Vaapi,
    X264,
    OpenH264,
}

impl Encoder {
    fn element(self, kbps: u32, gop: u32) -> String {
        match self {
            Encoder::Va => format!("vah264enc rate-control=cbr bitrate={kbps} key-int-max={gop}"),
            Encoder::Vaapi => format!("vaapih264enc rate-control=cbr bitrate={kbps} keyframe-period={gop}"),
            Encoder::X264 => format!("x264enc speed-preset=veryfast tune=zerolatency bitrate={kbps} key-int-max={gop} threads=0"),
            Encoder::OpenH264 => format!("openh264enc bitrate={} gop-size={gop}", kbps * 1000),
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Encoder::Va | Encoder::Vaapi => "graphics card (VA-API)",
            Encoder::X264 => "processor (x264)",
            Encoder::OpenH264 => "processor (OpenH264)",
        }
    }
}

/// Installed H.264 encoders, best first (checked once).
fn encoders() -> &'static [Encoder] {
    static E: OnceLock<Vec<Encoder>> = OnceLock::new();
    E.get_or_init(|| {
        if missing().is_some() {
            return Vec::new();
        }
        [("vah264enc", Encoder::Va), ("vaapih264enc", Encoder::Vaapi), ("x264enc", Encoder::X264), ("openh264enc", Encoder::OpenH264)]
            .into_iter()
            .filter(|(n, _)| element_exists(n))
            .map(|(_, e)| e)
            .collect()
    })
}

/// The encoder that last started (a VA element can exist without a working
/// driver); tried first next time, the others still after it.
static WORKING: Mutex<Option<Encoder>> = Mutex::new(None);

fn working() -> Option<Encoder> {
    *WORKING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Which encoder is in use, for the settings window.
pub fn encoder_label() -> Option<&'static str> {
    if let Some(e) = working() {
        return Some(e.label());
    }
    encoders().first().map(|e| e.label())
}

// ---------------------------------------------------------------- portal

/// A live ScreenCast session; closing it (drop) ends the stream.
pub struct Cast {
    node: u32,
    fd: OwnedFd,
    stop: Sender<()>,
}
impl Drop for Cast {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

fn token_file(kind: &str) -> PathBuf {
    Path::new(&crate::config::Config::dir()).join(format!("{kind}.token"))
}

/// Asks the portal for a monitor stream. `kind` keeps separate remembered
/// choices for recordings and the replay buffer.
fn open_cast(kind: &'static str) -> Result<Cast, String> {
    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use ashpd::desktop::PersistMode;
    let token = std::fs::read_to_string(token_file(kind)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let (ready_tx, ready_rx) = channel::<Result<(u32, OwnedFd), String>>();
    let (stop_tx, stop_rx) = channel::<()>();
    std::thread::spawn(move || {
        pollster::block_on(async move {
            let res = async {
                let e = |e: ashpd::Error| e.to_string();
                let sc = Screencast::new().await.map_err(e)?;
                let session = sc.create_session(Default::default()).await.map_err(e)?;
                let opts = SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::EMBEDDED)
                    .set_sources(SourceType::MONITOR)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::ExplicitlyRevoked)
                    .set_restore_token(token.as_deref());
                sc.select_sources(&session, opts).await.map_err(e)?.response().map_err(e)?;
                let streams = sc.start(&session, None, Default::default()).await.map_err(e)?.response().map_err(|err| match err {
                    ashpd::Error::Response(_) => "Screen sharing was cancelled".to_string(),
                    err => err.to_string(),
                })?;
                if let Some(t) = streams.restore_token() {
                    let _ = std::fs::create_dir_all(crate::config::Config::dir());
                    let _ = std::fs::write(token_file(kind), t);
                }
                let node = streams.streams().first().ok_or("No screen was shared")?.pipe_wire_node_id();
                let fd = sc.open_pipe_wire_remote(&session, Default::default()).await.map_err(e)?;
                Ok::<_, String>((sc, session, node, fd))
            }
            .await;
            match res {
                Ok((sc, session, node, fd)) => {
                    let _ = ready_tx.send(Ok((node, fd)));
                    let _ = stop_rx.recv(); // keep the session open until the Cast is dropped
                    let _ = session.close().await;
                    drop(sc);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            }
        });
    });
    // the user may be looking at the "choose a screen" dialog
    let (node, fd) = ready_rx.recv_timeout(Duration::from_secs(180)).map_err(|_| "Screen sharing didn't start".to_string())??;
    Ok(Cast { node, fd, stop: stop_tx })
}

// ---------------------------------------------------------------- pipelines

/// What to record. Coordinates are physical pixels.
#[derive(Clone, Copy, Debug)]
pub enum Area {
    /// X11: a rectangle of the root window.
    X11 { x: i32, y: i32, w: i32, h: i32 },
    /// Wayland: part of a monitor (`crop` within a `mon_w`×`mon_h` stream), or all of it.
    Monitor { crop: Option<(i32, i32, i32, i32)>, mon_w: i32, mon_h: i32 },
}

/// Placeholder for the output file in a pipeline description. gst-launch keeps
/// an argument with spaces in one piece, so the path is passed as its own argument.
const OUT: &str = "location=@OUT@";

/// gst-launch description: source → crop → scale → fixed fps → NV12 → H.264 → `sink`.
fn describe(area: Area, cast: Option<&Cast>, fps: u32, res: u32, enc: Encoder, sink: &str) -> (String, (u32, u32)) {
    let ex = extras();
    let (src, crop, (sw, sh)) = match area {
        Area::X11 { x, y, w, h } => {
            let (w, h) = (w / 2 * 2, h / 2 * 2);
            (
                format!("ximagesrc startx={x} starty={y} endx={} endy={} use-damage=false show-pointer=true ! video/x-raw,framerate={fps}/1", x + w - 1, y + h - 1),
                String::new(),
                (w as u32, h as u32),
            )
        }
        Area::Monitor { crop, mon_w, mon_h } => {
            let c = cast.expect("a portal stream");
            // a still screen sends no frames at all: repeat the last one, so the video
            // (and the replay buffer) keeps moving instead of jumping when something changes
            let keep = if ex.keepalive { " keepalive-time=500" } else { "" };
            let src = format!("pipewiresrc fd={} path={} do-timestamp=true{keep}", c.fd.as_raw_fd(), c.node);
            match crop {
                Some((l, t, w, h)) => {
                    let (w, h) = ((w / 2 * 2).max(64).min(mon_w), (h / 2 * 2).max(64).min(mon_h));
                    let (l, t) = (l.clamp(0, (mon_w - w).max(0)), t.clamp(0, (mon_h - h).max(0)));
                    let crop = format!(" ! videocrop left={l} top={t} right={} bottom={}", mon_w - l - w, mon_h - t - h);
                    (src, crop, (w as u32, h as u32))
                }
                None => (src, String::new(), (mon_w as u32, mon_h as u32)),
            }
        }
    };
    let (w, h) = scaled_size(sw, sh, res);
    let kbps = bitrate(w, h, fps) / 1000;
    // pixel conversion is the heaviest step done on the processor: spread it out
    let threads = if ex.threads { " n-threads=4" } else { "" };
    // the leaky queue drops frames the encoder can't take (videorate then repeats
    // one) instead of letting the capture fall behind
    let d = format!(
        "{src} ! queue max-size-buffers=8 leaky=downstream ! videoconvert{threads}{crop} ! videoscale{threads} ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 ! videorate ! video/x-raw,framerate={fps}/1 ! videoconvert{threads} ! video/x-raw,format=NV12 ! queue max-size-buffers=4 max-size-bytes=0 max-size-time=0 ! {} ! h264parse config-interval=-1 ! {sink}",
        enc.element(kbps, fps)
    );
    (d, (w, h))
}

/// gst-launch's messages, one file per job so a recording and the replay
/// buffer don't overwrite each other's.
fn log_path(kind: &str) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join(format!("aperture-gst-{kind}.log"))
}

fn last_error(kind: &str) -> String {
    let log = std::fs::read_to_string(log_path(kind)).unwrap_or_default();
    log.lines().rev().find(|l| l.contains("ERROR") || l.contains("rror")).map(|l| l.trim().to_string()).unwrap_or_else(|| "The video pipeline stopped".into())
}

fn set_cloexec(fd: i32, on: bool) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFD);
        if fl >= 0 {
            libc::fcntl(fd, libc::F_SETFD, if on { fl | libc::FD_CLOEXEC } else { fl & !libc::FD_CLOEXEC });
        }
    }
}

fn spawn(desc: &str, out: &Path, cast: Option<&Cast>, kind: &str) -> Result<Child, String> {
    let log = std::fs::File::create(log_path(kind)).map_err(|e| e.to_string())?;
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.arg("-e").arg("-q");
    // gst-launch joins its arguments and parses them itself
    for tok in desc.split(' ').filter(|s| !s.is_empty()) {
        if tok == OUT {
            cmd.arg(format!("location={}", out.to_string_lossy()));
        } else {
            cmd.arg(tok);
        }
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log);
    // the child inherits the PipeWire connection; programs started later must not
    let fd = cast.map(|c| c.fd.as_raw_fd());
    if let Some(fd) = fd {
        set_cloexec(fd, false);
    }
    let child = cmd.spawn();
    if let Some(fd) = fd {
        set_cloexec(fd, true);
    }
    child.map_err(|e| format!("Couldn't run GStreamer: {e}"))
}

/// Starts a pipeline, trying encoders until one keeps running.
fn launch(area: Area, cast: Option<&Cast>, fps: u32, res: u32, sink: &str, out: &Path, kind: &str) -> Result<(Child, (u32, u32)), String> {
    if let Some(m) = missing() {
        return Err(m.into());
    }
    let mut list: Vec<Encoder> = encoders().to_vec();
    if let Some(w) = working() {
        list.retain(|&e| e != w);
        list.insert(0, w);
    }
    if list.is_empty() {
        return Err("No H.264 encoder found. Run: sudo apt install gstreamer1.0-plugins-ugly".into());
    }
    let mut err = String::new();
    for enc in list {
        let (desc, size) = describe(area, cast, fps, res, enc, sink);
        let mut child = spawn(&desc, out, cast, kind)?;
        // a pipeline that can't start exits within a moment
        let t = Instant::now();
        let mut alive = true;
        while t.elapsed() < Duration::from_millis(1500) {
            if let Ok(Some(_)) = child.try_wait() {
                alive = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if alive {
            *WORKING.lock().unwrap_or_else(|e| e.into_inner()) = Some(enc);
            return Ok((child, size));
        }
        err = last_error(kind);
    }
    Err(format!("Recording couldn't start: {err}"))
}

/// Asks gst-launch to finish (EOS, so files get their index). Sent right away
/// rather than from a worker thread, so it happens even if Aperture is quitting.
/// A child that has already been waited for is left alone: its process id may
/// belong to another program by now.
fn interrupt(child: &mut Child) {
    if let Ok(None) = child.try_wait() {
        unsafe {
            libc::kill(child.id() as i32, libc::SIGINT);
        }
    }
}

/// Waits up to `limit` for a child to exit (killing it after that); true if it
/// exited cleanly.
fn wait_exit(child: &mut Child, limit: Duration) -> bool {
    let t = Instant::now();
    while t.elapsed() < limit {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

/// Claims `path`, or "name (2).mp4" and so on when that name is taken, so two
/// videos saved in the same second never overwrite each other.
fn reserve(path: &Path) -> Result<PathBuf, String> {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|s| s.to_string_lossy().into_owned());
    for n in 1..1000 {
        let p = match (n, &ext) {
            (1, _) => path.to_path_buf(),
            (_, Some(e)) => path.with_file_name(format!("{stem} ({n}).{e}")),
            (_, None) => path.with_file_name(format!("{stem} ({n})")),
        };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(_) => return Ok(p),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Couldn't create {}: {e}", p.display())),
        }
    }
    Err(format!("Couldn't create {}: too many files with that name", path.display()))
}

// ---------------------------------------------------------------- MP4 check

fn be32(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i.checked_add(4)?)?.try_into().ok()?))
}
fn be64(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(i..i.checked_add(8)?)?.try_into().ok()?))
}

/// The contents of the first `kind` box in `b`.
fn child_box<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut i = 0usize;
    while i.checked_add(8)? <= b.len() {
        let (head, size) = match be32(b, i)? {
            1 => (16, usize::try_from(be64(b, i + 8)?).ok()?),
            0 => (8, b.len() - i),
            n => (8, n as usize),
        };
        let end = i.checked_add(size)?;
        if size < head || end > b.len() {
            return None;
        }
        if &b[i + 4..i + 8] == kind {
            return Some(&b[i + head..end]);
        }
        i = end;
    }
    None
}

/// Seconds from a moov box: mvhd, or for a fragmented file mvex/mehd.
fn movie_secs(moov: &[u8]) -> Option<f64> {
    let mvhd = child_box(moov, b"mvhd")?;
    let (scale, mut dur) = if *mvhd.first()? == 1 { (be32(mvhd, 20)?, be64(mvhd, 24)?) } else { (be32(mvhd, 12)?, u64::from(be32(mvhd, 16)?)) };
    if dur == 0 {
        let mehd = child_box(moov, b"mvex").and_then(|x| child_box(x, b"mehd"));
        dur = mehd.and_then(|m| if *m.first()? == 1 { be64(m, 4) } else { be32(m, 4).map(u64::from) }).unwrap_or(0);
    }
    (scale > 0).then(|| dur as f64 / scale as f64)
}

/// How long an MP4 file plays: None if it can't be played at all (no index or
/// no pictures), 0 if it doesn't say (a fragmented file that was cut short).
fn mp4_secs(path: &Path) -> Option<f64> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let (mut pos, mut secs, mut pictures) = (0u64, None, false);
    while pos + 8 <= len {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(pos)).ok()?;
        f.read_exact(&mut h[..8]).ok()?;
        let (head, size) = match be32(&h, 0)? {
            0 => (8, len - pos),
            1 => {
                f.read_exact(&mut h[8..]).ok()?;
                (16, be64(&h, 8)?)
            }
            n => (8, u64::from(n)),
        };
        if size < head {
            break; // garbage
        }
        let size = size.min(len - pos); // the last box may be cut short
        match &h[4..8] {
            b"moov" if size - head <= 64 << 20 => {
                let mut moov = vec![0u8; (size - head) as usize];
                f.read_exact(&mut moov).ok()?;
                secs = Some(movie_secs(&moov).unwrap_or(0.0));
            }
            b"mdat" => pictures |= size > head,
            _ => {}
        }
        pos += size;
    }
    secs.filter(|_| pictures)
}

// ---------------------------------------------------------------- recordings

pub struct Recording {
    child: Child,
    _cast: Option<Cast>,
    pub path: PathBuf,
    pub start: Instant,
    /// the recorded rectangle in desktop pixels (X11 only, for the stop pill)
    pub rect: Option<(i32, i32, i32, i32)>,
}

impl Recording {
    /// The pipeline ended by itself (e.g. screen sharing was stopped from the desktop).
    pub fn ended(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

/// Starts recording in the background; the result arrives as `MediaEvent::Started`.
pub fn start_record(area: Area, path: PathBuf, fps: u32, res: u32) {
    std::thread::spawn(move || {
        let r = (|| {
            if let Some(d) = path.parent() {
                std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
            }
            let path = reserve(&path)?;
            let started = (|| {
                let cast = match area {
                    Area::Monitor { .. } => Some(open_cast("record")?),
                    Area::X11 { .. } => None,
                };
                // fragmented: each second is written out complete, so the file plays
                // even if the pipeline is cut off (no index to write at the very end)
                let sink = format!("mp4mux fragment-duration=1000 ! filesink {OUT}");
                let (child, _) = launch(area, cast.as_ref(), fps, res, &sink, &path, "record")?;
                Ok::<_, String>((child, cast))
            })();
            let (child, cast) = started.inspect_err(|_| {
                let _ = std::fs::remove_file(&path);
            })?;
            let rect = match area {
                Area::X11 { x, y, w, h } => Some((x, y, w, h)),
                _ => None,
            };
            Ok(Recording { child, _cast: cast, path, start: Instant::now(), rect })
        })();
        report(MediaEvent::Started(r));
    });
}

/// Finishes the file in the background; `MediaEvent::Saved` follows.
pub fn stop_record(mut r: Recording) {
    // ended by itself: on X11 that's a failure (on Wayland, sharing was stopped
    // from the desktop, which is a way to stop)
    let broke = r.ended() && r.rect.is_some();
    interrupt(&mut r.child);
    std::thread::spawn(move || {
        let elapsed = r.start.elapsed().as_secs_f64();
        let Recording { mut child, _cast, path, .. } = r;
        wait_exit(&mut child, Duration::from_secs(15));
        drop(_cast);
        match mp4_secs(&path) {
            Some(secs) => {
                if broke {
                    report(MediaEvent::Error(format!("The recording stopped early: {}", last_error("record"))));
                }
                report(MediaEvent::Saved { path, secs: if secs > 0.0 { secs } else { elapsed }, clip: false });
            }
            None => {
                let _ = std::fs::remove_file(&path);
                report(MediaEvent::Error(format!("The recording couldn't be finished: {}", last_error("record"))));
            }
        }
    });
}

// ---------------------------------------------------------------- replay buffer

pub struct Replay {
    child: Child,
    _cast: Option<Cast>,
    dir: PathBuf,
    secs: u32,
}

impl Replay {
    pub fn ended(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

/// Starts the replay buffer; `MediaEvent::ReplayStarted` follows.
pub fn start_replay(area: Area, secs: u32, fps: u32, res: u32, base: PathBuf) {
    std::thread::spawn(move || {
        let r = (|| {
            // a folder of its own: a buffer that is still shutting down then
            // cleans up only its own files, never the new one's
            let _ = std::fs::remove_dir_all(&base);
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = base.join(format!("{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let started = (|| {
                let cast = match area {
                    Area::Monitor { .. } => Some(open_cast("replay")?),
                    Area::X11 { .. } => None,
                };
                // the ring always holds a few seconds more than a clip needs
                let keep = secs.div_ceil(SEG_SECS) + 4;
                let sink = format!("splitmuxsink muxer-factory=mpegtsmux max-size-time={} max-files={keep} {OUT}", SEG_SECS as u64 * 1_000_000_000);
                let (child, _) = launch(area, cast.as_ref(), fps, res, &sink, &dir.join("seg_%06d.ts"), "replay")?;
                Ok::<_, String>((child, cast))
            })();
            let (child, cast) = started.inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&dir);
            })?;
            Ok(Replay { child, _cast: cast, dir, secs })
        })();
        report(MediaEvent::ReplayStarted(r));
    });
}

pub fn stop_replay(mut r: Replay) {
    interrupt(&mut r.child);
    std::thread::spawn(move || {
        let Replay { mut child, _cast, dir, .. } = r;
        wait_exit(&mut child, Duration::from_secs(15));
        drop(_cast);
        let _ = std::fs::remove_dir_all(dir);
    });
}

/// The replay segments on disk, oldest first. Once splitmuxsink has written
/// max-files of them it reuses the oldest names, so the names say nothing about
/// the order; the time each one was last written does.
fn segments(dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let mut v: Vec<(PathBuf, SystemTime)> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let p = e.path();
                    let name = p.file_name()?.to_str()?;
                    if !name.starts_with("seg_") || !name.ends_with(".ts") {
                        return None;
                    }
                    let m = e.metadata().ok().filter(|m| m.len() > 0)?;
                    Some((p, m.modified().ok()?))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// Index of the oldest segment needed for the `want` seconds before `pressed`
/// (a segment begins when the one before it was finished).
fn pick(segs: &[(PathBuf, SystemTime)], pressed: SystemTime, want: f64) -> Option<usize> {
    let mut first = segs.len().checked_sub(1)?;
    while first > 0 {
        let began = pressed.duration_since(segs[first - 1].1).map_or(0.0, |d| d.as_secs_f64());
        if began >= want {
            break;
        }
        first -= 1;
    }
    Some(first)
}

/// Appends the segments (MPEG-TS can simply be concatenated) and has GStreamer
/// put them in an MP4 at `out`. Returns the clip's length.
fn join(segs: &[(PathBuf, SystemTime)], dir: &Path, out: &Path) -> Result<f64, String> {
    static N: AtomicU32 = AtomicU32::new(0);
    // not a .ts name, so a clip saved at the same time doesn't take it for a segment
    let tmp = dir.join(format!("clip-{}.tmp", N.fetch_add(1, Ordering::Relaxed)));
    let res = (|| {
        let mut w = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp).map_err(|e| e.to_string())?);
        for (p, _) in segs {
            let mut f = std::fs::File::open(p).map_err(|e| e.to_string())?;
            // whole 188-byte packets only: the newest segment is still being written
            let len = f.metadata().map_err(|e| e.to_string())?.len() / 188 * 188;
            std::io::copy(&mut (&mut f).take(len), &mut w).map_err(|e| e.to_string())?;
        }
        w.into_inner().map_err(|e| e.error().to_string())?;
        let mut child = Command::new("gst-launch-1.0")
            .args(["-q", "-e", "filesrc"])
            .arg(format!("location={}", tmp.to_string_lossy()))
            .args(["!", "tsdemux", "!", "h264parse", "!", "mp4mux", "faststart=true", "!", "filesink"])
            .arg(format!("location={}", out.to_string_lossy()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Couldn't run GStreamer: {e}"))?;
        let clean = wait_exit(&mut child, Duration::from_secs(120));
        match mp4_secs(out) {
            Some(secs) if clean => Ok(secs),
            _ => Err("GStreamer couldn't write the MP4".to_string()),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    res
}

/// Saves the last `secs` (as set when the buffer started) as an MP4 next to
/// `out`'s name; `MediaEvent::Saved` follows. Nothing is re-encoded.
pub fn save_clip(r: &Replay, out: PathBuf) {
    let (dir, want) = (r.dir.clone(), r.secs as f64);
    let pressed = SystemTime::now();
    std::thread::spawn(move || {
        // the moments just before the key press are still on their way through the encoder
        std::thread::sleep(Duration::from_millis(400));
        let res = (|| {
            let segs = segments(&dir);
            let first = pick(&segs, pressed, want).ok_or("Nothing has been recorded yet")?;
            if let Some(d) = out.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let out = reserve(&out)?;
            match join(&segs[first..], &dir, &out) {
                Ok(secs) => Ok((out, secs)),
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    Err(e)
                }
            }
        })();
        match res {
            Ok((path, secs)) => report(MediaEvent::Saved { path, secs, clip: true }),
            Err(e) => report(MediaEvent::Error(format!("Couldn't save the clip: {e}"))),
        }
    });
}

/// The reason the replay buffer's pipeline stopped, for a notification.
pub fn replay_error() -> String {
    last_error("replay")
}
