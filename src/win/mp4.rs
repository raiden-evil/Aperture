//! A small MP4 (ISO BMFF) writer for one H.264 video track, plus the H.264
//! bitstream helpers it needs.
//!
//! Replay clips are written in one go with the index in front ("fast start",
//! so chat apps and browsers can play them while they download). Recordings
//! are written as they happen and get their index at the end. Both carry the
//! colour description (BT.709, limited range) so players never have to guess.
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};

/// What a decoder needs before the first frame.
#[derive(Clone, PartialEq, Debug)]
pub struct Params {
    /// sequence and picture parameter sets (NAL units without start codes)
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub fps: u32,
}

/// One coded frame: its size in the file, its frame slot (1/fps steps from the
/// start) and whether decoding can start there.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub size: u32,
    pub slot: u64,
    pub key: bool,
}

// ---------------------------------------------------------------- H.264 bitstream

/// The NAL units of one access unit, in Annex B form (start codes) or already
/// length-prefixed (4 bytes); encoders differ.
pub fn nal_units(d: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    if let Some(units) = length_prefixed(d) {
        return units;
    }
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i + 2] > 1 {
            i += 3; // can't be part of a start code at i, i+1 or i+2
        } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (k, &s) in starts.iter().enumerate() {
        let mut e = if k + 1 < starts.len() { starts[k + 1] - 3 } else { d.len() };
        // the zero byte of a 4-byte start code (and trailing zeros) aren't part of the NAL
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

/// The NAL units if `d` is a run of 4-byte-length-prefixed units that exactly
/// fills it (Annex B data practically never does).
fn length_prefixed(d: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let n = u32::from_be_bytes(d.get(i..i + 4)?.try_into().ok()?) as usize;
        i += 4;
        if n == 0 || i + n > d.len() {
            return None;
        }
        out.push(&d[i..i + n]);
        i += n;
    }
    (!out.is_empty()).then_some(out)
}

pub fn nal_type(n: &[u8]) -> u8 {
    n.first().map_or(0, |b| b & 0x1F)
}

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
const NAL_FILLER: u8 = 12;

/// The parameter sets carried by an access unit, if it has both.
pub fn param_sets(d: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let nals = nal_units(d);
    let sps = nals.iter().find(|n| nal_type(n) == NAL_SPS)?;
    let pps = nals.iter().find(|n| nal_type(n) == NAL_PPS)?;
    Some((sps.to_vec(), pps.to_vec()))
}

/// True when the access unit is an IDR picture (a clean starting point).
pub fn is_idr(d: &[u8]) -> bool {
    nal_units(d).iter().any(|n| nal_type(n) == NAL_IDR)
}

/// Appends the access unit in MP4 form (4-byte big-endian lengths) to `out`,
/// leaving out delimiters and filler, and parameter sets equal to `p`'s (those
/// live in the file header). Different ones stay in the stream, where decoders
/// pick them up.
pub fn to_mp4(d: &[u8], p: Option<&Params>, out: &mut Vec<u8>) {
    for n in nal_units(d) {
        let skip = match nal_type(n) {
            NAL_AUD | NAL_FILLER => true,
            NAL_SPS => p.is_some_and(|p| p.sps == n),
            NAL_PPS => p.is_some_and(|p| p.pps == n),
            _ => false,
        };
        if !skip {
            out.extend_from_slice(&(n.len() as u32).to_be_bytes());
            out.extend_from_slice(n);
        }
    }
}

// ---------------------------------------------------------------- boxes

struct B(Vec<u8>);

impl B {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }
    fn zeros(&mut self, n: usize) {
        self.0.resize(self.0.len() + n, 0);
    }
    fn open(&mut self, name: &[u8; 4]) -> usize {
        let at = self.0.len();
        self.u32(0);
        self.bytes(name);
        at
    }
    fn full(&mut self, name: &[u8; 4], version: u8, flags: u32) -> usize {
        let at = self.open(name);
        self.u32((version as u32) << 24 | flags);
        at
    }
    fn close(&mut self, at: usize) {
        let n = (self.0.len() - at) as u32;
        self.0[at..at + 4].copy_from_slice(&n.to_be_bytes());
    }
    fn matrix(&mut self) {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
    }
}

