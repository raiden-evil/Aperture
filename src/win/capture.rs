//! The video engine, one per monitor being recorded. It copies the screen
//! with Desktop Duplication, draws every output frame on the GPU (scaling, HDR
//! tone mapping, the mouse pointer, conversion to the encoder's NV12) and hands
//! the frames to the encoders: one per recording, one for the replay buffer.
//!
//! What keeps it smooth:
//!  * frames are timed by a high-resolution timer and stamped with the moment
//!    they were captured: a busy GPU or encoder can delay a frame, never move it
//!  * the CPU never waits for the GPU: a frame goes to its encoder once the GPU
//!    has finished drawing it, which is checked rather than waited for
//!  * nothing on this thread touches files, the UI or encoder start-up
//! What keeps it working:
//!  * lost screen access (UAC prompts, the lock screen, full-screen games,
//!    display changes), a lost GPU (driver updates, sleep) and failing encoders
//!    are recovered from as often as they happen; meanwhile the video keeps its
//!    timing (it shows the last picture)
use super::encoder::{self, Encoder, State};
use super::media::{self, notify, MediaEvent, Out, ST_BUSY, ST_ERR, ST_FRAMES, ST_LATE, ST_SLOW};
use super::sink::{self, SinkMsg};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{s, w, Interface, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::*;

// ---------------------------------------------------------------- commands

pub enum Cmd {
    Record { id: u64, rect: RECT, path: PathBuf, fps: u32, res: u32 },
    Stop { id: u64 },
    Replay { secs: u32, fps: u32, res: u32, dir: PathBuf, reply: Sender<Result<(), String>> },
    StopReplay,
    SaveClip { path: PathBuf },
    StopAll,
}

struct Handle {
    tx: Sender<Cmd>,
    /// the monitor's device name ("\\.\DISPLAY1"); empty = the main monitor
    name: String,
    id: u64,
    join: JoinHandle<()>,
    replay: bool,
}

static ENGINES: Mutex<Vec<Handle>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, SeqCst) as u64
}

fn engines() -> std::sync::MutexGuard<'static, Vec<Handle>> {
    ENGINES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sends a command to monitor `name`'s engine, starting one if there is none.
pub fn send(name: &str, mut cmd: Cmd) {
    let mut g = engines();
    g.retain(|e| !e.join.is_finished());
    let replay = matches!(cmd, Cmd::Replay { .. });
    if replay {
        // the replay buffer follows the main monitor: stop it anywhere else
        for e in g.iter_mut().filter(|e| e.replay && e.name != name) {
            let _ = e.tx.send(Cmd::StopReplay);
            e.replay = false;
        }
    }
    if let Some(e) = g.iter_mut().find(|e| e.name == name) {
        match e.tx.send(cmd) {
            Ok(()) => {
                e.replay |= replay;
                return;
            }
            Err(std::sync::mpsc::SendError(c)) => cmd = c,
        }
    }
    g.retain(|e| e.name != name);
    let (tx, rx) = channel();
    let _ = tx.send(cmd);
    let id = next_id();
    let n = name.to_string();
    let Ok(join) = std::thread::Builder::new().name("Aperture capture".into()).spawn(move || run(id, n, rx)) else {
        notify(MediaEvent::Error("Couldn't start video capture".into()));
        return;
    };
    g.push(Handle { tx, name: name.to_string(), id, join, replay });
}

/// Sends a command to every engine.
pub fn send_all(cmd: impl Fn() -> Cmd) {
    for e in engines().iter() {
        let _ = e.tx.send(cmd());
    }
}

pub fn stop_replay() {
    for e in engines().iter_mut().filter(|e| e.replay) {
        let _ = e.tx.send(Cmd::StopReplay);
        e.replay = false;
    }
}

/// Asks the replay buffer for a clip. False when there's no replay buffer.
pub fn save_clip(path: PathBuf) -> bool {
    engines().iter().filter(|e| e.replay && !e.join.is_finished()).any(|e| e.tx.send(Cmd::SaveClip { path: path.clone() }).is_ok())
}

/// True while any engine is still running.
pub fn running() -> bool {
    engines().iter().any(|e| !e.join.is_finished())
}

/// An engine about to exit takes itself off the list first (under the lock,
/// so no command can slip in afterwards) and hands back what arrived meanwhile.
fn retire(id: u64, rx: &Receiver<Cmd>) -> Vec<Cmd> {
    engines().retain(|e| e.id != id);
    rx.try_iter().collect()
}

fn run(id: u64, name: String, rx: Receiver<Cmd>) {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let boost = Boost::new();
    let mut e = Engine::new(name.clone());
    let left = unsafe { e.run(id, &rx, &boost) };
    drop(e);
    drop(boost);
    // (forwarded to a fresh engine)
    for c in left {
        match c {
            Cmd::Record { .. } | Cmd::Replay { .. } | Cmd::SaveClip { .. } => send(&name, c),
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- thread set-up

/// Scheduling help for the capture thread while it runs: higher priority, the
/// multimedia class scheduler, a precise timer, and no power throttling (a
/// tray app counts as "background" and Windows would otherwise slow it down).
struct Boost {
    timer: HANDLE,
    coarse: bool,
    mmcss: Option<HANDLE>,
}

static THROTTLE_OFF: AtomicUsize = AtomicUsize::new(0);

unsafe fn throttling(on: bool) {
    let mask = PROCESS_POWER_THROTTLING_EXECUTION_SPEED | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    let st = PROCESS_POWER_THROTTLING_STATE { Version: 1, ControlMask: if on { 0 } else { mask }, StateMask: 0 };
    let _ = SetProcessInformation(GetCurrentProcess(), ProcessPowerThrottling, &st as *const _ as *const _, size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32);
}

impl Boost {
    fn new() -> Boost {
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            let mut idx = 0u32;
            let mmcss = AvSetMmThreadCharacteristicsW(w!("Capture"), &mut idx).ok();
            if THROTTLE_OFF.fetch_add(1, SeqCst) == 0 {
                throttling(false);
            }
            let (timer, coarse) = match CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0) {
                Ok(t) => (t, false),
                // (Windows 10 before 1803)
                Err(_) => {
                    windows::Win32::Media::timeBeginPeriod(1);
                    (CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0).unwrap_or_default(), true)
                }
            };
            Boost { timer, coarse, mmcss }
        }
    }

    /// Sleeps until `t` (to within about half a millisecond).
    fn wait_until(&self, t: Instant) {
        let left = t.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        unsafe {
            let due = -((left.as_nanos() / 100) as i64).max(1);
            if self.timer.is_invalid() || SetWaitableTimer(self.timer, &due, 0, None, None, false).is_err() {
                std::thread::sleep(left);
                return;
            }
            WaitForSingleObject(self.timer, left.as_millis() as u32 + 50);
        }
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        unsafe {
            if !self.timer.is_invalid() {
                let _ = CloseHandle(self.timer);
            }
            if self.coarse {
                windows::Win32::Media::timeEndPeriod(1);
            }
            if let Some(h) = self.mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
            if THROTTLE_OFF.fetch_sub(1, SeqCst) == 1 {
                throttling(true);
            }
        }
    }
}

