//! Shell dialogs and file operations.

use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::GetDriveTypeW;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// NUL-terminated UTF-16.
pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

pub fn error_box(text: &str) {
    unsafe {
        MessageBoxW(None, PCWSTR(wide(text).as_ptr()), w!("SVEG"), MB_ICONERROR);
    }
}

pub fn confirm(owner: HWND, text: &str) -> bool {
    let text = wide(text);
    let style = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2;
    unsafe { MessageBoxW(Some(owner), PCWSTR(text.as_ptr()), w!("SVEG"), style) == IDYES }
}

fn file_dialog(owner: HWND, filter: &str, initial: Option<&Path>, save: bool) -> Option<PathBuf> {
    // "|" separates the parts of a filter; the list ends with a double NUL.
    let filter: Vec<u16> = filter
        .encode_utf16()
        .map(|c| if c == '|' as u16 { 0 } else { c })
        .chain([0, 0])
        .collect();
    let mut file = [0u16; 4096];
    if let Some(name) = initial.and_then(|p| p.file_name()) {
        for (d, s) in file[..4095].iter_mut().zip(name.encode_wide()) {
            *d = s;
        }
    }
    let dir = initial.and_then(|p| p.parent()).map(wide);
    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrInitialDir: dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        lpstrDefExt: w!("png"),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    let ok = unsafe {
        if save {
            ofn.Flags |= OFN_OVERWRITEPROMPT;
            GetSaveFileNameW(&mut ofn)
        } else {
            ofn.Flags |= OFN_FILEMUSTEXIST;
            GetOpenFileNameW(&mut ofn)
        }
    };
    let len = file.iter().position(|&c| c == 0)?;
    ok.as_bool()
        .then(|| PathBuf::from(std::ffi::OsString::from_wide(&file[..len])))
}

pub fn open_dialog(owner: HWND) -> Option<PathBuf> {
    let all = crate::decode::EXTENSIONS
        .map(|e| format!("*.{e}"))
        .join(";");
    let filter = format!("Images|{all}|All files|*.*");
    file_dialog(owner, &filter, None, false)
}

/// Asks where to save an image; asks before overwriting.
pub fn save_dialog(owner: HWND, suggested: &Path) -> Option<PathBuf> {
    let filter = "PNG|*.png|JPEG|*.jpg;*.jpeg|BMP|*.bmp";
    file_dialog(owner, filter, Some(suggested), true)
}

/// Moves a file to the Recycle Bin. Never deletes permanently without the shell warning.
pub fn recycle(owner: HWND, path: &Path) -> Result<(), String> {
    let root: PathBuf = path.components().take(2).collect();
    // shortcut: only fixed drives, since network and removable ones may have no Recycle Bin.
    const DRIVE_FIXED: u32 = 3;
    if unsafe { GetDriveTypeW(PCWSTR(wide(&root).as_ptr())) } != DRIVE_FIXED {
        return Err("This drive has no Recycle Bin, so the file was not deleted.".into());
    }
    let mut from = wide(path);
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let code = unsafe { SHFileOperationW(&mut op) };
    if code != 0 {
        return Err(format!("Could not delete the file (error {code:#x})."));
    }
    Ok(())
}

/// Opens the file's folder in Explorer with the file selected.
pub fn reveal(path: &Path) {
    unsafe {
        let item = ILCreateFromPathW(PCWSTR(wide(path).as_ptr()));
        if !item.is_null() {
            let _ = SHOpenFolderAndSelectItems(item, None, 0);
            ILFree(Some(item));
        }
    }
}
