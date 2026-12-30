//! Photo viewer: zoom, pan, rotate, folder navigation and animated GIFs.

use std::path::PathBuf;

use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, IDC_SIZEALL};

use crate::app::{Cx, Event, Mouse, MouseButton, Nav, View};
use crate::decode::{self, Animation, Image};
use crate::gfx::{self, Button, Painter, Rect, Toolbar};
use crate::{clipboard, shell};

const OPEN: u32 = 1;
const PREV: u32 = 2;
const NEXT: u32 = 3;
const ZOOM_OUT: u32 = 4;
const ZOOM_IN: u32 = 5;
const FIT: u32 = 6;
const ACTUAL: u32 = 7;
const ROTATE: u32 = 8;
const FULLSCREEN: u32 = 9;
const GALLERY: u32 = 10;
const EDIT: u32 = 11;
const COPY: u32 = 12;
const REVEAL: u32 = 13;
const DELETE: u32 = 14;

pub(crate) const GIF_TIMER: usize = 1;
const MAX_ZOOM: f32 = 32.0;

/// Zoom that shows the whole image without enlarging it.
pub fn fit_scale(image: (f32, f32), view: (f32, f32)) -> f32 {
    (view.0 / image.0).min(view.1 / image.1).min(1.0)
}

/// New pan that keeps the image point under `cursor` still. `cursor` and `pan` are
/// relative to the view center.
pub fn zoom_pan(pan: (f32, f32), cursor: (f32, f32), old: f32, new: f32) -> (f32, f32) {
    let k = new / old;
    (
        cursor.0 - (cursor.0 - pan.0) * k,
        cursor.1 - (cursor.1 - pan.1) * k,
    )
}

/// Keeps the image covering the view, or centered on an axis where it is smaller.
pub fn clamp_pan(pan: (f32, f32), shown: (f32, f32), view: (f32, f32)) -> (f32, f32) {
    let axis = |p: f32, s: f32, v: f32| {
        let limit = ((s - v) / 2.0).max(0.0);
        p.clamp(-limit, limit)
    };
    (axis(pan.0, shown.0, view.0), axis(pan.1, shown.1, view.1))
}

pub struct Viewer {
    path: Option<PathBuf>,
    /// Decoded pixels waiting to be uploaded; freed once on the GPU.
    pending: Option<Image>,
    bitmap: Option<ID2D1Bitmap>,
    animation: Option<Animation>,
    /// Source size in pixels.
    full: (u32, u32),
    /// The bitmap has as many pixels as it can have.
    sharp: bool,
    error: Option<String>,
    /// `None` fits the window.
    zoom: Option<f32>,
    pan: (f32, f32),
    /// Clockwise quarter turns, view only.
    turns: u32,
    drag: Option<(f32, f32)>,
    toolbar: Toolbar,
}

impl Viewer {
    pub fn new(cx: &mut Cx, path: Option<PathBuf>) -> Self {
        let mut viewer = Viewer {
            path: None,
            pending: None,
            bitmap: None,
            animation: None,
            full: (0, 0),
            sharp: false,
            error: None,
            zoom: None,
            pan: (0.0, 0.0),
            turns: 0,
            drag: None,
            toolbar: Toolbar::new(vec![
                Button::new(OPEN, "\u{e8e5}", "Open (Ctrl+O)"),
                Button::new(PREV, "\u{e76b}", "Previous (Left)"),
                Button::new(NEXT, "\u{e76c}", "Next (Right)"),
                Button::new(ZOOM_OUT, "\u{e71f}", "Zoom out (-)"),
                Button::new(ZOOM_IN, "\u{e8a3}", "Zoom in (+)"),
                Button::new(FIT, "\u{e9a6}", "Fit to window (0)"),
                Button::new(ACTUAL, "1:1", "Actual size (1)"),
                Button::new(ROTATE, "\u{e7ad}", "Rotate (R, Shift+R)"),
                Button::new(FULLSCREEN, "\u{e740}", "Fullscreen (F)"),
                Button::new(GALLERY, "\u{f0e2}", "Gallery (G)"),
                Button::new(EDIT, "\u{e70f}", "Edit (E)"),
                Button::new(COPY, "\u{e8c8}", "Copy (Ctrl+C)"),
                Button::new(REVEAL, "\u{e838}", "Show in Explorer (Ctrl+E)"),
                Button::new(DELETE, "\u{e74d}", "Delete to Recycle Bin (Del)"),
            ]),
        };
        match path {
            Some(path) => viewer.open(cx, path),
            None => {
                viewer.toolbar.pinned = true;
                cx.set_title("SVEG");
            }
        }
        viewer
    }

