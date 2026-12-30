<img src="assets/sveg.svg" width="96" height="96" alt="SVEG logo: a doodled owl">

# SVEG

**SVEG: Snap, View, Edit, Gallery.** A tiny photo viewer and screenshot editor for Windows, in one Rust executable.

## Features

- **Snap:** region, window or full-screen capture. Each shot goes to the clipboard and `Pictures\Screenshots`, then opens in the editor.
- **View:** zoom, pan, rotate, fullscreen, animated GIF, previous and next in the folder, delete to the Recycle Bin.
- **Edit:** line, arrow, rectangle, ellipse, pen, highlighter, text, numbered markers, solid redaction, crop, undo and redo.
- **Gallery:** a thumbnail grid per folder.
- Opens JPEG, PNG, GIF, BMP, TIFF, ICO, and WebP, HEIC and AVIF where Windows has the codec. Saves PNG, JPEG and BMP.
- Raw Win32 and Direct2D, no UI framework.

## Shortcuts

**Capture** (after install)

| Key | Action |
|---|---|
| PrtScr, Win+Shift+S | Region (click for a window, Enter for everything, Esc to cancel) |
| Alt+PrtScr | Window |
| Ctrl+PrtScr | Full screen |

Win+PrtScr is left to Windows.

**Viewer**

| Key | Action |
|---|---|
| Left, Right (also PgUp, PgDn, Backspace, Space) | Previous, next |
| Home, End | First, last |
| + and -, Up and Down, wheel | Zoom |
| 0, 1 | Fit, actual size |
| R, Shift+R | Rotate |
| F, F11 | Fullscreen |
| G, E | Gallery, edit |
| Ctrl+O, Ctrl+C, Ctrl+E | Open, copy, show in Explorer |
| Del | Move to the Recycle Bin |
| Esc | Leave fullscreen or close |

**Gallery**

| Key | Action |
|---|---|
| Arrows, PgUp, PgDn, Home, End | Move |
| Enter, E | Open, edit |
| Backspace | Parent folder |
| Ctrl+O, Del | Open folder, delete |
| Ctrl+wheel | Thumbnail size |
| G, Esc | Back to the viewer |

**Editor**

| Key | Action |
|---|---|
| V, L, A, R | Select, line, arrow, rectangle |
| O or E, P, H | Ellipse, pen, highlighter |
| T, N, B, C | Text, number, redact, crop |
| 1 to 6, [ and ] | Color, size |
| Shift while dragging | 45 degrees, square, circle |
| Wheel, middle drag or Space+drag | Zoom, pan |
| 0, Ctrl+1 | Fit, actual size |
| Ctrl+Z, Ctrl+Y, Ctrl+Shift+Z | Undo, redo |
| Ctrl+C, Ctrl+S, Ctrl+Shift+S | Copy, save, save as |
| Del, Backspace | Delete the selection |
| Enter or Esc, Shift+Enter (in text) | Finish, new line |

Saving an edited photo writes a copy, so the original stays. Saving a capture overwrites its screenshot file.

## Build

Needs Rust with the MSVC toolchain.

```powershell
.\build-release.ps1
```

The result is `target\release\sveg.exe`. The script also keeps local paths out of the executable. `cargo test` runs the tests.

## Install and uninstall

```powershell
.\target\release\sveg.exe install
```

Uninstall from Windows Settings > Apps > SVEG, or run `sveg.exe uninstall`. No administrator rights are needed.

### What install changes

Everything is for your user account only.

- Copies the program to `%LOCALAPPDATA%\Programs\SVEG` and adds a Start menu shortcut.
- Starts a tray agent now and at sign-in (`Run` registry entry). The agent uses a keyboard hook for the capture keys.
- Registers SVEG as an image app (`SVEG.Image`, "Open with", Default apps) and opens Settings. Windows lets only you choose the default.
- Adds the entry in Settings > Apps.
- Turns off "Print Screen opens Snipping Tool" and remembers your previous value.

Uninstall reverses these and restores your Print Screen setting. Your screenshots stay.

### Optional: removing Snipping Tool and Photos

Install asks, one app at a time, whether to remove Snipping Tool and Photos for your account, to save memory and CPU. Saying no changes nothing.

**Removing an app deletes its settings and local data, and SVEG cannot bring that back.** You also lose Snipping Tool's screen recording and text extraction, and Photos' video editing extras. Uninstalling SVEG tries to restore the apps, and opens their Microsoft Store page if that fails. Windows updates or company policy may install them again.

## Known limits

- Clipboard history (Win+V) and OneDrive version history can keep a capture from before you redacted it. Delete those copies yourself.
- The keyboard hook may be flagged by antivirus, and may miss keys while an administrator window has focus.
- HDR screenshots may look washed out.
- WebP, HEIC and AVIF need the Windows codec.
- The executable is not signed, so Windows may warn before running it.

## Measured

Release build on one Windows 11 machine:

| | |
|---|---|
| Executable | 724 KB |
| Viewer with a 12 MP JPEG (synthetic, 1.4 MB) | 37 to 38 MB working set, 16 MB private |
| Time to first paint of that photo, repeated launches | about 350 to 500 ms |
| Idle tray agent | 1.6 MB private |

## Not yet verified

- A real install and uninstall (the registry logic is tested against a scratch key).
- Removing and restoring Snipping Tool and Photos.
- Capture across several monitors.
- Display scaling above 100%.
- A real HEIC photo, including its orientation.

## License

[MIT](LICENSE)
