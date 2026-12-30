//! Direct2D/DirectWrite drawing and the shared toolbar. All coordinates are physical
//! pixels; multiply design sizes by `scale`.

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows_numerics::{Matrix3x2, Vector2};

use crate::decode::Image;

pub const fn rgba(rgb: u32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 255) as f32 / 255.0,
        g: ((rgb >> 8) & 255) as f32 / 255.0,
        b: (rgb & 255) as f32 / 255.0,
        a,
    }
}

/// Window background as 0xRRGGBB.
pub const BG_RGB: u32 = 0x111113;
pub const BG: D2D1_COLOR_F = rgba(BG_RGB, 1.0);
pub const PANEL: D2D1_COLOR_F = rgba(0x1f1f23, 0.96);
pub const HOVER: D2D1_COLOR_F = rgba(0xffffff, 0.10);
pub const ACCENT: D2D1_COLOR_F = rgba(0x4c8dff, 1.0);
pub const TEXT: D2D1_COLOR_F = rgba(0xededf0, 1.0);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Rect { x, y, w, h }
    }

    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }

    pub fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

/// Centered, vertically centered text formats for the current DPI.
#[derive(Clone)]
pub struct Fonts {
    pub ui: IDWriteTextFormat,
    pub icon: IDWriteTextFormat,
}

pub struct Gfx {
    pub d2d: ID2D1Factory,
    pub dwrite: IDWriteFactory,
    pub scale: f32,
    pub fonts: Fonts,
}

impl Gfx {
    pub fn new(scale: f32) -> Result<Gfx> {
        unsafe {
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fonts = Self::make_fonts(&dwrite, scale)?;
            Ok(Gfx {
                d2d,
                dwrite,
                scale,
                fonts,
            })
        }
    }

    pub fn set_scale(&mut self, scale: f32) -> Result<()> {
        self.scale = scale;
        self.fonts = Self::make_fonts(&self.dwrite, scale)?;
        Ok(())
    }

    fn make_fonts(dwrite: &IDWriteFactory, scale: f32) -> Result<Fonts> {
        Ok(Fonts {
            ui: Self::text_format(dwrite, w!("Segoe UI"), 14.0 * scale)?,
            icon: Self::text_format(dwrite, w!("Segoe MDL2 Assets"), 16.0 * scale)?,
        })
    }

    pub fn text_format(
        dwrite: &IDWriteFactory,
        family: PCWSTR,
        size: f32,
    ) -> Result<IDWriteTextFormat> {
        unsafe {
            let format = dwrite.CreateTextFormat(
                family,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!(""),
            )?;
            format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            Ok(format)
        }
    }

    pub fn window_target(&self, hwnd: HWND, w: u32, h: u32) -> Result<ID2D1HwndRenderTarget> {
        // Software rendering keeps the GPU driver out of the process, which saves tens of MB.
        let props = target_props(D2D1_RENDER_TARGET_TYPE_SOFTWARE);
        let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
            hwnd,
            pixelSize: D2D_SIZE_U {
                width: w,
                height: h,
            },
            presentOptions: D2D1_PRESENT_OPTIONS_NONE,
        };
        unsafe { self.d2d.CreateHwndRenderTarget(&props, &hwnd_props) }
    }

    pub fn painter(&self, rt: ID2D1RenderTarget) -> Result<Painter> {
        let brush = unsafe { rt.CreateSolidColorBrush(&TEXT, None)? };
        Ok(Painter {
            rt,
            brush,
            d2d: self.d2d.clone(),
            fonts: self.fonts.clone(),
            scale: self.scale,
        })
    }

    /// Draws on top of a copy of `base` at its own resolution (for saving annotations).
    pub fn render_image(&self, base: &Image, draw: impl FnOnce(&Painter)) -> Result<Image> {
        unsafe {
            let wic: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let target = wic.CreateBitmap(
                base.width,
                base.height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnLoad,
            )?;
            let rt = self
                .d2d
                .CreateWicBitmapRenderTarget(&target, &target_props(Default::default()))?;
            let painter = self.painter(rt)?;
            let bitmap = painter.bitmap(base)?;
            painter.rt.BeginDraw();
            painter.draw_bitmap(
                &bitmap,
                Rect::new(0.0, 0.0, base.width as f32, base.height as f32),
                true,
            );
            draw(&painter);
            painter.rt.EndDraw(None, None)?;
            let mut out = base.clone();
            target.CopyPixels(std::ptr::null(), base.width * 4, &mut out.pixels)?;
            Ok(out)
        }
    }
}

fn target_props(kind: D2D1_RENDER_TARGET_TYPE) -> D2D1_RENDER_TARGET_PROPERTIES {
    D2D1_RENDER_TARGET_PROPERTIES {
        r#type: kind,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        ..Default::default()
    }
}

