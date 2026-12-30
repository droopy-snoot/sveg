//! WIC decode and encode, GIF playback and folder listing.

use std::io::Write;
use std::path::{Path, PathBuf};

use windows::core::{w, Interface, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{GENERIC_READ, WINCODEC_ERR_COMPONENTNOTFOUND};
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2, PROPVARIANT};
use windows::Win32::System::Com::*;
use windows::Win32::System::Variant::{VARIANT, VT_UI1, VT_UI2};
use windows::Win32::UI::Shell::{SHCreateMemStream, StrCmpLogicalW};

use crate::shell::wide;

pub const EXTENSIONS: [&str; 15] = [
    "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "dib", "tif", "tiff", "ico", "webp", "heic",
    "heif", "avif",
];

/// Largest buffer a single decode may allocate.
const MAX_BYTES: u64 = 512 << 20;

/// Pixels are premultiplied BGRA, top-down, `width * 4` bytes per row.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl Image {
    /// A transparent image; fails instead of aborting when it does not fit in memory.
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        let bytes = (width as u64 * height as u64).saturating_mul(4);
        if width == 0 || height == 0 || bytes > MAX_BYTES {
            return Err(format!("Image size {width}x{height} is not supported."));
        }
        let mut pixels = Vec::new();
        pixels
            .try_reserve_exact(bytes as usize)
            .map_err(|_| "Not enough memory for this image.".to_string())?;
        pixels.resize(bytes as usize, 0);
        Ok(Image {
            width,
            height,
            pixels,
        })
    }
}

pub struct Decoded {
    pub image: Image,
    /// Size of the source after EXIF orientation; larger than `image` when downscaled.
    pub full: (u32, u32),
}

fn factory() -> windows::core::Result<IWICImagingFactory> {
    unsafe {
        // Fails harmlessly when this thread already initialised COM.
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
    }
}

