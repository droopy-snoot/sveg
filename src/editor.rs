//! Annotation editor: draw on an image, redact, crop, then copy or save it.
//! The screen and the exported file are drawn by the same code, in image pixels.

use std::path::{Path, PathBuf};

use windows::core::w;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{IDC_ARROW, IDC_CROSS, IDC_IBEAM, IDC_SIZEALL};
use windows_numerics::{Matrix3x2, Vector2};

use crate::annot::{self, Doc, History, Kind, Shape};
use crate::app::{Cx, Event, Mouse, MouseButton, Nav, View};
use crate::decode::{self, Format, Image};
use crate::gfx::{self, rgba, Button, Gfx, Painter, Rect, Toolbar};
use crate::viewer::{clamp_pan, fit_scale, zoom_pan};
use crate::{clipboard, shell};

const BACK: u32 = 1;
const SIZE: u32 = 2;
const UNDO: u32 = 3;
const REDO: u32 = 4;
const COPY: u32 = 5;
const SAVE: u32 = 6;
const SAVE_AS: u32 = 7;
/// Tool buttons are `TOOL + index`, color buttons `COLOR + index`.
const TOOL: u32 = 100;
const COLOR: u32 = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Tool {
    Select,
    Draw(Kind),
    Crop,
}

/// Tool, shortcut, toolbar label and tooltip.
const TOOLS: [(Tool, VIRTUAL_KEY, &str, &str); 11] = [
    (Tool::Select, VK_V, "\u{e7c9}", "Select, move (V)"),
    (Tool::Draw(Kind::Line), VK_L, "\u{2571}", "Line (L)"),
    (Tool::Draw(Kind::Arrow), VK_A, "\u{2197}", "Arrow (A)"),
    (Tool::Draw(Kind::Box), VK_R, "\u{25ad}", "Rectangle (R)"),
    (Tool::Draw(Kind::Ellipse), VK_O, "\u{25ef}", "Ellipse (O)"),
    (Tool::Draw(Kind::Pen), VK_P, "\u{e70f}", "Pen (P)"),
    (Tool::Draw(Kind::Highlight), VK_H, "\u{e7e6}", "Highlighter (H)"),
    (Tool::Draw(Kind::Text), VK_T, "T", "Text (T)"),
    (Tool::Draw(Kind::Marker), VK_N, "\u{2460}", "Number (N)"),
    (Tool::Draw(Kind::Redact), VK_B, "\u{25a0}", "Redact (B)"),
    (Tool::Crop, VK_C, "\u{e7a8}", "Crop (C)"),
];

const COLORS: [(u32, &str); 6] = [
    (0xff3b30, "Red (1)"),
    (0xffcc00, "Yellow (2)"),
    (0x34c759, "Green (3)"),
    (0x1e7bff, "Blue (4)"),
    (0x000000, "Black (5)"),
    (0xffffff, "White (6)"),
];

const SIZES: [&str; 4] = ["S", "M", "L", "XL"];
const STROKES: [f32; 4] = [2.0, 4.0, 7.0, 12.0];
const FONTS: [f32; 4] = [16.0, 22.0, 32.0, 48.0];
/// Largest piece rendered or uploaded at once.
const TILE: u32 = 4096;

fn vec2(p: (f32, f32)) -> Vector2 {
    Vector2 { X: p.0, Y: p.1 }
}

fn transform(p: &Painter, scale: f32, x: f32, y: f32) {
    let m = Matrix3x2 {
        M11: scale,
        M12: 0.0,
        M21: 0.0,
        M22: scale,
        M31: x,
        M32: y,
    };
    unsafe { p.rt.SetTransform(&m) }
}

fn text_layout(
    dwrite: &IDWriteFactory,
    text: &str,
    size: f32,
) -> windows::core::Result<IDWriteTextLayout> {
    let format = Gfx::text_format(dwrite, w!("Segoe UI"), size)?;
    let text: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        format.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
        format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
        dwrite.CreateTextLayout(&text, &format, 100_000.0, 100_000.0)
    }
}

fn measure(dwrite: &IDWriteFactory, text: &str, size: f32) -> (f32, f32) {
    let mut m = DWRITE_TEXT_METRICS::default();
    match text_layout(dwrite, text, size) {
        Ok(layout) if unsafe { layout.GetMetrics(&mut m) }.is_ok() => {
            (m.widthIncludingTrailingWhitespace, m.height)
        }
        _ => (size, size),
    }
}

fn path(
    p: &Painter,
    points: &[(f32, f32)],
    end: D2D1_FIGURE_END,
) -> windows::core::Result<ID2D1PathGeometry> {
    unsafe {
        let geometry = p.d2d.CreatePathGeometry()?;
        let sink = geometry.Open()?;
        sink.BeginFigure(vec2(points[0]), D2D1_FIGURE_BEGIN_FILLED);
        // Direct2D crashes on an empty list: a path just begun is a dot.
        let rest = &points[usize::from(points.len() > 1)..];
        let rest: Vec<Vector2> = rest.iter().map(|&q| vec2(q)).collect();
        sink.AddLines(&rest);
        sink.EndFigure(end);
        sink.Close()?;
        Ok(geometry)
    }
}