// ---------------------------------------------------------------- GPU

const SHADER: &str = r#"
Texture2D<float4> src : register(t0);
// mouse pointer: rows [0, h) are drawn over the picture (premultiplied alpha),
// rows [h, 2h) are XORed onto it where their alpha is set
Texture2D<float4> cur : register(t1);
cbuffer C : register(b0) {
    float2 src_off;  // top-left of the captured area in the desktop image
    float2 k;        // desktop pixels per output pixel
    float2 dst_off;  // where the picture sits in the output (letterboxing)
    float2 dst_size;
    float2 cur_tl;   // pointer's top-left in the desktop image
    float2 cur_size; // 0 = no pointer
    float hdr;       // the desktop image is linear scRGB
    float scale;     // 80 / SDR white (nits)
    float lw;        // display peak relative to SDR white
    float pad0;
    float2 src_size;
    float2 pad1;
};
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
float3 enc(float3 c) {
    c = saturate(c);
    float3 lo = c * 12.92;
    float3 hi = 1.055 * pow(c, 1.0 / 2.4) - 0.055;
    return lerp(hi, lo, step(c, 0.0031308));
}
float pq(float nits) {
    float y = pow(max(nits / 10000.0, 0), 0.1593017578125);
    return pow((0.8359375 + 18.8515625 * y) / (1 + 18.6875 * y), 78.84375);
}
float pq_inv(float e) {
    float p = pow(saturate(e), 1.0 / 78.84375);
    return pow(max(p - 0.8359375, 0) / (18.8515625 - 18.6875 * p), 1.0 / 0.1593017578125) * 10000.0;
}
// BT.2390 roll-off on max(R,G,B): the display's peak maps to SDR white; the
// same curve as screenshots
float3 tonemap(float3 c) {
    float3 l = max(c * scale, 0);
    float m = min(max(max(l.r, l.g), l.b), lw);
    if (m > 0 && lw > 1.0) {
        float sdr = 80.0 / scale;
        float pw = pq(lw * sdr);
        float e1 = pq(m * sdr) / pw;
        float ml = pq(sdr) / pw;
        float ks = max(1.5 * ml - 0.5, 0);
        float e2 = e1;
        if (e1 >= ks) {
            float t = (e1 - ks) / (1 - ks);
            float t2 = t * t, t3 = t2 * t;
            e2 = (2 * t3 - 3 * t2 + 1) * ks + (t3 - 2 * t2 + t) * (1 - ks) + (-2 * t3 + 3 * t2) * ml;
        }
        float outm = pq_inv(e2 * pw) / sdr;
        l *= outm / max(max(max(l.r, l.g), l.b), 1e-6);
    }
    return enc(l);
}
float3 pointer(float3 c, float2 sp) {
    float2 d = sp - cur_tl;
    if (d.x < 0 || d.y < 0 || d.x >= cur_size.x || d.y >= cur_size.y) return c;
    int2 q = int2(d);
    float4 b = cur.Load(int3(q, 0));
    c = c * (1 - b.a) + b.rgb;
    float4 x = cur.Load(int3(q.x, q.y + (int)cur_size.y, 0));
    if (x.a > 0.5) {
        uint3 ci = (uint3)(saturate(c) * 255 + 0.5);
        uint3 xi = (uint3)(saturate(x.rgb) * 255 + 0.5);
        c = (float3)(ci ^ xi) / 255.0;
    }
    return c;
}
float4 ps(float4 p : SV_Position) : SV_Target {
    float2 q = p.xy - dst_off;
    if (q.x < 0 || q.y < 0 || q.x >= dst_size.x || q.y >= dst_size.y) return float4(0, 0, 0, 1);
    // box-average the pixel's footprint when scaling down
    float2 o = src_off + (q - 0.5) * k;
    int nx = clamp((int)ceil(k.x - 0.01), 1, 4);
    int ny = clamp((int)ceil(k.y - 0.01), 1, 4);
    float2 st = k / float2(nx, ny);
    int2 hi = int2(src_size) - 1;
    float3 c = 0;
    [loop] for (int j = 0; j < ny; j++) {
        [loop] for (int i = 0; i < nx; i++) {
            c += src.Load(int3(clamp(int2(o + (float2(i, j) + 0.5) * st), int2(0, 0), hi), 0)).rgb;
        }
    }
    c /= nx * ny;
    if (hdr > 0.5) c = tonemap(c);
    if (cur_size.x > 0 && o.x + k.x > cur_tl.x && o.y + k.y > cur_tl.y && o.x < cur_tl.x + cur_size.x && o.y < cur_tl.y + cur_size.y) {
        float3 a = 0;
        [loop] for (int j2 = 0; j2 < ny; j2++) {
            [loop] for (int i2 = 0; i2 < nx; i2++) {
                a += pointer(c, o + (float2(i2, j2) + 0.5) * st);
            }
        }
        c = a / (nx * ny);
    }
    return float4(c, 1);
}
// RGB -> NV12 (BT.709, limited range), the encoder's own format
float4 psY(float4 p : SV_Position) : SV_Target {
    float3 c = src.Load(int3(int2(p.xy), 0)).rgb;
    return float4(dot(c, float3(0.2126, 0.7152, 0.0722)) * (219.0 / 255.0) + 16.0 / 255.0, 0, 0, 1);
}
float4 psUV(float4 p : SV_Position) : SV_Target {
    int2 q = int2(p.xy) * 2;
    float3 c = (src.Load(int3(q, 0)).rgb + src.Load(int3(q + int2(1, 0), 0)).rgb + src.Load(int3(q + int2(0, 1), 0)).rgb + src.Load(int3(q + int2(1, 1), 0)).rgb) * 0.25;
    float y = dot(c, float3(0.2126, 0.7152, 0.0722));
    return float4((c.b - y) / 1.8556 * (224.0 / 255.0) + 128.0 / 255.0, (c.r - y) / 1.5748 * (224.0 / 255.0) + 128.0 / 255.0, 0, 1);
}
"#;

fn bytecode() -> Result<&'static [Vec<u8>; 4], String> {
    static B: OnceLock<Result<[Vec<u8>; 4], String>> = OnceLock::new();
    B.get_or_init(|| unsafe {
        let one = |entry: PCSTR, target: PCSTR| -> Result<Vec<u8>, String> {
            let mut blob = None;
            let mut errs = None;
            if let Err(e) = D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), PCSTR::null(), None, None, entry, target, 0, 0, &mut blob, Some(&mut errs)) {
                let detail = errs.map(|b| String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize())).into_owned()).unwrap_or_default();
                return Err(format!("shader: {} {detail}", e.message()));
            }
            let b = blob.ok_or("shader: no output")?;
            Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
        };
        Ok([one(s!("vs"), s!("vs_4_0"))?, one(s!("ps"), s!("ps_4_0"))?, one(s!("psY"), s!("ps_4_0"))?, one(s!("psUV"), s!("ps_4_0"))?])
    })
    .as_ref()
    .map_err(|e| e.clone())
}