fn error_text(path: &Path, e: windows::core::Error) -> String {
    let ext = extension(path);
    if e.code() == WINCODEC_ERR_COMPONENTNOTFOUND
        && matches!(ext.as_str(), "webp" | "heic" | "heif" | "avif")
    {
        return format!(
            "Windows has no codec for .{ext} files, or this one is damaged.\nThe image extension is in Microsoft Store."
        );
    }
    format!("Cannot open this image.\n{}", e.message())
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn open(f: &IWICImagingFactory, path: &Path) -> windows::core::Result<IWICBitmapDecoder> {
    unsafe {
        f.CreateDecoderFromFilename(
            PCWSTR(wide(path).as_ptr()),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )
    }
}

fn query_u32(reader: &IWICMetadataQueryReader, name: PCWSTR) -> Option<u32> {
    let mut value = PROPVARIANT::default();
    unsafe {
        reader.GetMetadataByName(name, &mut value).ok()?;
        let v = &value.Anonymous.Anonymous;
        match v.vt {
            VT_UI1 => Some(v.Anonymous.bVal as u32),
            VT_UI2 => Some(v.Anonymous.uiVal as u32),
            _ => None,
        }
    }
}

fn orientation(frame: &IWICBitmapFrameDecode) -> u32 {
    let Ok(reader) = (unsafe { frame.GetMetadataQueryReader() }) else {
        return 1;
    };
    // JPEG, then TIFF.
    query_u32(&reader, w!("/app1/ifd/{ushort=274}"))
        .or_else(|| query_u32(&reader, w!("/ifd/{ushort=274}")))
        .filter(|o| (1..=8).contains(o))
        .unwrap_or(1)
}

/// Fits `size` inside `max`, never enlarging.
fn shrink(size: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let s = (max.0 as f64 / size.0 as f64)
        .min(max.1 as f64 / size.1 as f64)
        .min(1.0);
    (
        ((size.0 as f64 * s).round() as u32).max(1),
        ((size.1 as f64 * s).round() as u32).max(1),
    )
}

fn pbgra(
    f: &IWICImagingFactory,
    source: &IWICBitmapSource,
) -> windows::core::Result<IWICBitmapSource> {
    unsafe {
        let converter = f.CreateFormatConverter()?;
        converter.Initialize(
            source,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )?;
        converter.cast()
    }
}

/// Decodes the first frame with EXIF orientation applied, downscaled to fit `max` if given.
pub fn load(path: &Path, max: Option<(u32, u32)>) -> Result<Decoded, String> {
    let wrap = |e| error_text(path, e);
    let f = factory().map_err(wrap)?;
    unsafe {
        let decoder = open(&f, path).map_err(wrap)?;
        let frame = decoder.GetFrame(0).map_err(wrap)?;
        let (mut w, mut h) = (0, 0);
        frame.GetSize(&mut w, &mut h).map_err(wrap)?;
        if w == 0 || h == 0 {
            return Err("Cannot open this image.\nIt has no pixels.".into());
        }
        let container = decoder.GetContainerFormat().map_err(wrap)?;
        // The HEIF codec (HEIC, AVIF) rotates by itself but still reports the EXIF tag.
        let o = if container == GUID_ContainerFormatHeif {
            1
        } else {
            orientation(&frame)
        };
        let swap = o >= 5;
        let size = match max {
            Some((mw, mh)) => shrink((w, h), if swap { (mh, mw) } else { (mw, mh) }),
            None => (w, h),
        };
        let mut image = Image::new(size.0, size.1)?;
        let mut source: IWICBitmapSource = frame.cast().map_err(wrap)?;
        // Scaling the JPEG decoder directly lets it skip detail it would throw away;
        // other formats are premultiplied first so transparent edges scale correctly.
        let jpeg = container == GUID_ContainerFormatJpeg;
        if !jpeg {
            source = pbgra(&f, &source).map_err(wrap)?;
        }
        if size != (w, h) {
            let scaler = f.CreateBitmapScaler().map_err(wrap)?;
            scaler
                .Initialize(&source, size.0, size.1, WICBitmapInterpolationModeFant)
                .map_err(wrap)?;
            source = scaler.cast().map_err(wrap)?;
        }
        if jpeg {
            source = pbgra(&f, &source).map_err(wrap)?;
        }
        source
            .CopyPixels(std::ptr::null(), size.0 * 4, &mut image.pixels)
            .map_err(wrap)?;
        Ok(Decoded {
            image: orient(image, o)?,
            full: if swap { (h, w) } else { (w, h) },
        })
    }
}

/// Maps a destination pixel back to its source pixel for an EXIF orientation (1-8).
/// `w` and `h` are the source size.
fn source_of(o: u32, x: u32, y: u32, w: u32, h: u32) -> (u32, u32) {
    match o {
        2 => (w - 1 - x, y),
        3 => (w - 1 - x, h - 1 - y),
        4 => (x, h - 1 - y),
        5 => (y, x),
        6 => (y, h - 1 - x),
        7 => (w - 1 - y, h - 1 - x),
        8 => (w - 1 - y, x),
        _ => (x, y),
    }
}

/// Applies an EXIF orientation (1-8); 6 is 90 degrees clockwise, 3 is 180, 8 is 270.
pub fn orient(image: Image, o: u32) -> Result<Image, String> {
    if !(2..=8).contains(&o) {
        return Ok(image);
    }
    let (w, h) = (image.width, image.height);
    let (dw, dh) = if o >= 5 { (h, w) } else { (w, h) };
    let mut out = Image::new(dw, dh)?;
    for (i, px) in out.pixels.chunks_exact_mut(4).enumerate() {
        let (x, y) = ((i % dw as usize) as u32, (i / dw as usize) as u32);
        let (sx, sy) = source_of(o, x, y, w, h);
        let s = (sy as usize * w as usize + sx as usize) * 4;
        px.copy_from_slice(&image.pixels[s..s + 4]);
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Png,
    Jpeg,
    Bmp,
}

impl Format {
    pub fn from_path(path: &Path) -> Option<Format> {
        match extension(path).as_str() {
            "png" => Some(Format::Png),
            "jpg" | "jpeg" | "jpe" | "jfif" => Some(Format::Jpeg),
            "bmp" | "dib" => Some(Format::Bmp),
            _ => None,
        }
    }
}

/// Encodes to an in-memory file. PNG keeps alpha; JPEG and BMP are flattened on white.
pub fn encode(image: &Image, format: Format) -> Result<Vec<u8>, String> {
    let alpha = format == Format::Png;
    let bpp = if alpha { 4 } else { 3 };
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(image.width as usize * image.height as usize * bpp)
        .map_err(|_| "Not enough memory to save this image.".to_string())?;
    for px in image.pixels.chunks_exact(4) {
        let a = px[3] as u32;
        for &c in &px[..3] {
            pixels.push(if !alpha {
                c.saturating_add(255 - px[3])
            } else if a == 0 {
                0
            } else {
                ((c as u32 * 255 + a / 2) / a).min(255) as u8
            });
        }
        if alpha {
            pixels.push(px[3]);
        }
    }
    encode_raw(image.width, image.height, &pixels, format)
        .map_err(|e| format!("Could not encode the image.\n{}", e.message()))
}

fn encode_raw(w: u32, h: u32, pixels: &[u8], format: Format) -> windows::core::Result<Vec<u8>> {
    let f = factory()?;
    let (container, mut pixel_format): (GUID, GUID) = match format {
        Format::Png => (GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA),
        Format::Jpeg => (GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR),
        Format::Bmp => (GUID_ContainerFormatBmp, GUID_WICPixelFormat24bppBGR),
    };
    unsafe {
        let stream = SHCreateMemStream(None).ok_or_else(windows::core::Error::from_thread)?;
        let encoder = f.CreateEncoder(&container, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut options: Option<IPropertyBag2> = None;
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.ok_or_else(windows::core::Error::from_thread)?;
        if let (Format::Jpeg, Some(options)) = (format, &options) {
            let mut name = wide("ImageQuality");
            let property = PROPBAG2 {
                pstrName: PWSTR(name.as_mut_ptr()),
                ..Default::default()
            };
            options.Write(1, &property, &VARIANT::from(0.92f32))?;
        }
        frame.Initialize(options.as_ref())?;
        frame.SetSize(w, h)?;
        frame.SetPixelFormat(&mut pixel_format)?;
        let stride = w * if format == Format::Png { 4 } else { 3 };
        frame.WritePixels(h, stride, pixels)?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut len = 0;
        stream.Seek(0, STREAM_SEEK_END, Some(&mut len))?;
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut out = vec![0u8; len as usize];
        stream
            .Read(out.as_mut_ptr().cast(), out.len() as u32, None)
            .ok()?;
        Ok(out)
    }
}

/// Saves in the format given by the extension, replacing the file only once fully written.
pub fn save(image: &Image, path: &Path) -> Result<(), String> {
    let format = Format::from_path(path).ok_or("Save as .png, .jpg or .bmp.")?;
    let bytes = encode(image, format)?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".sveg-tmp");
    let temp = PathBuf::from(temp);
    std::fs::File::create(&temp)
        .and_then(|mut file| {
            file.write_all(&bytes)?;
            // On disk before it replaces the old file, in case of power loss.
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&temp);
            format!("Could not save the image.\n{e}")
        })
}

/// An animated GIF, composited one frame at a time. Keeps the file open while alive.
pub struct Animation {
    factory: IWICImagingFactory,
    decoder: IWICBitmapDecoder,
    frames: u32,
    index: u32,
    /// The picture to show.
    pub canvas: Image,
    /// Area and disposal of the frame on the canvas, undone before the next one.
    last: Option<([u32; 4], u32)>,
    saved: Option<Vec<u8>>,
}

impl Animation {
    /// `None` when the file is not an animation.
    pub fn open(path: &Path) -> Option<Animation> {
        if extension(path) != "gif" {
            return None;
        }
        let factory = factory().ok()?;
        let decoder = open(&factory, path).ok()?;
        let frames = unsafe { decoder.GetFrameCount() }.ok()?;
        if frames < 2 {
            return None;
        }
        let reader = unsafe { decoder.GetMetadataQueryReader() }.ok()?;
        let w = query_u32(&reader, w!("/logscrdesc/Width"))?;
        let h = query_u32(&reader, w!("/logscrdesc/Height"))?;
        Some(Animation {
            factory,
            decoder,
            frames,
            index: 0,
            canvas: Image::new(w, h).ok()?,
            last: None,
            saved: None,
        })
    }

    /// Composites the next frame and returns how long to show it, in milliseconds.
    pub fn advance(&mut self) -> Result<u32, String> {
        self.compose()
            .map_err(|e| format!("Broken animation.\n{}", e.message()))
    }

    fn compose(&mut self) -> windows::core::Result<u32> {
        if self.index == 0 {
            self.canvas.pixels.fill(0);
            self.last = None;
        }
        let stride = self.canvas.width as usize * 4;
        match self.last.take() {
            // Restore to background.
            Some(([x, y, w, h], 2)) => {
                for row in y..y + h {
                    let at = row as usize * stride + x as usize * 4;
                    self.canvas.pixels[at..at + w as usize * 4].fill(0);
                }
            }
            // Restore to previous.
            Some((_, 3)) => {
                if let Some(saved) = &self.saved {
                    self.canvas.pixels.copy_from_slice(saved);
                }
            }
            _ => {}
        }
        unsafe {
            let frame = self.decoder.GetFrame(self.index)?;
            let meta = frame.GetMetadataQueryReader()?;
            let left = query_u32(&meta, w!("/imgdesc/Left")).unwrap_or(0);
            let top = query_u32(&meta, w!("/imgdesc/Top")).unwrap_or(0);
            let delay = query_u32(&meta, w!("/grctlext/Delay")).unwrap_or(0);
            let disposal = query_u32(&meta, w!("/grctlext/Disposal")).unwrap_or(0);
            let (mut fw, mut fh) = (0, 0);
            frame.GetSize(&mut fw, &mut fh)?;
            // Clip frames that stick out of the logical screen.
            let x = left.min(self.canvas.width);
            let y = top.min(self.canvas.height);
            let w = fw.min(self.canvas.width - x);
            let h = fh.min(self.canvas.height - y);
            if disposal == 3 {
                self.saved = Some(self.canvas.pixels.clone());
            }
            if w > 0 && h > 0 {
                let source = pbgra(&self.factory, &frame.cast()?)?;
                let mut buf = vec![0u8; w as usize * h as usize * 4];
                let rect = WICRect {
                    X: 0,
                    Y: 0,
                    Width: w as i32,
                    Height: h as i32,
                };
                source.CopyPixels(&rect, w * 4, &mut buf)?;
                for (row, line) in buf.chunks_exact(w as usize * 4).enumerate() {
                    let at = (y as usize + row) * stride + x as usize * 4;
                    let dest = &mut self.canvas.pixels[at..at + line.len()];
                    for (d, s) in dest.chunks_exact_mut(4).zip(line.chunks_exact(4)) {
                        // GIF pixels are either opaque or fully transparent.
                        if s[3] != 0 {
                            d.copy_from_slice(s);
                        }
                    }
                }
            }
            self.last = Some(([x, y, w, h], disposal));
            self.index = (self.index + 1) % self.frames;
            // Like browsers: missing or 10 ms delays play at 100 ms.
            Ok(if delay <= 1 { 100 } else { delay * 10 })
        }
    }
}

/// Explorer-like ordering: "img2" before "img10".
pub fn natural_cmp(a: &Path, b: &Path) -> std::cmp::Ordering {
    let (a, b) = (wide(a), wide(b));
    unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0)
}

