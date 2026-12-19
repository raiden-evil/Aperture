//! H.264 encoding with a Media Foundation transform, driven directly.
//!
//! One encoder runs for the whole life of a recording or replay buffer (it
//! is never restarted every few seconds). It is the hardware encoder of the
//! graphics card that captures the screen; on laptops with two GPUs that is
//! the one driving the display, so frames never cross between GPUs. Without
//! one, Windows' software encoder takes over. Frames arrive from the capture
//! engine as GPU surfaces; coded frames (packets) go to a sink, an MP4 file
//! or the replay buffer. All of it happens on the encoder's own thread, so a
//! slow or busy encoder can never hold up screen capture.
use super::media::{log, slot_of, ts, SendBox, ST_ENC_ERR};
use super::mp4;
use super::sink::SinkMsg;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU8, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;

/// A coded frame: Annex B H.264 for one frame slot.
pub struct Packet {
    pub data: Vec<u8>,
    pub slot: u64,
    pub key: bool,
}

#[derive(Clone, Copy)]
pub struct Cfg {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub bitrate: u32,
    /// keyframe spacing the encoder falls back to when it can't be told when
    pub key_secs: u32,
}

/// The capture side's GPU, which the encoder shares.
#[derive(Clone)]
pub struct Dev {
    pub dev: ID3D11Device,
    pub mgr: IMFDXGIDeviceManager,
    /// the adapter's id and PCI vendor id (pick its hardware encoder)
    pub luid: LUID,
    pub vendor: u32,
}

enum In {
    /// a frame (its surface stays the encoder's until the sample is released)
    Frame(SendBox<IMFSample>, u64, bool),
    /// an event from an asynchronous (hardware) encoder
    Event(u32),
    Stop,
}

const RUNNING: u8 = 1;
const FAILED: u8 = 2;

/// How an encoder is doing, for the capture engine.
#[derive(Default)]
pub struct Status {
    state: AtomicU8,
    msg: Mutex<String>,
    name: Mutex<String>,
}

pub enum State {
    Starting,
    Running,
    Failed(String),
}

impl Status {
    pub fn get(&self) -> State {
        match self.state.load(SeqCst) {
            RUNNING => State::Running,
            FAILED => State::Failed(self.msg.lock().map(|m| m.clone()).unwrap_or_default()),
            _ => State::Starting,
        }
    }
    pub fn name(&self) -> String {
        self.name.lock().map(|n| n.clone()).unwrap_or_default()
    }
    fn fail(&self, m: String) {
        if let Ok(mut g) = self.msg.lock() {
            *g = m;
        }
        self.state.store(FAILED, SeqCst);
    }
}

/// Handle to a running encoder. Dropping it finishes the stream: frames
/// already handed over are still encoded and delivered.
pub struct Encoder {
    tx: Sender<In>,
    pub status: Arc<Status>,
}

impl Encoder {
    pub fn start(cfg: Cfg, dev: &Dev, sink: Sender<SinkMsg>) -> Encoder {
        let (tx, rx) = channel();
        let status = Arc::new(Status::default());
        let (st, me, dev) = (status.clone(), tx.clone(), SendBox(dev.clone()));
        std::thread::spawn(move || {
            let dev = dev;
            unsafe { run(cfg, &dev.0, rx, me, sink, &st) }
        });
        Encoder { tx, status }
    }

    /// Hands a frame over; `key` asks for a keyframe. False if the encoder is gone.
    pub fn send(&self, s: IMFSample, slot: u64, key: bool) -> bool {
        self.tx.send(In::Frame(SendBox(s), slot, key)).is_ok()
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.tx.send(In::Stop);
    }
}