struct Gpu {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    mt: ID3D11Multithread,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    enc: encoder::Dev,
    luid: LUID,
    /// bumps with every new device, so resources made on an old one are dropped
    epoch: u64,
}

static GPU_GEN: AtomicUsize = AtomicUsize::new(1);

fn err(what: &str, e: windows::core::Error) -> String {
    format!("{what} ({})", e.message())
}

impl Gpu {
    unsafe fn new(o: &Out) -> Result<Gpu, String> {
        let (dev, ctx) = media::device(&o.adapter).map_err(|e| err("No usable graphics device", e))?;
        let mt = dev.cast::<ID3D11Multithread>().map_err(|e| err("GPU", e))?;
        let _ = mt.SetMultithreadProtected(true);
        // our few draws go ahead of a game's frames, so capture stays smooth under load
        if let Ok(d) = dev.cast::<IDXGIDevice>() {
            let _ = d.SetGPUThreadPriority(7);
        }
        let b = bytecode()?;
        let (mut vs, mut ps, mut ps_y, mut ps_uv) = (None, None, None, None);
        dev.CreateVertexShader(&b[0], None, Some(&mut vs)).map_err(|e| err("shader", e))?;
        dev.CreatePixelShader(&b[1], None, Some(&mut ps)).map_err(|e| err("shader", e))?;
        dev.CreatePixelShader(&b[2], None, Some(&mut ps_y)).map_err(|e| err("shader", e))?;
        dev.CreatePixelShader(&b[3], None, Some(&mut ps_uv)).map_err(|e| err("shader", e))?;
        let mut token = 0u32;
        let mut mgr = None;
        MFCreateDXGIDeviceManager(&mut token, &mut mgr).map_err(|e| err("Media Foundation", e))?;
        let mgr = mgr.ok_or("Media Foundation")?;
        mgr.ResetDevice(&dev, token).map_err(|e| err("Media Foundation", e))?;
        Ok(Gpu {
            enc: encoder::Dev { dev: dev.clone(), mgr, luid: o.luid, vendor: o.vendor },
            dev,
            ctx,
            mt,
            vs: vs.unwrap(),
            ps: ps.unwrap(),
            ps_y: ps_y.unwrap(),
            ps_uv: ps_uv.unwrap(),
            luid: o.luid,
            epoch: GPU_GEN.fetch_add(1, SeqCst) as u64,
        })
    }

    fn lost(&self) -> bool {
        unsafe { self.dev.GetDeviceRemovedReason().is_err() }
    }
}

fn tex_desc(w: u32, h: u32, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

fn viewport(w: u32, h: u32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: w as f32, Height: h as f32, MinDepth: 0.0, MaxDepth: 1.0 }
}

// ---------------------------------------------------------------- the monitor

/// The latest desktop picture, on our GPU.
struct Desk {
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
}

struct Pointer {
    visible: bool,
    pos: (i32, i32),
    shape: Option<(ID3D11ShaderResourceView, u32, u32)>,
    buf: Vec<u8>,
}

struct Source {
    out: Out,
    dup: Option<IDXGIOutputDuplication>,
    desk: Option<Desk>,
    /// a real picture has arrived (until then the desk is black)
    real: bool,
    /// bumps whenever the picture or the pointer changes
    serial: u64,
    ptr: Pointer,
    retry: Retry,
    last_picture: Instant,
}

/// Exponential back-off for something that keeps failing.
struct Retry {
    at: Instant,
    n: u32,
}

impl Retry {
    fn new() -> Retry {
        Retry { at: Instant::now(), n: 0 }
    }
    fn due(&self, now: Instant) -> bool {
        now >= self.at
    }
    fn fail(&mut self, first_ms: u64, max_ms: u64) {
        self.n += 1;
        self.at = Instant::now() + Duration::from_millis((first_ms << (self.n - 1).min(16)).min(max_ms));
    }
    fn ok(&mut self) {
        self.n = 0;
    }
}

impl Source {
    fn new(out: Out) -> Source {
        Source { out, dup: None, desk: None, real: false, serial: 1, ptr: Pointer { visible: false, pos: (0, 0), shape: None, buf: Vec::new() }, retry: Retry::new(), last_picture: Instant::now() }
    }

    fn size(&self) -> (u32, u32) {
        match &self.desk {
            Some(d) => (d.w, d.h),
            None => ((self.out.rect.right - self.out.rect.left).max(1) as u32, (self.out.rect.bottom - self.out.rect.top).max(1) as u32),
        }
    }

    /// (Re)connects Desktop Duplication.
    unsafe fn connect(&mut self, g: &Gpu) -> Result<(), windows::core::Error> {
        let d = media::duplicate(&self.out.output, &g.dev)?;
        self.dup = Some(d);
        // the pointer shape is sent again by the new duplication
        self.ptr.shape = None;
        self.last_picture = Instant::now();
        if self.desk.is_none() {
            // black until the first picture arrives
            let (w, h) = self.size();
            self.desk = new_desk(g, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, true);
        }
        Ok(())
    }

    /// Takes the newest picture and pointer state. Err when the duplication broke.
    unsafe fn acquire(&mut self, g: &Gpu) -> Result<(), windows::core::Error> {
        let Some(dup) = &self.dup else { return Ok(()) };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match dup.AcquireNextFrame(0, &mut info, &mut res) {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
            Err(e) => return Err(e),
        }
        if info.LastPresentTime != 0 || !self.real {
            if let Some(t) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                let mut td = D3D11_TEXTURE2D_DESC::default();
                t.GetDesc(&mut td);
                if !self.desk.as_ref().is_some_and(|d| d.w == td.Width && d.h == td.Height && d.format == td.Format) {
                    self.desk = new_desk(g, td.Width, td.Height, td.Format, false);
                }
                if let Some(d) = &self.desk {
                    g.mt.Enter();
                    g.ctx.CopyResource(&d.tex, &t);
                    g.mt.Leave();
                    self.real = true;
                    self.serial += 1;
                    self.last_picture = Instant::now();
                }
            }
        }
        if info.LastMouseUpdateTime != 0 {
            let vis = info.PointerPosition.Visible.as_bool();
            let pos = (info.PointerPosition.Position.x, info.PointerPosition.Position.y);
            if vis != self.ptr.visible || (vis && pos != self.ptr.pos) {
                self.ptr.visible = vis;
                self.ptr.pos = pos;
                self.serial += 1;
            }
        }
        if info.PointerShapeBufferSize > 0 {
            let n = info.PointerShapeBufferSize as usize;
            if self.ptr.buf.len() < n {
                self.ptr.buf.resize(n, 0);
            }
            let mut need = 0u32;
            let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            if dup.GetFramePointerShape(self.ptr.buf.len() as u32, self.ptr.buf.as_mut_ptr() as *mut _, &mut need, &mut si).is_ok() {
                self.ptr.shape = pointer_shape(g, &si, &self.ptr.buf[..need.min(self.ptr.buf.len() as u32) as usize]);
                self.serial += 1;
            }
        }
        let _ = dup.ReleaseFrame();
        Ok(())
    }

    /// HDR values for the shader: (linear picture?, 80 / SDR white, peak / SDR white).
    fn hdr(&self) -> (bool, f32, f32) {
        let fp16 = self.desk.as_ref().is_some_and(|d| d.format == DXGI_FORMAT_R16G16B16A16_FLOAT);
        let white = self.out.sdr_nits.max(1.0);
        (fp16, 80.0 / white, self.out.max_nits / white)
    }
}

