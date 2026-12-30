//! Per-user install and uninstall. Touches only HKCU and the user's own folders.

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use windows::core::{w, Interface, GUID, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::debloat;
use crate::decode::EXTENSIONS;
use crate::shell::{self, wide};

const PROGID: &str = "SVEG.Image";
const APP_KEY: &str = r"Software\SVEG";
const CAPABILITIES: &str = r"Software\SVEG\Capabilities";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\SVEG";
const KEYBOARD: &str = r"Control Panel\Keyboard";
const SNIP: &str = "PrintScreenKeyForSnippingEnabled";
const SAVED: &str = "PreviousPrintScreenKey";
const SAVED_ABSENT: &str = "PreviousPrintScreenKeyAbsent";

/// Where to install; tests point it at a throwaway key and scratch folders.
pub(crate) struct Target {
    /// Prefix under HKCU, empty for the real registry.
    root: String,
    dir: PathBuf,
    start_menu: PathBuf,
}

fn known_folder(id: &GUID) -> Result<PathBuf, String> {
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_CREATE, None).map_err(|e| e.message())?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0 as *const _));
        text.map(PathBuf::from).map_err(|e| e.to_string())
    }
}

fn check(code: WIN32_ERROR) -> Result<(), String> {
    if code == ERROR_SUCCESS || code == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    Err(format!(
        "Registry error: {}",
        windows::core::Error::from(code).message()
    ))
}

impl Target {
    fn real() -> Result<Target, String> {
        Ok(Target {
            root: String::new(),
            dir: known_folder(&FOLDERID_LocalAppData)?.join(r"Programs\SVEG"),
            start_menu: known_folder(&FOLDERID_Programs)?,
        })
    }

    fn exe(&self) -> PathBuf {
        self.dir.join("sveg.exe")
    }

    fn shortcut(&self) -> PathBuf {
        self.start_menu.join("SVEG.lnk")
    }

    fn key(&self, key: &str) -> Vec<u16> {
        if self.root.is_empty() {
            wide(key)
        } else {
            wide(format!(r"{}\{key}", self.root))
        }
    }