    fn unload(&mut self, cx: &mut Cx) {
        cx.kill_timer(GIF_TIMER);
        self.animation = None;
        self.bitmap = None;
        self.pending = None;
        self.error = None;
    }

    fn open(&mut self, cx: &mut Cx, path: PathBuf) {
        self.unload(cx);
        (self.zoom, self.pan, self.turns, self.drag) = (None, (0.0, 0.0), 0, None);
        self.toolbar.pinned = false;
        self.path = Some(path);
        self.load(cx);
        self.update_title(cx);
        cx.invalidate();
    }

    /// Reads the current file at about screen size.
    fn load(&mut self, cx: &mut Cx) {
        let Some(path) = self.path.clone() else {
            return;
        };
        self.unload(cx);
        if let Some(mut animation) = Animation::open(&path) {
            match animation.advance() {
                Ok(delay) => {
                    self.full = (animation.canvas.width, animation.canvas.height);
                    self.sharp = true;
                    self.animation = Some(animation);
                    cx.set_timer(GIF_TIMER, delay);
                }
                Err(e) => self.error = Some(e),
            }
        } else {
            match decode::load(&path, Some(cx.monitor_size())) {
                Ok(d) => {
                    self.full = d.full;
                    self.sharp = (d.image.width, d.image.height) == d.full;
                    self.pending = Some(d.image);
                }
                Err(e) => self.error = Some(e),
            }
        }
    }

    /// Replaces the screen-sized bitmap with all the pixels the renderer accepts.
    fn load_sharp(&mut self, p: &Painter) {
        // Set first so that a failure is not retried on every paint.
        self.sharp = true;
        let Some(path) = &self.path else { return };
        let max = p.max_bitmap_size();
        if let Ok(d) = decode::load(path, Some((max, max))) {
            self.bitmap = p.bitmap(&d.image).ok();
        }
    }

    fn update_title(&self, cx: &Cx) {
        let name = self
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        cx.set_title(&if self.error.is_some() {
            format!("{name} - SVEG")
        } else {
            format!("{name} ({} x {}) - SVEG", self.full.0, self.full.1)
        });
    }

    fn loaded(&self) -> bool {
        self.path.is_some() && self.error.is_none()
    }

    /// Source size as shown, after rotation.
    fn turned(&self) -> (f32, f32) {
        let (w, h) = (self.full.0 as f32, self.full.1 as f32);
        if self.turns % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }

    fn scale(&self, view: (f32, f32)) -> f32 {
        self.zoom.unwrap_or_else(|| fit_scale(self.turned(), view))
    }

    /// Zooms around a client point.
    fn zoom_to(&mut self, cx: &Cx, scale: f32, at: (f32, f32)) {
        if !self.loaded() {
            return;
        }
        let view = cx.size();
        let old = self.scale(view);
        let new = scale.clamp(fit_scale(self.turned(), view).min(0.1), MAX_ZOOM);
        let cursor = (at.0 - view.0 / 2.0, at.1 - view.1 / 2.0);
        let pan = zoom_pan(self.pan, cursor, old, new);
        let (w, h) = self.turned();
        self.pan = clamp_pan(pan, (w * new, h * new), view);
        self.zoom = Some(new);
        cx.invalidate();
    }

