//! Screen capture: freeze the virtual desktop, pick a region or window on a GDI overlay,
//! then copy, save and open the shot in the editor.

use std::io::Write;
use std::path::{Path, PathBuf};

use windows::core::{w, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTimeAsFileTime};
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::decode::{self, Format, Image};
use crate::{app, clipboard, shell};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Region,
    Window,
    Full,
}

/// Pointer travel, in pixels, that turns a click into a drag.
const DRAG: i32 = 4;
/// COLORREF is 0x00BBGGRR.
const ACCENT: COLORREF = COLORREF(0x00ff_9c3d);

pub fn run(mode: Mode) -> Result<(), String> {
    // Held while picking, so that repeated hotkeys do not stack overlays.
    let guard = unsafe { CreateMutexW(None, false, w!("Local\\SVEGOverlay")) }
        .map_err(|e| e.message())?;
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    let image = grab(mode);
    unsafe {
        let _ = CloseHandle(guard);
    }
    match image? {
        Some(image) => finish(image),
        None => Ok(()),
    }
}

/// `None` when the user cancelled. Frees every screen-sized buffer before returning.
fn grab(mode: Mode) -> Result<Option<Image>, String> {
    let fail = |e: windows::core::Error| format!("Could not capture the screen.\n{}", e.message());
    let metric = |m| unsafe { GetSystemMetrics(m) };
    let origin = (metric(SM_XVIRTUALSCREEN), metric(SM_YVIRTUALSCREEN));
    let (w, h) = (metric(SM_CXVIRTUALSCREEN), metric(SM_CYVIRTUALSCREEN));
    let shot = Surface::new(w, h).map_err(fail)?;
    unsafe {
        let screen = GetDC(None);
        let copied = BitBlt(
            shot.dc,
            0,
            0,
            w,
            h,
            Some(screen),
            origin.0,
            origin.1,
            SRCCOPY | CAPTUREBLT,
        );
        ReleaseDC(None, screen);
        copied.map_err(fail)?;
        let _ = GdiFlush();
    }
    let all = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    let picked = match mode {
        Mode::Full => Some(all),
        _ => overlay(&shot, origin, mode).map_err(fail)?,
    };
    picked
        .map(|r| crop(shot.pixels(), w as u32, r))
        .transpose()
}

/// A top-down 32-bit DIB section selected into its own DC.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Surface {
    fn new(w: i32, h: i32) -> windows::core::Result<Surface> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e);
                }
            };
            let old = SelectObject(dc, bitmap.into());
            Ok(Surface {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                w,
                h,
            })
        }
    }

    fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.w as usize * self.h as usize * 4) }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, self.w as usize * self.h as usize * 4) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// The selection spanned by two pixels, both included.
fn normalize(a: (i32, i32), b: (i32, i32)) -> RECT {
    RECT {
        left: a.0.min(b.0),
        top: a.1.min(b.1),
        right: a.0.max(b.0) + 1,
        bottom: a.1.max(b.1) + 1,
    }
}

/// Cuts `r` (clipped to the picture) out of a BGRA buffer `width` pixels wide, made opaque.
fn crop(pixels: &[u8], width: u32, r: RECT) -> Result<Image, String> {
    let height = (pixels.len() / 4 / width as usize) as i32;
    let x = r.left.clamp(0, width as i32);
    let y = r.top.clamp(0, height);
    let w = (r.right.clamp(0, width as i32) - x).max(0) as u32;
    let h = (r.bottom.clamp(0, height) - y).max(0) as u32;
    let mut out = Image::new(w, h)?;
    let stride = width as usize * 4;
    for (row, line) in out.pixels.chunks_exact_mut(w as usize * 4).enumerate() {
        let at = (y as usize + row) * stride + x as usize * 4;
        line.copy_from_slice(&pixels[at..at + line.len()]);
        for px in line.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Ok(out)
}

/// Visible top-level windows, front first, in picture coordinates.
fn windows_list(origin: (i32, i32)) -> Vec<RECT> {
    unsafe extern "system" fn each(hwnd: HWND, out: LPARAM) -> BOOL {
        let out = &mut *(out.0 as *mut Vec<RECT>);
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4);
        // Click-through windows are invisible overlays, not something to capture.
        let through = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0;
        if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() && cloaked == 0 && !through
        {
            let mut r = RECT::default();
            let size = size_of::<RECT>() as u32;
            let framed = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut r as *mut RECT).cast(),
                size,
            );
            if framed.is_ok() || GetWindowRect(hwnd, &mut r).is_ok() {
                out.push(r);
            }
        }
        true.into()
    }
    let mut found: Vec<RECT> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut found as *mut _ as isize));
    }
    for r in &mut found {
        r.left -= origin.0;
        r.right -= origin.0;
        r.top -= origin.1;
        r.bottom -= origin.1;
    }
    found.retain(|r| r.right > r.left && r.bottom > r.top);
    found
}

