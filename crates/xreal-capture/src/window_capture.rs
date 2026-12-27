use crate::CapturedFrame;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetCursorPos, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, IsIconic, IsWindowVisible, SetCursorPos, SetForegroundWindow, GWL_EXSTYLE,
    WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

struct EnumState {
    windows: Vec<WindowInfo>,
    max_windows: usize,
}

const EXCLUDED_TITLES: &[&str] = &[
    "XReal Parallax",
    "Program Manager",
    "Windows Input Experience",
    "NVIDIA GeForce Overlay",
    "Default IME",
];

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut EnumState);
    if state.windows.len() >= state.max_windows {
        return BOOL(0);
    }

    if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }

    let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
    if (ex_style & WS_EX_TOOLWINDOW.0 as i32) != 0 {
        return BOOL(1);
    }

    let mut cloaked: u32 = 0;
    let _ = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    );
    if cloaked != 0 {
        return BOOL(1);
    }

    let title_len = GetWindowTextLengthW(hwnd);
    if title_len <= 0 {
        return BOOL(1);
    }

    let mut buf = vec![0u16; (title_len + 1) as usize];
    let copied = GetWindowTextW(hwnd, &mut buf);
    if copied <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&buf[..copied as usize]);
    if EXCLUDED_TITLES.iter().any(|&ex| title == ex) {
        return BOOL(1);
    }

    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return BOOL(1);
    }
    let width = (rect.right - rect.left).max(0) as u32;
    let height = (rect.bottom - rect.top).max(0) as u32;
    if width < 120 || height < 120 {
        return BOOL(1);
    }

    state.windows.push(WindowInfo {
        hwnd: hwnd.0 as isize,
        title,
        width,
        height,
    });

    BOOL(1)
}

/// Enumerate visible, non-minimized, non-cloaked application windows.
pub fn enumerate_app_windows(max_windows: usize) -> Vec<WindowInfo> {
    let mut state = EnumState {
        windows: Vec::new(),
        max_windows,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_windows_proc),
            LPARAM(&mut state as *mut EnumState as isize),
        );
    }
    state.windows
}

/// Capture a single window into an RGBA8 buffer using PrintWindow.
fn capture_window_rgba(hwnd_raw: isize, monitor_id: u32) -> Option<CapturedFrame> {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width < 16 || height < 16 {
            return None;
        }

        let mem_dc = CreateCompatibleDC(HDC::default());
        if mem_dc.is_invalid() {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // Top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbitmap = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
            Ok(hb) if !hb.is_invalid() && !bits_ptr.is_null() => hb,
            _ => {
                let _ = DeleteDC(mem_dc);
                return None;
            }
        };

        let old_obj = SelectObject(mem_dc, hbitmap);

        // PW_RENDERFULLCONTENT (2) captures hardware-accelerated / DWM-composed windows (Chrome, VS Code, etc.).
        let mut ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(2)).as_bool();
        if !ok {
            ok = PrintWindow(hwnd, mem_dc, PRINT_WINDOW_FLAGS(0)).as_bool();
        }

        let result = if ok {
            const MAX_W: u32 = 1280;
            const MAX_H: u32 = 960;
            let (out_w, out_h) = if width <= MAX_W && height <= MAX_H {
                (width, height)
            } else {
                let scale = (MAX_W as f32 / width as f32).min(MAX_H as f32 / height as f32);
                (
                    ((width as f32 * scale) as u32).max(16),
                    ((height as f32 * scale) as u32).max(16),
                )
            };

            let src_len = (width * height * 4) as usize;
            let src = std::slice::from_raw_parts(bits_ptr as *const u8, src_len);
            let mut rgba = vec![0u8; (out_w * out_h * 4) as usize];

            if out_w == width && out_h == height {
                for (dst_px, src_px) in rgba.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 255;
                }
            } else {
                for y in 0..out_h {
                    let sy = (y * height / out_h) as usize;
                    let src_row = sy * width as usize * 4;
                    let dst_row = (y * out_w) as usize * 4;
                    for x in 0..out_w {
                        let sx = (x * width / out_w) as usize * 4;
                        let s_idx = src_row + sx;
                        let d_idx = dst_row + (x as usize * 4);
                        rgba[d_idx] = src[s_idx + 2];
                        rgba[d_idx + 1] = src[s_idx + 1];
                        rgba[d_idx + 2] = src[s_idx];
                        rgba[d_idx + 3] = 255;
                    }
                }
            }
            Some(CapturedFrame {
                data: rgba,
                width: out_w,
                height: out_h,
                monitor_id,
            })
        } else {
            None
        };

        SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbitmap);
        let _ = DeleteDC(mem_dc);

        result
    }
}

