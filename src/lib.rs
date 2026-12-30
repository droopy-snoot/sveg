pub mod agent;
pub mod annot;
pub mod app;
pub mod capture;
pub mod clipboard;
mod debloat;
pub mod decode;
pub mod editor;
pub mod gallery;
pub mod gfx;
pub mod install;
pub mod shell;
pub mod viewer;

use std::ffi::OsString;
use std::path::PathBuf;

/// The icon that build.rs links into the exe.
pub(crate) const ICON: windows::core::PCWSTR = windows::core::PCWSTR(1 as *const u16);

#[derive(Debug, PartialEq)]
pub enum Command {
    Open(Option<PathBuf>),
    Agent,
    Capture(capture::Mode),
    Install,
    Uninstall,
}

pub fn parse_args(args: &[OsString]) -> Result<Command, String> {
    const USAGE: &str =
        "Usage: sveg [file|folder] | --agent | --capture region|window|full | install | uninstall";
    let Some(first) = args.first() else {
        return Ok(Command::Open(None));
    };
    Ok(match first.to_str() {
        Some("--agent") => Command::Agent,
        Some("--capture") => Command::Capture(match args.get(1).and_then(|a| a.to_str()) {
            Some("region") => capture::Mode::Region,
            Some("window") => capture::Mode::Window,
            Some("full") => capture::Mode::Full,
            _ => return Err(USAGE.into()),
        }),
        Some("install") => Command::Install,
        Some("uninstall") => Command::Uninstall,
        Some(s) if s.starts_with("--") => return Err(USAGE.into()),
        Some("") => Command::Open(None),
        _ => Command::Open(Some(PathBuf::from(first))),
    })
}

pub fn run(args: Vec<OsString>) -> Result<(), String> {
    use windows::Win32::UI::HiDpi::*;
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    match parse_args(&args)? {
        Command::Open(path) => {
            let path = path.map(|p| std::path::absolute(&p).unwrap_or(p));
            app::run(match path {
                Some(dir) if dir.is_dir() => app::Nav::Gallery {
                    dir,
                    selected: None,
                },
                path => app::Nav::Viewer(path),
            })
        }
        Command::Agent => agent::run(),
        Command::Capture(mode) => capture::run(mode),
        Command::Install => install::install(),
        Command::Uninstall => install::uninstall(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(&args.iter().map(OsString::from).collect::<Vec<_>>())
    }

    #[test]
    fn cli() {
        assert_eq!(parse(&[]), Ok(Command::Open(None)));
        assert_eq!(parse(&[""]), Ok(Command::Open(None)));
        assert_eq!(parse(&["a.png"]), Ok(Command::Open(Some("a.png".into()))));
        assert_eq!(parse(&["--agent"]), Ok(Command::Agent));
        assert_eq!(
            parse(&["--capture", "window"]),
            Ok(Command::Capture(capture::Mode::Window))
        );
        assert_eq!(parse(&["install"]), Ok(Command::Install));
        assert_eq!(parse(&["uninstall"]), Ok(Command::Uninstall));
        assert!(parse(&["--capture"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }
}
