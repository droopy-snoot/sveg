//! Tray agent with global hotkeys. Kept small: user32 and shell32 only, no Direct2D or WIC.

use std::sync::atomic::{AtomicIsize, AtomicU8, AtomicU32, Ordering::Relaxed};
use std::time::Duration;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::capture::Mode;

/// Class of the hidden window; the installer finds the agent by it.
pub const WINDOW_CLASS: PCWSTR = w!("SVEGAgent");

const WM_HOTKEY_PRESSED: u32 = WM_APP;
const WM_TRAY: u32 = WM_APP + 1;
/// An unassigned key, tapped so that releasing Win does not open the Start menu.
const MASK_KEY: VIRTUAL_KEY = VIRTUAL_KEY(0xe8);
const MODES: [(Mode, &str); 3] = [
    (Mode::Region, "region"),
    (Mode::Window, "window"),
    (Mode::Full, "full"),
];
const OPEN: usize = 10;
const EXIT: usize = 11;

static AGENT: AtomicIsize = AtomicIsize::new(0);
/// Which keys had their press swallowed, so that their release is too.
static SWALLOWED: AtomicU8 = AtomicU8::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

const PRINT: u8 = 1;
const S: u8 = 2;

#[derive(Clone, Copy, Default)]
struct Held {
    win: bool,
    shift: bool,
    ctrl: bool,
    alt: bool,
}

/// Returns whether to swallow the key, and the capture it asks for.
fn decide(swallowed: &mut u8, vk: VIRTUAL_KEY, down: bool, held: Held) -> (bool, Option<Mode>) {
    let bit = match vk {
        VK_SNAPSHOT => PRINT,
        VK_S => S,
        _ => return (false, None),
    };
    if !down {
        // Only the release of a swallowed press, or the key stays held for whoever saw it.
        let ours = *swallowed & bit != 0;
        *swallowed &= !bit;
        return (ours, None);
    }
    let mode = match vk {
        // Win+PrtScr stays with Windows.
        VK_SNAPSHOT if !held.win => Some(print_mode(held)),
        VK_S if held.win && held.shift && !held.ctrl && !held.alt => Some(Mode::Region),
        _ => None,
    };
    let repeat = *swallowed & bit != 0;
    if mode.is_none() {
        // A new press that is not ours: forget a release that never arrived.
        *swallowed &= !bit;
        return (false, None);
    }
    *swallowed |= bit;
    (true, mode.filter(|_| !repeat))
}

fn print_mode(held: Held) -> Mode {
    if held.alt {
        Mode::Window
    } else if held.ctrl {
        Mode::Full
    } else {
        Mode::Region
    }
}

/// Only decides and posts: a slow low-level hook stalls all typing.
unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let key = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = VIRTUAL_KEY(key.vkCode as u16);
        if vk == VK_SNAPSHOT || vk == VK_S {
            let down = |k: VIRTUAL_KEY| GetAsyncKeyState(k.0 as i32) < 0;
            let held = Held {
                win: down(VK_LWIN) || down(VK_RWIN),
                shift: down(VK_SHIFT),
                ctrl: down(VK_CONTROL),
                alt: down(VK_MENU),
            };
            let pressed = !key.flags.contains(LLKHF_UP);
            let mut swallowed = SWALLOWED.load(Relaxed);
            let (swallow, mode) = decide(&mut swallowed, vk, pressed, held);
            SWALLOWED.store(swallowed, Relaxed);
            if let Some(mode) = mode {
                let _ = PostMessageW(
                    Some(HWND(AGENT.load(Relaxed) as *mut _)),
                    WM_HOTKEY_PRESSED,
                    WPARAM(mode as usize),
                    // Releasing a lone Win or Alt would open the Start menu or the menu bar.
                    LPARAM((held.win || held.alt) as isize),
                );
            }
            if swallow {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

fn tap_mask_key() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: MASK_KEY,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    unsafe {
        SendInput(
            &[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)],
            size_of::<INPUT>() as i32,
        );
    }
}

/// Starts another SVEG off the hook's thread, which must never be kept busy.
fn launch(args: Vec<&'static str>, delay: Duration) {
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        match std::process::Command::new(exe).args(args).spawn() {
            // Lets the new window come to the front.
            Ok(child) => unsafe {
                let _ = AllowSetForegroundWindow(child.id());
            },
            Err(e) => crate::shell::error_box(&format!("Could not start SVEG.\n{e}")),
        }
    });
}

fn capture(mode: usize, delay: Duration) {
    if let Some((_, name)) = MODES.iter().find(|(m, _)| *m as usize == mode) {
        launch(vec!["--capture", name], delay);
    }
}

/// The exe's icon at the size the tray wants.
fn icon() -> windows::core::Result<HICON> {
    unsafe {
        let instance = HINSTANCE(GetModuleHandleW(None)?.0);
        let (w, h) = (
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
        );
        let icon = LoadImageW(Some(instance), crate::ICON, IMAGE_ICON, w, h, LR_DEFAULTCOLOR)?;
        Ok(HICON(icon.0))
    }
}