unsafe fn run(cfg: Cfg, dev: &Dev, rx: Receiver<In>, me: Sender<In>, sink: Sender<SinkMsg>, st: &Status) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let _ = windows::Win32::System::Threading::SetThreadPriority(windows::Win32::System::Threading::GetCurrentThread(), windows::Win32::System::Threading::THREAD_PRIORITY_ABOVE_NORMAL);
    let t = std::time::Instant::now();
    let mut m = match Mft::open(cfg, dev) {
        Ok(m) => m,
        Err(e) => {
            log(format!("encoder {}x{} {} fps: couldn't start: {e}", cfg.w, cfg.h, cfg.fps));
            ST_ENC_ERR.fetch_add(1, SeqCst);
            st.fail(e);
            return; // queued frames are dropped with `rx`, which frees their surfaces
        }
    };
    log(format!("encoder {}x{} {} fps {:.1} Mbit/s: {} ({} ms)", cfg.w, cfg.h, cfg.fps, cfg.bitrate as f64 / 1e6, m.name, t.elapsed().as_millis()));
    if let Ok(mut n) = st.name.lock() {
        *n = m.name.clone();
    }
    st.state.store(RUNNING, SeqCst);
    if let Some(g) = &m.events {
        // events come from a blocking call; forward them into this thread's queue
        let g = SendBox(g.clone());
        std::thread::spawn(move || {
            let g = g;
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            while let Ok(ev) = unsafe { g.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) } {
                let t = unsafe { ev.GetType() }.unwrap_or(0);
                if me.send(In::Event(t)).is_err() {
                    break;
                }
            }
        });
    } else {
        drop(me);
    }
    if let Err(e) = m.pump(&rx, &sink) {
        log(format!("encoder {}: {e}", m.name));
        ST_ENC_ERR.fetch_add(1, SeqCst);
        st.fail(e);
    }
    m.close();
}

struct Mft {
    mft: IMFTransform,
    activate: Option<IMFActivate>,
    events: Option<IMFMediaEventGenerator>,
    codec: Option<ICodecAPI>,
    name: String,
    cfg: Cfg,
    in_id: u32,
    out_id: u32,
    /// the encoder hands out its own output samples
    provides: bool,
    out_size: u32,
    /// can be told to make the next frame a keyframe
    force_key: bool,
    /// software encoder: frames are copied out of GPU memory first
    readback: Option<Readback>,
}

struct Readback {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mt: ID3D11Multithread,
    staging: Option<ID3D11Texture2D>,
}

/// The hardware H.264 encoders of the graphics adapter `luid` (vendor `vendor`).
unsafe fn hardware(luid: LUID, vendor: u32) -> Vec<(IMFActivate, String)> {
    let inp = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
    let out = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    // Windows 10 1703+ can list just this adapter's encoders: quicker, and it
    // leaves a sleeping second GPU (gaming laptops) asleep
    type Enum2 = unsafe extern "system" fn(GUID, u32, *const MFT_REGISTER_TYPE_INFO, *const MFT_REGISTER_TYPE_INFO, *mut core::ffi::c_void, *mut *mut Option<IMFActivate>, *mut u32) -> windows::core::HRESULT;
    let enum2 = {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let m = GetModuleHandleW(windows::core::w!("mfplat.dll").as_ptr());
        if m.is_null() { None } else { GetProcAddress(m, c"MFTEnum2".as_ptr() as *const u8).map(|f| std::mem::transmute::<_, Enum2>(f)) }
    };
    let mut listed = false;
    if let Some(f) = enum2 {
        let mut attrs = None;
        if MFCreateAttributes(&mut attrs, 1).is_ok() {
            if let Some(a) = attrs {
                let bytes = std::slice::from_raw_parts(&luid as *const LUID as *const u8, size_of::<LUID>());
                if a.SetBlob(&MFT_ENUM_ADAPTER_LUID, bytes).is_ok() {
                    listed = f(MFT_CATEGORY_VIDEO_ENCODER, flags.0 as u32, &inp, &out, a.as_raw(), &mut arr, &mut n).is_ok() && !arr.is_null();
                }
            }
        }
    }
    if !listed && (MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags, Some(&inp as *const _), Some(&out as *const _), &mut arr, &mut n).is_err() || arr.is_null()) {
        return Vec::new();
    }
    let want = format!("VEN_{vendor:04X}");
    let (mut mine, mut unknown) = (Vec::new(), Vec::new());
    for i in 0..n as usize {
        let Some(a) = std::ptr::read(arr.add(i)) else { continue };
        let vid = string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
        let name = string(&a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "hardware encoder".into());
        match vid {
            Some(v) if v.eq_ignore_ascii_case(&want) => mine.push((a, name)),
            // another GPU's encoder can't read this GPU's surfaces
            Some(_) => {}
            None => unknown.push((a, name)),
        }
    }
    CoTaskMemFree(Some(arr as *const _));
    mine.extend(unknown);
    mine
}