unsafe fn new_desk(g: &Gpu, w: u32, h: u32, format: DXGI_FORMAT, clear: bool) -> Option<Desk> {
    let bind = if clear { D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET } else { D3D11_BIND_SHADER_RESOURCE };
    let mut t = None;
    g.dev.CreateTexture2D(&tex_desc(w, h, format, bind), None, Some(&mut t)).ok()?;
    let tex = t?;
    let mut srv = None;
    g.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).ok()?;
    if clear {
        let mut rtv = None;
        if g.dev.CreateRenderTargetView(&tex, None, Some(&mut rtv)).is_ok() {
            if let Some(rtv) = rtv {
                g.mt.Enter();
                g.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                g.mt.Leave();
            }
        }
    }
    Some(Desk { tex, srv: srv?, w, h, format })
}

/// Turns a Desktop Duplication pointer shape into the shader's two-layer texture.
unsafe fn pointer_shape(g: &Gpu, si: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, buf: &[u8]) -> Option<(ID3D11ShaderResourceView, u32, u32)> {
    let mono = si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32;
    let (w, h) = (si.Width as usize, if mono { si.Height as usize / 2 } else { si.Height as usize });
    let pitch = si.Pitch as usize;
    if w == 0 || h == 0 || w > 512 || h > 512 {
        return None;
    }
    let mut px = vec![0u32; w * h * 2];
    let rgba = |x: usize, y: usize| -> u32 {
        let o = y * pitch + x * 4;
        buf.get(o..o + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0)
    };
    let bit = |x: usize, y: usize| -> bool { buf.get(y * pitch + x / 8).is_some_and(|b| (b >> (7 - x % 8)) & 1 == 1) };
    for y in 0..h {
        for x in 0..w {
            let (top, xor) = (y * w + x, (h + y) * w + x);
            if mono {
                let (and, xr) = (bit(x, y), bit(x, y + h));
                if !and {
                    px[top] = if xr { 0xFFFF_FFFF } else { 0xFF00_0000 };
                } else if xr {
                    px[xor] = 0xFFFF_FFFF; // inverts what's under it
                }
            } else if si.Type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32 {
                let p = rgba(x, y);
                if p >> 24 == 0 {
                    px[top] = p | 0xFF00_0000;
                } else {
                    px[xor] = p | 0xFF00_0000;
                }
            } else {
                // colour pointer with (straight) alpha: premultiply for the shader
                let p = rgba(x, y);
                let a = p >> 24;
                let m = |c: u32| ((c & 0xFF) * a + 127) / 255;
                px[top] = (a << 24) | (m(p >> 16) << 16) | (m(p >> 8) << 8) | m(p);
            }
        }
    }
    let mut d = tex_desc(w as u32, (h * 2) as u32, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE);
    d.Usage = D3D11_USAGE_IMMUTABLE;
    let init = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: (w * 4) as u32, SysMemSlicePitch: 0 };
    let mut t = None;
    g.dev.CreateTexture2D(&d, Some(&init), Some(&mut t)).ok()?;
    let mut srv = None;
    g.dev.CreateShaderResourceView(&t?, None, Some(&mut srv)).ok()?;
    Some((srv?, w as u32, h as u32))
}

// ---------------------------------------------------------------- consumers

enum Kind {
    Record { id: u64 },
    Replay { secs: u32, dir: PathBuf, reply: Option<Sender<Result<(), String>>> },
}

/// A consumer's GPU resources (made again on a new device).
struct Res {
    epoch: u64,
    alloc: IMFVideoSampleAllocatorEx,
    /// render-target views (luma, chroma) per encoder surface
    views: Vec<(ID3D11Texture2D, u32, ID3D11RenderTargetView, ID3D11RenderTargetView)>,
    _canvas: ID3D11Texture2D,
    canvas_rtv: ID3D11RenderTargetView,
    canvas_srv: ID3D11ShaderResourceView,
    cb: ID3D11Buffer,
    queries: Vec<ID3D11Query>,
}

/// A frame the GPU is still drawing.
struct Pending {
    sample: IMFSample,
    q: ID3D11Query,
    slot: u64,
    key: bool,
    at: Instant,
}

struct Consumer {
    kind: Kind,
    fps: u32,
    res: u32,
    /// the captured part of the monitor (pixels from its top-left); None = all
    area: Option<RECT>,
    /// encoded size: fixed for the consumer's life (0 until the monitor is known)
    w: u32,
    h: u32,
    sink: Option<Sender<SinkMsg>>,
    enc: Option<Encoder>,
    gpu: Option<Res>,
    pending: VecDeque<Pending>,
    /// clock: slot n is due at t0 + n / fps (starts with the first frame)
    started: bool,
    t0: Instant,
    tick: u64,
    /// last frame sent, the picture it showed, and until when every slot is sent
    last: Option<u64>,
    seen: u64,
    active_until: u64,
    next_key: u64,
    /// the next slot must be sent (a clip ends there)
    force: bool,
    fails: u32,
    retry_at: Instant,
    born: Instant,
    err: String,
}

/// Keyframe spacing. Replay clips start at a keyframe, so theirs is short:
/// a clip is at most a second longer than asked for.
const KEY_SECS_REPLAY: u32 = 1;
const KEY_SECS_RECORD: u32 = 2;
/// After the last change on screen, every frame is still sent for this long
/// (smooth, constant frame rate while anything moves); then a still screen
/// costs only a few frames a second.
const ACTIVE_SECS: f64 = 1.5;
const IDLE_FPS: u64 = 4;

impl Consumer {
    fn new(kind: Kind, fps: u32, res: u32, area: Option<RECT>) -> Consumer {
        let now = Instant::now();
        Consumer {
            kind,
            fps: fps.clamp(1, 240),
            res,
            area,
            w: 0,
            h: 0,
            sink: None,
            enc: None,
            gpu: None,
            pending: VecDeque::new(),
            started: false,
            t0: now,
            tick: 0,
            last: None,
            seen: 0,
            active_until: 0,
            next_key: 0,
            force: false,
            fails: 0,
            retry_at: now,
            born: now,
            err: String::new(),
        }
    }

    fn is_replay(&self) -> bool {
        matches!(self.kind, Kind::Replay { .. })
    }

    fn record_id(&self) -> Option<u64> {
        match self.kind {
            Kind::Record { id } => Some(id),
            _ => None,
        }
    }

    fn due(&self) -> Instant {
        self.t0 + Duration::from_nanos((self.tick as u128 * 1_000_000_000 / self.fps as u128) as u64)
    }