pub fn ftyp() -> Vec<u8> {
    let mut b = B(Vec::new());
    let at = b.open(b"ftyp");
    b.bytes(b"isom");
    b.u32(0x200);
    for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
        b.bytes(brand);
    }
    b.close(at);
    b.0
}

/// Media time units per second: a whole number of units per frame slot, and
/// fine enough for tools that expect at least 10000.
pub fn timescale(fps: u32) -> u32 {
    let fps = fps.max(1);
    fps * 10_000u32.div_ceil(fps).max(1000)
}

/// Each sample's duration in media units: up to the next sample, one slot for the last.
fn durations(samples: &[Sample], fps: u32) -> Vec<u32> {
    let per = (timescale(fps) / fps.max(1)) as u64;
    (0..samples.len())
        .map(|i| {
            let slots = samples.get(i + 1).map_or(1, |n| n.slot.saturating_sub(samples[i].slot).max(1));
            (slots * per).min(u32::MAX as u64) as u32
        })
        .collect()
}

/// Samples per chunk (a run of samples stored back to back).
const CHUNK: usize = 32;

/// The `moov` box for `samples` stored back to back from file offset `data`.
/// `wide` stores chunk offsets in 64 bits (needed past 4 GB).
fn moov(p: &Params, samples: &[Sample], data: u64, wide: bool) -> Vec<u8> {
    let ts = timescale(p.fps);
    let durs = durations(samples, p.fps);
    let media: u64 = durs.iter().map(|d| *d as u64).sum();
    let movie = (media * 1000).div_ceil(ts as u64); // in ms
    let v1 = media > u32::MAX as u64 || movie > u32::MAX as u64;
    let mut offsets = Vec::with_capacity(samples.len().div_ceil(CHUNK));
    let mut at = data;
    for (i, s) in samples.iter().enumerate() {
        if i % CHUNK == 0 {
            offsets.push(at);
        }
        at += s.size as u64;
    }
    let co64 = wide || offsets.last().is_some_and(|o| *o > u32::MAX as u64);

    let mut b = B(Vec::with_capacity(1024 + samples.len() * 8));
    let moov = b.open(b"moov");
    // mvhd
    let at = b.full(b"mvhd", v1 as u8, 0);
    if v1 {
        b.u64(0);
        b.u64(0);
        b.u32(1000);
        b.u64(movie);
    } else {
        b.u32(0);
        b.u32(0);
        b.u32(1000);
        b.u32(movie as u32);
    }
    b.u32(0x0001_0000); // rate 1.0
    b.u16(0x0100); // volume 1.0
    b.zeros(10);
    b.matrix();
    b.zeros(24);
    b.u32(2); // next track id
    b.close(at);
    // trak
    let trak = b.open(b"trak");
    let at = b.full(b"tkhd", v1 as u8, 3); // enabled, in movie
    if v1 {
        b.u64(0);
        b.u64(0);
        b.u32(1);
        b.u32(0);
        b.u64(movie);
    } else {
        b.u32(0);
        b.u32(0);
        b.u32(1);
        b.u32(0);
        b.u32(movie as u32);
    }
    b.zeros(8);
    b.u16(0); // layer
    b.u16(0); // alternate group
    b.u16(0); // volume (video)
    b.u16(0);
    b.matrix();
    b.u32(p.w << 16);
    b.u32(p.h << 16);
    b.close(at);
    let mdia = b.open(b"mdia");
    let at = b.full(b"mdhd", v1 as u8, 0);
    if v1 {
        b.u64(0);
        b.u64(0);
        b.u32(ts);
        b.u64(media);
    } else {
        b.u32(0);
        b.u32(0);
        b.u32(ts);
        b.u32(media as u32);
    }
    b.u16(0x55C4); // "und"
    b.u16(0);
    b.close(at);
    let at = b.full(b"hdlr", 0, 0);
    b.u32(0);
    b.bytes(b"vide");
    b.zeros(12);
    b.bytes(b"VideoHandler\0");
    b.close(at);
    let minf = b.open(b"minf");
    let at = b.full(b"vmhd", 0, 1);
    b.zeros(8);
    b.close(at);
    let dinf = b.open(b"dinf");
    let dref = b.full(b"dref", 0, 0);
    b.u32(1);
    let url = b.full(b"url ", 0, 1); // data is in this file
    b.close(url);
    b.close(dref);
    b.close(dinf);
    let stbl = b.open(b"stbl");
    // stsd: one avc1 sample entry
    let stsd = b.full(b"stsd", 0, 0);
    b.u32(1);
    let avc1 = b.open(b"avc1");
    b.zeros(6);
    b.u16(1); // data reference index
    b.zeros(16);
    b.u16(p.w as u16);
    b.u16(p.h as u16);
    b.u32(0x0048_0000); // 72 dpi
    b.u32(0x0048_0000);
    b.u32(0);
    b.u16(1); // frames per sample
    let mut name = [0u8; 32];
    name[0] = 8;
    name[1..9].copy_from_slice(b"Aperture");
    b.bytes(&name);
    b.u16(0x18); // depth
    b.u16(0xFFFF);
    let avcc = b.open(b"avcC");
    let profile = p.sps.get(1).copied().unwrap_or(100);
    b.u8(1);
    b.u8(profile);
    b.u8(p.sps.get(2).copied().unwrap_or(0));
    b.u8(p.sps.get(3).copied().unwrap_or(40));
    b.u8(0xFF); // 4-byte NAL lengths
    b.u8(0xE1); // one SPS
    b.u16(p.sps.len() as u16);
    b.bytes(&p.sps);
    b.u8(1); // one PPS
    b.u16(p.pps.len() as u16);
    b.bytes(&p.pps);
    if matches!(profile, 100 | 110 | 122 | 144) {
        b.u8(0xFC | 1); // 4:2:0
        b.u8(0xF8); // 8-bit luma
        b.u8(0xF8); // 8-bit chroma
        b.u8(0);
    }
    b.close(avcc);
    let colr = b.open(b"colr");
    b.bytes(b"nclx");
    b.u16(1); // BT.709 primaries
    b.u16(1); // BT.709 transfer
    b.u16(1); // BT.709 matrix
    b.u8(0); // limited range
    b.close(colr);
    let pasp = b.open(b"pasp");
    b.u32(1);
    b.u32(1);
    b.close(pasp);
    b.close(avc1);
    b.close(stsd);
    // stts: run-length coded durations
    let at = b.full(b"stts", 0, 0);
    let count_at = b.0.len();
    b.u32(0);
    let mut runs = 0u32;
    let mut i = 0;
    while i < durs.len() {
        let mut n = 1;
        while i + n < durs.len() && durs[i + n] == durs[i] {
            n += 1;
        }
        b.u32(n as u32);
        b.u32(durs[i]);
        runs += 1;
        i += n;
    }
    b.0[count_at..count_at + 4].copy_from_slice(&runs.to_be_bytes());
    b.close(at);
    // stss: which samples are keyframes
    let keys: Vec<u32> = samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32 + 1).collect();
    let at = b.full(b"stss", 0, 0);
    b.u32(keys.len() as u32);
    for k in keys {
        b.u32(k);
    }
    b.close(at);
    // stsc: CHUNK samples per chunk, the last one possibly fewer
    let at = b.full(b"stsc", 0, 0);
    let rest = samples.len() % CHUNK;
    let full = samples.len() / CHUNK;
    let mut entries = Vec::new();
    if full > 0 {
        entries.push((1u32, CHUNK as u32));
    }
    if rest > 0 {
        entries.push((full as u32 + 1, rest as u32));
    }
    b.u32(entries.len() as u32);
    for (first, n) in entries {
        b.u32(first);
        b.u32(n);
        b.u32(1);
    }
    b.close(at);
    let at = b.full(b"stsz", 0, 0);
    b.u32(0);
    b.u32(samples.len() as u32);
    for s in samples {
        b.u32(s.size);
    }
    b.close(at);
    let at = b.full(if co64 { b"co64" } else { b"stco" }, 0, 0);
    b.u32(offsets.len() as u32);
    for o in offsets {
        if co64 {
            b.u64(o);
        } else {
            b.u32(o as u32);
        }
    }
    b.close(at);
    b.close(stbl);
    b.close(minf);
    b.close(mdia);
    b.close(trak);
    b.close(moov);
    b.0
}