unsafe fn string(a: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p = PWSTR::null();
    let mut n = 0u32;
    a.GetAllocatedString(key, &mut p, &mut n).ok()?;
    if p.is_null() {
        return None;
    }
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

fn variant(v: u32) -> VARIANT {
    VARIANT::from(v)
}

unsafe fn tag_color(t: &IMFMediaType) {
    let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
    let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
    let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
    let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
}

unsafe fn video_type(sub: &GUID, c: &Cfg) -> windows::core::Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, sub)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, ((c.w as u64) << 32) | c.h as u64)?;
    t.SetUINT64(&MF_MT_FRAME_RATE, ((c.fps as u64) << 32) | 1)?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    tag_color(&t);
    Ok(t)
}

impl Mft {
    unsafe fn open(cfg: Cfg, dev: &Dev) -> Result<Mft, String> {
        let mut why = Vec::new();
        for (a, name) in hardware(dev.luid, dev.vendor) {
            match a.ActivateObject::<IMFTransform>() {
                Ok(t) => match Mft::setup(t, Some(a.clone()), name.clone(), cfg, dev, true) {
                    Ok(m) => return Ok(m),
                    Err(e) => why.push(format!("{name}: {e}")),
                },
                Err(e) => why.push(format!("{name}: {}", e.message())),
            }
            let _ = a.ShutdownObject();
        }
        match CoCreateInstance::<_, IMFTransform>(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) {
            Ok(t) => match Mft::setup(t, None, "Windows software encoder".into(), cfg, dev, false) {
                Ok(m) => return Ok(m),
                Err(e) => why.push(format!("software encoder: {e}")),
            },
            Err(e) => why.push(format!("software encoder: {}", e.message())),
        }
        Err(if why.is_empty() { "No H.264 encoder found".into() } else { why.join("; ") })
    }