/// Draws the annotations in image coordinates. Redactions are not drawn here: they
/// are already part of the pixels underneath.
fn draw_shapes(
    p: &Painter,
    dwrite: &IDWriteFactory,
    shapes: &[Shape],
) -> windows::core::Result<()> {
    let props = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: D2D1_CAP_STYLE_ROUND,
        endCap: D2D1_CAP_STYLE_ROUND,
        dashCap: D2D1_CAP_STYLE_ROUND,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 1.0,
        ..Default::default()
    };
    let style = unsafe { p.d2d.CreateStrokeStyle(&props, None)? };
    unsafe {
        p.rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }
    for (i, s) in shapes.iter().enumerate() {
        let alpha = if s.kind == Kind::Highlight { 0.4 } else { 1.0 };
        unsafe { p.brush.SetColor(&rgba(s.color, alpha)) };
        let a = s.pts[0];
        let b = *s.pts.last().unwrap_or(&a);
        let line = |a, b| unsafe {
            p.rt.DrawLine(vec2(a), vec2(b), &p.brush, s.size, &style);
        };
        match s.kind {
            Kind::Line => line(a, b),
            Kind::Arrow => {
                let (dx, dy) = (b.0 - a.0, b.1 - a.1);
                let len = dx.hypot(dy).max(0.001);
                let (ux, uy) = (dx / len, dy / len);
                let head = (s.size * 4.5).min(len);
                let base = (b.0 - ux * head, b.1 - uy * head);
                let side = head * 0.5;
                line(a, (b.0 - ux * head * 0.8, b.1 - uy * head * 0.8));
                let tip = [
                    b,
                    (base.0 - uy * side, base.1 + ux * side),
                    (base.0 + uy * side, base.1 - ux * side),
                ];
                let geometry = path(p, &tip, D2D1_FIGURE_END_CLOSED)?;
                unsafe { p.rt.FillGeometry(&geometry, &p.brush, None) };
            }
            Kind::Box | Kind::Ellipse => {
                let (l, t, r, btm) = s.bounds();
                unsafe {
                    if s.kind == Kind::Box {
                        let rect = Rect::new(l, t, r - l, btm - t).d2d();
                        p.rt.DrawRectangle(&rect, &p.brush, s.size, &style);
                    } else {
                        let e = D2D1_ELLIPSE {
                            point: vec2(((l + r) / 2.0, (t + btm) / 2.0)),
                            radiusX: (r - l) / 2.0,
                            radiusY: (btm - t) / 2.0,
                        };
                        p.rt.DrawEllipse(&e, &p.brush, s.size, &style);
                    }
                }
            }
            Kind::Pen | Kind::Highlight => {
                // One path, so a highlighter does not darken where it crosses itself.
                let geometry = path(p, &s.pts, D2D1_FIGURE_END_OPEN)?;
                unsafe { p.rt.DrawGeometry(&geometry, &p.brush, s.size, &style) };
            }
            Kind::Text => {
                let layout = text_layout(dwrite, &s.text, s.size)?;
                unsafe {
                    p.rt.DrawTextLayout(vec2(a), &layout, &p.brush, D2D1_DRAW_TEXT_OPTIONS_NONE)
                };
            }
            Kind::Marker => {
                let r = annot::marker_radius(s.size);
                let circle = Rect::new(a.0 - r, a.1 - r, 2.0 * r, 2.0 * r);
                let light = matches!(s.color, 0xffffff | 0xffcc00 | 0x34c759);
                let ink = rgba(if light { 0x000000 } else { 0xffffff }, 1.0);
                p.ellipse(circle, rgba(s.color, 1.0), None);
                p.ellipse(circle, ink, Some(s.size * 0.08));
                let format = Gfx::text_format(dwrite, w!("Segoe UI"), s.size)?;
                unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)? };
                p.text(
                    &annot::number(shapes, i).to_string(),
                    circle,
                    &format,
                    ink,
                );
            }
            Kind::Redact => {}
        }
    }
    Ok(())
}

/// The exported picture: redacted, cropped and annotated at full resolution, rendered
/// in pieces of at most `tile` pixels so that no image is too large.
pub fn flatten(gfx: &Gfx, image: &Image, doc: &Doc, tile: u32) -> Result<Image, String> {
    let crop = doc.crop.unwrap_or([0, 0, image.width, image.height]);
    let mut out = if doc.shapes.iter().any(|s| s.kind == Kind::Redact) {
        let mut base = image.clone();
        annot::redact(&mut base, &doc.shapes);
        annot::region(&base, crop)?
    } else {
        annot::region(image, crop)?
    };
    if doc.shapes.iter().all(|s| s.kind == Kind::Redact) {
        return Ok(out);
    }
    let fail = |e: windows::core::Error| format!("Could not draw the image.\n{}", e.message());
    // A capture may reach here before anything else initialised COM.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    for t in annot::tiles(out.width, out.height, tile) {
        let part = annot::region(&out, t)?;
        let mut drawn = Ok(());
        let part = gfx
            .render_image(&part, |p| {
                let (x, y) = (crop[0] + t[0], crop[1] + t[1]);
                transform(p, 1.0, -(x as f32), -(y as f32));
                drawn = draw_shapes(p, &gfx.dwrite, &doc.shapes);
            })
            .map_err(fail)?;
        drawn.map_err(fail)?;
        annot::blit(&mut out, &part, t[0], t[1]);
    }
    Ok(out)
}

/// What a document removes from the picture: redacted areas and the crop.
fn hides(doc: &Doc) -> (Vec<&[(f32, f32)]>, Option<[u32; 4]>) {
    let redacted = doc.shapes.iter().filter(|s| s.kind == Kind::Redact);
    (redacted.map(|s| s.pts.as_slice()).collect(), doc.crop)
}

/// Whether saving to `target` also replaces the capture's own file: always to remove
/// redacted content, and for a crop alone only if the user agrees (asked once).
fn replaces_original(
    capture: Option<&Path>,
    target: &Path,
    doc: &Doc,
    answer: &mut Option<bool>,
    ask: impl FnOnce() -> bool,
) -> bool {
    if capture.is_none_or(|p| p == target) {
        return false;
    }
    let (redacted, crop) = hides(doc);
    !redacted.is_empty() || crop.is_some() && *answer.get_or_insert_with(ask)
}

/// Saves to `target` and then over `original`. Failing the second is returned as a
/// warning, since the first file was written.
fn write_files(
    image: &Image,
    target: &Path,
    original: Option<&Path>,
) -> Result<Option<String>, String> {
    decode::save(image, target)?;
    Ok(original.and_then(|path| {
        let error = decode::save(image, path).err()?;
        Some(format!(
            "Saved, but the original screenshot still has everything you redacted or cropped:\n{}\n\n{error}",
            path.display()
        ))
    }))
}

fn discard_prompt(exposed: Option<&Path>) -> String {
    let mut text = "Discard unsaved changes?".to_string();
    if let Some(path) = exposed {
        text += &format!(
            "\n\nThe original screenshot, without your redaction or crop, stays in:\n{}",
            path.display()
        );
    }
    text
}

enum Drag {
    Pan(f32, f32),
    Draw(Shape),
    Move {
        index: usize,
        from: (f32, f32),
        by: (f32, f32),
    },
    Crop((f32, f32), (f32, f32)),
}

struct Typing {
    shape: Shape,
    /// The shape being edited, if not a new one.
    index: Option<usize>,
    /// Byte position in the text.
    caret: usize,
}

/// How the image is placed on screen: `screen = origin + (image - crop) * scale`.
struct Placement {
    scale: f32,
    origin: (f32, f32),
    visible: [u32; 4],
}