    /// Creates the key as needed. An empty `name` is the default value.
    fn set_raw(&self, key: &str, name: &str, kind: u32, data: &[u8]) -> Result<(), String> {
        let (key, name) = (self.key(key), wide(name));
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                kind,
                Some(data.as_ptr().cast()),
                data.len() as u32,
            )
        })
    }

    fn set(&self, key: &str, name: &str, value: impl AsRef<std::ffi::OsStr>) -> Result<(), String> {
        let data: Vec<u8> = wide(value).iter().flat_map(|c| c.to_le_bytes()).collect();
        self.set_raw(key, name, REG_SZ.0, &data)
    }

    pub(crate) fn set_dword(&self, key: &str, name: &str, value: u32) -> Result<(), String> {
        self.set_raw(key, name, REG_DWORD.0, &value.to_le_bytes())
    }

    /// The type and bytes of a value; `None` when it does not exist.
    pub(crate) fn get(&self, key: &str, name: &str) -> Result<Option<(u32, Vec<u8>)>, String> {
        let (key, name) = (self.key(key), wide(name));
        let mut kind = REG_VALUE_TYPE(0);
        let mut data = vec![0u8; 4096];
        let mut len = data.len() as u32;
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
                RRF_RT_ANY | RRF_NOEXPAND,
                Some(&mut kind),
                Some(data.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        check(code)?;
        data.truncate(len as usize);
        Ok((code == ERROR_SUCCESS).then_some((kind.0, data)))
    }

    pub(crate) fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        let (key, name) = (self.key(key), wide(name));
        check(unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                PCWSTR(key.as_ptr()),
                PCWSTR(name.as_ptr()),
            )
        })
    }

    /// For keys that are SVEG's own.
    fn delete_tree(&self, key: &str) -> Result<(), String> {
        let key = self.key(key);
        unsafe {
            check(RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr())))?;
            check(RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr())))
        }
    }

    /// For keys shared with other programs.
    pub(crate) fn delete_if_empty(&self, key: &str) {
        let key = self.key(key);
        let (mut handle, mut keys, mut values) = (HKEY::default(), 0, 0);
        unsafe {
            let path = PCWSTR(key.as_ptr());
            if RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut handle) != ERROR_SUCCESS {
                return;
            }
            let code = RegQueryInfoKeyW(
                handle,
                None,
                None,
                None,
                Some(&mut keys),
                None,
                None,
                Some(&mut values),
                None,
                None,
                None,
                None,
            );
            let _ = RegCloseKey(handle);
            if code == ERROR_SUCCESS && keys == 0 && values == 0 {
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, path);
            }
        }
    }

    fn install(&self, source: &Path) -> Result<(), String> {
        let exe = self.exe();
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("Could not create the folder.\n{e}"))?;
        let same = std::fs::canonicalize(source).ok() == std::fs::canonicalize(&exe).ok()
            && exe.exists();
        if !same {
            std::fs::copy(source, &exe).map_err(|e| {
                format!("Could not copy SVEG. Close any open SVEG window and try again.\n{e}")
            })?;
        }
        let quoted = |rest: &str| {
            let mut s = std::ffi::OsString::from("\"");
            s.push(&exe);
            s.push("\"");
            s.push(rest);
            s
        };

        self.set(RUN, "SVEG", quoted(" --agent"))?;

        let progid = format!(r"Software\Classes\{PROGID}");
        self.set(&progid, "", "SVEG image")?;
        self.set(&format!(r"{progid}\shell\open\command"), "", quoted(" \"%1\""))?;
        self.set(CAPABILITIES, "ApplicationName", "SVEG")?;
        self.set(CAPABILITIES, "ApplicationDescription", "Photo viewer and screenshot editor")?;
        for ext in EXTENSIONS {
            let dot = format!(".{ext}");
            self.set(&format!(r"{CAPABILITIES}\FileAssociations"), &dot, PROGID)?;
            self.set(&format!(r"Software\Classes\{dot}\OpenWithProgids"), PROGID, "")?;
        }
        self.set(r"Software\RegisteredApplications", "SVEG", CAPABILITIES)?;

        self.set(UNINSTALL, "DisplayName", "SVEG")?;
        self.set(UNINSTALL, "DisplayVersion", env!("CARGO_PKG_VERSION"))?;
        self.set(UNINSTALL, "Publisher", "SVEG")?;
        self.set(UNINSTALL, "DisplayIcon", &exe)?;
        self.set(UNINSTALL, "InstallLocation", &self.dir)?;
        self.set(UNINSTALL, "UninstallString", quoted(" uninstall"))?;
        let kb = std::fs::metadata(&exe).map_or(0, |m| m.len() / 1024);
        self.set_dword(UNINSTALL, "EstimatedSize", kb as u32)?;
        self.set_dword(UNINSTALL, "NoModify", 1)?;
        self.set_dword(UNINSTALL, "NoRepair", 1)?;

        std::fs::create_dir_all(&self.start_menu)
            .map_err(|e| format!("Could not create the Start menu folder.\n{e}"))?;
        create_shortcut(&self.shortcut(), &exe)
            .map_err(|e| format!("Could not create the Start menu shortcut.\n{}", e.message()))?;

        // Remember the setting once: a second install would otherwise save our own 0.
        if self.get(APP_KEY, SAVED)?.is_none() && self.get(APP_KEY, SAVED_ABSENT)?.is_none() {
            match self.get(KEYBOARD, SNIP)? {
                Some((kind, data)) => self.set_raw(APP_KEY, SAVED, kind, &data)?,
                None => self.set_dword(APP_KEY, SAVED_ABSENT, 1)?,
            }
        }
        self.set_dword(KEYBOARD, SNIP, 0)
    }

    /// Returns true when the installed exe is still there and must be deleted later.
    fn uninstall(&self, running: &Path) -> Result<bool, String> {
        // Restore before deleting the key that holds the saved value.
        if let Some((kind, data)) = self.get(APP_KEY, SAVED)? {
            self.set_raw(KEYBOARD, SNIP, kind, &data)?;
        } else if self.get(APP_KEY, SAVED_ABSENT)?.is_some() {
            self.delete_value(KEYBOARD, SNIP)?;
        }
        self.delete_value(RUN, "SVEG")?;
        self.delete_value(r"Software\RegisteredApplications", "SVEG")?;
        for ext in EXTENSIONS {
            let key = format!(r"Software\Classes\.{ext}");
            let with = format!(r"{key}\OpenWithProgids");
            self.delete_value(&with, PROGID)?;
            self.delete_if_empty(&with);
            self.delete_if_empty(&key);
        }
        self.delete_tree(&format!(r"Software\Classes\{PROGID}"))?;
        self.delete_tree(UNINSTALL)?;
        // Not the whole key: the record of removed apps outlives a failed restore.
        self.delete_tree(CAPABILITIES)?;
        self.delete_value(APP_KEY, SAVED)?;
        self.delete_value(APP_KEY, SAVED_ABSENT)?;
        self.delete_if_empty(APP_KEY);
        let _ = std::fs::remove_file(self.shortcut());

        let exe = self.exe();
        let ours = std::fs::canonicalize(running).ok() == std::fs::canonicalize(&exe).ok();
        if exe.exists() && (ours || std::fs::remove_file(&exe).is_err()) {
            return Ok(true);
        }
        // Only succeeds when empty.
        let _ = std::fs::remove_dir(&self.dir);
        Ok(false)
    }
}