    unsafe fn setup(mft: IMFTransform, activate: Option<IMFActivate>, name: String, cfg: Cfg, dev: &Dev, hw: bool) -> Result<Mft, String> {
        let e = |what: &str, err: windows::core::Error| format!("{what} ({})", err.message());
        let attrs = mft.GetAttributes().ok();
        let is_async = attrs.as_ref().and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok()).unwrap_or(0) != 0;
        if is_async {
            attrs.as_ref().ok_or("no attributes")?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|x| e("unlock", x))?;
        }
        if hw {
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, dev.mgr.as_raw() as usize).map_err(|x| e("doesn't take this GPU's frames", x))?;
        }
        let (mut i, mut o) = ([0u32], [0u32]);
        let (in_id, out_id) = if mft.GetStreamIDs(&mut i, &mut o).is_ok() { (i[0], o[0]) } else { (0, 0) };
        let codec = mft.cast::<ICodecAPI>().ok();
        // (S_FALSE means "not supported", which the wrapper would report as success)
        let force_key = codec.as_ref().is_some_and(|c| (Interface::vtable(c).IsSupported)(Interface::as_raw(c), &CODECAPI_AVEncVideoForceKeyFrame) == windows::Win32::Foundation::S_OK);
        // keyframes are requested on a timer (that also covers a still screen,
        // where few frames are sent); the encoder's own spacing is the backstop
        let gop = cfg.fps * cfg.key_secs;
        let props = || {
            let Some(c) = &codec else { return };
            let set = |k: &GUID, v: VARIANT| c.SetValue(k, &v).is_ok();
            // variable bitrate: a still screen costs next to nothing while motion
            // may use up to twice the average
            if !set(&CODECAPI_AVEncCommonRateControlMode, variant(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32)) {
                set(&CODECAPI_AVEncCommonRateControlMode, variant(eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32));
            }
            set(&CODECAPI_AVEncCommonMeanBitRate, variant(cfg.bitrate));
            set(&CODECAPI_AVEncCommonMaxBitRate, variant(cfg.bitrate.saturating_mul(2)));
            set(&CODECAPI_AVEncMPVGOPSize, variant(gop.max(1)));
            // no B-frames: frames come out in order and right away
            set(&CODECAPI_AVEncMPVDefaultBPictureCount, variant(0));
            set(&CODECAPI_AVEncH264CABACEnable, VARIANT::from(true));
        };
        props();
        // High profile (CABAC, 8x8 transforms) compresses screen content much
        // better than the Baseline some encoders default to
        let mut set_out = Err("no output type".to_string());
        for profile in [Some(eAVEncH264VProfile_High), Some(eAVEncH264VProfile_Main), None] {
            let t = video_type(&MFVideoFormat_H264, &cfg).map_err(|x| e("output type", x))?;
            let _ = t.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate);
            if let Some(p) = profile {
                let _ = t.SetUINT32(&MF_MT_MPEG2_PROFILE, p.0 as u32);
            }
            match mft.SetOutputType(out_id, &t, 0) {
                Ok(()) => {
                    set_out = Ok(());
                    break;
                }
                Err(x) => set_out = Err(e("refuses H.264 output", x)),
            }
        }
        set_out?;
        let t = video_type(&MFVideoFormat_NV12, &cfg).map_err(|x| e("input type", x))?;
        if !hw {
            let _ = t.SetUINT32(&MF_MT_DEFAULT_STRIDE, cfg.w);
        }
        if mft.SetInputType(in_id, &t, 0).is_err() {
            // take the encoder's own NV12 type, with our size and rate
            let mut ok = false;
            for k in 0..64 {
                let Ok(t) = mft.GetInputAvailableType(in_id, k) else { break };
                if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                let _ = t.SetUINT64(&MF_MT_FRAME_SIZE, ((cfg.w as u64) << 32) | cfg.h as u64);
                let _ = t.SetUINT64(&MF_MT_FRAME_RATE, ((cfg.fps as u64) << 32) | 1);
                if mft.SetInputType(in_id, &t, 0).is_ok() {
                    ok = true;
                    break;
                }
            }
            if !ok {
                return Err(format!("doesn't take {}x{} NV12 frames", cfg.w, cfg.h));
            }
        }
        // some encoders only take settings once both types are set
        props();
        let info = mft.GetOutputStreamInfo(out_id).map_err(|x| e("stream info", x))?;
        let provides = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
        let out_size = if info.cbSize > 0 { info.cbSize } else { cfg.w * cfg.h * 3 / 2 + 4096 };
        let readback = if hw {
            None
        } else {
            let ctx = dev.dev.GetImmediateContext().map_err(|x| e("GPU context", x))?;
            let mt = dev.dev.cast::<ID3D11Multithread>().map_err(|x| e("GPU lock", x))?;
            Some(Readback { dev: dev.dev.clone(), ctx, mt, staging: None })
        };
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|x| e("begin", x))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|x| e("start", x))?;
        let events = if is_async { Some(mft.cast::<IMFMediaEventGenerator>().map_err(|x| e("events", x))?) } else { None };
        Ok(Mft { mft, activate, events, codec, name, cfg, in_id, out_id, provides, out_size, force_key, readback })
    }

    /// Feeds frames and collects packets until stopped (and drained) or broken.
    unsafe fn pump(&mut self, rx: &Receiver<In>, sink: &Sender<SinkMsg>) -> Result<(), String> {
        let mut queue: VecDeque<(IMFSample, u64, bool)> = VecDeque::new();
        // inputs an asynchronous encoder has asked for
        let mut need = 0usize;
        let mut stopping = false;
        let mut draining = false;
        loop {
            let msg = if stopping {
                // a stuck encoder mustn't hang the end of a recording
                match rx.recv_timeout(Duration::from_secs(4)) {
                    Ok(m) => m,
                    Err(RecvTimeoutError::Timeout) => return Err("the encoder stopped responding".into()),
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                }
            } else {
                rx.recv().unwrap_or(In::Stop)
            };
            match msg {
                In::Frame(SendBox(s), slot, key) => queue.push_back((s, slot, key)),
                In::Stop => stopping = true,
                In::Event(t) => {
                    if t == METransformNeedInput.0 as u32 {
                        need += 1;
                    } else if t == METransformHaveOutput.0 as u32 {
                        self.output(sink)?;
                    } else if t == METransformDrainComplete.0 as u32 {
                        if draining {
                            return Ok(());
                        }
                    } else if t == MEError.0 as u32 {
                        return Err("the encoder reported an error".into());
                    }
                }
            }
            if self.events.is_some() {
                while need > 0 {
                    let Some(f) = queue.pop_front() else { break };
                    let s = self.prepare(f)?;
                    self.mft.ProcessInput(self.in_id, &s, 0).map_err(|x| format!("encoding failed ({})", x.message()))?;
                    need -= 1;
                }
                if stopping && queue.is_empty() && !draining {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).map_err(|x| x.message())?;
                    draining = true;
                }
            } else {
                while let Some(f) = queue.pop_front() {
                    let s = self.prepare(f)?;
                    let mut tries = 0;
                    loop {
                        match self.mft.ProcessInput(self.in_id, &s, 0) {
                            Ok(()) => break,
                            // output waiting first
                            Err(x) if x.code() == MF_E_NOTACCEPTING && tries < 64 => {
                                tries += 1;
                                self.output(sink)?;
                            }
                            Err(x) => return Err(format!("encoding failed ({})", x.message())),
                        }
                    }
                    while self.output(sink)? {}
                }
                if stopping {
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                    let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
                    while self.output(sink)? {}
                    return Ok(());
                }
            }
        }
    }

    /// Timestamps a frame (and copies it to system memory for the software encoder).
    unsafe fn prepare(&mut self, (s, slot, key): (IMFSample, u64, bool)) -> Result<IMFSample, String> {
        let fps = self.cfg.fps;
        let s = match &mut self.readback {
            Some(rb) => rb.copy(&s, self.cfg.w, self.cfg.h).map_err(|x| format!("couldn't read the frame back ({})", x.message()))?,
            None => s,
        };
        let _ = s.SetSampleTime(ts(slot, fps));
        let _ = s.SetSampleDuration(ts(slot + 1, fps) - ts(slot, fps));
        if key && self.force_key {
            if let Some(c) = &self.codec {
                let _ = c.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant(1));
            }
        }
        Ok(s)
    }

    /// Collects one packet. False when the encoder has nothing ready.
    unsafe fn output(&mut self, sink: &Sender<SinkMsg>) -> Result<bool, String> {
        for _ in 0..4 {
            let sample = if self.provides {
                None
            } else {
                let s = MFCreateSample().map_err(|x| x.message())?;
                let b = MFCreateMemoryBuffer(self.out_size).map_err(|x| x.message())?;
                s.AddBuffer(&b).map_err(|x| x.message())?;
                Some(s)
            };
            let mut buf = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: self.out_id, pSample: ManuallyDrop::new(sample), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut buf, &mut status);
            let sample = ManuallyDrop::take(&mut buf[0].pSample);
            drop(ManuallyDrop::take(&mut buf[0].pEvents));
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        if let Some(p) = packet(&s, self.cfg.fps) {
                            let _ = sink.send(SinkMsg::Packet(p));
                        }
                    }
                    return Ok(true);
                }
                Err(x) if x.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                Err(x) if x.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // the encoder updated its output format (e.g. with the
                    // sequence header): take it and ask again
                    let t = self.mft.GetOutputAvailableType(self.out_id, 0).map_err(|x| x.message())?;
                    self.mft.SetOutputType(self.out_id, &t, 0).map_err(|x| x.message())?;
                    if let Ok(info) = self.mft.GetOutputStreamInfo(self.out_id) {
                        self.provides = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32 != 0;
                        if info.cbSize > 0 {
                            self.out_size = info.cbSize;
                        }
                    }
                    // an asynchronous encoder says when the output is ready
                    // again; asking before that is an error
                    if self.events.is_some() {
                        return Ok(false);
                    }
                }
                Err(x) => return Err(format!("encoder output failed ({})", x.message())),
            }
        }
        Ok(false)
    }

    unsafe fn close(&mut self) {
        let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        // ends the event thread's wait too
        if let Ok(s) = self.mft.cast::<IMFShutdown>() {
            let _ = s.Shutdown();
        }
        if let Some(a) = &self.activate {
            let _ = a.ShutdownObject();
        }
    }
}