pub fn is_image(path: &Path) -> bool {
    EXTENSIONS.contains(&extension(path).as_str())
}

/// The images in a folder, naturally sorted.
pub fn list_images(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .map(|e| e.path())
        .filter(|p| is_image(p))
        .collect();
    files.sort_by(|a, b| natural_cmp(a, b));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("sveg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn sample(w: u32, h: u32) -> Image {
        let mut image = Image::new(w, h).unwrap();
        for (i, px) in image.pixels.chunks_exact_mut(4).enumerate() {
            px.copy_from_slice(&[(i * 7) as u8, (i * 3) as u8, 200, 255]);
        }
        image
    }

    #[test]
    fn natural_sort() {
        let mut names = ["img10.png", "img2.png", "IMG1.png", "a.png"].map(PathBuf::from);
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            names,
            ["a.png", "IMG1.png", "img2.png", "img10.png"].map(PathBuf::from)
        );
    }

    #[test]
    fn lossless_round_trip() {
        let image = sample(37, 21);
        for name in ["r.png", "r.bmp"] {
            let path = temp(name);
            save(&image, &path).unwrap();
            let back = load(&path, None).unwrap();
            assert_eq!(back.full, (37, 21));
            assert_eq!(back.image, image, "{name}");
        }
    }

    #[test]
    fn png_keeps_alpha() {
        let mut image = Image::new(2, 1).unwrap();
        image.pixels = vec![0, 0, 128, 128, 0, 0, 0, 0];
        let path = temp("alpha.png");
        save(&image, &path).unwrap();
        assert_eq!(load(&path, None).unwrap().image, image);
    }

    #[test]
    fn jpeg_round_trip_and_downscale() {
        let mut image = Image::new(400, 200).unwrap();
        for px in image.pixels.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 120, 230, 255]);
        }
        let path = temp("r.jpg");
        save(&image, &path).unwrap();
        let back = load(&path, Some((100, 100))).unwrap();
        assert_eq!(back.full, (400, 200));
        assert_eq!((back.image.width, back.image.height), (100, 50));
        for (a, b) in back.image.pixels.iter().zip([10u8, 120, 230, 255]) {
            assert!(a.abs_diff(b) <= 3);
        }
    }

    #[test]
    fn exif_orientation_mapping() {
        // 3x2 source with pixels numbered 0..6:  0 1 2 / 3 4 5
        let mut image = Image::new(3, 2).unwrap();
        for (i, px) in image.pixels.chunks_exact_mut(4).enumerate() {
            px[0] = i as u8;
        }
        let expected: [(u32, [u8; 6]); 8] = [
            (1, [0, 1, 2, 3, 4, 5]),
            (2, [2, 1, 0, 5, 4, 3]),
            (3, [5, 4, 3, 2, 1, 0]),
            (4, [3, 4, 5, 0, 1, 2]),
            (5, [0, 3, 1, 4, 2, 5]),
            (6, [3, 0, 4, 1, 5, 2]),
            (7, [5, 2, 4, 1, 3, 0]),
            (8, [2, 5, 1, 4, 0, 3]),
        ];
        for (o, want) in expected {
            let out = orient(image.clone(), o).unwrap();
            let got: Vec<u8> = out.pixels.chunks_exact(4).map(|p| p[0]).collect();
            assert_eq!(got, want, "orientation {o}");
            assert_eq!(out.width, if o >= 5 { 2 } else { 3 });
        }
    }

    #[test]
    fn exif_tag_is_read_from_jpeg() {
        let mut jpeg = encode(&sample(40, 20), Format::Jpeg).unwrap();
        // APP1 holding a little-endian TIFF with one entry: orientation = 6.
        let app1: &[u8] = b"\xff\xe1\0\x22Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
        jpeg.splice(2..2, app1.iter().copied());
        let path = temp("exif.jpg");
        std::fs::write(&path, jpeg).unwrap();
        let out = load(&path, None).unwrap();
        assert_eq!(out.full, (20, 40));
        assert_eq!((out.image.width, out.image.height), (20, 40));
    }

    #[test]
    fn bad_files_are_errors() {
        let path = temp("corrupt.png");
        std::fs::write(&path, b"not an image").unwrap();
        assert!(load(&path, None).is_err());
        assert!(load(&temp("missing.png"), None).is_err());
        assert!(Image::new(u32::MAX, u32::MAX).is_err());
        assert!(Image::new(0, 5).is_err());
    }

    #[test]
    fn gif_frames_and_disposal() {
        // 2x1, two frames: red+red, then a 1x1 blue frame at x=1.
        #[rustfmt::skip]
        let gif: &[u8] = &[
            b'G', b'I', b'F', b'8', b'9', b'a', 2, 0, 1, 0, 0x81, 0, 0,
            255, 0, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0,
            0x21, 0xF9, 4, 4, 5, 0, 0, 0,
            0x2C, 0, 0, 0, 0, 2, 0, 1, 0, 0, 2, 2, 0x04, 0x0A, 0,
            0x21, 0xF9, 4, 4, 0, 0, 0, 0,
            0x2C, 1, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0,
            0x3B,
        ];
        let path = temp("a.gif");
        std::fs::write(&path, gif).unwrap();
        let mut anim = Animation::open(&path).unwrap();
        assert_eq!(anim.advance().unwrap(), 50);
        assert_eq!(anim.canvas.pixels, [0, 0, 255, 255, 0, 0, 255, 255]);
        assert_eq!(anim.advance().unwrap(), 100);
        assert_eq!(anim.canvas.pixels, [0, 0, 255, 255, 255, 0, 0, 255]);
        anim.advance().unwrap();
        assert_eq!(anim.canvas.pixels, [0, 0, 255, 255, 0, 0, 255, 255]);
    }
}
