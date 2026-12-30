//! The window, its message loop and the switching between views.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U;
use windows::Win32::Graphics::Direct2D::ID2D1HwndRenderTarget;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::decode::Image;
use crate::gfx::{Gfx, Painter, BG, BG_RGB};
use crate::{editor, gallery, shell, viewer};

/// A request to switch views.
pub enum Nav {
    /// Show a file; `None` shows the empty viewer.
    Viewer(Option<PathBuf>),
    Gallery {
        dir: PathBuf,
        selected: Option<PathBuf>,
    },
    Editor {
        image: Image,
        path: Option<PathBuf>,
        /// A shot just taken by SVEG, so saving may overwrite its own file.
        capture: bool,
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseButton {
    None,
    Left,
    Right,
    Middle,
}

/// Position in physical pixels of the client area.
#[derive(Clone, Copy, Debug)]
pub struct Mouse {
    pub x: f32,
    pub y: f32,
    pub button: MouseButton,
    pub mods: Mods,
}

#[derive(Clone, Copy, Debug)]
pub enum Event {
    /// The mouse is captured until `MouseUp`.
    MouseDown(Mouse),
    MouseUp(Mouse),
    MouseMove(Mouse),
    DoubleClick(Mouse),
    MouseLeave,
    /// The capture was taken away mid-drag (alt-tab, dialog).
    CaptureLost,
    /// `delta` is in notches; positive scrolls away from the user.
    Wheel {
        x: f32,
        y: f32,
        delta: f32,
        mods: Mods,
    },
    Key {
        key: VIRTUAL_KEY,
        mods: Mods,
    },
    /// Typed text; control characters such as backspace arrive here too.
    Char(char),
    Timer(usize),
    Resize,
    DpiChanged,
    /// Drop every `ID2D1Bitmap` and other device resource.
    DeviceLost,
    /// A `WM_APP` or higher message, e.g. posted by a worker thread.
    App {
        msg: u32,
        wparam: usize,
        lparam: isize,
    },
}

pub trait View {
    fn paint(&mut self, cx: &mut Cx, p: &Painter);
    fn event(&mut self, cx: &mut Cx, ev: Event);
    /// Return false to keep the window open, e.g. to protect unsaved edits.
    fn can_close(&mut self, _cx: &mut Cx) -> bool {
        true
    }
}

/// What a view can do with its window.
pub struct Cx {
    pub hwnd: HWND,
    pub gfx: Gfx,
    size: (f32, f32),
    nav: Option<Nav>,
    cursor: PCWSTR,
    /// Placement to restore when leaving fullscreen.
    windowed: Option<WINDOWPLACEMENT>,
}

impl Cx {
    /// Client size in physical pixels.
    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    pub fn scale(&self) -> f32 {
        self.gfx.scale
    }

    pub fn go(&mut self, nav: Nav) {
        self.nav = Some(nav);
    }

    pub fn close(&self) {
        unsafe {
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    pub fn invalidate(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// Repeats until `kill_timer`.
    pub fn set_timer(&self, id: usize, ms: u32) {
        unsafe {
            SetTimer(Some(self.hwnd), id, ms, None);
        }
    }

    pub fn kill_timer(&self, id: usize) {
        unsafe {
            let _ = KillTimer(Some(self.hwnd), id);
        }
    }

    pub fn set_title(&self, title: &str) {
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(shell::wide(title).as_ptr()));
        }
    }

    /// An `IDC_*` cursor for the client area.
    pub fn set_cursor(&mut self, cursor: PCWSTR) {
        if self.cursor != cursor {
            self.cursor = cursor;
            unsafe {
                SetCursor(LoadCursorW(None, cursor).ok());
            }
        }
    }

    pub fn confirm(&self, text: &str) -> bool {
        shell::confirm(self.hwnd, text)
    }

    /// The pixel size of the monitor showing the window.
    pub fn monitor_size(&self) -> (u32, u32) {
        let r = monitor_info(self.hwnd).rcMonitor;
        ((r.right - r.left) as u32, (r.bottom - r.top) as u32)
    }

    pub fn is_fullscreen(&self) -> bool {
        self.windowed.is_some()
    }

    pub fn toggle_fullscreen(&mut self) {
        unsafe {
            let style = GetWindowLongPtrW(self.hwnd, GWL_STYLE) as u32;
            if let Some(placement) = self.windowed.take() {
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    (style | WS_OVERLAPPEDWINDOW.0) as isize,
                );
                let _ = SetWindowPlacement(self.hwnd, &placement);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED,
                );
            } else {
                let mut placement = WINDOWPLACEMENT {
                    length: size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if GetWindowPlacement(self.hwnd, &mut placement).is_err() {
                    return;
                }
                self.windowed = Some(placement);
                let r = monitor_info(self.hwnd).rcMonitor;
                SetWindowLongPtrW(
                    self.hwnd,
                    GWL_STYLE,
                    (style & !WS_OVERLAPPEDWINDOW.0) as isize,
                );
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOP),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_FRAMECHANGED,
                );
            }
        }
    }
}