unsafe fn packet(s: &IMFSample, fps: u32) -> Option<Packet> {
    let b = s.ConvertToContiguousBuffer().ok()?;
    let mut p = std::ptr::null_mut();
    let mut n = 0u32;
    b.Lock(&mut p, None, Some(&mut n)).ok()?;
    let data = std::slice::from_raw_parts(p, n as usize).to_vec();
    let _ = b.Unlock();
    if data.is_empty() {
        return None;
    }
    let t = s.GetSampleTime().unwrap_or(0);
    let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 || mp4::is_idr(&data);
    Some(Packet { data, slot: slot_of(t, fps), key })
}

impl Readback {
    /// Copies an NV12 GPU frame into a system-memory sample. Waits for the GPU
    /// without holding the device lock, so capture keeps running meanwhile.
    unsafe fn copy(&mut self, s: &IMFSample, w: u32, h: u32) -> windows::core::Result<IMFSample> {
        let buf = s.GetBufferByIndex(0)?;
        let db: IMFDXGIBuffer = buf.cast()?;
        let mut p = std::ptr::null_mut();
        db.GetResource(&ID3D11Texture2D::IID, &mut p)?;
        let tex = ID3D11Texture2D::from_raw(p);
        let sub = db.GetSubresourceIndex().unwrap_or(0);
        if self.staging.is_none() {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            self.dev.CreateTexture2D(&d, None, Some(&mut t))?;
            self.staging = t;
        }
        let st = self.staging.as_ref().unwrap();
        self.mt.Enter();
        self.ctx.CopySubresourceRegion(st, 0, 0, 0, 0, &tex, sub, None);
        self.mt.Leave();
        let out = MFCreateMemoryBuffer(w * h * 3 / 2)?;
        loop {
            self.mt.Enter();
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            match self.ctx.Map(st, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)) {
                Ok(()) => {
                    let mut dst = std::ptr::null_mut();
                    let r = out.Lock(&mut dst, None, None);
                    if r.is_ok() {
                        let pitch = m.RowPitch as usize;
                        let src = m.pData as *const u8;
                        // luma rows, then the interleaved chroma rows (which follow the luma plane)
                        for y in 0..h as usize {
                            std::ptr::copy_nonoverlapping(src.add(y * pitch), dst.add(y * w as usize), w as usize);
                        }
                        for y in 0..(h / 2) as usize {
                            std::ptr::copy_nonoverlapping(src.add((h as usize + y) * pitch), dst.add((h as usize + y) * w as usize), w as usize);
                        }
                        let _ = out.Unlock();
                    }
                    self.ctx.Unmap(st, 0);
                    self.mt.Leave();
                    r?;
                    break;
                }
                Err(x) if x.code() == DXGI_ERROR_WAS_STILL_DRAWING => {
                    self.mt.Leave();
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(x) => {
                    self.mt.Leave();
                    return Err(x);
                }
            }
        }
        out.SetCurrentLength(w * h * 3 / 2)?;
        let ns = MFCreateSample()?;
        ns.AddBuffer(&out)?;
        Ok(ns)
    }
}


/// Lists the encoders once: the first listing in a process takes a second or
/// two, later ones are instant, so a first recording starts at once.
pub unsafe fn warm_up(luid: LUID, vendor: u32) {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    drop(hardware(luid, vendor));
}