impl Placement {
    fn to_screen(&self, p: (f32, f32)) -> (f32, f32) {
        (
            self.origin.0 + (p.0 - self.visible[0] as f32) * self.scale,
            self.origin.1 + (p.1 - self.visible[1] as f32) * self.scale,
        )
    }

    fn to_image(&self, x: f32, y: f32) -> (f32, f32) {
        (
            (x - self.origin.0) / self.scale + self.visible[0] as f32,
            (y - self.origin.1) / self.scale + self.visible[1] as f32,
        )
    }

    /// The screen rectangle between two image points.
    fn rect(&self, a: (f32, f32), b: (f32, f32)) -> Rect {
        let (a, b) = (self.to_screen(a), self.to_screen(b));
        Rect::new(a.0.min(b.0), a.1.min(b.1), (a.0 - b.0).abs(), (a.1 - b.1).abs())
    }
}

pub struct Editor {
    /// Full resolution, premultiplied BGRA, never modified.
    image: Image,
    /// `None` for a capture that has never been saved.
    path: Option<PathBuf>,
    capture: bool,
    history: History,
    /// The state that is on disk, if any.
    saved: Option<Doc>,
    /// The state last written over the capture's own file.
    on_capture: Doc,
    /// The answer to replacing that file with a crop saved elsewhere.
    replace_original: Option<bool>,
    /// Where later saves go, once one has chosen a file.
    saved_to: Option<PathBuf>,
    tool: Tool,
    color: u32,
    level: usize,
    /// Image pixels per design unit, so strokes suit both screenshots and photos.
    unit: f32,
    /// The redacted image uploaded in pieces, and the redactions it was made with.
    bitmaps: Vec<(ID2D1Bitmap, [u32; 4])>,
    redactions: Vec<Shape>,
    error: Option<String>,
    /// `None` fits the window.
    zoom: Option<f32>,
    pan: (f32, f32),
    selected: Option<usize>,
    drag: Option<Drag>,
    typing: Option<Typing>,
    toolbar: Toolbar,
}

impl Editor {
    pub fn new(cx: &mut Cx, image: Image, path: Option<PathBuf>, capture: bool) -> Self {
        let mut buttons = vec![Button::new(BACK, "\u{e72b}", "Back (Esc)")];
        for (i, &(_, _, label, tip)) in TOOLS.iter().enumerate() {
            buttons.push(Button::new(TOOL + i as u32, label, tip));
        }
        for (i, &(color, tip)) in COLORS.iter().enumerate() {
            let mut button = Button::new(COLOR + i as u32, "", tip);
            button.swatch = Some(rgba(color, 1.0));
            buttons.push(button);
        }
        buttons.extend([
            Button::new(SIZE, "M", "Size ([ and ])"),
            Button::new(UNDO, "\u{e7a7}", "Undo (Ctrl+Z)"),
            Button::new(REDO, "\u{e7a6}", "Redo (Ctrl+Y)"),
            Button::new(COPY, "\u{e8c8}", "Copy (Ctrl+C)"),
            Button::new(SAVE, "\u{e74e}", "Save (Ctrl+S)"),
            Button::new(SAVE_AS, "\u{e792}", "Save as (Ctrl+Shift+S)"),
        ]);
        let mut toolbar = Toolbar::new(buttons);
        toolbar.pinned = true;
        let unit = cx
            .scale()
            .max(image.width.max(image.height) as f32 / 2000.0);
        let mut editor = Editor {
            saved: path.is_some().then(Doc::default),
            image,
            path,
            capture,
            history: History::default(),
            on_capture: Doc::default(),
            replace_original: None,
            saved_to: None,
            tool: Tool::Draw(Kind::Arrow),
            color: COLORS[0].0,
            level: 1,
            unit,
            bitmaps: Vec::new(),
            redactions: Vec::new(),
            error: None,
            zoom: None,
            pan: (0.0, 0.0),
            selected: None,
            drag: None,
            typing: None,
            toolbar,
        };
        editor.sync_toolbar();
        editor.title(cx, "Edit");
        cx.set_cursor(IDC_CROSS);
        editor
    }

    fn title(&self, cx: &Cx, what: &str) {
        let name = self
            .saved_to
            .as_ref()
            .or(self.path.as_ref())
            .and_then(|p| p.file_name())
            .map_or("Screenshot".into(), |n| n.to_string_lossy().into_owned());
        cx.set_title(&format!("{what}: {name} - SVEG"));
    }

    fn sync_toolbar(&mut self) {
        for b in &mut self.toolbar.buttons {
            b.active = match b.id {
                id if id >= COLOR => COLORS[(id - COLOR) as usize].0 == self.color,
                id if id >= TOOL => TOOLS[(id - TOOL) as usize].0 == self.tool,
                _ => false,
            };
            if b.id == SIZE {
                b.label = SIZES[self.level];
            }
        }
    }

    fn size_for(&self, kind: Kind) -> f32 {
        self.unit
            * match kind {
                Kind::Text | Kind::Marker => FONTS[self.level],
                Kind::Highlight => STROKES[self.level] * 4.0,
                _ => STROKES[self.level],
            }
    }

    fn shape(&self, kind: Kind, at: (f32, f32)) -> Shape {
        Shape {
            kind,
            color: self.color,
            size: self.size_for(kind),
            pts: vec![at],
            text: String::new(),
            ext: (0.0, 0.0),
        }
    }

    fn visible(&self) -> [u32; 4] {
        // The crop tool shows everything, so a crop can also be widened.
        match self.history.doc.crop {
            Some(crop) if self.tool != Tool::Crop => crop,
            _ => [0, 0, self.image.width, self.image.height],
        }
    }

    /// The part of the window below the toolbar.
    fn area(&self, cx: &Cx) -> Rect {
        let (w, h) = cx.size();
        let top = self
            .toolbar
            .layout(w, cx.scale())
            .last()
            .map_or(0.0, |r| r.y + r.h)
            + 16.0 * cx.scale();
        Rect::new(0.0, top, w, (h - top).max(1.0))
    }

    fn placement(&self, cx: &Cx) -> Placement {
        let area = self.area(cx);
        let visible = self.visible();
        let (w, h) = (visible[2] as f32, visible[3] as f32);
        let scale = self
            .zoom
            .unwrap_or_else(|| fit_scale((w, h), (area.w, area.h)));
        let pan = clamp_pan(self.pan, (w * scale, h * scale), (area.w, area.h));
        Placement {
            scale,
            origin: (
                (area.x + (area.w - w * scale) / 2.0 + pan.0).round(),
                (area.y + (area.h - h * scale) / 2.0 + pan.1).round(),
            ),
            visible,
        }
    }

