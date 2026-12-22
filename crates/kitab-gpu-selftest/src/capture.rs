//! Capture a window's own pixels: `PrintWindow` with full content (the window
//! is GPU-composed, so a plain `WM_PRINT` would be black), falling back to
//! copying the screen when the desktop compositor refuses.

use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, ClientToScreen, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::core::BOOL;
// PrintWindow is declared with XPS, not with GDI, in the windows crate.
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowThreadProcessId, HWND_TOPMOST, IsWindowVisible,
    PostMessageW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
    SetWindowPos, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
};

use crate::shared::{is_green, pixel_at};

/// A window's client area, top-down BGRA.
pub struct Capture {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub method: &'static str,
}

impl Capture {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        pixel_at(
            &self.bgra,
            self.width,
            x.min(self.width - 1),
            y.min(self.height - 1),
        )
    }

    /// Fraction of a 4-pixel grid that is the green we cleared the shared
    /// texture to. A whole client area of it means the quad covered the window.
    pub fn green_fraction(&self) -> f32 {
        let mut total = 0u32;
        let mut green = 0u32;
        let mut y = 0;
        while y < self.height {
            let mut x = 0;
            while x < self.width {
                total += 1;
                if is_green(self.pixel(x, y)) {
                    green += 1;
                }
                x += 4;
            }
            y += 4;
        }
        if total == 0 {
            0.0
        } else {
            green as f32 / total as f32
        }
    }
}

static TARGET_PID: AtomicU32 = AtomicU32::new(0);
static FOUND: AtomicIsize = AtomicIsize::new(0);

/// The first visible top-level window of this process with a client area.
pub fn find_window() -> Option<HWND> {
    find_window_of(std::process::id())
}

/// Wheel the window at its centre, `notches` times (positive scrolls down).
///
/// The reader draws page `n + 1` only after a scroll, so this is how a window
/// capture can reach a page the GPU drew: the first pages come from the CPU
/// while the renderer opens (decisions D20).
pub unsafe fn scroll(window: HWND, notches: i32) -> bool {
    scroll_by(window, notches, 60)
}

/// As [`scroll`], with the pause between notches chosen by the caller: a short
/// pause floods the reader with requests, which is how pages get skipped.
pub unsafe fn scroll_by(window: HWND, notches: i32, delay_ms: u64) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(window, &mut rect) }.is_err() {
        return false;
    }
    let mut point = POINT {
        x: rect.right / 2,
        y: rect.bottom / 2,
    };
    if !unsafe { ClientToScreen(window, &mut point) }.as_bool() {
        return false;
    }
    let lparam = ((point.y as u32 & 0xFFFF) << 16) | (point.x as u32 & 0xFFFF);
    for _ in 0..notches.abs() {
        // One notch is 120 units; scrolling up is negative, and a wheel event
        // needs the screen position in lParam.
        let delta: u16 = if notches > 0 { 0xFF88 } else { 0x78 };
        let wparam = (u32::from(delta) << 16) as usize;
        let posted = unsafe {
            PostMessageW(
                Some(window),
                WM_MOUSEWHEEL,
                WPARAM(wparam),
                LPARAM(lparam as isize),
            )
        };
        if posted.is_err() {
            return false;
        }
        if delay_ms > 0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        }
    }
    true
}

/// Press the reader's zoom-in binding (`ctrl-=`) on the window.
///
/// Zooming asks the reader for pages at a new scale, which is how a capture can
/// observe the GPU drawing: the pages already on screen came from the CPU while
/// the renderer was opening (decisions D20).
pub unsafe fn zoom_in(window: HWND) -> bool {
    const VK_CONTROL: usize = 0x11;
    const VK_OEM_PLUS: usize = 0xBB;
    let keys = [
        (WM_KEYDOWN, VK_CONTROL),
        (WM_KEYDOWN, VK_OEM_PLUS),
        (WM_KEYUP, VK_OEM_PLUS),
        (WM_KEYUP, VK_CONTROL),
    ];
    for (message, key) in keys {
        let posted = unsafe { PostMessageW(Some(window), message, WPARAM(key), LPARAM(0)) };
        if posted.is_err() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    true
}
/// Wheel with the Ctrl key down at the window's centre: the reader zooms.
///
/// gpui reads the control flag out of the wheel message itself (`MK_CONTROL`),
/// so this works on a window that was never focused — which is how a script can
/// take the zoom path (decisions D20/D21: keyboard shortcuts need focus, this
/// does not).
/// Put the window above the others without taking focus (a window that other
/// windows cover does not get frames, which makes timing look wrong).
pub unsafe fn topmost(window: HWND) -> bool {
    unsafe {
        SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        )
    }
    .is_ok()
}