    fn running(&self) -> bool {
        self.started && self.gpu.is_some() && self.enc.as_ref().is_some_and(|e| matches!(e.status.get(), State::Running))
    }

    /// Picks the captured rectangle (in desktop-image pixels) and where it goes
    /// in the output: stretched when the shapes match, letterboxed when the
    /// monitor's shape changed since the start.
    fn layout(&self, sw: u32, sh: u32) -> [f32; 8] {
        let (ow, oh) = (sw as i32, sh as i32);
        let a = self.area.unwrap_or(RECT { left: 0, top: 0, right: ow, bottom: oh });
        let (l, t) = (a.left.clamp(0, ow - 1), a.top.clamp(0, oh - 1));
        let (r, b) = (a.right.clamp(l + 1, ow), a.bottom.clamp(t + 1, oh));
        let (cw, ch) = ((r - l) as f32, (b - t) as f32);
        let (fw, fh) = (self.w as f32, self.h as f32);
        let (dw, dh) = if ((cw / ch) / (fw / fh) - 1.0).abs() < 0.02 {
            (fw, fh)
        } else {
            let s = (fw / cw).min(fh / ch);
            ((cw * s).round().max(1.0), (ch * s).round().max(1.0))
        };
        [l as f32, t as f32, cw / dw, ch / dh, ((fw - dw) / 2.0).floor(), ((fh - dh) / 2.0).floor(), dw, dh]
    }

    /// Makes the GPU side: encoder surfaces, the canvas, constants.
    unsafe fn make_res(&mut self, g: &Gpu) -> Result<(), String> {
        let (w, h) = (self.w, self.h);
        let mut p = std::ptr::null_mut();
        MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut p).map_err(|e| err("Video surfaces", e))?;
        let alloc = IMFVideoSampleAllocatorEx::from_raw(p);
        alloc.SetDirectXManager(&g.enc.mgr).map_err(|e| err("Video surfaces", e))?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1).map_err(|e| err("Video surfaces", e))?;
        let attrs = attrs.ok_or("Video surfaces")?;
        let _ = attrs.SetUINT32(&MF_SA_D3D11_BINDFLAGS, D3D11_BIND_RENDER_TARGET.0 as u32);
        let mt = MFCreateMediaType().map_err(|e| err("Video surfaces", e))?;
        let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
        let _ = mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64);
        // a surface is handed out again only once the encoder is done with it;
        // the pool grows while the encoder holds frames
        alloc.InitializeSampleAllocatorEx(4, 16, &attrs, &mt).map_err(|e| err("Video surfaces", e))?;
        let mut t = None;
        g.dev.CreateTexture2D(&tex_desc(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE), None, Some(&mut t)).map_err(|e| err("GPU memory", e))?;
        let canvas = t.ok_or("GPU memory")?;
        let (mut rtv, mut srv, mut cb) = (None, None, None);
        g.dev.CreateRenderTargetView(&canvas, None, Some(&mut rtv)).map_err(|e| err("GPU", e))?;
        g.dev.CreateShaderResourceView(&canvas, None, Some(&mut srv)).map_err(|e| err("GPU", e))?;
        let bd = D3D11_BUFFER_DESC { ByteWidth: 80, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() };
        g.dev.CreateBuffer(&bd, None, Some(&mut cb)).map_err(|e| err("GPU", e))?;
        let mut r = Res { epoch: g.epoch, alloc, views: Vec::new(), _canvas: canvas, canvas_rtv: rtv.ok_or("GPU")?, canvas_srv: srv.ok_or("GPU")?, cb: cb.ok_or("GPU")?, queries: Vec::new() };
        // make sure its surfaces can be drawn into
        r.surface(g).ok_or_else(|| format!("This graphics card can't prepare {w}x{h} video frames"))?;
        self.gpu = Some(r);
        Ok(())
    }

    /// Ends the consumer. A recording's frames still on the GPU are passed on
    /// first, then its encoder finishes and the file is completed.
    unsafe fn end(mut self, g: Option<&Gpu>) {
        if self.record_id().is_some() {
            if let Some(g) = g {
                handoff(g, &mut self, true);
            }
        }
        self.pending.clear();
        drop(self.enc.take());
        drop(self.sink.take());
        if let Kind::Replay { reply: Some(r), .. } = &self.kind {
            // replaced or stopped while starting: not an error
            let _ = r.send(Ok(()));
        }
    }
}

impl Res {
    /// A free encoder surface and its views; None while the encoder holds them all.
    unsafe fn surface(&mut self, g: &Gpu) -> Option<(IMFSample, ID3D11RenderTargetView, ID3D11RenderTargetView)> {
        let sample = self.alloc.AllocateSample().ok()?;
        let buf = sample.GetBufferByIndex(0).ok()?;
        let db: IMFDXGIBuffer = buf.cast().ok()?;
        let mut p = std::ptr::null_mut();
        db.GetResource(&ID3D11Texture2D::IID, &mut p).ok()?;
        let tex = ID3D11Texture2D::from_raw(p);
        let slice = db.GetSubresourceIndex().unwrap_or(0);
        let (y, uv) = match self.views.iter().find(|v| v.0 == tex && v.1 == slice) {
            Some(v) => (v.2.clone(), v.3.clone()),
            None => {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                tex.GetDesc(&mut d);
                let desc = |f: DXGI_FORMAT| {
                    if d.ArraySize > 1 {
                        D3D11_RENDER_TARGET_VIEW_DESC {
                            Format: f,
                            ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DARRAY,
                            Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2DArray: D3D11_TEX2D_ARRAY_RTV { MipSlice: 0, FirstArraySlice: slice, ArraySize: 1 } },
                        }
                    } else {
                        D3D11_RENDER_TARGET_VIEW_DESC { Format: f, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 } } }
                    }
                };
                let (mut y, mut uv) = (None, None);
                g.dev.CreateRenderTargetView(&tex, Some(&desc(DXGI_FORMAT_R8_UNORM)), Some(&mut y)).ok()?;
                g.dev.CreateRenderTargetView(&tex, Some(&desc(DXGI_FORMAT_R8G8_UNORM)), Some(&mut uv)).ok()?;
                let (y, uv) = (y?, uv?);
                self.views.push((tex.clone(), slice, y.clone(), uv.clone()));
                (y, uv)
            }
        };
        if let Ok(b2) = buf.cast::<IMF2DBuffer>() {
            if let Ok(l) = b2.GetContiguousLength() {
                let _ = buf.SetCurrentLength(l);
            }
        }
        Some((sample, y, uv))
    }

    unsafe fn query(&mut self, g: &Gpu) -> Option<ID3D11Query> {
        if let Some(q) = self.queries.pop() {
            return Some(q);
        }
        let mut q = None;
        g.dev.CreateQuery(&D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 }, Some(&mut q)).ok()?;
        q
    }
}