    fn step(&mut self, cx: &mut Cx, to: impl Fn(usize, usize) -> usize) {
        let Some(path) = &self.path else { return };
        let Some(dir) = path.parent() else { return };
        let files = decode::list_images(dir);
        if files.is_empty() {
            return;
        }
        // A file that is gone keeps its place in the sort order.
        let at = files
            .partition_point(|f| decode::natural_cmp(f, path).is_lt())
            .min(files.len() - 1);
        let next = files[to(at, files.len())].clone();
        if next != *path {
            self.open(cx, next);
        }
    }

    /// The current picture at full resolution, rotated as shown.
    fn full_image(&self) -> Result<Image, String> {
        let image = match (&self.animation, &self.path) {
            (Some(a), _) => a.canvas.clone(),
            (None, Some(path)) => decode::load(path, None)?.image,
            _ => return Err("No image.".into()),
        };
        decode::orient(image, [1, 6, 3, 8][self.turns as usize % 4])
    }

    fn delete(&mut self, cx: &mut Cx) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !cx.confirm(&format!("Move \"{name}\" to the Recycle Bin?")) {
            return;
        }
        let dir = path.parent().map(PathBuf::from).unwrap_or_default();
        let at = decode::list_images(&dir).iter().position(|f| *f == path);
        // An open animation holds the file.
        let animated = self.animation.take().is_some();
        cx.kill_timer(GIF_TIMER);
        let result = shell::recycle(cx.hwnd, &path);
        if result.is_err() || path.exists() {
            if animated {
                self.load(cx);
            }
            if let Err(e) = result {
                shell::error_box(&e);
            }
            cx.invalidate();
            return;
        }
        let files = decode::list_images(&dir);
        match at.map(|i| i.min(files.len().saturating_sub(1))) {
            Some(i) if !files.is_empty() => self.open(cx, files[i].clone()),
            _ => cx.go(Nav::Viewer(None)),
        }
    }

    fn command(&mut self, cx: &mut Cx, id: u32) {
        let view = cx.size();
        let center = (view.0 / 2.0, view.1 / 2.0);
        match id {
            OPEN => {
                if let Some(path) = shell::open_dialog(cx.hwnd) {
                    self.open(cx, path);
                }
            }
            PREV => self.step(cx, |i, n| (i + n - 1) % n),
            NEXT => self.step(cx, |i, n| (i + 1) % n),
            ZOOM_IN => self.zoom_to(cx, self.scale(view) * 1.25, center),
            ZOOM_OUT => self.zoom_to(cx, self.scale(view) / 1.25, center),
            FIT => (self.zoom, self.pan) = (None, (0.0, 0.0)),
            ACTUAL => self.zoom_to(cx, 1.0, center),
            ROTATE if self.loaded() => {
                self.turns = (self.turns + 1) % 4;
                (self.zoom, self.pan) = (None, (0.0, 0.0));
            }
            FULLSCREEN => cx.toggle_fullscreen(),
            GALLERY => {
                if let Some(dir) = self.path.as_ref().and_then(|p| p.parent()) {
                    cx.go(Nav::Gallery {
                        dir: dir.into(),
                        selected: self.path.clone(),
                    });
                }
            }
            EDIT if self.loaded() => match self.full_image() {
                Ok(image) => cx.go(Nav::Editor {
                    image,
                    path: self.path.clone(),
                    capture: false,
                }),
                Err(e) => shell::error_box(&e),
            },
            COPY if self.loaded() => {
                if let Err(e) = self
                    .full_image()
                    .and_then(|image| clipboard::set_image(cx.hwnd, &image))
                {
                    shell::error_box(&e);
                }
            }
            REVEAL => {
                if let Some(path) = &self.path {
                    shell::reveal(path);
                }
            }
            DELETE => self.delete(cx),
            _ => {}
        }
        cx.invalidate();
    }

    fn key(&mut self, cx: &mut Cx, key: VIRTUAL_KEY, ctrl: bool, shift: bool) {
        let id = match key {
            VK_O if ctrl => OPEN,
            VK_C if ctrl => COPY,
            VK_E if ctrl => REVEAL,
            _ if ctrl => return,
            VK_LEFT | VK_PRIOR | VK_BACK => PREV,
            VK_RIGHT | VK_NEXT | VK_SPACE => NEXT,
            VK_OEM_PLUS | VK_ADD | VK_UP => ZOOM_IN,
            VK_OEM_MINUS | VK_SUBTRACT | VK_DOWN => ZOOM_OUT,
            VK_0 | VK_NUMPAD0 => FIT,
            VK_1 | VK_NUMPAD1 => ACTUAL,
            VK_F | VK_F11 => FULLSCREEN,
            VK_G => GALLERY,
            VK_E => EDIT,
            VK_DELETE => DELETE,
            VK_R => {
                // Three clockwise turns make one counter-clockwise.
                for _ in 0..if shift { 3 } else { 1 } {
                    self.command(cx, ROTATE);
                }
                return;
            }
            VK_HOME => return self.step(cx, |_, _| 0),
            VK_END => return self.step(cx, |_, n| n - 1),
            VK_ESCAPE => {
                if cx.is_fullscreen() {
                    cx.toggle_fullscreen();
                } else {
                    cx.close();
                }
                return;
            }
            _ => return,
        };
        self.command(cx, id);
    }

    fn mouse_move(&mut self, cx: &mut Cx, m: Mouse) {
        let view = cx.size();
        if let Some((x, y)) = self.drag {
            let s = self.scale(view);
            let (w, h) = self.turned();
            let pan = (self.pan.0 + m.x - x, self.pan.1 + m.y - y);
            self.pan = clamp_pan(pan, (w * s, h * s), view);
            self.drag = Some((m.x, m.y));
            cx.invalidate();
        } else if self.toolbar.mouse_move(m.x, m.y, view.0, cx.scale()) {
            cx.invalidate();
        }
    }
}