/// Draws into a window or an offscreen image. `rt` is there for anything not wrapped.
pub struct Painter {
    pub rt: ID2D1RenderTarget,
    pub brush: ID2D1SolidColorBrush,
    pub d2d: ID2D1Factory,
    pub fonts: Fonts,
    pub scale: f32,
}

impl Painter {
    fn color(&self, color: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&color) };
        &self.brush
    }

    pub fn fill_rect(&self, r: Rect, color: D2D1_COLOR_F) {
        unsafe { self.rt.FillRectangle(&r.d2d(), self.color(color)) }
    }

    pub fn stroke_rect(&self, r: Rect, color: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.rt
                .DrawRectangle(&r.d2d(), self.color(color), width, None)
        }
    }

    pub fn fill_round(&self, r: Rect, radius: f32, color: D2D1_COLOR_F) {
        let rounded = D2D1_ROUNDED_RECT {
            rect: r.d2d(),
            radiusX: radius,
            radiusY: radius,
        };
        unsafe { self.rt.FillRoundedRectangle(&rounded, self.color(color)) }
    }

    pub fn line(&self, a: (f32, f32), b: (f32, f32), color: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.rt.DrawLine(
                Vector2 { X: a.0, Y: a.1 },
                Vector2 { X: b.0, Y: b.1 },
                self.color(color),
                width,
                None,
            )
        }
    }

    /// Ellipse inscribed in `r`; filled when `width` is `None`.
    pub fn ellipse(&self, r: Rect, color: D2D1_COLOR_F, width: Option<f32>) {
        let e = D2D1_ELLIPSE {
            point: Vector2 {
                X: r.x + r.w / 2.0,
                Y: r.y + r.h / 2.0,
            },
            radiusX: r.w / 2.0,
            radiusY: r.h / 2.0,
        };
        unsafe {
            match width {
                Some(width) => self.rt.DrawEllipse(&e, self.color(color), width, None),
                None => self.rt.FillEllipse(&e, self.color(color)),
            }
        }
    }

    pub fn text(&self, s: &str, r: Rect, format: &IDWriteTextFormat, color: D2D1_COLOR_F) {
        let text: Vec<u16> = s.encode_utf16().collect();
        unsafe {
            self.rt.DrawText(
                &text,
                format,
                &r.d2d(),
                self.color(color),
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            )
        }
    }

    pub fn max_bitmap_size(&self) -> u32 {
        unsafe { self.rt.GetMaximumBitmapSize() }
    }

    /// Uploads an image. The bitmap is only valid until `Event::DeviceLost`.
    pub fn bitmap(&self, image: &Image) -> Result<ID2D1Bitmap> {
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: target_props(Default::default()).pixelFormat,
            dpiX: 96.0,
            dpiY: 96.0,
        };
        unsafe {
            self.rt.CreateBitmap(
                D2D_SIZE_U {
                    width: image.width,
                    height: image.height,
                },
                Some(image.pixels.as_ptr().cast()),
                image.width * 4,
                &props,
            )
        }
    }

    /// `smooth` is bilinear; otherwise nearest neighbour.
    pub fn draw_bitmap(&self, bitmap: &ID2D1Bitmap, dest: Rect, smooth: bool) {
        let mode = if smooth {
            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR
        } else {
            D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR
        };
        unsafe {
            self.rt
                .DrawBitmap(bitmap, Some(&dest.d2d()), 1.0, mode, None)
        }
    }

    /// Rotates later drawing clockwise by quarter turns around a point; 0 resets.
    pub fn rotate(&self, quarters: u32, x: f32, y: f32) {
        let (s, c) = [(0.0, 1.0), (1.0, 0.0), (0.0, -1.0), (-1.0, 0.0)][quarters as usize % 4];
        let m = Matrix3x2 {
            M11: c,
            M12: s,
            M21: -s,
            M22: c,
            M31: x - x * c + y * s,
            M32: y - x * s - y * c,
        };
        unsafe {
            self.rt
                .cast::<ID2D1RenderTarget>()
                .unwrap()
                .SetTransform(&m)
        }
    }
}

pub struct Button {
    pub id: u32,
    /// A Segoe MDL2 Assets glyph or a short text.
    pub label: &'static str,
    /// Tooltip; include the shortcut key.
    pub tip: &'static str,
    pub active: bool,
    /// A color chip drawn instead of the label.
    pub swatch: Option<D2D1_COLOR_F>,
}

impl Button {
    pub const fn new(id: u32, label: &'static str, tip: &'static str) -> Self {
        Button {
            id,
            label,
            tip,
            active: false,
            swatch: None,
        }
    }

    fn is_icon(&self) -> bool {
        self.label
            .starts_with(|c: char| ('\u{e000}'..'\u{f900}').contains(&c))
    }
}

/// A centered toolbar at the top that appears while the pointer is near it.
#[derive(Default)]
pub struct Toolbar {
    pub buttons: Vec<Button>,
    /// Keeps it visible regardless of the pointer.
    pub pinned: bool,
    near: bool,
    hover: Option<usize>,
}