/// Draws the current picture into a free encoder surface. False when the
/// encoder holds every surface (the slot is skipped, not waited for).
unsafe fn render(g: &Gpu, src: &Source, c: &mut Consumer, slot: u64, key: bool) -> bool {
    let Some(desk) = src.desk.as_ref() else { return false };
    let l = c.layout(desk.w, desk.h);
    let Some(r) = c.gpu.as_mut() else { return false };
    let Some((sample, y, uv)) = r.surface(g) else { return false };
    let Some(q) = r.query(g) else { return false };
    let (hdr, scale, lw) = src.hdr();
    let shape = src.ptr.shape.as_ref().filter(|_| src.ptr.visible);
    let (cx, cy, cw, ch) = match shape {
        Some((_, w, h)) => (src.ptr.pos.0 as f32, src.ptr.pos.1 as f32, *w as f32, *h as f32),
        None => (0.0, 0.0, 0.0, 0.0),
    };
    let cb: [f32; 20] = [l[0], l[1], l[2], l[3], l[4], l[5], l[6], l[7], cx, cy, cw, ch, if hdr { 1.0 } else { 0.0 }, scale, lw, 0.0, desk.w as f32, desk.h as f32, 0.0, 0.0];
    let (w, h) = (c.w, c.h);
    let x = &g.ctx;
    g.mt.Enter();
    x.UpdateSubresource(&r.cb, 0, None, cb.as_ptr() as *const _, 0, 0);
    x.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    x.IASetInputLayout(None);
    x.VSSetShader(&g.vs, None);
    x.GSSetShader(None, None);
    x.RSSetState(None);
    x.OMSetBlendState(None, None, 0xFFFF_FFFF);
    x.OMSetDepthStencilState(None, 0);
    x.PSSetConstantBuffers(0, Some(&[Some(r.cb.clone())]));
    // 1: compose (scale, tone map, pointer) onto the canvas
    x.OMSetRenderTargets(Some(&[Some(r.canvas_rtv.clone())]), None);
    x.RSSetViewports(Some(&[viewport(w, h)]));
    x.PSSetShader(&g.ps, None);
    x.PSSetShaderResources(0, Some(&[Some(desk.srv.clone()), shape.map(|s| s.0.clone())]));
    x.Draw(3, 0);
    // 2, 3: canvas -> the encoder surface's luma and chroma planes
    x.OMSetRenderTargets(Some(&[Some(y)]), None);
    x.PSSetShaderResources(0, Some(&[Some(r.canvas_srv.clone()), None]));
    x.PSSetShader(&g.ps_y, None);
    x.Draw(3, 0);
    x.OMSetRenderTargets(Some(&[Some(uv)]), None);
    x.RSSetViewports(Some(&[viewport(w / 2, h / 2)]));
    x.PSSetShader(&g.ps_uv, None);
    x.Draw(3, 0);
    x.OMSetRenderTargets(None, None);
    x.PSSetShaderResources(0, Some(&[None, None]));
    x.End(&q);
    g.mt.Leave();
    c.pending.push_back(Pending { sample, q, slot, key, at: Instant::now() });
    true
}

