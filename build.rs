/// Linker options of sveg.exe only, so that build scripts are not linked with them.
fn main() {
    println!("cargo:rerun-if-changed=assets/sveg.res");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    for arg in [
        // The icon; `assets/make-icon.py` writes it.
        &format!("{dir}\\assets\\sveg.res"),
        // Delay-loaded so that the tray agent never maps them.
        "/DELAYLOAD:d2d1.dll",
        "/DELAYLOAD:dwrite.dll",
        "/DELAYLOAD:comdlg32.dll",
        "delayimp.lib",
        // Imports resolve from System32 only, never from the exe's folder.
        "/DEPENDENTLOADFLAG:0x800",
    ] {
        println!("cargo:rustc-link-arg-bins={arg}");
    }
}
