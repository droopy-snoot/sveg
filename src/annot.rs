//! The annotation model: shapes, undo, constraints, hit testing and pixel redaction.
//! Everything is in image pixels and free of Windows calls.

use std::path::{Path, PathBuf};

use crate::decode::{Format, Image};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Line,
    Arrow,
    Box,
    Ellipse,
    Pen,
    Highlight,
    Text,
    Marker,
    Redact,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub kind: Kind,
    /// 0xRRGGBB.
    pub color: u32,
    /// Stroke width, or the font size for text and markers.
    pub size: f32,
    /// Two corners or ends; a freehand path; or the anchor of a text or marker.
    pub pts: Vec<(f32, f32)>,
    pub text: String,
    /// Measured size of the text block.
    pub ext: (f32, f32),
}

impl Shape {
    pub fn translate(&mut self, dx: f32, dy: f32) {
        for p in &mut self.pts {
            *p = (p.0 + dx, p.1 + dy);
        }
    }

    /// `(left, top, right, bottom)` of the geometry, ignoring stroke width.
    pub fn bounds(&self) -> (f32, f32, f32, f32) {
        let mut b = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &(x, y) in &self.pts {
            b = (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y));
        }
        match self.kind {
            Kind::Text => (b.0, b.1, b.2 + self.ext.0, b.3 + self.ext.1),
            Kind::Marker => {
                let r = marker_radius(self.size);
                (b.0 - r, b.1 - r, b.2 + r, b.3 + r)
            }
            _ => b,
        }
    }

    /// Whether a click at `p` picks this shape; `slack` is the tolerance.
    pub fn hit(&self, p: (f32, f32), slack: f32) -> bool {
        let (l, t, r, b) = self.bounds();
        let inside = |m: f32| p.0 >= l - m && p.0 <= r + m && p.1 >= t - m && p.1 <= b + m;
        let near = slack.max(self.size / 2.0);
        match self.kind {
            Kind::Text | Kind::Redact => inside(slack),
            Kind::Marker => dist(p, self.pts[0]) <= marker_radius(self.size) + slack,
            // Outlines only, so that what is inside stays clickable.
            Kind::Box => inside(near) && !(inside(-near)),
            Kind::Ellipse => {
                let (rx, ry) = ((r - l) / 2.0, (b - t) / 2.0);
                let (dx, dy) = (p.0 - l - rx, p.1 - t - ry);
                let k = (dx / rx.max(1.0)).hypot(dy / ry.max(1.0));
                (k - 1.0).abs() * rx.min(ry).max(1.0) <= near
            }
            _ => self.pts.windows(2).any(|w| segment(p, w[0], w[1]) <= near),
        }
    }
}

pub fn marker_radius(size: f32) -> f32 {
    size * 0.8
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx * dx + dy * dy;
    let t = if len > 0.0 {
        (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0)
    } else {
        0.0
    };
    dist(p, (a.0 + dx * t, a.1 + dy * t))
}

/// Shift-drag: lines snap to 45 degrees, boxes become squares.
pub fn constrain(kind: Kind, a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    match kind {
        Kind::Box | Kind::Ellipse | Kind::Redact => {
            let side = dx.abs().max(dy.abs());
            (a.0 + side.copysign(dx), a.1 + side.copysign(dy))
        }
        _ => {
            let step = std::f32::consts::FRAC_PI_4;
            let angle = (dy.atan2(dx) / step).round() * step;
            let len = dx.hypot(dy);
            (a.0 + len * angle.cos(), a.1 + len * angle.sin())
        }
    }
}

/// The topmost shape under `p`.
pub fn hit(shapes: &[Shape], p: (f32, f32), slack: f32) -> Option<usize> {
    shapes.iter().rposition(|s| s.hit(p, slack))
}

/// The number shown by the marker at `i`: its position among the markers.
pub fn number(shapes: &[Shape], i: usize) -> usize {
    shapes[..=i]
        .iter()
        .filter(|s| s.kind == Kind::Marker)
        .count()
}

/// The pixels `[x, y, w, h]` covered by a drag from `a` to `b`, clipped to the image.
/// `None` when the drag lies outside it.
pub fn pixel_rect(a: (f32, f32), b: (f32, f32), image: (u32, u32)) -> Option<[u32; 4]> {
    let axis = |a: f32, b: f32, max: u32| {
        let lo = (a.min(b).floor().max(0.0) as u32).min(max);
        let hi = (a.max(b).ceil().max(0.0) as u32).min(max);
        (lo, hi - lo)
    };
    let (x, w) = axis(a.0, b.0, image.0);
    let (y, h) = axis(a.1, b.1, image.1);
    (w > 0 && h > 0).then_some([x, y, w, h])
}

