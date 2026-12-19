//! Where coded video goes: a recording's MP4 file, or the replay buffer.
//!
//! The replay buffer keeps the coded frames (not finished video files) in a
//! few temporary files that Windows deletes by itself when they are closed,
//! even after a crash. Saving a clip copies the last N seconds out of them into
//! a new MP4, which takes well under a second and never touches capture.
use super::encoder::Packet;
use super::media::{notify, Busy, MediaEvent};
use super::mp4;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub enum SinkMsg {
    Packet(Packet),
    /// replay buffer: keep this many seconds
    Window(u32),
    /// replay buffer: save the last seconds, up to and including frame slot
    /// `upto` (frames still being encoded are waited for, briefly)
    Save { path: PathBuf, upto: u64 },
    /// recording: it's ending because of this problem
    Fail(String),
}

/// Opens `path`, or "path (2)", "path (3)"… when the name is taken (two clips
/// saved within the same second must not overwrite each other).
pub fn create_unique(path: &Path) -> io::Result<(File, PathBuf)> {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "Aperture".into());
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
    if !dir.as_os_str().is_empty() {
        std::fs::create_dir_all(&dir)?; // (e.g. access denied: say that, not "path not found")
    }
    let mut p = path.to_path_buf();
    for n in 2..1000 {
        match OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => return Ok((f, p)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => p = dir.join(format!("{stem} ({n}){ext}")),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many files with that name"))
}

/// A recording stops when the disk has less room than this (plus its index).
const LOW_DISK: u64 = 64 << 20;

/// Free space (for this user) on the disk that holds `path`.
fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let dir: Vec<u16> = path.parent()?.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

fn plain(e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(112) | Some(39) => "the disk is full".into(),
        Some(5) => "access was denied".into(),
        Some(2) | Some(3) => "the folder doesn't exist".into(),
        Some(32) | Some(33) => "another program is using it".into(),
        // (without the "(os error n)" tail: the notification has one short line)
        _ => {
            let s = e.to_string();
            s.find(" (os error").map_or(s.clone(), |i| s[..i].trim_end_matches('.').to_string())
        }
    }
}

/// "the disk…" → "The disk…"
fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

// ---------------------------------------------------------------- recording

/// Writes a recording as its frames arrive. It ends (and the UI hears about
/// it) once every sender is gone, which is after the encoder has delivered its
/// last frame.
pub fn record(id: u64, path: PathBuf, w: u32, h: u32, fps: u32) -> Sender<SinkMsg> {
    let (tx, rx) = channel::<SinkMsg>();
    let busy = Busy::new();
    std::thread::spawn(move || {
        let _busy = busy;
        let fail = |msg: String| notify(MediaEvent::RecordFailed { id, msg, saved: None });
        let (file, path) = match create_unique(&path) {
            Ok(x) => x,
            Err(e) => {
                // say so now, not when the user presses stop
                super::media::stop_record(id);
                fail(format!("Couldn't create the video file: {}", plain(&e)));
                for _ in rx {} // until the encoder has let go
                return;
            }
        };
        // already (almost) full: say so, rather than make a file of a frame or two
        if free_space(&path).is_some_and(|free| free < LOW_DISK) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            super::media::stop_record(id);
            fail("The disk is almost full".into());
            for _ in rx {}
            return;
        }
        let mut file = Some(file);
        let mut wr: Option<mp4::Writer> = None;
        let mut err: Option<io::Error> = None;
        let mut failed: Option<String> = None;
        let mut buf = Vec::new();
        let (mut frames, mut next_check) = (0u64, Instant::now() + Duration::from_secs(2));
        // a write problem ends the recording at once; what's written so far is kept
        let stop = |e: io::Error, err: &mut Option<io::Error>| {
            *err = Some(e);
            super::media::stop_record(id);
        };
        for m in rx {
            let p = match m {
                SinkMsg::Packet(p) => p,
                SinkMsg::Fail(msg) => {
                    failed = Some(msg);
                    continue;
                }
                _ => continue,
            };
            if err.is_some() {
                continue;
            }
            if wr.is_none() {
                // a file starts with a keyframe, which carries the stream's parameters
                let Some((sps, pps)) = p.key.then(|| mp4::param_sets(&p.data)).flatten() else { continue };
                let Some(f) = file.take() else { continue };
                match mp4::Writer::new(f, mp4::Params { sps, pps, w, h, fps }) {
                    Ok(x) => wr = Some(x),
                    Err(e) => {
                        stop(e, &mut err);
                        continue;
                    }
                }
            }
            let Some(wr) = wr.as_mut() else { continue };
            buf.clear();
            mp4::to_mp4(&p.data, None, &mut buf);
            if let Err(e) = wr.add(&buf, p.slot, p.key) {
                stop(e, &mut err);
                continue;
            }
            frames += 1;
            // stop while the disk still has room for the file's index (a few
            // bytes a frame), instead of losing the whole recording to a full disk
            if Instant::now() >= next_check {
                next_check = Instant::now() + Duration::from_secs(2);
                if free_space(&path).is_some_and(|free| free < LOW_DISK + frames * 32) {
                    stop(io::Error::other("the disk is almost full"), &mut err);
                }
            }
        }
        let problem = err.as_ref().map(|e| if e.raw_os_error().is_some() { format!("Couldn't write the video file: {}", plain(e)) } else { cap(&plain(e)) }).or(failed);
        match wr {
            Some(wr) if !wr.is_empty() => match wr.finish() {
                // what was written before a problem is still a playable file
                Ok(secs) => match problem {
                    Some(msg) => notify(MediaEvent::RecordFailed { id, msg, saved: Some((path, secs)) }),
                    None => notify(MediaEvent::Saved { path, secs, clip: false }),
                },
                Err(e) => fail(format!("The recording couldn't be finished: {}", plain(&e))),
            },
            _ => {
                drop(wr);
                drop(file);
                let _ = std::fs::remove_file(&path);
                fail(problem.unwrap_or_else(|| "Nothing was recorded".into()));
            }
        }
    });
    tx
}