/// Playing time of `samples`, in seconds.
pub fn duration_secs(samples: &[Sample], fps: u32) -> f64 {
    match (samples.first(), samples.last()) {
        (Some(a), Some(z)) => (z.slot - a.slot + 1) as f64 / fps.max(1) as f64,
        _ => 0.0,
    }
}

/// Writes a complete file with the index in front. `data(i, buf)` replaces
/// `buf` with sample `i`'s bytes (exactly `samples[i].size` of them).
/// Slots are counted from the first sample. Returns the playing time.
pub fn write_fast_start(f: File, p: &Params, samples: &[Sample], mut data: impl FnMut(usize, &mut Vec<u8>) -> io::Result<()>) -> io::Result<f64> {
    let first = samples.first().map_or(0, |s| s.slot);
    let rel: Vec<Sample> = samples.iter().map(|s| Sample { slot: s.slot - first, ..*s }).collect();
    let head = ftyp();
    let payload: u64 = rel.iter().map(|s| s.size as u64).sum();
    // the index's size doesn't depend on where the data lands, only on whether
    // offsets need 64 bits: measure it, then build it with the real offsets
    let wide = head.len() as u64 + moov(p, &rel, 0, false).len() as u64 + 16 + payload > u32::MAX as u64;
    let size = moov(p, &rel, 0, wide).len() as u64;
    let index = moov(p, &rel, head.len() as u64 + size + 16, wide);
    let mut w = BufWriter::with_capacity(1 << 20, f);
    w.write_all(&head)?;
    w.write_all(&index)?;
    w.write_all(&1u32.to_be_bytes())?;
    w.write_all(b"mdat")?;
    w.write_all(&(16 + payload).to_be_bytes())?;
    let mut buf = Vec::new();
    for (i, s) in rel.iter().enumerate() {
        data(i, &mut buf)?;
        if buf.len() != s.size as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "sample size changed"));
        }
        w.write_all(&buf)?;
    }
    w.flush()?;
    Ok(duration_secs(&rel, p.fps))
}