/// Paints `area` solid black. Nothing of what was there may remain: averaged blocks
/// of text can be matched back to the characters.
pub fn cover(image: &mut Image, [x, y, w, h]: [u32; 4]) {
    let stride = image.width as usize * 4;
    for row in y as usize..y as usize + h as usize {
        let at = row * stride + x as usize * 4;
        for px in image.pixels[at..at + w as usize * 4].chunks_exact_mut(4) {
            px.copy_from_slice(&[0, 0, 0, 255]);
        }
    }
}

/// Applies every redaction to the image, underneath all other annotations.
pub fn redact(image: &mut Image, shapes: &[Shape]) {
    let size = (image.width, image.height);
    for s in shapes.iter().filter(|s| s.kind == Kind::Redact) {
        if let Some(area) = pixel_rect(s.pts[0], s.pts[1], size) {
            cover(image, area);
        }
    }
}

/// Copies `[x, y, w, h]` out of an image; the area must lie inside it.
pub fn region(image: &Image, [x, y, w, h]: [u32; 4]) -> Result<Image, String> {
    let mut out = Image::new(w, h)?;
    for (row, line) in out.pixels.chunks_exact_mut(w as usize * 4).enumerate() {
        let at = ((y as usize + row) * image.width as usize + x as usize) * 4;
        line.copy_from_slice(&image.pixels[at..at + line.len()]);
    }
    Ok(out)
}

/// Writes `part` into `image` with its top left corner at `(x, y)`.
pub fn blit(image: &mut Image, part: &Image, x: u32, y: u32) {
    for (row, line) in part.pixels.chunks_exact(part.width as usize * 4).enumerate() {
        let at = ((y as usize + row) * image.width as usize + x as usize) * 4;
        image.pixels[at..at + line.len()].copy_from_slice(line);
    }
}