pub unsafe fn zoom_wheel(window: HWND, notches: i32) -> bool {
    zoom_wheel_by(window, notches, 120)
}

/// As [`zoom_wheel`], with the pause between notches chosen by the caller: a
/// short pause is the continuous zoom a trackpad or a held key produces.
pub unsafe fn zoom_wheel_by(window: HWND, notches: i32, delay_ms: u64) -> bool {
    for _ in 0..notches.abs() {
        if !unsafe { zoom_wheel_units_by(window, notches.signum() * 120, delay_ms) } {
            return false;
        }
    }
    true
}

/// Like [`zoom_wheel_by`], but with the wheel delta in Windows units instead of
/// whole notches. Allows replaying slow wheel/touchpad zoom without changing
/// the application's input handling.
pub unsafe fn zoom_wheel_units_by(window: HWND, units: i32, delay_ms: u64) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(window, &mut rect) }.is_err() {
        return false;
    }
    let mut point = POINT {
        x: rect.right / 2,
        y: rect.bottom / 2,
    };
    if !unsafe { ClientToScreen(window, &mut point) }.as_bool() {
        return false;
    }
    let lparam = ((point.y as u32 & 0xFFFF) << 16) | (point.x as u32 & 0xFFFF);
    let delta = units as i16 as u16;
    // Low word: MK_CONTROL.
    let wparam = ((u32::from(delta) << 16) | 0x0008) as usize;
    let posted = unsafe {
        PostMessageW(
            Some(window),
            WM_MOUSEWHEEL,
            WPARAM(wparam),
            LPARAM(lparam as isize),
        )
    };
    if posted.is_err() {
        return false;
    }
    if delay_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
    }
    true
}
/// Click at `(x, y)` in client coordinates, so the view under it takes focus.
/// Move the pointer over the window without pressing anything: enough for a
/// repaint, which is what shows whether the reader only updates on input.
pub unsafe fn hover(window: HWND, x: i32, y: i32) -> bool {
    hover_with(window, x, y, 0)
}

/// As [`hover`], with `delay_ms` between repeats (a few moves in a row, like a
/// pointer wandering over the page).
pub unsafe fn hover_with(window: HWND, x: i32, y: i32, delay_ms: u64) -> bool {
    let mut point = POINT { x, y };
    if !unsafe { ClientToScreen(window, &mut point) }.as_bool() {
        return false;
    }
    let lparam = (((point.y as u32) & 0xFFFF) << 16) | ((point.x as u32) & 0xFFFF);
    let posted = unsafe {
        PostMessageW(
            Some(window),
            WM_MOUSEMOVE,
            WPARAM(0),
            LPARAM(lparam as isize),
        )
    };
    if posted.is_err() {
        return false;
    }
    std::thread::sleep(std::time::Duration::from_millis(delay_ms.max(20)));
    true
}