impl View for Viewer {
    fn paint(&mut self, cx: &mut Cx, p: &Painter) {
        let view = cx.size();
        let area = Rect::new(0.0, 0.0, view.0, view.1);
        if let Some(image) = self.pending.take() {
            match p.bitmap(&image) {
                Ok(bitmap) => self.bitmap = Some(bitmap),
                Err(e) => self.error = Some(format!("Cannot show this image.\n{}", e.message())),
            }
        }
        if let Some(animation) = &self.animation {
            match &self.bitmap {
                Some(bitmap) => unsafe {
                    let canvas = &animation.canvas;
                    let _ = bitmap.CopyFromMemory(
                        None,
                        canvas.pixels.as_ptr().cast(),
                        canvas.width * 4,
                    );
                },
                None => self.bitmap = p.bitmap(&animation.canvas).ok(),
            }
        }
        if let Some(error) = &self.error {
            p.text(error, area, &p.fonts.ui, gfx::TEXT);
        } else if self.path.is_none() {
            p.text(
                "Drop an image here or press Ctrl+O",
                area,
                &p.fonts.ui,
                gfx::TEXT,
            );
        } else {
            let scale = self.scale(view);
            let (w, h) = (self.full.0 as f32 * scale, self.full.1 as f32 * scale);
            let stretched = self
                .bitmap
                .as_ref()
                .is_some_and(|b| w > unsafe { b.GetPixelSize() }.width as f32 * 1.01);
            if stretched && !self.sharp {
                self.load_sharp(p);
            }
            if let Some(bitmap) = &self.bitmap {
                let center = (view.0 / 2.0 + self.pan.0, view.1 / 2.0 + self.pan.1);
                let dest = Rect::new(
                    (center.0 - w / 2.0).round(),
                    (center.1 - h / 2.0).round(),
                    w,
                    h,
                );
                p.rotate(self.turns, dest.x + w / 2.0, dest.y + h / 2.0);
                // Crisp pixels when zoomed far in.
                p.draw_bitmap(bitmap, dest, scale < 3.0);
                p.rotate(0, 0.0, 0.0);
            }
        }
        self.toolbar.draw(p, view.0);
    }