fn monitor_info(hwnd: HWND) -> MONITORINFO {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
    }
    info
}

fn make_view(cx: &mut Cx, nav: Nav) -> Box<dyn View> {
    match nav {
        Nav::Viewer(path) => Box::new(viewer::Viewer::new(cx, path)),
        Nav::Gallery { dir, selected } => Box::new(gallery::Gallery::new(cx, dir, selected)),
        Nav::Editor {
            image,
            path,
            capture,
        } => Box::new(editor::Editor::new(cx, image, path, capture)),
    }
}

struct App {
    cx: Cx,
    target: Option<ID2D1HwndRenderTarget>,
    view: Box<dyn View>,
    high_surrogate: u16,
    tracking_leave: bool,
    painted: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// A paint arrived while the app was busy (inside a dialog) and must be redone.
    static REPAINT: Cell<bool> = const { Cell::new(false) };
    /// `WM_APP` messages that arrived while busy.
    static DEFERRED: RefCell<Vec<(u32, usize, isize)>> = const { RefCell::new(Vec::new()) };
}

/// Opens the main window on a view and runs until it is closed.
pub fn run(start: Nav) -> Result<(), String> {
    // Shell dialogs need COM, and a folder can be opened before any decode starts it.
    // Failing means the thread already has it.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }
    let hwnd = create_window().map_err(|e| e.message())?;
    let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
    let gfx = Gfx::new(scale).map_err(|e| e.message())?;
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    let mut cx = Cx {
        hwnd,
        gfx,
        size: (rect.right as f32, rect.bottom as f32),
        nav: None,
        cursor: IDC_ARROW,
        windowed: None,
    };
    let view = make_view(&mut cx, start);
    APP.set(Some(App {
        cx,
        target: None,
        view,
        high_surrogate: 0,
        tracking_leave: false,
        painted: false,
    }));
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    APP.set(None);
    Ok(())
}

fn create_window() -> windows::core::Result<HWND> {
    // COLORREF is 0x00BBGGRR.
    let bg = COLORREF((BG_RGB >> 16) | (BG_RGB & 0x00ff00) | ((BG_RGB & 255) << 16));
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            // Windows picks the small size from the same resource.
            hIcon: LoadIconW(Some(instance), crate::ICON).unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            hbrBackground: CreateSolidBrush(bg),
            lpszClassName: w!("SVEG"),
            ..Default::default()
        };
        RegisterClassExW(&class);
        // Open on the monitor under the pointer, centered, at most its work area.
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dpi, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        let work = info.rcWork;
        let w = (1100 * dpi as i32 / 96).min(work.right - work.left);
        let h = (750 * dpi as i32 / 96).min(work.bottom - work.top);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("SVEG"),
            w!("SVEG"),
            WS_OVERLAPPEDWINDOW,
            work.left + (work.right - work.left - w) / 2,
            work.top + (work.bottom - work.top - h) / 2,
            w,
            h,
            None,
            None,
            Some(instance),
            None,
        )?;
        // Dark title bar in the window color; the caption color needs Windows 11.
        let dark = 1i32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark as *const i32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_CAPTION_COLOR,
            (&bg as *const COLORREF).cast(),
            4,
        );
        DragAcceptFiles(hwnd, true);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        Ok(hwnd)
    }
}

fn mods() -> Mods {
    let down = |k: VIRTUAL_KEY| unsafe { GetKeyState(k.0 as i32) } < 0;
    Mods {
        ctrl: down(VK_CONTROL),
        shift: down(VK_SHIFT),
        alt: down(VK_MENU),
    }
}

