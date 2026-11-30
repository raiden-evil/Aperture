//! Developer self-test: `Aperture.exe --test-replay <out.mp4> [fps]`
//! Runs the real replay buffer for a few seconds while a small window animates
//! at 60 fps (so the screen keeps changing), saves a clip, then waits for it.
//! Used to check that clips keep every frame.
use crate::util::wz;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub unsafe fn test_replay(out: &str, fps: u32) {
    let hinst = GetModuleHandleW(null());
    let cls = wz("ApertureSelfTest");
    let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hinst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, cls.as_ptr(), wz("test").as_ptr(), WS_POPUP | WS_VISIBLE, 40, 40, 320, 200, null_mut(), null_mut(), hinst, null());
    let dir = std::env::temp_dir().join("Aperture").join("replay-test");
    let _ = std::fs::remove_file(out);
    if let Err(e) = crate::media::start_replay(10, fps, 0, dir) {
        eprintln!("replay failed to start: {e}");
        return;
    }
    let t0 = Instant::now();
    let mut n = 0u32;
    let mut saved = false;
    while t0.elapsed() < Duration::from_secs(30) {
        // animate: a bar sweeping across the window, a new color every frame,
        // with a still pause in the middle (exercises the capture watchdog)
        let t = t0.elapsed().as_secs_f32();
        let still = (2.5..6.5).contains(&t);
        let hdc = if still { null_mut() } else { GetDC(hwnd) };
        if !hdc.is_null() {
        let rc = RECT { left: 0, top: 0, right: 320, bottom: 200 };
        let bg = CreateSolidBrush(0x00202020);
        FillRect(hdc, &rc, bg);
        DeleteObject(bg);
        let x = (n * 7 % 294) as i32;
        let br = CreateSolidBrush((n.wrapping_mul(2654435761) & 0x00FF_FFFF) as u32);
        FillRect(hdc, &RECT { left: x, top: 20, right: x + 20, bottom: 180 }, br);
        DeleteObject(br);
        ReleaseDC(hwnd, hdc);
        }
        n += 1;
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
        std::thread::sleep(Duration::from_millis(16));
        if !saved && t0.elapsed() > Duration::from_secs(9) {
            crate::media::save_clip(std::path::PathBuf::from(out));
            saved = true;
        }
        // done once the clip exists and has stopped growing
        if saved && t0.elapsed() > Duration::from_secs(12) {
            if let Ok(m) = std::fs::metadata(out) {
                std::thread::sleep(Duration::from_millis(800));
                if std::fs::metadata(out).map(|m2| m2.len()).unwrap_or(0) == m.len() && m.len() > 0 {
                    break;
                }
            }
        }
    }
    crate::media::stop_replay();
    DestroyWindow(hwnd);
    crate::media::shutdown();
}

/// `Aperture.exe --test-retune <dir>`: retunes the replay buffer several times in a
/// row without waiting (like clicking through the frame-rate stepper), saves a
/// clip, then quits with a recording still running. Both files must be playable.
pub unsafe fn test_retune(dir: &str) {
    let _ = std::fs::create_dir_all(dir);
    let clip = std::path::Path::new(dir).join("clip.mp4");
    let rec = std::path::Path::new(dir).join("rec.mp4");
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&rec);
    let rdir = std::env::temp_dir().join("Aperture").join("replay-test");
    let answers: Vec<_> = [(30, 0), (60, 0), (90, 720), (120, 0), (60, 1080)].iter().map(|(f, r)| crate::media::request_replay(10, *f, *r, rdir.clone())).collect();
    for (i, a) in answers.into_iter().enumerate() {
        println!("retune {i}: {:?}", a.recv_timeout(Duration::from_secs(10)));
    }
    let r = windows::Win32::Foundation::RECT { left: 0, top: 0, right: 640, bottom: 360 };
    println!("record: {:?}", crate::media::start_record(r, rec.clone(), 30, 0));
    std::thread::sleep(Duration::from_secs(5));
    crate::media::save_clip(clip.clone());
    std::thread::sleep(Duration::from_secs(3));
    let t = Instant::now();
    crate::media::shutdown(); // recording still running: must be finished, not lost
    println!("shutdown took {:.2}s; buffer folders left: {:?}", t.elapsed().as_secs_f32(), std::fs::read_dir(&rdir).map(|d| d.count()).ok());
    println!("{}", crate::media::analyze(&clip.to_string_lossy(), 0, 0));
    println!("{}", crate::media::analyze(&rec.to_string_lossy(), 0, 0));
}