/// Background multi-window capturer.
pub struct WindowCapturer {
    windows: Arc<Mutex<Vec<WindowInfo>>>,
    frames: Arc<Mutex<HashMap<isize, (u64, CapturedFrame)>>>,
    stop: Arc<AtomicBool>,
}

impl WindowCapturer {
    pub fn new(initial_windows: Vec<WindowInfo>) -> Self {
        let windows = Arc::new(Mutex::new(initial_windows));
        let frames: Arc<Mutex<HashMap<isize, (u64, CapturedFrame)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let w_clone = Arc::clone(&windows);
        let f_clone = Arc::clone(&frames);
        let s_clone = Arc::clone(&stop);

        std::thread::spawn(move || {
            let mut gen_counter: u64 = 1;
            while !s_clone.load(Ordering::Relaxed) {
                let list = {
                    let guard = w_clone.lock().unwrap();
                    guard.clone()
                };

                for (idx, win) in list.iter().enumerate() {
                    if s_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(frame) = capture_window_rgba(win.hwnd, idx as u32) {
                        let mut f_guard = f_clone.lock().unwrap();
                        f_guard.insert(win.hwnd, (gen_counter, frame));
                        gen_counter = gen_counter.wrapping_add(1);
                    }
                }

                std::thread::sleep(Duration::from_millis(33));
            }
        });

        Self {
            windows,
            frames,
            stop,
        }
    }

    pub fn set_windows(&self, new_windows: Vec<WindowInfo>) {
        if let Ok(mut guard) = self.windows.lock() {
            *guard = new_windows;
        }
        if let Ok(mut f_guard) = self.frames.lock() {
            f_guard.clear();
        }
    }

    pub fn take_latest_frame(&self, hwnd: isize, last_gen: &mut u64) -> Option<CapturedFrame> {
        let mut guard = self.frames.lock().ok()?;
        let (frame_gen, _) = guard.get(&hwnd)?;
        if *frame_gen <= *last_gen {
            return None;
        }
        let (g, frame) = guard.remove(&hwnd)?;
        *last_gen = g;
        Some(frame)
    }
}

impl Drop for WindowCapturer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Forward a mouse click at normalized (u, v) coordinates onto a tracked window,
/// then restore the cursor back to its previous position.
pub fn click_window_at_uv(hwnd_raw: isize, u: f32, v: f32, right_button: bool) {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let w = (rect.right - rect.left).max(1) as f32;
        let h = (rect.bottom - rect.top).max(1) as f32;
        let tx = rect.left + (u.clamp(0.0, 1.0) * w) as i32;
        let ty = rect.top + (v.clamp(0.0, 1.0) * h) as i32;

        let mut saved = POINT::default();
        let has_saved = GetCursorPos(&mut saved).is_ok();

        let _ = SetForegroundWindow(hwnd);
        let _ = SetCursorPos(tx, ty);

        let (down_flag, up_flag) = if right_button {
            (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP)
        } else {
            (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP)
        };

        let inputs = [
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: down_flag,
                        ..Default::default()
                    },
                },
            },
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: up_flag,
                        ..Default::default()
                    },
                },
            },
        ];
        SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);

        if has_saved {
            let _ = SetCursorPos(saved.x, saved.y);
        }
    }
}

/// Forward a mouse wheel scroll at normalized (u, v) coordinates onto a tracked window,
/// then restore the cursor back to its previous position.
pub fn scroll_window_at_uv(hwnd_raw: isize, u: f32, v: f32, wheel_delta: i32) {
    let hwnd = HWND(hwnd_raw as *mut _);
    unsafe {
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let w = (rect.right - rect.left).max(1) as f32;
        let h = (rect.bottom - rect.top).max(1) as f32;
        let tx = rect.left + (u.clamp(0.0, 1.0) * w) as i32;
        let ty = rect.top + (v.clamp(0.0, 1.0) * h) as i32;

        let mut saved = POINT::default();
        let has_saved = GetCursorPos(&mut saved).is_ok();

        let _ = SetCursorPos(tx, ty);
        let input = [INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    mouseData: wheel_delta as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    ..Default::default()
                },
            },
        }];
        SendInput(&input, std::mem::size_of::<INPUT>() as i32);

        if has_saved {
            let _ = SetCursorPos(saved.x, saved.y);
        }
    }
}
