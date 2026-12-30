#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // First, so that no DLL planted next to the exe (say in Downloads) is ever loaded.
    unsafe {
        use windows::Win32::System::LibraryLoader::*;
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Err(e) = sveg::run(args) {
        sveg::shell::error_box(&e);
        std::process::exit(1);
    }
}