// ---------------------------------------------------------------- replay buffer

/// A temporary file holding a stretch of the buffer. Windows deletes it when
/// it's closed, which happens when no frame in it is needed any more.
struct Chunk {
    file: File,
}

struct Entry {
    chunk: Arc<Chunk>,
    off: u64,
    size: u32,
    slot: u64,
    /// keyframes carry the stream parameters a clip starting there needs
    key: Option<Arc<mp4::Params>>,
}

struct Ring {
    dir: PathBuf,
    w: u32,
    h: u32,
    fps: u32,
    secs: u32,
    entries: VecDeque<Entry>,
    /// absolute positions of the keyframes in `entries`
    keys: VecDeque<u64>,
    /// absolute position of entries[0]
    base: u64,
    /// the chunk being written: file, bytes in it, first slot
    cur: Option<(Arc<Chunk>, u64, u64)>,
    params: Option<Arc<mp4::Params>>,
    /// why frames are being lost, if they are
    broken: Option<String>,
}

static CHUNK_SEQ: AtomicU64 = AtomicU64::new(0);
const CHUNK_MAX_BYTES: u64 = 64 << 20;

impl Ring {
    fn new_chunk(&self) -> io::Result<Arc<Chunk>> {
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        let _ = std::fs::create_dir_all(&self.dir);
        let name = format!("{}-{}.tmp", std::process::id(), CHUNK_SEQ.fetch_add(1, SeqCst));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(self.dir.join(name))?;
        Ok(Arc::new(Chunk { file }))
    }

    /// Slots of video the buffer holds on to: the length asked for plus a
    /// little, so the keyframe a clip starts from is still there.
    fn window(&self) -> u64 {
        (self.secs as u64 + 3) * self.fps as u64
    }

    fn push(&mut self, p: &Packet, buf: &mut Vec<u8>) {
        if self.entries.back().is_some_and(|e| p.slot <= e.slot) {
            return;
        }
        let mut key = None;
        if p.key {
            if let Some((sps, pps)) = mp4::param_sets(&p.data) {
                let np = mp4::Params { sps, pps, w: self.w, h: self.h, fps: self.fps };
                if self.params.as_deref() != Some(&np) {
                    self.params = Some(Arc::new(np));
                }
                key = self.params.clone();
            }
        }
        // a new temporary file every few seconds of video (starting at a
        // keyframe), so old video can be let go of a file at a time
        let span = (self.secs as u64 / 4).clamp(4, 60) * self.fps as u64;
        if key.is_some() && self.cur.as_ref().is_none_or(|(_, len, first)| *len >= CHUNK_MAX_BYTES || p.slot >= first + span) {
            match self.new_chunk() {
                Ok(c) => self.cur = Some((c, 0, p.slot)),
                Err(e) => {
                    self.broken = Some(format!("Couldn't write the replay buffer: {}", plain(&e)));
                    self.cur = None;
                }
            }
        }
        // until a keyframe has been stored, nothing can be decoded
        let Some((chunk, len, _)) = &mut self.cur else { return };
        buf.clear();
        mp4::to_mp4(&p.data, None, buf);
        if let Err(e) = chunk.file.seek_write(buf, *len) {
            // (e.g. a full disk) start over at the next keyframe
            self.broken = Some(format!("Couldn't write the replay buffer: {}", plain(&e)));
            self.cur = None;
            return;
        }
        let e = Entry { chunk: chunk.clone(), off: *len, size: buf.len() as u32, slot: p.slot, key };
        *len += buf.len() as u64;
        self.broken = None;
        if e.key.is_some() {
            self.keys.push_back(self.base + self.entries.len() as u64);
        }
        self.entries.push_back(e);
        self.trim();
    }