fn window_at(windows: &[RECT], p: (i32, i32)) -> Option<RECT> {
    windows
        .iter()
        .find(|r| p.0 >= r.left && p.0 < r.right && p.1 >= r.top && p.1 < r.bottom)
        .copied()
}

/// What the overlay shows on top of the dimmed picture.
#[derive(Clone, Copy, Default)]
struct Shown {
    selection: Option<RECT>,
    label: RECT,
}

/// Places the size readout below the pointer, inside the pointer's monitor.
fn label_at(p: (i32, i32), origin: (i32, i32)) -> (RECT, i32) {
    let screen = POINT {
        x: p.0 + origin.0,
        y: p.1 + origin.1,
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        let monitor = MonitorFromPoint(screen, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(monitor, &mut info);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    let s = |v: i32| v * dpi as i32 / 96;
    let (w, h, gap) = (s(104), s(24), s(16));
    let right = info.rcMonitor.right - origin.0;
    let bottom = info.rcMonitor.bottom - origin.1;
    let x = if p.0 + gap + w > right {
        p.0 - gap - w
    } else {
        p.0 + gap
    };
    let y = if p.1 + gap + h > bottom {
        p.1 - gap - h
    } else {
        p.1 + gap
    };
    let r = RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    (r, s(13))
}

unsafe fn paint(hwnd: HWND, shot: &Surface, dim: &Surface, back: &Surface, shown: Shown, px: i32) {
    let mut ps = PAINTSTRUCT::default();
    let screen = BeginPaint(hwnd, &mut ps);
    let u = ps.rcPaint;
    let (x, y, w, h) = (u.left, u.top, u.right - u.left, u.bottom - u.top);
    let _ = BitBlt(back.dc, x, y, w, h, Some(dim.dc), x, y, SRCCOPY);
    if let Some(r) = shown.selection {
        let _ = BitBlt(
            back.dc,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            Some(shot.dc),
            r.left,
            r.top,
            SRCCOPY,
        );
        let brush = CreateSolidBrush(ACCENT);
        let mut edge = r;
        for _ in 0..2 {
            FrameRect(back.dc, &edge, brush);
            let _ = InflateRect(&mut edge, -1, -1);
        }
        let _ = DeleteObject(brush.into());
        let black = CreateSolidBrush(COLORREF(0x0020_1c1a));
        let mut label = shown.label;
        FillRect(back.dc, &label, black);
        let _ = DeleteObject(black.into());
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let old = SelectObject(back.dc, font.into());
        SetBkMode(back.dc, TRANSPARENT);
        SetTextColor(back.dc, COLORREF(0x00ff_ffff));
        let mut text: Vec<u16> = format!("{} \u{d7} {}", r.right - r.left, r.bottom - r.top)
            .encode_utf16()
            .collect();
        DrawTextW(
            back.dc,
            &mut text,
            &mut label,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        SelectObject(back.dc, old);
        let _ = DeleteObject(font.into());
    }
    let _ = BitBlt(screen, x, y, w, h, Some(back.dc), x, y, SRCCOPY);
    let _ = EndPaint(hwnd, &ps);
}

/// Takes the keyboard even when another process is in the foreground, as after a hotkey.
fn force_foreground(hwnd: HWND) {
    unsafe {
        let front = GetForegroundWindow();
        let other = GetWindowThreadProcessId(front, None);
        let me = GetCurrentThreadId();
        // Sharing input with a hung window would hang the overlay with it.
        let attached = other != 0
            && other != me
            && !IsHungAppWindow(front).as_bool()
            && AttachThreadInput(me, other, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        if attached {
            let _ = AttachThreadInput(me, other, false);
        }
    }
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, w, l)
}

fn overlay(shot: &Surface, origin: (i32, i32), mode: Mode) -> windows::core::Result<Option<RECT>> {
    let windows = windows_list(origin);
    let mut dim = Surface::new(shot.w, shot.h)?;
    for (d, s) in dim.pixels_mut().iter_mut().zip(shot.pixels()) {
        *d = ((*s as u16 * 9) >> 4) as u8;
    }
    let back = Surface::new(shot.w, shot.h)?;
    let hwnd = unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(overlay_proc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_CROSS)?,
            lpszClassName: w!("SVEGOverlay"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("SVEG capture"),
            WS_POPUP,
            origin.0,
            origin.1,
            shot.w,
            shot.h,
            None,
            None,
            Some(instance),
            None,
        )?;
        let off = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&off as *const BOOL).cast(),
            4,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        force_foreground(hwnd);
        hwnd
    };

    let mut pointer = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pointer);
    }
    let mut at = (pointer.x - origin.0, pointer.y - origin.1);
    let mut start: Option<(i32, i32)> = None;
    let mut dragging = false;
    let mut shown = Shown::default();
    let mut px = 13;
    let mut timed = std::env::var_os("SVEG_TIMING").is_none();
    let mut picked = None;
    let mut refresh = true;
    let mut msg = MSG::default();
    loop {
        if refresh {
            let selection = match start {
                Some(from) if dragging => Some(normalize(from, at)),
                _ => window_at(&windows, at),
            }
            .and_then(|r| {
                let mut out = RECT::default();
                let all = normalize((0, 0), (shot.w - 1, shot.h - 1));
                unsafe { IntersectRect(&mut out, &r, &all) }
                    .as_bool()
                    .then_some(out)
            });
            let (label, font) = label_at(at, origin);
            px = font;
            unsafe {
                for r in [shown.selection, selection].into_iter().flatten() {
                    // Most moves keep the hovered window, so only the label changes.
                    if shown.selection != selection {
                        let _ = InvalidateRect(Some(hwnd), Some(&r), false);
                    }
                }
                let _ = InvalidateRect(Some(hwnd), Some(&shown.label), false);
                let _ = InvalidateRect(Some(hwnd), Some(&label), false);
            }
            shown = Shown { selection, label };
            refresh = false;
        }
        if unsafe { !IsWindow(Some(hwnd)).as_bool() || GetMessageW(&mut msg, None, 0, 0).0 <= 0 } {
            break;
        }
        let point = (msg.lParam.0 as i16 as i32, (msg.lParam.0 >> 16) as i16 as i32);
        match msg.message {
            WM_PAINT if msg.hwnd == hwnd => {
                unsafe { paint(hwnd, shot, &dim, &back, shown, px) };
                if !timed {
                    timed = true;
                    report_overlay_time();
                }
            }
            WM_MOUSEMOVE => {
                at = point;
                if let Some(from) = start {
                    let far = (at.0 - from.0).abs() > DRAG || (at.1 - from.1).abs() > DRAG;
                    dragging |= mode == Mode::Region && far;
                }
                refresh = true;
            }
            WM_LBUTTONDOWN => {
                at = point;
                start = Some(at);
                dragging = false;
                unsafe {
                    SetCapture(hwnd);
                }
                refresh = true;
            }
            WM_LBUTTONUP => {
                at = point;
                // A release without its press belongs to whatever opened the overlay.
                if start.is_some() {
                    picked = match start {
                        Some(from) if dragging => Some(normalize(from, at)),
                        _ => window_at(&windows, at),
                    };
                    start = None;
                    if picked.is_some() {
                        break;
                    }
                }
            }
            WM_RBUTTONUP => break,
            WM_KEYDOWN | WM_SYSKEYDOWN => match VIRTUAL_KEY(msg.wParam.0 as u16) {
                VK_ESCAPE => break,
                VK_RETURN if mode == Mode::Region => {
                    picked = Some(normalize((0, 0), (shot.w - 1, shot.h - 1)));
                    break;
                }
                // Alt+F4.
                _ => unsafe {
                    DispatchMessageW(&msg);
                },
            },
            _ => unsafe {
                DispatchMessageW(&msg);
            },
        }
    }
    unsafe {
        let _ = ReleaseCapture();
        let _ = DestroyWindow(hwnd);
    }
    Ok(picked)
}