    fn zoom_to(&mut self, cx: &Cx, scale: f32, at: (f32, f32)) {
        let area = self.area(cx);
        let old = self.placement(cx).scale;
        let visible = self.visible();
        let (w, h) = (visible[2] as f32, visible[3] as f32);
        let new = scale.clamp(fit_scale((w, h), (area.w, area.h)).min(0.1), 32.0);
        let cursor = (
            at.0 - area.x - area.w / 2.0,
            at.1 - area.y - area.h / 2.0,
        );
        let pan = zoom_pan(self.pan, cursor, old, new);
        self.pan = clamp_pan(pan, (w * new, h * new), (area.w, area.h));
        self.zoom = Some(new);
        cx.invalidate();
    }

    fn fit(&mut self) {
        (self.zoom, self.pan) = (None, (0.0, 0.0));
    }

    /// Ends the text being typed, keeping it; an empty one is removed.
    fn commit_text(&mut self, cx: &Cx) {
        let Some(mut t) = self.typing.take() else {
            return;
        };
        t.shape.ext = measure(&cx.gfx.dwrite, &t.shape.text, t.shape.size);
        let empty = t.shape.text.trim().is_empty();
        self.history.edit(|d| match (t.index, empty) {
            (Some(i), true) => {
                d.shapes.remove(i);
            }
            (Some(i), false) => d.shapes[i] = t.shape,
            (None, false) => d.shapes.push(t.shape),
            (None, true) => {}
        });
    }