/// Covers `w` x `h` with rectangles no larger than `tile` on a side.
pub fn tiles(w: u32, h: u32, tile: u32) -> impl Iterator<Item = [u32; 4]> {
    (0..h).step_by(tile as usize).flat_map(move |y| {
        (0..w)
            .step_by(tile as usize)
            .map(move |x| [x, y, tile.min(w - x), tile.min(h - y)])
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doc {
    /// Bottom to top.
    pub shapes: Vec<Shape>,
    /// `[x, y, w, h]` in image pixels.
    pub crop: Option<[u32; 4]>,
}

#[derive(Default)]
pub struct History {
    pub doc: Doc,
    undo: Vec<Doc>,
    redo: Vec<Doc>,
}

impl History {
    /// Makes one undoable change; nothing is recorded if nothing changed.
    pub fn edit(&mut self, change: impl FnOnce(&mut Doc)) {
        let before = self.doc.clone();
        change(&mut self.doc);
        if self.doc != before {
            self.undo.push(before);
            self.redo.clear();
        }
    }

    pub fn undo(&mut self) {
        if let Some(doc) = self.undo.pop() {
            self.redo.push(std::mem::replace(&mut self.doc, doc));
        }
    }

    pub fn redo(&mut self) {
        if let Some(doc) = self.redo.pop() {
            self.undo.push(std::mem::replace(&mut self.doc, doc));
        }
    }
}

/// Where the first save of an edited file goes: "name (edited).ext", numbered so that
/// nothing is overwritten. Formats that cannot be encoded become PNG.
pub fn copy_name(original: &Path, exists: impl Fn(&Path) -> bool) -> PathBuf {
    let ext = match Format::from_path(original) {
        Some(_) => original.extension().unwrap_or_default().to_string_lossy(),
        None => "png".into(),
    };
    let stem = original.file_stem().unwrap_or_default().to_string_lossy();
    let mut n = 1;
    loop {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!(" {n}")
        };
        let path = original.with_file_name(format!("{stem} (edited{suffix}).{ext}"));
        if !exists(&path) {
            return path;
        }
        n += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(kind: Kind, pts: &[(f32, f32)]) -> Shape {
        Shape {
            kind,
            color: 0xff0000,
            size: 4.0,
            pts: pts.to_vec(),
            text: String::new(),
            ext: (0.0, 0.0),
        }
    }

    fn noise(w: u32, h: u32) -> Image {
        let mut image = Image::new(w, h).unwrap();
        for (i, px) in image.pixels.chunks_exact_mut(4).enumerate() {
            let v = (i as u32).wrapping_mul(2654435761) >> 24;
            px.copy_from_slice(&[v as u8, (v * 3) as u8, (v * 7) as u8, 255]);
        }
        image
    }

    #[test]
    fn undo_redo_covers_shapes_and_crop() {
        let mut h = History::default();
        h.edit(|d| d.shapes.push(shape(Kind::Line, &[(0.0, 0.0), (9.0, 9.0)])));
        h.edit(|d| d.crop = Some([1, 2, 3, 4]));
        h.edit(|_| {});
        h.undo();
        assert_eq!((h.doc.shapes.len(), h.doc.crop), (1, None));
        h.undo();
        assert_eq!(h.doc, Doc::default());
        h.undo();
        h.redo();
        h.redo();
        assert_eq!(h.doc.crop, Some([1, 2, 3, 4]));
        h.undo();
        h.edit(|d| d.shapes.clear());
        h.redo();
        assert_eq!(h.doc, Doc::default(), "a new edit drops the redo stack");
    }

    #[test]
    fn numbering_follows_delete_and_undo() {
        let mut h = History::default();
        for x in [0.0, 50.0, 100.0] {
            h.edit(|d| d.shapes.push(shape(Kind::Marker, &[(x, 0.0)])));
            h.edit(|d| d.shapes.push(shape(Kind::Line, &[(x, 0.0), (x, 9.0)])));
        }
        let numbers = |d: &Doc| -> Vec<usize> {
            (0..d.shapes.len())
                .filter(|&i| d.shapes[i].kind == Kind::Marker)
                .map(|i| number(&d.shapes, i))
                .collect()
        };
        assert_eq!(numbers(&h.doc), [1, 2, 3]);
        h.edit(|d| {
            d.shapes.remove(2);
        });
        assert_eq!(numbers(&h.doc), [1, 2]);
        h.undo();
        assert_eq!(numbers(&h.doc), [1, 2, 3]);
    }

    #[test]
    fn constraints() {
        assert_eq!(
            constrain(Kind::Box, (10.0, 10.0), (30.0, 5.0)),
            (30.0, -10.0)
        );
        let flat = constrain(Kind::Line, (0.0, 0.0), (100.0, 10.0));
        assert!(flat.1.abs() < 0.01 && flat.0 > 99.0);
        let diagonal = constrain(Kind::Arrow, (0.0, 0.0), (90.0, 110.0));
        assert!((diagonal.0 - diagonal.1).abs() < 0.01);
    }

    #[test]
    fn hit_testing() {
        let shapes = [
            shape(Kind::Box, &[(0.0, 0.0), (100.0, 100.0)]),
            shape(Kind::Line, &[(0.0, 50.0), (100.0, 50.0)]),
            shape(Kind::Ellipse, &[(200.0, 0.0), (300.0, 60.0)]),
            shape(Kind::Marker, &[(50.0, 50.0)]),
        ];
        assert_eq!(hit(&shapes, (1.0, 30.0), 3.0), Some(0));
        assert_eq!(hit(&shapes, (30.0, 30.0), 3.0), None);
        assert_eq!(hit(&shapes, (20.0, 52.0), 3.0), Some(1));
        assert_eq!(hit(&shapes, (250.0, 1.0), 3.0), Some(2));
        assert_eq!(hit(&shapes, (250.0, 30.0), 3.0), None);
        assert_eq!(hit(&shapes, (51.0, 50.0), 3.0), Some(3));
    }

    #[test]
    fn redaction_leaves_nothing_of_the_area() {
        let source = noise(200, 120);
        for area in [[10, 10, 100, 50], [199, 119, 1, 1], [0, 0, 200, 120]] {
            let mut out = source.clone();
            cover(&mut out, area);
            let inside = region(&out, area).unwrap();
            assert!(inside.pixels.chunks_exact(4).all(|p| p == [0, 0, 0, 255]));
            // Exactly the area changes.
            blit(&mut out, &region(&source, area).unwrap(), area[0], area[1]);
            assert_eq!(out, source);
        }
    }

    #[test]
    fn pixel_rects_are_clipped() {
        assert_eq!(
            pixel_rect((-5.0, 90.5), (20.2, 200.0), (100, 100)),
            Some([0, 90, 21, 10])
        );
        assert_eq!(pixel_rect((-9.0, 0.0), (-1.0, 5.0), (100, 100)), None);
    }

    #[test]
    fn tiles_cover_exactly_and_blit_restores() {
        let source = noise(23, 17);
        let mut out = Image::new(23, 17).unwrap();
        for t in tiles(23, 17, 8) {
            blit(&mut out, &region(&source, t).unwrap(), t[0], t[1]);
        }
        assert_eq!(out, source);
    }

    #[test]
    fn save_names() {
        let none = |_: &Path| false;
        assert_eq!(
            copy_name(Path::new("d/a.jpg"), none),
            Path::new("d/a (edited).jpg")
        );
        assert_eq!(
            copy_name(Path::new("d/a.webp"), none),
            Path::new("d/a (edited).png")
        );
        let taken =
            |p: &Path| p.ends_with("a (edited).png") || p.ends_with("a (edited 2).png");
        assert_eq!(
            copy_name(Path::new("d/a.png"), taken),
            Path::new("d/a (edited 3).png")
        );
    }
}