fn point(lparam: LPARAM) -> (f32, f32) {
    (lparam.0 as i16 as f32, (lparam.0 >> 16) as i16 as f32)
}

impl App {
    fn send(&mut self, ev: Event) {
        self.view.event(&mut self.cx, ev);
    }

    fn mouse(&self, lparam: LPARAM, button: MouseButton) -> Mouse {
        let (x, y) = point(lparam);
        Mouse {
            x,
            y,
            button,
            mods: mods(),
        }
    }

    fn paint(&mut self) {
        let hwnd = self.cx.hwnd;
        let mut ps = PAINTSTRUCT::default();
        let mut rect = RECT::default();
        unsafe {
            BeginPaint(hwnd, &mut ps);
            let _ = GetClientRect(hwnd, &mut rect);
            self.draw(rect.right as u32, rect.bottom as u32);
            let _ = EndPaint(hwnd, &ps);
        }
    }

    unsafe fn draw(&mut self, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        if self.target.is_none() {
            self.target = self.cx.gfx.window_target(self.cx.hwnd, w, h).ok();
        }
        let Some(target) = self.target.clone() else {
            return;
        };
        let size = target.GetPixelSize();
        if (size.width, size.height) != (w, h) {
            let _ = target.Resize(&D2D_SIZE_U {
                width: w,
                height: h,
            });
        }
        if self.cx.size != (w as f32, h as f32) {
            self.cx.size = (w as f32, h as f32);
            self.send(Event::Resize);
        }
        let Ok(painter) = self.cx.gfx.painter((*target).clone()) else {
            return;
        };
        painter.rt.BeginDraw();
        painter.rt.Clear(Some(&BG));
        self.view.paint(&mut self.cx, &painter);
        match painter.rt.EndDraw(None, None) {
            Err(e) if e.code() == D2DERR_RECREATE_TARGET => {
                self.target = None;
                self.send(Event::DeviceLost);
                self.cx.invalidate();
            }
            _ if !self.painted => {
                self.painted = true;
                report_first_paint();
            }
            _ => {}
        }
    }