fn tray(hwnd: HWND, message: NOTIFY_ICON_MESSAGE) {
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: icon().unwrap_or_default(),
        ..Default::default()
    };
    for (d, s) in data.szTip.iter_mut().zip("SVEG".encode_utf16()) {
        *d = s;
    }
    unsafe {
        let _ = Shell_NotifyIconW(message, &data);
        // The shell keeps its own copy.
        let _ = DestroyIcon(data.hIcon);
    }
}

fn menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        for (id, text) in [
            (1, w!("Capture region\tPrtScr")),
            (2, w!("Capture window\tAlt+PrtScr")),
            (3, w!("Capture full screen\tCtrl+PrtScr")),
            (0, PCWSTR::null()),
            (OPEN, w!("Open SVEG")),
            (EXIT, w!("Exit")),
        ] {
            let kind = if id == 0 { MF_SEPARATOR } else { MF_STRING };
            let _ = AppendMenuW(menu, kind, id, text);
        }
        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // Without these two calls the menu does not close when clicking elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let flags = TPM_RETURNCMD | TPM_RIGHTBUTTON;
        let id = TrackPopupMenu(menu, flags, at.x, at.y, None, hwnd, None).0 as usize;
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        match id {
            1..=3 => {
                // Let the menu fade out of the picture.
                capture(MODES[id - 1].0 as usize, Duration::from_millis(200));
            }
            OPEN => launch(Vec::new(), Duration::ZERO),
            EXIT => {
                let _ = DestroyWindow(hwnd);
            }
            _ => {}
        }
        trim();
    }
}

/// Gives idle pages back to the system.
fn trim() {
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_HOTKEY_PRESSED => {
            if lparam.0 != 0 {
                tap_mask_key();
            }
            capture(wparam.0, Duration::ZERO);
            trim();
        }
        WM_TRAY => {
            if matches!(lparam.0 as u32, WM_LBUTTONUP | WM_RBUTTONUP) {
                menu(hwnd);
            }
        }
        WM_DESTROY => {
            tray(hwnd, NIM_DELETE);
            PostQuitMessage(0);
        }
        // Explorer restarted and forgot the icon.
        _ if msg == TASKBAR_CREATED.load(Relaxed) => tray(hwnd, NIM_ADD),
        _ => return DefWindowProcW(hwnd, msg, wparam, lparam),
    }
    LRESULT(0)
}

pub fn run() -> Result<(), String> {
    let fail = |e: windows::core::Error| format!("Could not start the SVEG agent.\n{}", e.message());
    unsafe {
        // Released when the process exits.
        CreateMutexW(None, false, w!("Local\\SVEGAgent")).map_err(fail)?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        let instance = HINSTANCE(GetModuleHandleW(None).map_err(fail)?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            lpszClassName: WINDOW_CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Relaxed);
        // Hidden but not message-only, which would miss the TaskbarCreated broadcast.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            WINDOW_CLASS,
            w!("SVEG"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(fail)?;
        AGENT.store(hwnd.0 as isize, Relaxed);
        let keyboard =
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), Some(instance), 0).map_err(fail)?;
        tray(hwnd, NIM_ADD);
        trim();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(keyboard);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkeys() {
        let none = Held::default();
        let mut state = 0;
        let mut key = |vk, down, held| decide(&mut state, vk, down, held);
        assert_eq!(key(VK_SNAPSHOT, true, none), (true, Some(Mode::Region)));
        // Auto-repeat is swallowed without a second capture.
        assert_eq!(key(VK_SNAPSHOT, true, none), (true, None));
        assert_eq!(key(VK_SNAPSHOT, false, none), (true, None));
        // Release without a press.
        assert_eq!(key(VK_SNAPSHOT, false, none), (false, None));
        let alt = Held { alt: true, ..none };
        assert_eq!(key(VK_SNAPSHOT, true, alt), (true, Some(Mode::Window)));
        key(VK_SNAPSHOT, false, alt);
        let ctrl = Held { ctrl: true, ..none };
        assert_eq!(key(VK_SNAPSHOT, true, ctrl), (true, Some(Mode::Full)));
        key(VK_SNAPSHOT, false, ctrl);
        let win = Held { win: true, ..none };
        assert_eq!(key(VK_SNAPSHOT, true, win), (false, None));
        assert_eq!(key(VK_SNAPSHOT, false, win), (false, None));
        // Win released first: the release still belongs to Windows.
        assert_eq!(key(VK_SNAPSHOT, true, win), (false, None));
        assert_eq!(key(VK_SNAPSHOT, false, none), (false, None));

        assert_eq!(key(VK_S, true, none), (false, None));
        assert_eq!(key(VK_S, false, none), (false, None));
        let chord = Held {
            win: true,
            shift: true,
            ..none
        };
        assert_eq!(key(VK_S, true, chord), (true, Some(Mode::Region)));
        // The modifiers may be released first.
        assert_eq!(key(VK_S, false, none), (true, None));
        // A lost release must not swallow the release of a later plain S.
        key(VK_S, true, chord);
        assert_eq!(key(VK_S, true, none), (false, None));
        assert_eq!(key(VK_S, false, none), (false, None));
    }
}