/// A file written as frames arrive; the index goes at the end.
pub struct Writer {
    w: BufWriter<File>,
    p: Params,
    samples: Vec<Sample>,
    first: Option<u64>,
    mdat: u64,
    pos: u64,
}

impl Writer {
    pub fn new(f: File, p: Params) -> io::Result<Writer> {
        let mut w = BufWriter::with_capacity(4 << 20, f);
        let head = ftyp();
        w.write_all(&head)?;
        let mdat = head.len() as u64;
        // 64-bit size, filled in at the end (recordings can pass 4 GB)
        w.write_all(&1u32.to_be_bytes())?;
        w.write_all(b"mdat")?;
        w.write_all(&0u64.to_be_bytes())?;
        Ok(Writer { w, p, samples: Vec::new(), first: None, mdat, pos: mdat + 16 })
    }

    /// Adds one frame (already in MP4 form). The first one must be a keyframe.
    pub fn add(&mut self, data: &[u8], slot: u64, key: bool) -> io::Result<()> {
        let first = *self.first.get_or_insert(slot);
        let slot = slot.saturating_sub(first);
        if self.samples.last().is_some_and(|s| slot <= s.slot) {
            return Ok(()); // never goes backwards (it can't, but a broken file would be worse)
        }
        self.w.write_all(data)?;
        self.samples.push(Sample { size: data.len() as u32, slot, key });
        self.pos += data.len() as u64;
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Writes the index and closes the file. Returns the playing time.
    pub fn finish(mut self) -> io::Result<f64> {
        let index = moov(&self.p, &self.samples, self.mdat + 16, self.pos > u32::MAX as u64);
        self.w.write_all(&index)?;
        let mut f = self.w.into_inner().map_err(|e| e.into_error())?;
        f.seek(SeekFrom::Start(self.mdat + 8))?;
        f.write_all(&(self.pos - self.mdat).to_be_bytes())?;
        f.flush()?;
        Ok(duration_secs(&self.samples, self.p.fps))
    }
}