    fn finish_drag(&mut self, cx: &Cx) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let size = (self.image.width, self.image.height);
        // Ignores clicks that did not really drag.
        let min = 3.0 / self.placement(cx).scale;
        match drag {
            Drag::Draw(s) => {
                let (l, t, r, b) = s.bounds();
                let outside =
                    s.kind == Kind::Redact && annot::pixel_rect(s.pts[0], s.pts[1], size).is_none();
                if s.kind == Kind::Marker || (!outside && (r - l).max(b - t) >= min) {
                    self.history.edit(|d| d.shapes.push(s));
                }
            }
            Drag::Move { index, by, .. } => {
                if by.0.hypot(by.1) >= min {
                    self.history
                        .edit(|d| d.shapes[index].translate(by.0, by.1));
                }
            }
            Drag::Crop(a, b) => {
                if (a.0 - b.0).abs() < min || (a.1 - b.1).abs() < min {
                    return;
                }
                if let Some(rect) = annot::pixel_rect(a, b, size) {
                    let whole = rect == [0, 0, size.0, size.1];
                    self.history.edit(|d| d.crop = (!whole).then_some(rect));
                    // Back to drawing, which shows the cropped result.
                    self.tool = Tool::Select;
                    self.fit();
                    self.sync_toolbar();
                }
            }
            Drag::Pan(..) => {}
        }
    }

    /// Makes whatever is in progress part of the document.
    fn commit(&mut self, cx: &Cx) {
        self.finish_drag(cx);
        self.commit_text(cx);
    }

    fn dirty(&self) -> bool {
        self.saved.as_ref() != Some(&self.history.doc)
    }

    fn leave(&mut self, cx: &mut Cx) {
        if self.can_close(cx) {
            let path = self.saved_to.clone().or_else(|| self.path.clone());
            cx.go(Nav::Viewer(path));
        }
    }

    fn copy(&mut self, cx: &mut Cx) {
        match flatten(&cx.gfx, &self.image, &self.history.doc, TILE)
            .and_then(|image| clipboard::set_image(cx.hwnd, &image))
        {
            Ok(()) => self.title(cx, "Copied"),
            Err(e) => shell::error_box(&e),
        }
    }

    /// Where a plain save goes; `None` asks.
    fn target(&self) -> Option<PathBuf> {
        if let Some(path) = &self.saved_to {
            return Some(path.clone());
        }
        let path = self.path.as_ref()?;
        Some(if self.capture && Format::from_path(path).is_some() {
            path.clone()
        } else {
            annot::copy_name(path, Path::exists)
        })
    }

    /// The screenshot file of a capture.
    fn capture_file(&self) -> Option<&Path> {
        self.path.as_deref().filter(|_| self.capture)
    }

    fn save(&mut self, cx: &mut Cx, ask: bool) {
        let suggested = self.target();
        let target = match (&suggested, ask) {
            (Some(path), false) => path.clone(),
            _ => {
                let name = suggested.unwrap_or_else(|| "Screenshot.png".into());
                let Some(path) = shell::save_dialog(cx.hwnd, &name) else {
                    return;
                };
                path
            }
        };
        let image = match flatten(&cx.gfx, &self.image, &self.history.doc, TILE) {
            Ok(image) => image,
            Err(e) => return shell::error_box(&e),
        };
        // Every Save As is a new choice; later saves keep its answer.
        if ask {
            self.replace_original = None;
        }
        let capture = self.capture_file().map(Path::to_path_buf);
        let original = capture.as_deref().filter(|&p| {
            replaces_original(
                Some(p),
                &target,
                &self.history.doc,
                &mut self.replace_original,
                || cx.confirm("Also replace the original screenshot with this version?"),
            )
        });
        let written = original.is_some() || self.capture_file() == Some(&target);
        let leftover = match write_files(&image, &target, original) {
            Ok(leftover) => leftover,
            Err(e) => return shell::error_box(&e),
        };
        if written && leftover.is_none() {
            self.on_capture = self.history.doc.clone();
        }
        self.saved = Some(self.history.doc.clone());
        self.saved_to = Some(target);
        self.title(cx, "Saved");
        if let Some(e) = leftover {
            shell::error_box(&e);
        }
        if self.capture {
            if let Err(e) = clipboard::set_image(cx.hwnd, &image) {
                shell::error_box(&e);
            }
        }
    }

    /// Applies a new color or size to the text being typed or the selected shape.
    fn restyle(&mut self, cx: &Cx, color: Option<u32>, level: Option<usize>) {
        self.color = color.unwrap_or(self.color);
        self.level = level.unwrap_or(self.level);
        let apply = |s: &mut Shape, size: f32| {
            s.color = color.unwrap_or(s.color);
            if level.is_some() {
                s.size = size;
            }
        };
        if let Some(mut t) = self.typing.take() {
            let size = self.size_for(t.shape.kind);
            apply(&mut t.shape, size);
            self.typing = Some(t);
        } else if let Some(i) = self.selected {
            let mut s = self.history.doc.shapes[i].clone();
            let size = self.size_for(s.kind);
            apply(&mut s, size);
            if s.kind == Kind::Text {
                s.ext = measure(&cx.gfx.dwrite, &s.text, s.size);
            }
            self.history.edit(|d| d.shapes[i] = s);
        }
    }

    fn set_tool(&mut self, cx: &mut Cx, tool: Tool) {
        self.commit(cx);
        if (self.tool == Tool::Crop) != (tool == Tool::Crop) {
            self.fit();
        }
        self.tool = tool;
        if tool != Tool::Select {
            self.selected = None;
        }
    }

    fn command(&mut self, cx: &mut Cx, id: u32) {
        match id {
            BACK => self.leave(cx),
            SIZE => self.restyle(cx, None, Some((self.level + 1) % SIZES.len())),
            UNDO | REDO => {
                self.commit(cx);
                let crop = self.history.doc.crop;
                if id == UNDO {
                    self.history.undo();
                } else {
                    self.history.redo();
                }
                self.selected = None;
                if crop != self.history.doc.crop {
                    self.fit();
                }
            }
            COPY => {
                self.commit(cx);
                self.copy(cx);
            }
            SAVE | SAVE_AS => {
                self.commit(cx);
                self.save(cx, id == SAVE_AS);
            }
            id if id >= COLOR => self.restyle(cx, Some(COLORS[(id - COLOR) as usize].0), None),
            id if id >= TOOL => self.set_tool(cx, TOOLS[(id - TOOL) as usize].0),
            _ => {}
        }
        self.sync_toolbar();
        cx.invalidate();
    }

    fn typing_key(t: &mut Typing, key: VIRTUAL_KEY, shift: bool) -> bool {
        let text = &mut t.shape.text;
        let before = text[..t.caret].chars().next_back().map_or(0, char::len_utf8);
        let after = text[t.caret..].chars().next().map_or(0, char::len_utf8);
        match key {
            VK_RETURN if shift => {
                text.insert(t.caret, '\n');
                t.caret += 1;
            }
            VK_RETURN | VK_ESCAPE => return true,
            VK_LEFT => t.caret -= before,
            VK_RIGHT => t.caret += after,
            VK_HOME => t.caret = text[..t.caret].rfind('\n').map_or(0, |i| i + 1),
            VK_END => t.caret += text[t.caret..].find('\n').unwrap_or(text.len() - t.caret),
            VK_DELETE if after > 0 => {
                text.remove(t.caret);
            }
            _ => {}
        }
        false
    }

    fn key(&mut self, cx: &mut Cx, key: VIRTUAL_KEY, ctrl: bool, shift: bool) {
        if ctrl {
            let id = match key {
                VK_Z if shift => REDO,
                VK_Z => UNDO,
                VK_Y => REDO,
                VK_C => COPY,
                VK_S if shift => SAVE_AS,
                VK_S => SAVE,
                VK_0 | VK_NUMPAD0 => {
                    self.fit();
                    return cx.invalidate();
                }
                VK_1 | VK_NUMPAD1 => {
                    let area = self.area(cx);
                    let center = (area.x + area.w / 2.0, area.y + area.h / 2.0);
                    return self.zoom_to(cx, 1.0, center);
                }
                _ => return,
            };
            return self.command(cx, id);
        }
        if let Some(t) = &mut self.typing {
            if Self::typing_key(t, key, shift) {
                self.commit_text(cx);
            }
            return cx.invalidate();
        }
        if let Some(i) = TOOLS.iter().position(|t| t.1 == key) {
            return self.command(cx, TOOL + i as u32);
        }
        match key {
            VK_E => self.command(cx, TOOL + 4),
            VK_1 | VK_2 | VK_3 | VK_4 | VK_5 | VK_6 => {
                self.command(cx, COLOR + (key.0 - VK_1.0) as u32);
            }
            VK_0 => {
                self.fit();
                cx.invalidate();
            }
            VK_DELETE | VK_BACK => {
                if let Some(i) = self.selected.take() {
                    self.drag = None;
                    self.history.edit(|d| {
                        d.shapes.remove(i);
                    });
                    cx.invalidate();
                }
            }
            VK_ESCAPE => {
                if self.drag.take().is_none() && self.selected.take().is_none() {
                    self.leave(cx);
                }
                cx.invalidate();
            }
            _ => {}
        }
    }

    fn character(&mut self, cx: &mut Cx, c: char) {
        if let Some(t) = &mut self.typing {
            if c == '\u{8}' {
                if let Some(last) = t.shape.text[..t.caret].chars().next_back() {
                    t.caret -= last.len_utf8();
                    t.shape.text.remove(t.caret);
                }
            } else if !c.is_control() {
                t.shape.text.insert(t.caret, c);
                t.caret += c.len_utf8();
            }
        } else if c == '[' || c == ']' {
            let level = if c == '[' {
                self.level.saturating_sub(1)
            } else {
                (self.level + 1).min(SIZES.len() - 1)
            };
            self.restyle(cx, None, Some(level));
            self.sync_toolbar();
        }
        cx.invalidate();
    }

    fn edit_text(&mut self, i: usize) {
        let shape = self.history.doc.shapes[i].clone();
        self.selected = None;
        self.typing = Some(Typing {
            caret: shape.text.len(),
            shape,
            index: Some(i),
        });
    }

    fn press(&mut self, cx: &mut Cx, m: Mouse) {
        let width = cx.size().0;
        if let Some(id) = self.toolbar.hit(m.x, m.y, width, cx.scale()) {
            return self.command(cx, id);
        }
        if self.toolbar.covers(m.x, m.y, width, cx.scale()) {
            return;
        }
        // A click elsewhere ends the text or a drag whose release was lost.
        self.commit(cx);
        cx.invalidate();
        let space = unsafe { GetKeyState(VK_SPACE.0 as i32) } < 0;
        if m.button == MouseButton::Middle || space {
            self.drag = Some(Drag::Pan(m.x, m.y));
            return cx.set_cursor(IDC_SIZEALL);
        }
        if m.button != MouseButton::Left {
            return;
        }
        let place = self.placement(cx);
        let at = place.to_image(m.x, m.y);
        let slack = 6.0 * cx.scale() / place.scale;
        let under = annot::hit(&self.history.doc.shapes, at, slack);
        self.drag = match self.tool {
            Tool::Select => {
                self.selected = under;
                Some(match under {
                    Some(index) => Drag::Move {
                        index,
                        from: at,
                        by: (0.0, 0.0),
                    },
                    None => Drag::Pan(m.x, m.y),
                })
            }
            Tool::Crop => Some(Drag::Crop(at, at)),
            Tool::Draw(Kind::Text) => {
                match under.filter(|&i| self.history.doc.shapes[i].kind == Kind::Text) {
                    Some(i) => self.edit_text(i),
                    None => {
                        let mut shape = self.shape(Kind::Text, at);
                        // The click marks the middle of the first line.
                        shape.pts[0].1 -= shape.size * 0.65;
                        self.typing = Some(Typing {
                            shape,
                            index: None,
                            caret: 0,
                        });
                    }
                }
                None
            }
            Tool::Draw(kind) => {
                let mut shape = self.shape(kind, at);
                if !matches!(kind, Kind::Pen | Kind::Highlight | Kind::Marker) {
                    shape.pts.push(at);
                }
                Some(Drag::Draw(shape))
            }
        };
    }

    fn mouse_move(&mut self, cx: &mut Cx, m: Mouse) {
        let width = cx.size().0;
        if self.toolbar.mouse_move(m.x, m.y, width, cx.scale()) {
            cx.invalidate();
        }
        let place = self.placement(cx);
        let at = place.to_image(m.x, m.y);
        match &mut self.drag {
            None => {
                let over = self.toolbar.covers(m.x, m.y, width, cx.scale());
                return cx.set_cursor(match self.tool {
                    _ if over => IDC_ARROW,
                    Tool::Select => IDC_ARROW,
                    Tool::Draw(Kind::Text) => IDC_IBEAM,
                    _ => IDC_CROSS,
                });
            }
            Some(Drag::Pan(x, y)) => {
                let moved = (m.x - *x, m.y - *y);
                (*x, *y) = (m.x, m.y);
                let area = self.area(cx);
                let shown = (
                    place.visible[2] as f32 * place.scale,
                    place.visible[3] as f32 * place.scale,
                );
                // Start from what is shown, which may be less than what was asked.
                let pan = clamp_pan(self.pan, shown, (area.w, area.h));
                let pan = (pan.0 + moved.0, pan.1 + moved.1);
                self.pan = clamp_pan(pan, shown, (area.w, area.h));
            }
            Some(Drag::Draw(s)) => match s.kind {
                Kind::Marker => s.pts[0] = at,
                Kind::Pen | Kind::Highlight if !m.mods.shift => {
                    let last = s.pts[s.pts.len() - 1];
                    if (at.0 - last.0).hypot(at.1 - last.1) * place.scale >= 1.5 {
                        s.pts.push(at);
                    }
                }
                _ => {
                    let a = s.pts[0];
                    let b = if m.mods.shift {
                        annot::constrain(s.kind, a, at)
                    } else {
                        at
                    };
                    s.pts.truncate(1);
                    s.pts.push(b);
                }
            },
            Some(Drag::Move { from, by, .. }) => *by = (at.0 - from.0, at.1 - from.1),
            Some(Drag::Crop(a, b)) => {
                *b = if m.mods.shift {
                    annot::constrain(Kind::Box, *a, at)
                } else {
                    at
                };
            }
        }
        cx.invalidate();
    }

    /// Uploads the redacted image again whenever the redactions change.
    fn upload(&mut self, p: &Painter) {
        let redactions: Vec<Shape> = self
            .history
            .doc
            .shapes
            .iter()
            .filter(|s| s.kind == Kind::Redact)
            .cloned()
            .collect();
        if redactions == self.redactions && !self.bitmaps.is_empty() {
            return;
        }
        self.redactions = redactions;
        self.bitmaps.clear();
        let mut redacted;
        let image = if self.redactions.is_empty() {
            &self.image
        } else {
            redacted = self.image.clone();
            annot::redact(&mut redacted, &self.redactions);
            &redacted
        };
        let tile = p.max_bitmap_size().min(TILE * 2);
        let mut upload = || -> Result<(), String> {
            for t in annot::tiles(image.width, image.height, tile) {
                let bitmap = if (t[2], t[3]) == (image.width, image.height) {
                    p.bitmap(image)
                } else {
                    p.bitmap(&annot::region(image, t)?)
                };
                self.bitmaps.push((bitmap.map_err(|e| e.message())?, t));
            }
            Ok(())
        };
        self.error = upload()
            .err()
            .map(|e| format!("Cannot show this image.\n{e}"));
    }

    /// The document as it looks right now, including what is in progress.
    fn preview(&self) -> Vec<Shape> {
        let mut shapes = self.history.doc.shapes.clone();
        match &self.drag {
            Some(Drag::Draw(s)) => shapes.push(s.clone()),
            Some(Drag::Move { index, by, .. }) => shapes[*index].translate(by.0, by.1),
            _ => {}
        }
        if let Some(t) = &self.typing {
            match t.index {
                Some(i) => shapes[i] = t.shape.clone(),
                None => shapes.push(t.shape.clone()),
            }
        }
        shapes
    }

    fn overlay(&self, cx: &Cx, p: &Painter, place: &Placement, shapes: &[Shape]) {
        let px = cx.scale();
        let outline = |r: Rect| {
            p.stroke_rect(r, rgba(0x000000, 0.6), 3.0 * px);
            p.stroke_rect(r, gfx::ACCENT, px);
        };
        let boxed = |s: &Shape| {
            let (l, t, r, b) = s.bounds();
            place.rect((l, t), (r, b))
        };
        // Redactions have nothing of their own to show until they are applied.
        match &self.drag {
            Some(Drag::Draw(s)) if s.kind == Kind::Redact => outline(boxed(s)),
            Some(Drag::Crop(a, b)) => outline(place.rect(*a, *b)),
            _ => {}
        }
        if self.tool == Tool::Crop && self.drag.is_none() {
            if let Some([x, y, w, h]) = self.history.doc.crop {
                let (x, y) = (x as f32, y as f32);
                outline(place.rect((x, y), (x + w as f32, y + h as f32)));
            }
        }
        if let Some(s) = self.selected.and_then(|i| shapes.get(i)) {
            let r = boxed(s);
            let m = 4.0 * px;
            outline(Rect::new(
                r.x - m,
                r.y - m,
                r.w + 2.0 * m,
                r.h + 2.0 * m,
            ));
        }
        if let Some(t) = &self.typing {
            let Ok(layout) = text_layout(&cx.gfx.dwrite, &t.shape.text, t.shape.size) else {
                return;
            };
            let at = t.shape.text[..t.caret].encode_utf16().count() as u32;
            let (mut x, mut y) = (0.0, 0.0);
            let mut hit = DWRITE_HIT_TEST_METRICS::default();
            if unsafe { layout.HitTestTextPosition(at, false, &mut x, &mut y, &mut hit) }.is_ok() {
                let (ax, ay) = t.shape.pts[0];
                let top = place.to_screen((ax + x, ay + y));
                let bottom = (top.0, top.1 + hit.height * place.scale);
                p.line(top, bottom, rgba(0x000000, 0.7), 3.0 * px);
                p.line(top, bottom, rgba(0xffffff, 1.0), px);
            }
        }
    }
}