fn create_shortcut(link: &Path, target: &Path) -> windows::core::Result<()> {
    unsafe {
        // Fails harmlessly when this thread already initialised COM.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let shortcut: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        shortcut.SetPath(PCWSTR(wide(target).as_ptr()))?;
        shortcut.SetDescription(w!("Photo viewer and screenshot editor"))?;
        shortcut
            .cast::<IPersistFile>()?
            .Save(PCWSTR(wide(link).as_ptr()), true)
    }
}

/// Deletes a running exe once it exits, then its folder if that leaves it empty.
fn delete_later(exe: &Path, dir: &Path) -> std::io::Result<std::process::Child> {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // cmd parses the expanded values; the quotes are what keep `&` and the like literal.
    // The full path, or a cmd.exe lying next to sveg.exe would be run instead.
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    std::process::Command::new(Path::new(&root).join(r"System32\cmd.exe"))
        .raw_arg(
            "/d /v:off /c \"for /l %i in (1,1,30) do @if exist \"%SVEG_EXE%\" \
             (ping -n 2 127.0.0.1 >nul & del /f /q \"%SVEG_EXE%\" 2>nul)\
             & rmdir \"%SVEG_DIR%\" 2>nul\"",
        )
        .env("SVEG_EXE", exe)
        .env("SVEG_DIR", dir)
        .current_dir(std::env::temp_dir())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
}

/// Asks a running agent to exit and waits for it.
fn stop_agent() -> Result<(), String> {
    unsafe {
        let Ok(hwnd) = FindWindowW(crate::agent::WINDOW_CLASS, None) else {
            return Ok(());
        };
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process = OpenProcess(PROCESS_SYNCHRONIZE, false, pid);
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        if let Ok(process) = process {
            let stopped = WaitForSingleObject(process, 5000) == WAIT_OBJECT_0;
            let _ = CloseHandle(process);
            if !stopped {
                return Err("The running SVEG agent did not exit. Close it and try again.".into());
            }
        }
    }
    Ok(())
}

fn info_box(text: &str) {
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide(text).as_ptr()),
            w!("SVEG"),
            MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
}

fn running_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| e.to_string())
}

fn start_agent(target: &Target) -> std::io::Result<std::process::Child> {
    std::process::Command::new(target.exe())
        .arg("--agent")
        .current_dir(std::env::temp_dir())
        .spawn()
}

/// Installs; if that fails over an earlier install, brings its stopped agent back.
fn upgrade(target: &Target, source: &Path, restart: impl FnOnce()) -> Result<(), String> {
    target.install(source).inspect_err(|_| {
        if target.exe().exists() {
            restart();
        }
    })
}