pub unsafe fn click(window: HWND, x: i32, y: i32) -> bool {
    let mut point = POINT { x, y };
    if !unsafe { ClientToScreen(window, &mut point) }.as_bool() {
        return false;
    }
    let lparam = (((point.y as u32) & 0xFFFF) << 16) | ((point.x as u32) & 0xFFFF);
    let messages = [
        (WM_MOUSEMOVE, WPARAM(0)),
        (WM_LBUTTONDOWN, WPARAM(0x0001)),
        (WM_LBUTTONUP, WPARAM(0)),
    ];
    for (message, wparam) in messages {
        let posted =
            unsafe { PostMessageW(Some(window), message, wparam, LPARAM(lparam as isize)) };
        if posted.is_err() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    true
}
/// Bring the window to the foreground so it receives the posted keys.
pub unsafe fn focus(window: HWND) -> bool {
    unsafe { SetForegroundWindow(window).as_bool() }
}
/// Resize the window, keeping its position and z-order.
///
/// A fit-width reader lays the page out at a new scale, which makes it ask the
/// engine for new page sizes, and those are drawn after the renderer opened
/// (decisions D20).
pub unsafe fn resize(window: HWND, width: i32, height: i32) -> bool {
    let resized = unsafe {
        SetWindowPos(
            window,
            None,
            0,
            0,
            width,
            height,
            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    };
    resized.is_ok()
}
/// The first visible top-level window of `pid` with a client area.
pub fn find_window_of(pid: u32) -> Option<HWND> {
    TARGET_PID.store(pid, Ordering::Relaxed);
    FOUND.store(0, Ordering::Relaxed);
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(0));
    }
    let found = FOUND.load(Ordering::Relaxed);
    if found == 0 {
        None
    } else {
        Some(HWND(found as *mut c_void))
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, _param: LPARAM) -> BOOL {
    let pid = TARGET_PID.load(Ordering::Relaxed);
    let mut window_pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut window_pid)) };
    if window_pid == pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        let mut rect = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut rect) }.is_ok()
            && rect.right - rect.left > 64
            && rect.bottom - rect.top > 64
        {
            FOUND.store(hwnd.0 as isize, Ordering::Relaxed);
            return BOOL(0);
        }
    }
    BOOL(1)
}

/// Capture the client area of `hwnd`.
pub fn capture(hwnd: HWND) -> Option<Capture> {
    unsafe {
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect).ok()?;
        let width = (rect.right - rect.left).max(1) as u32;
        let height = (rect.bottom - rect.top).max(1) as u32;

        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height: rows top-down, as every other image here.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(Some(screen), &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        let old = SelectObject(mem, HGDIOBJ(dib.0));

        let mut method = "screen copy";
        // Client-only first (PW_CLIENTONLY | PW_RENDERFULLCONTENT): with GPU
        // composition a plain WM_PRINT comes back black, but full-content
        // rendering does work, and then the capture is exactly the client area
        // with no caption bar painted over it. Older compositors only honour the
        // full-window form, so that is the fallback.
        let mut printed = false;
        for (flags, name) in [(3u32, "PrintWindow client"), (2u32, "PrintWindow window")] {
            if bits.is_null() {
                break;
            }
            std::ptr::write_bytes(bits as *mut u8, 0, (width * height * 4) as usize);
            let ok = PrintWindow(hwnd, mem, PRINT_WINDOW_FLAGS(flags)).as_bool();
            if ok && !is_blank(bits, width, height) {
                method = name;
                printed = true;
                break;
            }
        }
        if !printed {
            // The window is on screen in front of the desktop, so the screen copy
            // sees its pixels too. (PrintWindow is preferred: it works covered.)
            let mut origin = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(hwnd, &mut origin);
            let _ = BitBlt(
                mem,
                0,
                0,
                width as i32,
                height as i32,
                Some(screen),
                origin.x,
                origin.y,
                SRCCOPY,
            );
            method = "screen copy";
        }

        let mut bgra = vec![0u8; (width * height * 4) as usize];
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(bits as *const u8, bgra.as_mut_ptr(), bgra.len());
        }
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);

        Some(Capture {
            width,
            height,
            bgra,
            method,
        })
    }
}

/// Whether every pixel is zero: PrintWindow "succeeded" but drew nothing, which
/// is what a GPU-composited window does for an unsupported flag combination.
unsafe fn is_blank(bits: *mut c_void, width: u32, height: u32) -> bool {
    let bytes = (width as usize) * (height as usize) * 4;
    let slice = unsafe { std::slice::from_raw_parts(bits as *const u8, bytes) };
    slice
        .chunks_exact(4)
        .all(|pixel| pixel[0] == 0 && pixel[3] == 0)
}