    /// Returns `None` for messages Windows should still handle.
    fn message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let hwnd = self.cx.hwnd;
        match msg {
            WM_PAINT => self.paint(),
            WM_ERASEBKGND => return Some(LRESULT(1)),
            WM_SIZE => self.cx.invalidate(),
            WM_DPICHANGED => {
                let _ = self.cx.gfx.set_scale((wparam.0 & 0xffff) as f32 / 96.0);
                let r = unsafe { *(lparam.0 as *const RECT) };
                self.send(Event::DpiChanged);
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                self.cx.invalidate();
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let button = match msg {
                    WM_RBUTTONDOWN => MouseButton::Right,
                    WM_MBUTTONDOWN => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                let m = self.mouse(lparam, button);
                if msg == WM_LBUTTONDBLCLK {
                    self.send(Event::DoubleClick(m));
                } else {
                    unsafe {
                        SetCapture(hwnd);
                    }
                    self.send(Event::MouseDown(m));
                }
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                let button = match msg {
                    WM_RBUTTONUP => MouseButton::Right,
                    WM_MBUTTONUP => MouseButton::Middle,
                    _ => MouseButton::Left,
                };
                let m = self.mouse(lparam, button);
                unsafe {
                    let _ = ReleaseCapture();
                }
                self.send(Event::MouseUp(m));
            }
            WM_CAPTURECHANGED => self.send(Event::CaptureLost),
            WM_MOUSEMOVE => {
                if !self.tracking_leave {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    self.tracking_leave = unsafe { TrackMouseEvent(&mut track) }.is_ok();
                }
                let m = self.mouse(lparam, MouseButton::None);
                self.send(Event::MouseMove(m));
            }
            WM_MOUSELEAVE => {
                self.tracking_leave = false;
                self.send(Event::MouseLeave);
            }
            WM_MOUSEWHEEL => {
                // Wheel positions are in screen coordinates.
                let (sx, sy) = point(lparam);
                let mut p = POINT {
                    x: sx as i32,
                    y: sy as i32,
                };
                unsafe {
                    let _ = ScreenToClient(hwnd, &mut p);
                }
                let delta = (wparam.0 >> 16) as i16 as f32 / WHEEL_DELTA as f32;
                self.send(Event::Wheel {
                    x: p.x as f32,
                    y: p.y as f32,
                    delta,
                    mods: mods(),
                });
            }
            WM_KEYDOWN => self.send(Event::Key {
                key: VIRTUAL_KEY(wparam.0 as u16),
                mods: mods(),
            }),
            WM_CHAR => {
                let unit = wparam.0 as u16;
                if (0xd800..0xdc00).contains(&unit) {
                    self.high_surrogate = unit;
                } else {
                    let high = std::mem::take(&mut self.high_surrogate);
                    let units = [high, unit];
                    let units = if high == 0 { &units[1..] } else { &units[..] };
                    if let Some(Ok(c)) = char::decode_utf16(units.iter().copied()).next() {
                        self.send(Event::Char(c));
                    }
                }
            }
            WM_TIMER => self.send(Event::Timer(wparam.0)),
            WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => unsafe {
                SetCursor(LoadCursorW(None, self.cx.cursor).ok());
                return Some(LRESULT(1));
            },
            WM_DROPFILES => {
                let drop = HDROP(wparam.0 as *mut _);
                let mut buf = [0u16; 4096];
                let len = unsafe {
                    let len = DragQueryFileW(drop, 0, Some(&mut buf));
                    DragFinish(drop);
                    len
                };
                let path = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
                if len > 0 && self.view.can_close(&mut self.cx) {
                    self.cx.go(if path.is_dir() {
                        Nav::Gallery {
                            dir: path,
                            selected: None,
                        }
                    } else {
                        Nav::Viewer(Some(path))
                    });
                }
            }
            // Logoff and shutdown would otherwise drop unsaved edits.
            WM_QUERYENDSESSION => {
                return Some(LRESULT(self.view.can_close(&mut self.cx) as isize))
            }
            WM_CLOSE => {
                if self.view.can_close(&mut self.cx) {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
            WM_APP.. if msg < 0xc000 => self.send(Event::App {
                msg,
                wparam: wparam.0,
                lparam: lparam.0,
            }),
            _ => return None,
        }
        Some(LRESULT(0))
    }

    fn switch_view(&mut self) {
        while let Some(nav) = self.cx.nav.take() {
            self.cx.set_cursor(IDC_ARROW);
            self.cx.kill_timer(viewer::GIF_TIMER);
            // Free the old view's image before decoding the next one.
            self.view = Box::new(Blank);
            self.view = make_view(&mut self.cx, nav);
            self.cx.invalidate();
        }
    }
}

struct Blank;

impl View for Blank {
    fn paint(&mut self, _: &mut Cx, _: &Painter) {}
    fn event(&mut self, _: &mut Cx, _: Event) {}
}

/// Prints the time from process start to the first frame when `SVEG_TIMING` is set.
fn report_first_paint() {
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    if std::env::var_os("SVEG_TIMING").is_none() {
        return;
    }
    let mut times = [FILETIME::default(); 4];
    let [start, exit, kernel, user] = &mut times;
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), start, exit, kernel, user).is_err() {
            return;
        }
        let now = GetSystemTimeAsFileTime();
        let ticks = |t: &FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
        eprintln!("first paint: {} ms", (ticks(&now) - ticks(start)) / 10_000);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    let handled = APP.with(|app| match app.try_borrow_mut() {
        Ok(mut app) => {
            let app = app.as_mut()?;
            let result = app.message(msg, wparam, lparam);
            app.switch_view();
            if REPAINT.take() {
                app.cx.invalidate();
            }
            for (msg, wparam, lparam) in DEFERRED.take() {
                let _ = PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(lparam));
            }
            result
        }
        // Re-entered while a view is running, e.g. from its message box.
        Err(_) if msg == WM_PAINT => {
            let _ = ValidateRect(Some(hwnd), None);
            REPAINT.set(true);
            Some(LRESULT(0))
        }
        Err(_) if (WM_APP..0xc000).contains(&msg) => {
            DEFERRED.with_borrow_mut(|d| d.push((msg, wparam.0, lparam.0)));
            Some(LRESULT(0))
        }
        // A view is asking something, e.g. whether to discard edits: do not destroy it.
        Err(_) if msg == WM_CLOSE || msg == WM_QUERYENDSESSION => Some(LRESULT(0)),
        Err(_) => None,
    });
    handled.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
}