/// `Aperture.exe --test-media <dir> [secs] [replay fps] [record fps]`
/// Replay buffer on the primary monitor plus a region recording at the same
/// time, for `secs` seconds of animation, then saves a clip, stops the recording
/// and prints a frame analysis of both files (backwards frames = flicker).
pub unsafe fn test_media(dir: &str, secs: u64, rfps: u32, cfps: u32) {
    let hinst = GetModuleHandleW(null());
    let cls = wz("ApertureSelfTest2");
    let wc = WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: hinst, lpszClassName: cls.as_ptr(), ..std::mem::zeroed() };
    RegisterClassW(&wc);
    let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, cls.as_ptr(), wz("test").as_ptr(), WS_POPUP | WS_VISIBLE, 40, 40, 320, 200, null_mut(), null_mut(), hinst, null());
    let _ = std::fs::create_dir_all(dir);
    let clip = std::path::Path::new(dir).join("clip.mp4");
    let rec = std::path::Path::new(dir).join("rec.mp4");
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&rec);
    let rdir = std::env::temp_dir().join("Aperture").join("replay-test");
    if let Err(e) = crate::media::start_replay(10, rfps, 0, rdir) {
        println!("replay failed to start: {e}");
        return;
    }
    let t0 = Instant::now();
    let mut n = 0u32;
    let mut rec_id = None;
    let mut saved = false;
    let end = Duration::from_secs(secs.max(8));
    while t0.elapsed() < end + Duration::from_secs(20) {
        let t = t0.elapsed().as_secs_f32();
        if rec_id.is_none() && t > 1.0 && t < 2.0 {
            let r = windows::Win32::Foundation::RECT { left: 0, top: 0, right: 640, bottom: 360 };
            match crate::media::start_record(r, rec.clone(), cfps, 0) {
                Ok(id) => rec_id = Some(id),
                Err(e) => println!("record failed to start: {e}"),
            }
        }
        let still = (2.5..6.5).contains(&t);
        if t0.elapsed() < end && !still {
            let hdc = GetDC(hwnd);
            let rc = RECT { left: 0, top: 0, right: 320, bottom: 200 };
            let bg = CreateSolidBrush(0x00202020);
            FillRect(hdc, &rc, bg);
            DeleteObject(bg);
            let x = (n * 7 % 294) as i32;
            let br = CreateSolidBrush(0x00F0F0F0 ^ (n.wrapping_mul(2654435761) & 0x003F_3F3F));
            FillRect(hdc, &RECT { left: x, top: 20, right: x + 20, bottom: 180 }, br);
            DeleteObject(br);
            ReleaseDC(hwnd, hdc);
            n += 1;
        }
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            DispatchMessageW(&msg);
        }
        std::thread::sleep(Duration::from_millis(16));
        if !saved && t0.elapsed() >= end {
            crate::media::save_clip(clip.clone());
            if let Some(id) = rec_id.take() {
                crate::media::stop_record(id);
            }
            saved = true;
        }
        let stable = |p: &std::path::Path| {
            let a = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
            std::thread::sleep(Duration::from_millis(500));
            a > 0 && std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) == a
        };
        if saved && t0.elapsed() > end + Duration::from_secs(2) && stable(&clip) && stable(&rec) {
            break;
        }
    }
    crate::media::stop_replay();
    DestroyWindow(hwnd);
    crate::media::shutdown();
    println!("drawn {n} frames in {:.1}s; engine: {}", end.as_secs_f32(), crate::media::stats());
    println!("{}", crate::media::analyze(&clip.to_string_lossy(), 0, 0));
    println!("{}", crate::media::analyze(&rec.to_string_lossy(), 0, 0));
}