impl Toolbar {
    pub fn new(buttons: Vec<Button>) -> Self {
        Toolbar {
            buttons,
            ..Default::default()
        }
    }

    pub fn visible(&self) -> bool {
        self.pinned || self.near
    }

    /// Button rectangles, wrapped into centered rows.
    pub fn layout(&self, width: f32, scale: f32) -> Vec<Rect> {
        let (size, gap, pad) = (36.0 * scale, 4.0 * scale, 8.0 * scale);
        let widths: Vec<f32> = self
            .buttons
            .iter()
            .map(|b| {
                if b.is_icon() {
                    size
                } else {
                    size.max((b.label.chars().count() as f32 * 8.0 + 20.0) * scale)
                }
            })
            .collect();
        let mut rects = Vec::with_capacity(widths.len());
        let (mut start, mut y) = (0, 2.0 * pad);
        while start < widths.len() {
            let (mut end, mut row) = (start + 1, widths[start]);
            while end < widths.len() && row + gap + widths[end] <= width - 4.0 * pad {
                row += gap + widths[end];
                end += 1;
            }
            let mut x = ((width - row) / 2.0).max(pad).round();
            for &w in &widths[start..end] {
                rects.push(Rect::new(x, y, w, size));
                x += w + gap;
            }
            y += size + gap;
            start = end;
        }
        rects
    }

    fn panel(rects: &[Rect], scale: f32) -> Rect {
        let pad = 6.0 * scale;
        let left = rects.iter().fold(f32::MAX, |a, r| a.min(r.x));
        let right = rects.iter().fold(0.0f32, |a, r| a.max(r.x + r.w));
        let top = rects.first().map_or(0.0, |r| r.y);
        let bottom = rects.last().map_or(0.0, |r| r.y + r.h);
        Rect::new(
            left - pad,
            top - pad,
            right - left + 2.0 * pad,
            bottom - top + 2.0 * pad,
        )
    }

    /// Returns true when the toolbar must be redrawn.
    pub fn mouse_move(&mut self, x: f32, y: f32, width: f32, scale: f32) -> bool {
        let rects = self.layout(width, scale);
        let panel = Self::panel(&rects, scale);
        let near = y >= 0.0 && y < panel.y + panel.h + 24.0 * scale;
        let hover = rects.iter().position(|r| r.contains(x, y));
        let changed = (near, hover) != (self.near, self.hover);
        (self.near, self.hover) = (near, hover);
        changed
    }

    pub fn mouse_leave(&mut self) -> bool {
        let changed = self.near || self.hover.is_some();
        (self.near, self.hover) = (false, None);
        changed
    }

    /// Whether a visible toolbar covers the point, so clicks must not reach the content.
    pub fn covers(&self, x: f32, y: f32, width: f32, scale: f32) -> bool {
        self.visible() && Self::panel(&self.layout(width, scale), scale).contains(x, y)
    }

    pub fn hit(&self, x: f32, y: f32, width: f32, scale: f32) -> Option<u32> {
        if !self.visible() {
            return None;
        }
        let i = self
            .layout(width, scale)
            .iter()
            .position(|r| r.contains(x, y))?;
        Some(self.buttons[i].id)
    }

    pub fn draw(&self, p: &Painter, width: f32) {
        if !self.visible() || self.buttons.is_empty() {
            return;
        }
        let s = p.scale;
        let rects = self.layout(width, s);
        let panel = Self::panel(&rects, s);
        p.fill_round(panel, 8.0 * s, PANEL);
        for (i, (b, &r)) in self.buttons.iter().zip(&rects).enumerate() {
            if b.active {
                p.fill_round(r, 6.0 * s, ACCENT);
            } else if self.hover == Some(i) {
                p.fill_round(r, 6.0 * s, HOVER);
            }
            let font = if b.is_icon() {
                &p.fonts.icon
            } else {
                &p.fonts.ui
            };
            p.text(b.label, r, font, TEXT);
            if let Some(color) = b.swatch {
                let d = 9.0 * s;
                let chip = Rect::new(r.x + d, r.y + d, r.w - 2.0 * d, r.h - 2.0 * d);
                p.ellipse(chip, color, None);
                p.ellipse(chip, rgba(0xffffff, 0.45), Some(s));
            }
        }
        if let Some(i) = self.hover.filter(|&i| i < rects.len()) {
            let tip = self.buttons[i].tip;
            let w = (tip.chars().count() as f32 * 7.5 + 20.0) * s;
            let x = (rects[i].x + rects[i].w / 2.0 - w / 2.0)
                .min(width - w - 4.0 * s)
                .max(4.0 * s);
            let tip_rect = Rect::new(x, panel.y + panel.h + 6.0 * s, w, 28.0 * s);
            p.fill_round(tip_rect, 6.0 * s, PANEL);
            p.text(tip, tip_rect, &p.fonts.ui, TEXT);
        }
    }
}