pub fn install() -> Result<(), String> {
    let target = Target::real()?;
    stop_agent()?;
    upgrade(&target, &running_exe()?, || {
        let _ = start_agent(&target);
    })?;
    let ask = |question: &str| shell::confirm(HWND::default(), question);
    for failure in debloat::offer(&target, &debloat::Windows, ask) {
        shell::error_box(&failure);
    }
    start_agent(&target).map_err(|e| format!("Installed, but the agent did not start.\n{e}"))?;
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
        ShellExecuteW(
            None,
            w!("open"),
            w!("ms-settings:defaultapps?registeredAppUser=SVEG"),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
    info_box(
        "SVEG is installed and running in the tray.\n\n\
         PrtScr and Win+Shift+S now capture with SVEG.\n\
         To open photos with SVEG, choose it in the Settings page that just opened.",
    );
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    let target = Target::real()?;
    stop_agent()?;
    let pending = target.uninstall(&running_exe()?)?;
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    for (app, e) in debloat::restore(&target, &debloat::Windows) {
        shell::error_box(&format!(
            "Could not restore {}. Its Microsoft Store page will open so you can install it.\n{e}",
            app.name
        ));
        let page = wide(format!("ms-windows-store://pdp/?productid={}", app.store));
        unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(page.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            );
        }
    }
    info_box("SVEG was uninstalled and your previous PrtScr setting restored.");
    // Last, so that the exe is free to be deleted.
    if pending {
        delete_later(&target.exe(), &target.dir)
            .map_err(|e| format!("Could not remove sveg.exe.\n{e}"))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A target under a throwaway key and folder, removed on drop.
    pub(crate) struct Scratch(pub Target, PathBuf);

    impl Scratch {
        pub fn new(name: &str) -> Scratch {
            let id = format!("{}-{name}", std::process::id());
            // Spaces and non-ASCII, as in many user names.
            let base = std::env::temp_dir().join(format!("sveg teste ção {id}"));
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join("source.exe"), b"exe").unwrap();
            let target = Target {
                root: format!(r"Software\SVEGTest-{id}"),
                dir: base.join(r"Programs\SVEG"),
                start_menu: base.join("Start Menu"),
            };
            Scratch(target, base)
        }

        fn install(&self) {
            self.0.install(&self.1.join("source.exe")).unwrap();
        }

        pub fn uninstall(&self) -> bool {
            self.0.uninstall(&self.1.join("source.exe")).unwrap()
        }

        fn dword(&self, key: &str, name: &str) -> Option<u32> {
            let (_, data) = self.0.get(key, name).unwrap()?;
            Some(u32::from_le_bytes(data.try_into().unwrap()))
        }

        fn text(&self, key: &str, name: &str) -> Option<String> {
            let (_, data) = self.0.get(key, name).unwrap()?;
            let units: Vec<u16> = data
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            Some(String::from_utf16_lossy(&units).trim_end_matches('\0').into())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let root = wide(&self.0.root);
            unsafe {
                let _ = RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(root.as_ptr()));
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(root.as_ptr()));
            }
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    #[test]
    fn install_twice_then_uninstall_restores() {
        let s = Scratch::new("restore");
        let t = &s.0;
        t.set_dword(KEYBOARD, SNIP, 1).unwrap();
        t.set(r"Software\Classes\.png\OpenWithProgids", "Other.App", "").unwrap();
        s.install();
        s.install();
        assert_eq!(s.dword(KEYBOARD, SNIP), Some(0));
        assert_eq!(s.dword(APP_KEY, SAVED), Some(1));
        let exe = t.exe().to_str().unwrap().to_string();
        assert_eq!(s.text(RUN, "SVEG"), Some(format!("\"{exe}\" --agent")));
        assert_eq!(
            s.text(r"Software\Classes\SVEG.Image\shell\open\command", ""),
            Some(format!("\"{exe}\" \"%1\""))
        );
        assert_eq!(s.text(UNINSTALL, "UninstallString"), Some(format!("\"{exe}\" uninstall")));
        assert!(t.exe().exists() && t.shortcut().exists());

        assert!(!s.uninstall());
        assert_eq!(s.dword(KEYBOARD, SNIP), Some(1));
        assert!(!t.dir.exists() && !t.shortcut().exists());
        for (key, name) in [
            (RUN, "SVEG"),
            (r"Software\RegisteredApplications", "SVEG"),
            (UNINSTALL, "DisplayName"),
            (CAPABILITIES, "ApplicationName"),
            (r"Software\Classes\.png\OpenWithProgids", PROGID),
        ] {
            assert_eq!(s.text(key, name), None, "{key} {name}");
        }
        assert!(s.text(r"Software\Classes\.png\OpenWithProgids", "Other.App").is_some());
    }

    #[test]
    fn absent_setting_stays_absent_and_uninstall_is_harmless() {
        let s = Scratch::new("absent");
        // Never installed.
        s.0.set_dword(KEYBOARD, SNIP, 7).unwrap();
        assert!(!s.uninstall());
        assert_eq!(s.dword(KEYBOARD, SNIP), Some(7));
        s.0.delete_value(KEYBOARD, SNIP).unwrap();

        s.install();
        s.install();
        assert_eq!(s.dword(KEYBOARD, SNIP), Some(0));
        s.uninstall();
        s.uninstall();
        assert_eq!(s.dword(KEYBOARD, SNIP), None);
    }

    #[test]
    fn failed_upgrade_restarts_the_agent() {
        let s = Scratch::new("upgrade");
        let missing = s.1.join("missing.exe");
        let mut restarts = 0;
        assert!(upgrade(&s.0, &missing, || restarts += 1).is_err());
        assert_eq!(restarts, 0);
        s.install();
        assert!(upgrade(&s.0, &missing, || restarts += 1).is_err());
        assert_eq!(restarts, 1);
    }

    #[test]
    fn running_exe_is_deleted_later() {
        let s = Scratch::new("later");
        s.install();
        assert!(s.0.uninstall(&s.0.exe()).unwrap());
        assert!(s.0.exe().exists());
        assert!(delete_later(&s.0.exe(), &s.0.dir).unwrap().wait().is_ok());
        assert!(!s.0.exe().exists() && !s.0.dir.exists());
    }
}