/// Passes frames the GPU has finished to the encoder. `wait` waits (briefly)
/// for the rest too.
unsafe fn handoff(g: &Gpu, c: &mut Consumer, wait: bool) {
    let until = Instant::now() + Duration::from_millis(300);
    while let Some(p) = c.pending.front() {
        let mut done = BOOL(0);
        let r = g.ctx.GetData(&p.q, Some(&mut done as *mut BOOL as *mut _), size_of::<BOOL>() as u32, D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32);
        // (a broken device or a frame stuck for long: let the encoder sort it out)
        if r.is_ok() && !done.as_bool() && p.at.elapsed() < Duration::from_millis(500) {
            if wait && Instant::now() < until {
                g.mt.Enter();
                g.ctx.Flush();
                g.mt.Leave();
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            break;
        }
        let p = c.pending.pop_front().unwrap();
        if let Some(r) = c.gpu.as_mut() {
            r.queries.push(p.q);
        }
        if c.enc.as_ref().is_some_and(|e| e.send(p.sample, p.slot, p.key)) {
            ST_FRAMES.fetch_add(1, SeqCst);
        }
    }
}

// ---------------------------------------------------------------- the engine

struct Engine {
    name: String,
    gpu: Option<Gpu>,
    gpu_retry: Retry,
    gpu_err: Option<String>,
    src: Option<Source>,
    consumers: Vec<Consumer>,
    factory: Option<IDXGIFactory1>,
    last_check: Instant,
    /// told to stop everything (the app is quitting): no lingering
    quit: bool,
}

/// How long a recording may take to get going before it counts as failed.
const RECORD_START_LIMIT: Duration = Duration::from_secs(6);
/// After this long without starting, the replay buffer reports a problem (it
/// keeps trying regardless).
const REPLAY_START_LIMIT: Duration = Duration::from_secs(8);
/// How long an engine with nothing to do stays around for the next command.
const LINGER: Duration = Duration::from_secs(2);

impl Engine {
    fn new(name: String) -> Engine {
        Engine { name, gpu: None, gpu_retry: Retry::new(), gpu_err: None, src: None, consumers: Vec::new(), factory: None, last_check: Instant::now(), quit: false }
    }

    /// This engine's monitor (by name; the main one when it's gone or unnamed).
    fn find_output(&self) -> Option<Out> {
        let all = media::outputs();
        let i = all.iter().position(|o| !self.name.is_empty() && o.name == self.name).or_else(|| all.iter().position(|o| o.rect.left == 0 && o.rect.top == 0)).or(if all.is_empty() { None } else { Some(0) })?;
        all.into_iter().nth(i)
    }

    unsafe fn run(&mut self, id: u64, rx: &Receiver<Cmd>, boost: &Boost) -> Vec<Cmd> {
        let mut idle_since: Option<Instant> = None;
        loop {
            loop {
                match rx.try_recv() {
                    Ok(c) => self.command(c),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        self.stop_all();
                        return Vec::new();
                    }
                }
            }
            if self.consumers.is_empty() {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if self.quit || since.elapsed() >= LINGER {
                    return retire(id, rx);
                }
                match rx.recv_timeout(Duration::from_millis(50)) {
                    Ok(c) => self.command(c),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Vec::new(),
                }
                continue;
            }
            idle_since = None;
            let now = Instant::now();
            self.health(now);
            self.ensure(now);
            self.watch(now);
            if let Some(g) = &self.gpu {
                for c in self.consumers.iter_mut() {
                    handoff(g, c, false);
                }
            }
            // sleep until the next frame is due
            let due = self.consumers.iter().filter(|c| c.running()).map(|c| c.due()).min();
            let wake = match due {
                Some(d) => d.min(now + Duration::from_millis(20)),
                None => now + Duration::from_millis(10),
            };
            boost.wait_until(wake);
            if due.is_some_and(|d| d <= Instant::now()) {
                self.frame();
            }
        }
    }

    unsafe fn command(&mut self, cmd: Cmd) {
        if matches!(cmd, Cmd::Record { .. } | Cmd::Replay { .. }) {
            self.quit = false;
        }
        match cmd {
            Cmd::Record { id, rect, path, fps, res } => {
                let Some(out) = self.src.as_ref().map(|s| s.out.clone()).or_else(|| self.find_output()) else {
                    return notify(MediaEvent::RecordFailed { id, msg: "No monitor found for that area".into(), saved: None });
                };
                let (ow, oh) = ((out.rect.right - out.rect.left).max(64), (out.rect.bottom - out.rect.top).max(64));
                let mut l = (rect.left - out.rect.left).clamp(0, ow);
                let mut t = (rect.top - out.rect.top).clamp(0, oh);
                let mut r = (rect.right - out.rect.left).clamp(0, ow);
                let mut b = (rect.bottom - out.rect.top).clamp(0, oh);
                // encoders want even sizes and a sane minimum
                for (a, z, max) in [(&mut l, &mut r, ow), (&mut t, &mut b, oh)] {
                    if *z - *a < 64 {
                        *z = (*a + 64).min(max);
                        *a = (*z - 64).max(0);
                    }
                    if (*z - *a) % 2 == 1 {
                        if *z < max {
                            *z += 1
                        } else if *a > 0 {
                            *a -= 1
                        } else {
                            *z -= 1
                        }
                    }
                }
                let mut c = Consumer::new(Kind::Record { id }, fps, res, Some(RECT { left: l, top: t, right: r, bottom: b }));
                (c.w, c.h) = media::scaled_size((r - l).max(2) as u32, (b - t).max(2) as u32, res);
                c.sink = Some(sink::record(id, path, c.w, c.h, c.fps));
                self.consumers.push(c);
            }
            Cmd::Stop { id } => {
                if let Some(i) = self.consumers.iter().position(|c| c.record_id() == Some(id)) {
                    let c = self.consumers.remove(i);
                    c.end(self.gpu.as_ref());
                }
            }
            Cmd::Replay { secs, fps, res, dir, reply } => {
                if let Some(c) = self.consumers.iter_mut().find(|c| c.is_replay()) {
                    if c.fps == fps.clamp(1, 240) && c.res == res {
                        // only the length changed: keep what's buffered
                        if let Kind::Replay { secs: s, reply: r, .. } = &mut c.kind {
                            *s = secs;
                            if let Some(sink) = &c.sink {
                                let _ = sink.send(SinkMsg::Window(secs));
                            }
                            if c.started {
                                let _ = reply.send(Ok(()));
                            } else if let Some(old) = r.replace(reply) {
                                let _ = old.send(Ok(()));
                            }
                        }
                        return;
                    }
                }
                self.stop_replay();
                self.consumers.push(Consumer::new(Kind::Replay { secs, dir, reply: Some(reply) }, fps, res, None));
            }
            Cmd::StopReplay => self.stop_replay(),
            Cmd::SaveClip { path } => {
                let Some(c) = self.consumers.iter_mut().find(|c| c.is_replay()) else {
                    return notify(MediaEvent::Error("Replay clips aren't running".into()));
                };
                match &c.sink {
                    Some(sink) if c.started => {
                        // the clip ends with the very next frame
                        c.force = true;
                        let _ = sink.send(SinkMsg::Save { path, upto: c.tick });
                    }
                    _ => notify(MediaEvent::Error(if c.err.is_empty() { "Replay clips are still starting, try again in a moment".into() } else { format!("Replay clips aren't running right now: {}", c.err) })),
                }
            }
            Cmd::StopAll => {
                self.stop_all();
                self.quit = true;
            }
        }
    }

    unsafe fn stop_replay(&mut self) {
        if let Some(i) = self.consumers.iter().position(|c| c.is_replay()) {
            let c = self.consumers.remove(i);
            c.end(self.gpu.as_ref());
        }
    }

    unsafe fn stop_all(&mut self) {
        for c in std::mem::take(&mut self.consumers) {
            c.end(self.gpu.as_ref());
        }
    }

    /// Drops the GPU and everything made on it (a new one is made next).
    unsafe fn drop_gpu(&mut self) {
        for c in self.consumers.iter_mut() {
            c.pending.clear();
            c.gpu = None;
            c.enc = None;
        }
        if let Some(s) = &mut self.src {
            s.dup = None;
            s.desk = None;
            s.ptr.shape = None;
        }
        self.gpu = None;
    }

    /// Notices display changes and lost GPUs.
    unsafe fn health(&mut self, now: Instant) {
        if now.duration_since(self.last_check) < Duration::from_millis(500) {
            return;
        }
        self.last_check = now;
        if self.gpu.as_ref().is_some_and(|g| g.lost()) {
            ST_ERR.fetch_add(1, SeqCst);
            self.drop_gpu();
            return;
        }
        let stale = self.factory.as_ref().is_none_or(|f| !f.IsCurrent().as_bool());
        if stale {
            // displays changed (resolution, HDR, monitors, GPU): find ours again
            let first = self.factory.is_none();
            self.factory = CreateDXGIFactory1::<IDXGIFactory1>().ok();
            if !first {
                if let Some(o) = self.find_output() {
                    if self.gpu.as_ref().is_some_and(|g| g.luid != o.luid) {
                        self.drop_gpu();
                    }
                    if let Some(s) = &mut self.src {
                        s.out = o;
                        s.dup = None;
                        s.retry = Retry::new();
                    }
                }
            }
        }
        // a duplication can go silent without an error: after a long quiet
        // spell, reconnect (cheap on a still screen, and it can't hurt)
        if let Some(s) = &mut self.src {
            if s.dup.is_some() && s.last_picture.elapsed() > Duration::from_secs(10) {
                s.dup = None;
            }
        }
    }

    /// Makes whatever is missing: GPU, screen access, consumers' resources and encoders.
    unsafe fn ensure(&mut self, now: Instant) {
        if self.gpu.is_none() {
            if !self.gpu_retry.due(now) {
                return;
            }
            let made = self.find_output().ok_or_else(|| "No monitor found".to_string()).and_then(|o| Gpu::new(&o).map(|g| (g, o)));
            match made {
                Ok((g, o)) => {
                    self.gpu_retry.ok();
                    self.gpu_err = None;
                    match &mut self.src {
                        Some(s) => s.out = o,
                        None => self.src = Some(Source::new(o)),
                    }
                    self.gpu = Some(g);
                }
                Err(e) => {
                    self.gpu_retry.fail(500, 5000);
                    self.gpu_err = Some(e.clone());
                    for c in self.consumers.iter_mut() {
                        c.err = e.clone();
                    }
                    return;
                }
            }
        }
        let (Some(g), Some(s)) = (&self.gpu, &mut self.src) else { return };
        if s.dup.is_none() && s.retry.due(now) {
            match s.connect(g) {
                Ok(()) => s.retry.ok(),
                Err(e) => {
                    ST_ERR.fetch_add(1, SeqCst);
                    s.retry.fail(100, 2000);
                    if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET {
                        return self.drop_gpu();
                    }
                    // (the output object may be stale, or the monitor now on
                    // another graphics adapter: look again now and then)
                    if s.retry.n % 8 == 0 {
                        if let Some(o) = self.find_output() {
                            if self.gpu.as_ref().is_some_and(|g| g.luid != o.luid) {
                                self.drop_gpu();
                            }
                            if let Some(s) = &mut self.src {
                                s.out = o;
                            }
                        }
                    }
                    let msg = format!("Screen capture isn't available ({})", e.message());
                    for c in self.consumers.iter_mut().filter(|c| !c.started) {
                        c.err = msg.clone();
                    }
                }
            }
        }
        let (Some(g), Some(s)) = (&self.gpu, &self.src) else { return };
        for c in self.consumers.iter_mut() {
            if c.w == 0 {
                // the replay buffer covers the whole monitor
                let (sw, sh) = s.size();
                (c.w, c.h) = media::scaled_size(sw, sh, c.res);
                if let Kind::Replay { secs, dir, .. } = &c.kind {
                    c.sink = Some(sink::replay(dir.clone(), c.w, c.h, c.fps, *secs));
                }
            }
            if c.gpu.as_ref().is_some_and(|r| r.epoch != g.epoch) {
                c.gpu = None;
                c.enc = None;
                c.pending.clear();
            }
            if c.gpu.is_none() && now >= c.retry_at {
                if let Err(e) = c.make_res(g) {
                    c.fails += 1;
                    c.err = e;
                    c.retry_at = now + Duration::from_millis((500u64 << c.fails.min(6)).min(30_000));
                    continue;
                }
            }
            if c.gpu.is_some() && c.enc.is_none() && now >= c.retry_at {
                let key_secs = if c.is_replay() { KEY_SECS_REPLAY } else { KEY_SECS_RECORD };
                let cfg = encoder::Cfg { w: c.w, h: c.h, fps: c.fps, bitrate: media::bitrate(c.w, c.h, c.fps), key_secs };
                if let Some(sink) = &c.sink {
                    c.enc = Some(Encoder::start(cfg, &g.enc, sink.clone()));
                }
            }
        }
    }

    /// Follows encoders starting, running and failing; gives up on what can't start.
    unsafe fn watch(&mut self, now: Instant) {
        let have_picture = self.src.as_ref().is_some_and(|s| s.dup.is_some() || s.real);
        let mut gone = Vec::new();
        for (i, c) in self.consumers.iter_mut().enumerate() {
            match c.enc.as_ref().map(|e| e.status.get()) {
                Some(State::Running) => {
                    if !c.started && have_picture {
                        c.started = true;
                        c.t0 = now;
                        c.tick = 0;
                        c.next_key = 0;
                        c.err.clear();
                        if let Kind::Replay { reply, .. } = &mut c.kind {
                            if let Some(r) = reply.take() {
                                let _ = r.send(Ok(()));
                            }
                        }
                    }
                    // running fine for a while: earlier failures are forgiven
                    if c.fails > 0 && now >= c.retry_at + Duration::from_secs(10) {
                        c.fails = 0;
                    }
                }
                Some(State::Failed(msg)) => {
                    let name = c.enc.as_ref().map(|e| e.status.name()).unwrap_or_default();
                    c.enc = None;
                    c.pending.clear();
                    c.fails += 1;
                    c.err = if name.is_empty() { format!("The video encoder failed: {msg}") } else { format!("The video encoder failed: {msg} ({name})") };
                    c.retry_at = now + Duration::from_millis((500u64 << (c.fails - 1).min(6)).min(30_000));
                    // the next frame starts a new stream, so it must be a keyframe
                    c.next_key = c.tick;
                }
                _ => {}
            }
            if !c.started {
                let waited = c.born.elapsed();
                match &mut c.kind {
                    Kind::Record { .. } if waited > RECORD_START_LIMIT || c.fails >= 3 => {
                        let msg = if c.err.is_empty() { "The video encoder didn't start".to_string() } else { c.err.clone() };
                        if let Some(sink) = &c.sink {
                            let _ = sink.send(SinkMsg::Fail(msg));
                        }
                        gone.push(i);
                    }
                    Kind::Replay { reply, .. } if waited > REPLAY_START_LIMIT || c.fails >= 3 => {
                        if let Some(r) = reply.take() {
                            let msg = if c.err.is_empty() { "The video encoder didn't start".to_string() } else { c.err.clone() };
                            let _ = r.send(Err(msg));
                        }
                    }
                    _ => {}
                }
            } else if c.record_id().is_some() && c.fails >= 6 {
                // keeps failing mid-recording: end it with what was recorded
                if let Some(sink) = &c.sink {
                    let _ = sink.send(SinkMsg::Fail(c.err.clone()));
                }
                gone.push(i);
            }
        }
        for i in gone.into_iter().rev() {
            let c = self.consumers.remove(i);
            c.end(self.gpu.as_ref());
        }
    }

    /// One tick: the newest picture, then a frame for every consumer that is due.
    unsafe fn frame(&mut self) {
        let (Some(g), Some(s)) = (&self.gpu, &mut self.src) else { return };
        if let Err(e) = s.acquire(g) {
            // screen access lost (UAC, lock screen, mode change…): reconnect;
            // frames keep coming meanwhile, showing the last picture
            ST_ERR.fetch_add(1, SeqCst);
            s.dup = None;
            if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET || g.lost() {
                return self.drop_gpu();
            }
        }
        let now = Instant::now();
        let serial = s.serial;
        let mut drew = false;
        for c in self.consumers.iter_mut() {
            if !c.started || c.due() > now {
                continue;
            }
            let started = Instant::now();
            let slot = c.tick;
            let fps = c.fps as u64;
            if serial != c.seen {
                c.active_until = slot + (ACTIVE_SECS * c.fps as f64) as u64;
            }
            let idle_beat = c.last.is_none_or(|l| slot >= l + (fps / IDLE_FPS).max(1));
            let want = c.force || c.last.is_none() || slot <= c.active_until || idle_beat;
            if want && c.running() {
                let key = slot >= c.next_key;
                if render(g, s, c, slot, key) {
                    drew = true;
                    c.last = Some(slot);
                    c.seen = serial;
                    c.force = false;
                    if key {
                        let ks = if c.is_replay() { KEY_SECS_REPLAY } else { KEY_SECS_RECORD } as u64;
                        c.next_key = slot + ks * fps;
                    }
                } else {
                    ST_BUSY.fetch_add(1, SeqCst);
                }
            }
            c.tick += 1;
            // fell behind (a stall)? skip ahead instead of bursting frames
            let now_tick = (c.t0.elapsed().as_nanos() * fps as u128 / 1_000_000_000) as u64;
            if now_tick > c.tick + 2 {
                ST_LATE.fetch_add((now_tick - c.tick) as usize, SeqCst);
                c.tick = now_tick;
            }
            ST_SLOW.fetch_max(started.elapsed().as_micros() as usize, SeqCst);
        }
        if drew {
            g.mt.Enter();
            g.ctx.Flush();
            g.mt.Leave();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        unsafe { self.stop_all() };
    }
}