impl View for Editor {
    fn paint(&mut self, cx: &mut Cx, p: &Painter) {
        self.upload(p);
        let place = self.placement(cx);
        let area = self.area(cx);
        let shapes = self.preview();
        let [x, y, w, h] = place.visible;
        let dest = place.rect((x as f32, y as f32), ((x + w) as f32, (y + h) as f32));
        unsafe {
            p.rt.PushAxisAlignedClip(&area.d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
            p.rt.PushAxisAlignedClip(&dest.d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
        }
        for (bitmap, [tx, ty, tw, th]) in &self.bitmaps {
            let r = place.rect(
                (*tx as f32, *ty as f32),
                ((tx + tw) as f32, (ty + th) as f32),
            );
            p.draw_bitmap(bitmap, r, place.scale < 3.0);
        }
        let zero = place.to_screen((0.0, 0.0));
        transform(p, place.scale, zero.0, zero.1);
        if let Err(e) = draw_shapes(p, &cx.gfx.dwrite, &shapes) {
            self.error = Some(format!("Cannot draw.\n{}", e.message()));
        }
        transform(p, 1.0, 0.0, 0.0);
        unsafe {
            p.rt.PopAxisAlignedClip();
        }
        self.overlay(cx, p, &place, &shapes);
        unsafe {
            p.rt.PopAxisAlignedClip();
        }
        if let Some(error) = &self.error {
            p.text(error, area, &p.fonts.ui, gfx::TEXT);
        }
        self.toolbar.draw(p, cx.size().0);
    }

    fn event(&mut self, cx: &mut Cx, ev: Event) {
        match ev {
            Event::MouseDown(m) => self.press(cx, m),
            // The second of two quick clicks, e.g. placing two numbers in a row.
            Event::DoubleClick(m) => {
                self.press(cx, m);
                if self.tool == Tool::Select {
                    if let Some(i) = self
                        .selected
                        .filter(|&i| self.history.doc.shapes[i].kind == Kind::Text)
                    {
                        self.drag = None;
                        self.edit_text(i);
                    }
                }
            }
            Event::MouseMove(m) => self.mouse_move(cx, m),
            Event::MouseUp(_) | Event::CaptureLost => {
                self.finish_drag(cx);
                cx.invalidate();
            }
            Event::MouseLeave => {
                if self.toolbar.mouse_leave() {
                    cx.invalidate();
                }
            }
            Event::Wheel { x, y, delta, .. } => {
                let scale = self.placement(cx).scale * 1.2f32.powf(delta);
                self.zoom_to(cx, scale, (x, y));
            }
            // Ctrl with Alt is AltGr, which types characters.
            Event::Key { key, mods } => {
                self.key(cx, key, mods.ctrl && !mods.alt, mods.shift)
            }
            Event::Char(c) => self.character(cx, c),
            Event::DeviceLost => self.bitmaps.clear(),
            _ => {}
        }
    }

    fn can_close(&mut self, cx: &mut Cx) -> bool {
        self.commit(cx);
        cx.invalidate();
        if !self.dirty() {
            return true;
        }
        let hidden = hides(&self.history.doc);
        let exposed = self
            .capture_file()
            .filter(|_| hidden != Default::default() && hidden != hides(&self.on_capture));
        cx.confirm(&discard_prompt(exposed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Image {
        let mut image = Image::new(w, h).unwrap();
        for (i, px) in image.pixels.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            px.copy_from_slice(&[x as u8, y as u8, ((x ^ y) * 9) as u8, 255]);
        }
        image
    }

    fn pixel(image: &Image, x: u32, y: u32) -> [u8; 4] {
        let at = (y * image.width + x) as usize * 4;
        image.pixels[at..at + 4].try_into().unwrap()
    }

    fn shape(kind: Kind, color: u32, size: f32, pts: &[(f32, f32)]) -> Shape {
        Shape {
            kind,
            color,
            size,
            pts: pts.to_vec(),
            text: String::new(),
            ext: (0.0, 0.0),
        }
    }

    fn scene() -> Doc {
        let mut text = shape(Kind::Text, 0x000000, 24.0, &[(20.0, 150.0)]);
        text.text = "Ação\nção".into();
        Doc {
            shapes: vec![
                shape(Kind::Line, 0xff0000, 6.0, &[(10.0, 20.0), (290.0, 20.0)]),
                shape(Kind::Box, 0x00ff00, 4.0, &[(150.0, 40.0), (250.0, 100.0)]),
                shape(Kind::Redact, 0, 0.0, &[(20.0, 40.0), (120.0, 90.0)]),
                shape(Kind::Marker, 0x0000ff, 30.0, &[(200.0, 150.0)]),
                shape(Kind::Arrow, 0xff0000, 4.0, &[(10.0, 120.0), (100.0, 120.0)]),
                shape(Kind::Ellipse, 0x00ff00, 4.0, &[(230.0, 110.0), (290.0, 190.0)]),
                shape(Kind::Pen, 0xff0000, 4.0, &[(10.0, 100.0), (40.0, 104.0), (80.0, 100.0)]),
                shape(Kind::Highlight, 0xffff00, 16.0, &[(100.0, 186.0), (180.0, 186.0)]),
                text,
            ],
            crop: None,
        }
    }

    fn changed(a: &Image, b: &Image, [x, y, w, h]: [u32; 4]) -> usize {
        (y..y + h)
            .flat_map(|y| (x..x + w).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(a, x, y) != pixel(b, x, y))
            .count()
    }

    #[test]
    fn export_draws_every_shape_and_redacts() {
        let gfx = Gfx::new(1.0).unwrap();
        let source = gradient(300, 200);
        let out = flatten(&gfx, &source, &scene(), TILE).unwrap();
        assert_eq!((out.width, out.height), (300, 200));
        // BGRA.
        assert_eq!(pixel(&out, 150, 20), [0, 0, 255, 255], "line");
        assert_eq!(pixel(&out, 150, 70), [0, 255, 0, 255], "box edge");
        assert_eq!(pixel(&out, 180, 150), [255, 0, 0, 255], "marker fill");
        assert!(changed(&out, &source, [185, 135, 30, 30]) > 700, "marker");
        assert_eq!(pixel(&out, 92, 120), [0, 0, 255, 255], "arrow head");
        assert_eq!(pixel(&out, 10, 100), [0, 0, 255, 255], "pen");
        assert_ne!(pixel(&out, 140, 186), pixel(&source, 140, 186), "highlighter");
        assert!(changed(&out, &source, [228, 148, 6, 4]) > 0, "ellipse");
        assert!(changed(&out, &source, [20, 150, 80, 50]) > 100, "text");
        assert!(changed(&out, &source, [20, 40, 100, 50]) > 4900, "redaction");
        assert_eq!(pixel(&out, 40, 55), [0, 0, 0, 255], "solid");
        assert_eq!(pixel(&out, 299, 199), pixel(&source, 299, 199), "untouched");
    }

    #[test]
    fn export_crops_with_offset() {
        let gfx = Gfx::new(1.0).unwrap();
        let source = gradient(300, 200);
        let mut doc = scene();
        let whole = flatten(&gfx, &source, &doc, TILE).unwrap();
        doc.crop = Some([50, 10, 200, 150]);
        let out = flatten(&gfx, &source, &doc, TILE).unwrap();
        assert_eq!((out.width, out.height), (200, 150));
        assert_eq!(pixel(&out, 100, 10), [0, 0, 255, 255]);
        let part = annot::region(&whole, [50, 10, 200, 150]).unwrap();
        assert_close(&out, &part);
    }

    #[test]
    fn export_in_tiles_matches_one_piece() {
        let gfx = Gfx::new(1.0).unwrap();
        let source = gradient(300, 200);
        let one = flatten(&gfx, &source, &scene(), TILE).unwrap();
        let tiled = flatten(&gfx, &source, &scene(), 64).unwrap();
        assert_close(&one, &tiled);
    }

    /// Same picture, allowing for antialiasing to round differently.
    fn assert_close(a: &Image, b: &Image) {
        assert_eq!((a.width, a.height), (b.width, b.height));
        let far = a
            .pixels
            .iter()
            .zip(&b.pixels)
            .filter(|(a, b)| a.abs_diff(**b) > 8)
            .count();
        assert!(far < a.pixels.len() / 1000, "{far} channels differ");
    }

    #[test]
    fn saving_elsewhere_also_overwrites_the_screenshot() {
        let dir = std::env::temp_dir().join(format!("sveg-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (target, original) = (dir.join("copy.png"), dir.join("shot.png"));
        decode::save(&gradient(40, 40), &original).unwrap();
        let image = gradient(8, 8);
        assert_eq!(write_files(&image, &target, Some(&original)), Ok(None));
        assert_eq!(decode::load(&original, None).unwrap().image, image);

        // A screenshot that cannot be written is reported by name.
        let locked = dir.join("locked.png");
        std::fs::create_dir_all(&locked).unwrap();
        let warning = write_files(&image, &target, Some(&locked)).unwrap().unwrap();
        assert!(warning.contains("locked.png"));
        assert!(discard_prompt(Some(&original)).contains("shot.png"));

        let mut doc = scene();
        assert_ne!(hides(&doc), Default::default());
        doc.shapes.retain(|s| s.kind != Kind::Redact);
        assert_eq!(hides(&doc), Default::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_redaction_replaces_the_screenshot_unasked() {
        let (shot, copy) = (Path::new("shot.png"), Path::new("copy.png"));
        let cropped = Doc {
            shapes: Vec::new(),
            crop: Some([0, 0, 8, 8]),
        };
        let never = || -> bool { panic!("must not ask") };
        let run = |target, doc: &Doc, answer: &mut Option<bool>, reply: bool| {
            replaces_original(Some(shot), target, doc, answer, || reply)
        };
        assert!(replaces_original(Some(shot), copy, &scene(), &mut None, never));
        assert!(!replaces_original(Some(shot), shot, &scene(), &mut None, never));
        assert!(!replaces_original(None, copy, &scene(), &mut None, never));
        assert!(!replaces_original(Some(shot), copy, &Doc::default(), &mut None, never));
        assert!(run(copy, &cropped, &mut None, true));
        let mut answer = None;
        assert!(!run(copy, &cropped, &mut answer, false));
        // A later save does not ask again.
        assert!(!replaces_original(Some(shot), copy, &cropped, &mut answer, never));
    }

    #[test]
    fn a_stroke_just_begun_is_a_dot() {
        let gfx = Gfx::new(1.0).unwrap();
        let source = gradient(40, 40);
        for kind in [Kind::Pen, Kind::Highlight] {
            let doc = Doc {
                shapes: vec![shape(kind, 0xff0000, 8.0, &[(20.0, 20.0)])],
                crop: None,
            };
            let out = flatten(&gfx, &source, &doc, TILE).unwrap();
            assert_ne!(pixel(&out, 20, 20), pixel(&source, 20, 20));
        }
    }

    #[test]
    fn wider_than_any_bitmap_keeps_all_pixels() {
        let gfx = Gfx::new(1.0).unwrap();
        let source = gradient(20_000, 8);
        let doc = Doc {
            shapes: vec![shape(
                Kind::Line,
                0xff0000,
                2.0,
                &[(19_900.0, 4.0), (19_990.0, 4.0)],
            )],
            crop: None,
        };
        let out = flatten(&gfx, &source, &doc, TILE).unwrap();
        assert_eq!((out.width, out.height), (20_000, 8));
        assert_eq!(pixel(&out, 19_950, 4), [0, 0, 255, 255]);
        assert_eq!(pixel(&out, 19_999, 0), pixel(&source, 19_999, 0));
    }
}
