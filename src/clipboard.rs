//! Copy an image to the clipboard as CF_DIB (flattened on white) and PNG (keeps alpha).

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows::Win32::Graphics::Gdi::{BITMAPINFOHEADER, BI_RGB};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::CF_DIB;

use crate::decode::{self, Format, Image};

pub fn set_image(owner: HWND, image: &Image) -> Result<(), String> {
    let header = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: image.width as i32,
        biHeight: image.height as i32, // positive: bottom-up, which every consumer accepts
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };
    let mut dib = Vec::with_capacity(size_of::<BITMAPINFOHEADER>() + image.pixels.len());
    dib.extend_from_slice(unsafe {
        std::slice::from_raw_parts(
            (&header as *const BITMAPINFOHEADER).cast::<u8>(),
            size_of::<BITMAPINFOHEADER>(),
        )
    });
    for row in image.pixels.chunks_exact(image.width as usize * 4).rev() {
        for px in row.chunks_exact(4) {
            let white = 255 - px[3];
            dib.extend([
                px[0].saturating_add(white),
                px[1].saturating_add(white),
                px[2].saturating_add(white),
                255,
            ]);
        }
    }
    let png = decode::encode(image, Format::Png)?;
    unsafe {
        // Another program, often a clipboard manager, may be holding it for a moment.
        let mut opened = OpenClipboard(Some(owner));
        for _ in 0..10 {
            if opened.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
            opened = OpenClipboard(Some(owner));
        }
        opened.map_err(|e| e.to_string())?;
        let result = (|| {
            EmptyClipboard()?;
            put(CF_DIB.0 as u32, &dib)?;
            put(RegisterClipboardFormatW(w!("PNG")), &png)
        })();
        let _ = CloseClipboard();
        result.map_err(|e: windows::core::Error| e.message())
    }
}

unsafe fn put(format: u32, data: &[u8]) -> windows::core::Result<()> {
    let handle = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
    let ptr = GlobalLock(handle).cast::<u8>();
    if ptr.is_null() {
        let _ = GlobalFree(Some(handle));
        return Err(windows::core::Error::from_thread());
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
    let _ = GlobalUnlock(handle);
    // The clipboard owns the memory only if this succeeds.
    if let Err(e) = SetClipboardData(format, Some(HANDLE(handle.0))) {
        let _ = GlobalFree(Some(handle));
        return Err(e);
    }
    Ok(())
}