    fn event(&mut self, cx: &mut Cx, ev: Event) {
        let (width, dpi) = (cx.size().0, cx.scale());
        match ev {
            Event::Key { key, mods } => self.key(cx, key, mods.ctrl, mods.shift),
            Event::MouseDown(m) if m.button != MouseButton::Right => {
                if let Some(id) = self.toolbar.hit(m.x, m.y, width, dpi) {
                    self.command(cx, id);
                } else if !self.toolbar.covers(m.x, m.y, width, dpi) && self.loaded() {
                    self.drag = Some((m.x, m.y));
                    cx.set_cursor(IDC_SIZEALL);
                }
            }
            Event::MouseUp(_) | Event::CaptureLost => {
                self.drag = None;
                cx.set_cursor(IDC_ARROW);
            }
            Event::MouseMove(m) => self.mouse_move(cx, m),
            Event::MouseLeave => {
                if self.toolbar.mouse_leave() {
                    cx.invalidate();
                }
            }
            Event::DoubleClick(m) => {
                // Double-clicking a button is two clicks; elsewhere toggles fit and 100%.
                if let Some(id) = self.toolbar.hit(m.x, m.y, width, dpi) {
                    self.command(cx, id);
                } else if !self.toolbar.covers(m.x, m.y, width, dpi) {
                    if self.zoom.is_some() {
                        self.command(cx, FIT);
                    } else {
                        self.zoom_to(cx, 1.0, (m.x, m.y));
                    }
                }
            }
            Event::Wheel { x, y, delta, .. } => {
                let scale = self.scale(cx.size()) * 1.2f32.powf(delta);
                self.zoom_to(cx, scale, (x, y));
            }
            Event::Timer(GIF_TIMER) => {
                let Some(animation) = &mut self.animation else {
                    return;
                };
                match animation.advance() {
                    Ok(delay) => cx.set_timer(GIF_TIMER, delay),
                    Err(e) => {
                        self.unload(cx);
                        self.error = Some(e);
                    }
                }
                cx.invalidate();
            }
            Event::Resize => {
                if self.zoom.is_some() {
                    let view = cx.size();
                    let s = self.scale(view);
                    let (w, h) = self.turned();
                    self.pan = clamp_pan(self.pan, (w * s, h * s), view);
                }
            }
            Event::DeviceLost => {
                self.bitmap = None;
                if self.animation.is_none() {
                    self.load(cx);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_never_enlarges() {
        assert_eq!(fit_scale((4000.0, 3000.0), (1000.0, 1000.0)), 0.25);
        assert_eq!(fit_scale((3000.0, 4000.0), (1000.0, 1000.0)), 0.25);
        assert_eq!(fit_scale((100.0, 100.0), (1000.0, 1000.0)), 1.0);
    }

    #[test]
    fn zoom_keeps_point_under_cursor() {
        let (pan, cursor, old, new) = ((30.0, -10.0), (200.0, 120.0), 0.5, 2.0);
        let after = zoom_pan(pan, cursor, old, new);
        let image_point = |p: (f32, f32), s: f32| ((cursor.0 - p.0) / s, (cursor.1 - p.1) / s);
        assert_eq!(image_point(pan, old), image_point(after, new));
    }

    #[test]
    fn pan_is_clamped() {
        assert_eq!(
            clamp_pan((900.0, 900.0), (2000.0, 500.0), (1000.0, 800.0)),
            (500.0, 0.0)
        );
        assert_eq!(
            clamp_pan((-900.0, 0.0), (2000.0, 500.0), (1000.0, 800.0)),
            (-500.0, 0.0)
        );
    }
}