/// Prints the time from process start to the first overlay frame.
fn report_overlay_time() {
    let mut times = [FILETIME::default(); 4];
    let [start, exit, kernel, user] = &mut times;
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), start, exit, kernel, user).is_err() {
            return;
        }
        let now = GetSystemTimeAsFileTime();
        let ticks = |t: &FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        eprintln!("overlay: {} ms", (ticks(&now) - ticks(start)) / 10_000);
    }
}

fn screenshots_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("SVEG_CAPTURE_DIR") {
        return Ok(dir.into());
    }
    unsafe {
        let path: PWSTR = SHGetKnownFolderPath(&FOLDERID_Screenshots, KF_FLAG_CREATE, None)
            .map_err(|e| e.message())?;
        let dir = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        dir.map(PathBuf::from).map_err(|e| e.to_string())
    }
}

/// Writes a new file named after `stamp`; an existing one is never replaced.
fn save_new(dir: &Path, stamp: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("SVEG {stamp}.png")
        } else {
            format!("SVEG {stamp} ({n}).png")
        };
        let path = dir.join(name);
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                if let Err(e) = file.write_all(bytes) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(e);
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e),
        }
    }
}

fn save(image: &Image) -> Result<PathBuf, String> {
    let t = unsafe { GetLocalTime() };
    let stamp = format!(
        "{:04}-{:02}-{:02} {:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    let bytes = decode::encode(image, Format::Png)?;
    save_new(&screenshots_dir()?, &stamp, &bytes).map_err(|e| e.to_string())
}

fn finish(image: Image) -> Result<(), String> {
    // The clipboard needs an owner window. It stays alive and in the foreground so that the
    // editor opens in front.
    let owner = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            w!("STATIC"),
            PCWSTR::null(),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        )
    }
    .map_err(|e| e.message())?;
    force_foreground(owner);
    let copied = clipboard::set_image(owner, &image);
    let path = match save(&image) {
        Ok(path) => Some(path),
        Err(e) => {
            shell::error_box(&format!("The screenshot could not be saved.\n{e}"));
            None
        }
    };
    if let Err(e) = copied {
        shell::error_box(&format!("The screenshot could not be copied.\n{e}"));
    }
    app::run(app::Nav::Editor {
        image,
        path,
        capture: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_is_normalised() {
        let r = normalize((30, -5), (10, 20));
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, -5, 31, 21));
        assert_eq!(normalize((3, 3), (3, 3)).right, 4);
    }

    #[test]
    fn crop_clips_and_makes_opaque() {
        // 3x2, the blue channel numbers the pixels.
        let pixels: Vec<u8> = (0..6u8).flat_map(|i| [i, 0, 0, 0]).collect();
        let out = crop(&pixels, 3, normalize((1, 0), (9, 9))).unwrap();
        assert_eq!((out.width, out.height), (2, 2));
        let got: Vec<u8> = out.pixels.chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(got, [1, 2, 4, 5]);
        assert!(out.pixels.chunks_exact(4).all(|p| p[3] == 255));
        assert!(crop(&pixels, 3, normalize((5, 5), (9, 9))).is_err());
    }

    #[test]
    fn front_window_wins() {
        let windows = [normalize((5, 5), (9, 9)), normalize((0, 0), (20, 20))];
        assert_eq!(window_at(&windows, (6, 6)), Some(windows[0]));
        assert_eq!(window_at(&windows, (1, 1)), Some(windows[1]));
        assert_eq!(window_at(&windows, (50, 1)), None);
    }

    #[test]
    fn saving_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("sveg-shots-{}", std::process::id()));
        let a = save_new(&dir, "2026-01-02 030405", b"a").unwrap();
        let b = save_new(&dir, "2026-01-02 030405", b"b").unwrap();
        assert_eq!(a.file_name().unwrap(), "SVEG 2026-01-02 030405.png");
        assert_eq!(b.file_name().unwrap(), "SVEG 2026-01-02 030405 (2).png");
        assert_eq!(std::fs::read(&a).unwrap(), b"a");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