    /// Lets go of video older than the window, a keyframe interval at a time.
    fn trim(&mut self) {
        let Some(newest) = self.entries.back().map(|e| e.slot) else { return };
        let cut = newest.saturating_sub(self.window());
        while self.keys.len() >= 2 {
            let k1 = (self.keys[1] - self.base) as usize;
            if self.entries[k1].slot > cut {
                break;
            }
            self.entries.drain(..k1);
            self.base += k1 as u64;
            self.keys.pop_front();
        }
    }

    fn newest(&self) -> Option<u64> {
        self.entries.back().map(|e| e.slot)
    }

    /// The frames of a clip ending at slot `upto`: from the last keyframe at
    /// least `secs` before it. None when nothing is buffered yet.
    fn snapshot(&self, upto: u64) -> Option<Clip> {
        let end = self.entries.iter().rposition(|e| e.slot <= upto).or_else(|| self.entries.len().checked_sub(1))?;
        let want = self.entries[end].slot.saturating_sub(self.secs as u64 * self.fps as u64);
        let start = self
            .keys
            .iter()
            .rev()
            .map(|k| (k - self.base) as usize)
            .find(|&k| k <= end && self.entries[k].slot <= want)
            .or_else(|| self.keys.front().map(|k| (k - self.base) as usize).filter(|&k| k <= end))?;
        let params = self.entries[start].key.as_deref()?.clone();
        let parts: Vec<(Arc<Chunk>, u64)> = self.entries.range(start..=end).map(|e| (e.chunk.clone(), e.off)).collect();
        let samples = self.entries.range(start..=end).map(|e| mp4::Sample { size: e.size, slot: e.slot, key: e.key.is_some() }).collect();
        Some(Clip { params, parts, samples })
    }
}

struct Clip {
    params: mp4::Params,
    parts: Vec<(Arc<Chunk>, u64)>,
    samples: Vec<mp4::Sample>,
}

impl Clip {
    /// Writes the clip on its own thread; the buffer keeps recording meanwhile.
    fn save(self, path: PathBuf) {
        let busy = Busy::new();
        std::thread::spawn(move || {
            let _busy = busy;
            let r = create_unique(&path).and_then(|(f, path)| {
                let r = mp4::write_fast_start(f, &self.params, &self.samples, |i, buf| {
                    buf.resize(self.samples[i].size as usize, 0);
                    let (c, off) = &self.parts[i];
                    let mut done = 0;
                    while done < buf.len() {
                        match c.file.seek_read(&mut buf[done..], off + done as u64)? {
                            0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "replay buffer data missing")),
                            n => done += n,
                        }
                    }
                    Ok(())
                });
                match r {
                    Ok(secs) => Ok((path, secs)),
                    Err(e) => {
                        let _ = std::fs::remove_file(&path);
                        Err(e)
                    }
                }
            });
            match r {
                Ok((path, secs)) => notify(MediaEvent::Saved { path, secs, clip: true }),
                Err(e) => notify(MediaEvent::Error(format!("Couldn't save the clip: {}", plain(&e)))),
            }
        });
    }
}

/// Runs a replay buffer of `secs` seconds; ends once every sender is gone.
pub fn replay(dir: PathBuf, w: u32, h: u32, fps: u32, secs: u32) -> Sender<SinkMsg> {
    let (tx, rx) = channel::<SinkMsg>();
    let busy = Busy::new();
    std::thread::spawn(move || {
        let _busy = busy;
        let mut ring = Ring { dir, w, h, fps, secs, entries: VecDeque::new(), keys: VecDeque::new(), base: 0, cur: None, params: None, broken: None };
        run_replay(&mut ring, rx);
    });
    tx
}

fn run_replay(ring: &mut Ring, rx: Receiver<SinkMsg>) {
    let mut buf = Vec::new();
    // clips waiting for their last frames to come out of the encoder
    let mut waiting: Vec<(PathBuf, u64, Instant)> = Vec::new();
    loop {
        let m = if waiting.is_empty() { rx.recv().map_err(|_| RecvTimeoutError::Disconnected) } else { rx.recv_timeout(Duration::from_millis(50)) };
        let gone = match m {
            Ok(SinkMsg::Packet(p)) => {
                ring.push(&p, &mut buf);
                false
            }
            Ok(SinkMsg::Window(s)) => {
                ring.secs = s;
                ring.trim();
                false
            }
            Ok(SinkMsg::Save { path, upto }) => {
                waiting.push((path, upto, Instant::now() + Duration::from_millis(800)));
                false
            }
            Ok(SinkMsg::Fail(_)) | Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => true,
        };
        let now = Instant::now();
        let newest = ring.newest();
        let mut i = 0;
        while i < waiting.len() {
            let (_, upto, until) = &waiting[i];
            if gone || newest.is_some_and(|n| n >= *upto) || now >= *until {
                let (path, upto, _) = waiting.remove(i);
                match ring.snapshot(upto) {
                    Some(clip) => clip.save(path),
                    None => notify(MediaEvent::Error(ring.broken.clone().unwrap_or_else(|| "Nothing to save yet: replay clips have only just started".into()))),
                }
            } else {
                i += 1;
            }
        }
        if gone {
            return;
        }
    }
}
