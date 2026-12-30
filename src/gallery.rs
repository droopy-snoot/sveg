//! Folder gallery: a virtualized grid of subfolders and shell thumbnails.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};

use windows::core::{Result, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, PostMessageW, WM_APP};

use crate::app::{Cx, Event, Mouse, MouseButton, Nav, View};
use crate::decode::{self, Image};
use crate::gfx::{self, Button, Gfx, Painter, Rect, Toolbar};
use crate::shell::{self, wide};

const UP: u32 = 1;
const OPEN: u32 = 2;
const BACK: u32 = 3;
const EDIT: u32 = 4;
const DELETE: u32 = 5;
const SMALLER: u32 = 6;
const LARGER: u32 = 7;

const SCROLL_TIMER: usize = 40;
const THUMB_READY: u32 = WM_APP + 40;

/// Thumbnail edge in unscaled pixels, kept while moving between folders.
static TILE: AtomicU32 = AtomicU32::new(144);
const TILE_STEP: u32 = 24;
const TILE_RANGE: (u32, u32) = (72, 264);

/// Geometry of the grid. All values are physical pixels.
#[derive(Clone, Copy, Debug)]
struct Grid {
    count: usize,
    cols: usize,
    left: f32,
    top: f32,
    cell: (f32, f32),
    gap: f32,
    height: f32,
}

impl Grid {
    fn new(count: usize, size: (f32, f32), thumb: f32, scale: f32) -> Grid {
        let (gap, top) = (4.0 * scale, 12.0 * scale);
        let cell = (thumb + 16.0 * scale, thumb + 40.0 * scale);
        let room = size.0 - 2.0 * top;
        let cols = (((room + gap) / (cell.0 + gap)) as usize).max(1);
        let used = cols as f32 * (cell.0 + gap) - gap;
        Grid {
            count,
            cols,
            left: ((size.0 - used) / 2.0).max(0.0).round(),
            top,
            cell,
            gap,
            height: size.1,
        }
    }

    fn pitch(&self) -> f32 {
        self.cell.1 + self.gap
    }

    fn content_height(&self) -> f32 {
        self.count.div_ceil(self.cols) as f32 * self.pitch() + 2.0 * self.top
    }

    fn max_scroll(&self) -> f32 {
        (self.content_height() - self.height).max(0.0)
    }

    fn rect(&self, i: usize, scroll: f32) -> Rect {
        Rect::new(
            self.left + (i % self.cols) as f32 * (self.cell.0 + self.gap),
            (self.top + (i / self.cols) as f32 * self.pitch() - scroll).round(),
            self.cell.0,
            self.cell.1,
        )
    }

    /// Items on screen, plus `margin` rows on each side.
    fn visible(&self, scroll: f32, margin: usize) -> Range<usize> {
        let row = |y: f32| ((y - self.top) / self.pitch()).max(0.0) as usize;
        let first = row(scroll).saturating_sub(margin) * self.cols;
        let last = (row(scroll + self.height) + 1 + margin) * self.cols;
        first.min(self.count)..last.min(self.count)
    }

    fn index_at(&self, x: f32, y: f32, scroll: f32) -> Option<usize> {
        self.visible(scroll, 1)
            .find(|&i| self.rect(i, scroll).contains(x, y))
    }

    /// The scroll position closest to `scroll` that shows item `i` whole.
    fn reveal(&self, i: usize, scroll: f32) -> f32 {
        let y = (i / self.cols) as f32 * self.pitch();
        let low = y + self.pitch() + 2.0 * self.top - self.height;
        scroll.max(low).min(y).clamp(0.0, self.max_scroll())
    }

    /// The selection after a navigation key, or `None` for any other key.
    fn step(&self, i: usize, key: VIRTUAL_KEY) -> Option<usize> {
        let last = self.count.checked_sub(1)?;
        let cols = self.cols;
        let page = ((self.height / self.pitch()) as usize).max(1) * cols;
        // Vertical moves stop at the first and last row, keeping the column.
        let up = |n: usize| {
            if i >= n {
                i - n
            } else {
                i % cols
            }
        };
        let down = |n: usize| {
            if i + n <= last {
                i + n
            } else if i / cols < last / cols {
                last
            } else {
                i
            }
        };
        Some(match key {
            VK_LEFT => i.saturating_sub(1),
            VK_RIGHT => (i + 1).min(last),
            VK_UP => up(cols),
            VK_DOWN => down(cols),
            VK_PRIOR => up(page),
            VK_NEXT => down(page),
            VK_HOME => 0,
            VK_END => last,
            _ => return None,
        })
    }
}

struct Item {
    path: PathBuf,
    dir: bool,
}

/// Subfolders first, then images, each naturally sorted.
fn list(dir: &Path) -> std::io::Result<Vec<Item>> {
    const HIDDEN_SYSTEM: u32 = 0x2 | 0x4;
    const DIRECTORY: u32 = 0x10;
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        // Free on Windows: the attributes come with the directory listing.
        let Ok(meta) = entry.metadata() else { continue };
        let attributes = meta.file_attributes();
        let is_dir = attributes & DIRECTORY != 0;
        let path = entry.path();
        let shown = if is_dir {
            attributes & HIDDEN_SYSTEM != HIDDEN_SYSTEM
        } else {
            decode::is_image(&path)
        };
        if shown {
            items.push((wide(&path), Item { path, dir: is_dir }));
        }
    }
    items.sort_by(|(a, x), (b, y)| {
        y.dir.cmp(&x.dir).then_with(|| {
            unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0)
        })
    });
    Ok(items.into_iter().map(|(_, item)| item).collect())
}

struct Job {
    generation: u32,
    index: usize,
    path: PathBuf,
    size: i32,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    current: Option<(u32, usize)>,
    stop: bool,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;
type Loaded = (u32, usize, Option<Image>);

fn worker(shared: Shared, results: Sender<Loaded>, hwnd: isize) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
    }
    let (queue, wake) = &*shared;
    loop {
        let job = {
            let mut q = queue.lock().unwrap();
            loop {
                if q.stop {
                    return;
                }
                if let Some(job) = q.jobs.pop_front() {
                    q.current = Some((job.generation, job.index));
                    break job;
                }
                q = wake.wait(q).unwrap();
            }
        };
        let image = thumbnail(&job.path, job.size).ok();
        if results.send((job.generation, job.index, image)).is_err() {
            return;
        }
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd as *mut _)),
                THUMB_READY,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

/// The shell's thumbnail (from its cache when it has one), at most `size` pixels square.
fn thumbnail(path: &Path, size: i32) -> Result<Image> {
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide(path).as_ptr()), None)?;
        let bitmap = factory.GetImage(SIZE { cx: size, cy: size }, SIIGBF_RESIZETOFIT)?;
        let image = pixels(bitmap);
        let _ = DeleteObject(bitmap.into());
        image
    }
}

unsafe fn pixels(bitmap: HBITMAP) -> Result<Image> {
    let fail = windows::core::Error::from_thread;
    let mut info = BITMAP::default();
    let len = size_of::<BITMAP>() as i32;
    if GetObjectW(bitmap.into(), len, Some((&mut info as *mut BITMAP).cast())) == 0 {
        return Err(fail());
    }
    let (w, h) = (info.bmWidth, info.bmHeight.abs());
    let mut image = Image::new(w as u32, h as u32).map_err(|_| fail())?;
    let mut header = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = CreateCompatibleDC(None);
    let lines = GetDIBits(
        dc,
        bitmap,
        0,
        h as u32,
        Some(image.pixels.as_mut_ptr().cast()),
        &mut header,
        DIB_RGB_COLORS,
    );
    let _ = DeleteDC(dc);
    if lines != h {
        return Err(fail());
    }
    // Opaque sources may come back with no alpha at all.
    if image.pixels.chunks_exact(4).all(|p| p[3] == 0) {
        image.pixels.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    Ok(image)
}

fn pick_folder(owner: HWND) -> Option<PathBuf> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.Show(Some(owner)).ok()?;
        let name = dialog
            .GetResult()
            .ok()?
            .GetDisplayName(SIGDN_FILESYSPATH)
            .ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const _));
        path
    }
}

/// Centered single-line text cut with an ellipsis.
fn label_format(gfx: &Gfx) -> Result<IDWriteTextFormat> {
    let format = Gfx::text_format(&gfx.dwrite, windows::core::w!("Segoe UI"), 12.0 * gfx.scale)?;
    unsafe {
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trimming = DWRITE_TRIMMING {
            granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
            ..Default::default()
        };
        format.SetTrimming(&trimming, &gfx.dwrite.CreateEllipsisTrimmingSign(&format)?)?;
    }
    Ok(format)
}

enum Thumb {
    /// Waiting for the next paint to be uploaded.
    Pixels(Image),
    Ready(ID2D1Bitmap),
    Failed,
}

pub struct Gallery {
    dir: PathBuf,
    items: Vec<Item>,
    error: Option<String>,
    selected: usize,
    hover: Option<usize>,
    scroll: f32,
    /// Where smooth scrolling is heading.
    target: f32,
    /// Scroll to the selection on the next paint.
    reveal: bool,
    /// Pointer offset inside the scrollbar thumb while dragging it.
    drag: Option<f32>,
    /// Only the items on and near the screen.
    cache: HashMap<usize, Thumb>,
    /// Changes when indices or thumbnail sizes do, so older results are ignored.
    generation: u32,
    queue: Shared,
    results: Receiver<Loaded>,
    label: Option<IDWriteTextFormat>,
    toolbar: Toolbar,
    hwnd: HWND,
}

impl Gallery {
    pub fn new(cx: &mut Cx, dir: PathBuf, selected: Option<PathBuf>) -> Self {
        // A bare file name has an empty parent.
        let dir = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        let dir = std::path::absolute(&dir).unwrap_or(dir);
        cx.set_title(&format!("{} - SVEG", dir.display()));
        let (items, error) = match list(&dir) {
            Ok(items) => (items, None),
            Err(e) => (Vec::new(), Some(format!("Cannot open this folder.\n{e}"))),
        };
        let selected = selected
            .and_then(|s| items.iter().position(|i| i.path == s))
            .unwrap_or(0);

        let queue = Shared::default();
        let (sender, results) = mpsc::channel();
        let (shared, hwnd) = (queue.clone(), cx.hwnd.0 as isize);
        std::thread::spawn(move || worker(shared, sender, hwnd));

        let mut toolbar = Toolbar::new(vec![
            Button::new(UP, "\u{e74a}", "Parent folder (Backspace)"),
            Button::new(OPEN, "\u{e8da}", "Open folder (Ctrl+O)"),
            Button::new(BACK, "\u{e8b9}", "Viewer (Esc)"),
            Button::new(EDIT, "\u{e70f}", "Edit (E)"),
            Button::new(DELETE, "\u{e74d}", "Delete to Recycle Bin (Del)"),
            Button::new(SMALLER, "\u{e71f}", "Smaller (Ctrl+Wheel)"),
            Button::new(LARGER, "\u{e8a3}", "Larger (Ctrl+Wheel)"),
        ]);
        toolbar.pinned = items.is_empty();

        Gallery {
            dir,
            items,
            error,
            selected,
            hover: None,
            scroll: 0.0,
            target: 0.0,
            reveal: true,
            drag: None,
            cache: HashMap::new(),
            generation: 0,
            queue,
            results,
            label: None,
            toolbar,
            hwnd: cx.hwnd,
        }
    }

    fn grid(&self, cx: &Cx) -> Grid {
        let thumb = (TILE.load(Ordering::Relaxed) as f32 * cx.scale()).round();
        Grid::new(self.items.len(), cx.size(), thumb, cx.scale())
    }

    /// The scrollbar thumb, when the content does not fit.
    fn bar(&self, cx: &Cx) -> Option<Rect> {
        let g = self.grid(cx);
        let (w, h) = cx.size();
        if g.max_scroll() <= 0.0 {
            return None;
        }
        let width = 8.0 * cx.scale();
        let len = (h * h / g.content_height()).max(32.0 * cx.scale()).min(h);
        let y = (h - len) * (self.scroll / g.max_scroll());
        Some(Rect::new(w - width - 2.0, y, width, len))
    }

    fn scroll_to(&mut self, cx: &Cx, target: f32) {
        let g = self.grid(cx);
        self.target = target.clamp(0.0, g.max_scroll());
        // Long jumps animate only their last screen.
        self.scroll = self
            .scroll
            .clamp(self.target - g.height, self.target + g.height);
        if self.scroll != self.target {
            cx.set_timer(SCROLL_TIMER, 10);
        }
        cx.invalidate();
    }

    fn animate(&mut self, cx: &mut Cx) {
        let left = self.target - self.scroll;
        if left.abs() < 1.5 {
            self.scroll = self.target;
            cx.kill_timer(SCROLL_TIMER);
        } else {
            self.scroll += left * 0.35;
        }
        cx.invalidate();
    }

    fn forget_thumbnails(&mut self) {
        self.generation += 1;
        self.cache.clear();
        self.queue.0.lock().unwrap().jobs.clear();
    }

    /// Drops what left the screen and asks for what is missing, visible items first.
    fn request(&mut self, grid: &Grid, size: i32) {
        let near = grid.visible(self.scroll, 1);
        self.cache.retain(|i, _| near.contains(i));
        let shown = grid.visible(self.scroll, 0);
        let order = shown
            .clone()
            .chain(shown.end..near.end)
            .chain(near.start..shown.start);
        let (queue, wake) = &*self.queue;
        let mut q = queue.lock().unwrap();
        let current = q.current;
        q.jobs = order
            .filter(|&i| {
                !self.items[i].dir
                    && !self.cache.contains_key(&i)
                    && current != Some((self.generation, i))
            })
            .map(|index| Job {
                generation: self.generation,
                index,
                path: self.items[index].path.clone(),
                size,
            })
            .collect();
        if !q.jobs.is_empty() {
            wake.notify_one();
        }
    }

    fn receive(&mut self) {
        for (generation, index, image) in self.results.try_iter() {
            if generation == self.generation {
                let thumb = image.map_or(Thumb::Failed, Thumb::Pixels);
                self.cache.insert(index, thumb);
            }
        }
    }

    fn select(&mut self, cx: &Cx, i: usize) {
        self.selected = i;
        let target = self.grid(cx).reveal(i, self.target);
        self.scroll_to(cx, target);
    }

    fn open(&mut self, cx: &mut Cx) {
        let Some(item) = self.items.get(self.selected) else {
            return;
        };
        let path = item.path.clone();
        cx.go(if item.dir {
            Nav::Gallery {
                dir: path,
                selected: None,
            }
        } else {
            Nav::Viewer(Some(path))
        });
    }

    fn selected_file(&self) -> Option<PathBuf> {
        let item = self.items.get(self.selected)?;
        (!item.dir).then(|| item.path.clone())
    }

    fn delete(&mut self, cx: &mut Cx) {
        let Some(path) = self.selected_file() else {
            return;
        };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !cx.confirm(&format!("Move \"{name}\" to the Recycle Bin?")) {
            return;
        }
        if let Err(e) = shell::recycle(cx.hwnd, &path) {
            shell::error_box(&e);
        } else if !path.exists() {
            self.items.remove(self.selected);
            self.selected = self.selected.min(self.items.len().saturating_sub(1));
            self.toolbar.pinned = self.items.is_empty();
            self.forget_thumbnails();
            let target = self.target;
            self.scroll_to(cx, target);
        }
        cx.invalidate();
    }

    /// Changes the thumbnail size, keeping the first item on screen in place.
    fn resize_tiles(&mut self, cx: &Cx, bigger: bool) {
        let old = TILE.load(Ordering::Relaxed);
        let new = if bigger {
            old + TILE_STEP
        } else {
            old - TILE_STEP
        }
        .clamp(TILE_RANGE.0, TILE_RANGE.1);
        if new == old {
            return;
        }
        let first = self.grid(cx).visible(self.scroll, 0).start;
        TILE.store(new, Ordering::Relaxed);
        let g = self.grid(cx);
        self.target = ((first / g.cols) as f32 * g.pitch()).min(g.max_scroll());
        self.scroll = self.target;
        self.forget_thumbnails();
        cx.invalidate();
    }

    fn command(&mut self, cx: &mut Cx, id: u32) {
        match id {
            UP => {
                if let Some(parent) = self.dir.parent() {
                    cx.go(Nav::Gallery {
                        dir: parent.into(),
                        selected: Some(self.dir.clone()),
                    });
                }
            }
            OPEN => {
                if let Some(dir) = pick_folder(cx.hwnd) {
                    cx.go(Nav::Gallery {
                        dir,
                        selected: None,
                    });
                }
            }
            BACK => {
                let first = || self.items.iter().find(|i| !i.dir).map(|i| i.path.clone());
                cx.go(Nav::Viewer(self.selected_file().or_else(first)));
            }
            EDIT => {
                let Some(path) = self.selected_file() else {
                    return;
                };
                match decode::load(&path, None) {
                    Ok(d) => cx.go(Nav::Editor {
                        image: d.image,
                        path: Some(path),
                        capture: false,
                    }),
                    Err(e) => shell::error_box(&e),
                }
            }
            DELETE => self.delete(cx),
            SMALLER => self.resize_tiles(cx, false),
            LARGER => self.resize_tiles(cx, true),
            _ => {}
        }
    }

    fn key(&mut self, cx: &mut Cx, key: VIRTUAL_KEY, ctrl: bool) {
        let id = match key {
            VK_O if ctrl => OPEN,
            _ if ctrl => return,
            VK_BACK => UP,
            VK_ESCAPE | VK_G => BACK,
            VK_E => EDIT,
            VK_DELETE => DELETE,
            VK_RETURN => return self.open(cx),
            _ => {
                if let Some(i) = self.grid(cx).step(self.selected, key) {
                    self.select(cx, i);
                }
                return;
            }
        };
        self.command(cx, id);
    }

    fn mouse_down(&mut self, cx: &mut Cx, m: Mouse, double: bool) {
        let (width, dpi) = (cx.size().0, cx.scale());
        if let Some(id) = self.toolbar.hit(m.x, m.y, width, dpi) {
            return self.command(cx, id);
        }
        if self.toolbar.covers(m.x, m.y, width, dpi) {
            return;
        }
        if let Some(bar) = self.bar(cx).filter(|b| m.x >= b.x - 4.0 * dpi) {
            let grab = if bar.contains(bar.x, m.y) {
                m.y - bar.y
            } else {
                bar.h / 2.0
            };
            // A double click is not captured, so it cannot drag.
            if !double {
                self.drag = Some(grab);
                self.drag_to(cx, m.y);
            }
        } else if let Some(i) = self.grid(cx).index_at(m.x, m.y, self.scroll) {
            self.selected = i;
            if double {
                self.open(cx);
            }
            cx.invalidate();
        }
    }

    fn drag_to(&mut self, cx: &Cx, y: f32) {
        let (Some(grab), Some(bar)) = (self.drag, self.bar(cx)) else {
            return;
        };
        let track = cx.size().1 - bar.h;
        if track > 0.0 {
            let at = ((y - grab) / track).clamp(0.0, 1.0) * self.grid(cx).max_scroll();
            (self.scroll, self.target) = (at, at);
            cx.invalidate();
        }
    }

    fn draw_tile(&self, p: &Painter, i: usize, cell: Rect) {
        let s = p.scale;
        if i == self.selected {
            p.fill_round(cell, 8.0 * s, gfx::rgba(0x4c8dff, 0.28));
        } else if self.hover == Some(i) {
            p.fill_round(cell, 8.0 * s, gfx::HOVER);
        }
        let edge = cell.w - 16.0 * s;
        let area = Rect::new(cell.x + 8.0 * s, cell.y + 8.0 * s, edge, edge);
        let item = &self.items[i];
        if item.dir {
            let (w, h) = ((edge * 0.62).round(), (edge * 0.46).round());
            let x = (area.x + (edge - w) / 2.0).round();
            let y = (area.y + (edge - h) / 2.0).round();
            let tab = Rect::new(x, y - 7.0 * s, w * 0.42, 14.0 * s);
            p.fill_round(tab, 4.0 * s, gfx::rgba(0x3d6fc4, 1.0));
            p.fill_round(Rect::new(x, y, w, h), 5.0 * s, gfx::ACCENT);
        } else if let Some(Thumb::Ready(bitmap)) = self.cache.get(&i) {
            let size = unsafe { bitmap.GetPixelSize() };
            let (w, h) = (size.width as f32, size.height as f32);
            let k = (edge / w).min(edge / h).min(1.0);
            let (w, h) = (w * k, h * k);
            let dest = Rect::new(
                (area.x + (edge - w) / 2.0).round(),
                (area.y + (edge - h) / 2.0).round(),
                w,
                h,
            );
            p.draw_bitmap(bitmap, dest, true);
        } else {
            p.fill_round(area, 6.0 * s, gfx::rgba(0xffffff, 0.04));
        }
        if let Some(label) = &self.label {
            let name = item.path.file_name().unwrap_or_default().to_string_lossy();
            let line = Rect::new(area.x, area.y + edge + 4.0 * s, edge, 20.0 * s);
            p.text(&name, line, label, gfx::TEXT);
        }
    }
}

impl View for Gallery {
    fn paint(&mut self, cx: &mut Cx, p: &Painter) {
        let (w, h) = cx.size();
        let grid = self.grid(cx);
        if self.reveal {
            self.reveal = false;
            self.target = grid.reveal(self.selected, self.target.min(grid.max_scroll()));
            self.scroll = self.target;
        }
        self.receive();
        let size = grid.cell.0 - 16.0 * cx.scale();
        self.request(&grid, size.round() as i32);
        if self.label.is_none() {
            self.label = label_format(&cx.gfx).ok();
        }
        for i in grid.visible(self.scroll, 0) {
            if matches!(self.cache.get(&i), Some(Thumb::Pixels(_))) {
                if let Some(Thumb::Pixels(image)) = self.cache.remove(&i) {
                    let thumb = p.bitmap(&image).map_or(Thumb::Failed, Thumb::Ready);
                    self.cache.insert(i, thumb);
                }
            }
            self.draw_tile(p, i, grid.rect(i, self.scroll));
        }
        if self.items.is_empty() {
            let text = self
                .error
                .as_deref()
                .unwrap_or("No images or folders here.");
            p.text(text, Rect::new(0.0, 0.0, w, h), &p.fonts.ui, gfx::TEXT);
        }
        if let Some(bar) = self.bar(cx) {
            let alpha = if self.drag.is_some() { 0.45 } else { 0.22 };
            p.fill_round(bar, bar.w / 2.0, gfx::rgba(0xffffff, alpha));
        }
        self.toolbar.draw(p, w);
    }

    fn event(&mut self, cx: &mut Cx, ev: Event) {
        let (width, dpi) = (cx.size().0, cx.scale());
        match ev {
            Event::Key { key, mods } => self.key(cx, key, mods.ctrl),
            Event::MouseDown(m) if m.button == MouseButton::Left => self.mouse_down(cx, m, false),
            Event::DoubleClick(m) => self.mouse_down(cx, m, true),
            Event::MouseUp(_) | Event::CaptureLost => {
                if self.drag.take().is_some() {
                    cx.invalidate();
                }
            }
            Event::MouseMove(m) => {
                if self.drag.is_some() {
                    self.drag_to(cx, m.y);
                    return;
                }
                let toolbar = self.toolbar.mouse_move(m.x, m.y, width, dpi);
                let hover = if self.toolbar.covers(m.x, m.y, width, dpi) {
                    None
                } else {
                    self.grid(cx).index_at(m.x, m.y, self.scroll)
                };
                if toolbar || hover != self.hover {
                    self.hover = hover;
                    cx.invalidate();
                }
            }
            Event::MouseLeave => {
                self.toolbar.mouse_leave();
                self.hover = None;
                cx.invalidate();
            }
            Event::Wheel { delta, mods, .. } => {
                if mods.ctrl {
                    self.resize_tiles(cx, delta > 0.0);
                } else {
                    let step = self.grid(cx).pitch() * 0.75;
                    let target = self.target - delta * step;
                    self.hover = None;
                    self.scroll_to(cx, target);
                }
            }
            Event::Timer(SCROLL_TIMER) => self.animate(cx),
            Event::App {
                msg: THUMB_READY, ..
            } => {
                self.receive();
                cx.invalidate();
            }
            Event::Resize => self.reveal = true,
            Event::DpiChanged => {
                self.label = None;
                self.forget_thumbnails();
                self.reveal = true;
            }
            Event::DeviceLost => self.forget_thumbnails(),
            _ => {}
        }
    }
}

impl Drop for Gallery {
    fn drop(&mut self) {
        // Not joined: a slow shell call must not freeze the window.
        let (queue, wake) = &*self.queue;
        if let Ok(mut q) = queue.lock() {
            q.stop = true;
        }
        wake.notify_one();
        unsafe {
            let _ = KillTimer(Some(self.hwnd), SCROLL_TIMER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 columns of 116x140 cells, 144 px per row.
    fn grid(count: usize) -> Grid {
        Grid::new(count, (500.0, 400.0), 100.0, 1.0)
    }

    #[test]
    fn layout() {
        let g = grid(10);
        assert_eq!((g.cols, g.left), (4, 12.0));
        assert_eq!(g.rect(5, 0.0), Rect::new(132.0, 156.0, 116.0, 140.0));
        assert_eq!(g.content_height(), 456.0);
        assert_eq!(g.max_scroll(), 56.0);
        assert_eq!(g.index_at(140.0, 160.0, 0.0), Some(5));
        assert_eq!(g.index_at(130.0, 160.0, 0.0), None);
        assert_eq!(Grid::new(10, (50.0, 50.0), 100.0, 1.0).cols, 1);
    }

    #[test]
    fn only_rows_on_screen_are_visible() {
        let g = grid(5000);
        assert_eq!(g.visible(0.0, 0), 0..12);
        assert_eq!(g.visible(0.0, 1), 0..16);
        assert_eq!(g.visible(1452.0, 1), 36..56);
        assert_eq!(g.visible(g.max_scroll(), 0).end, 5000);
        assert_eq!(grid(0).visible(0.0, 1), 0..0);
    }

    #[test]
    fn reveal_scrolls_as_little_as_possible() {
        let g = grid(5000);
        assert_eq!(g.reveal(0, 0.0), 0.0);
        assert_eq!(g.reveal(5, 0.0), 0.0);
        // Row 10 starts at 1440: from above it lands at the bottom, from below at the top.
        assert_eq!(g.reveal(40, 0.0), 1208.0);
        assert_eq!(g.reveal(40, 3000.0), 1440.0);
        assert_eq!(g.reveal(4999, 0.0), g.max_scroll());
    }

    #[test]
    fn keyboard_movement() {
        let g = grid(10);
        let go = |i, key| g.step(i, key).unwrap();
        assert_eq!(go(0, VK_LEFT), 0);
        assert_eq!(go(9, VK_RIGHT), 9);
        assert_eq!(go(5, VK_UP), 1);
        assert_eq!(go(1, VK_UP), 1);
        assert_eq!(go(1, VK_DOWN), 5);
        // Into a short last row, then no further.
        assert_eq!(go(7, VK_DOWN), 9);
        assert_eq!(go(8, VK_DOWN), 8);
        assert_eq!(go(9, VK_PRIOR), 1);
        assert_eq!(go(1, VK_NEXT), 9);
        assert_eq!((go(5, VK_HOME), go(5, VK_END)), (0, 9));
        assert_eq!(g.step(0, VK_A), None);
        assert_eq!(grid(0).step(0, VK_DOWN), None);
    }

    #[test]
    fn folders_first_and_natural_order() {
        let dir = std::env::temp_dir().join(format!("sveg-gallery-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("z")).unwrap();
        for name in ["10.png", "2.png", "notes.txt"] {
            std::fs::write(dir.join(name), b"").unwrap();
        }
        let names: Vec<_> = list(&dir)
            .unwrap()
            .iter()
            .map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(names, ["z", "2.png", "10.png"]);
        assert!(list(&dir).is_err());
    }

    #[test]
    fn shell_thumbnail_is_bounded_and_opaque() {
        let path = std::env::temp_dir().join(format!("sveg-thumb-{}.png", std::process::id()));
        let mut image = Image::new(400, 200).unwrap();
        image.pixels.fill(255);
        decode::save(&image, &path).unwrap();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let thumb = thumbnail(&path, 96);
        std::fs::remove_file(&path).unwrap();
        let thumb = thumb.unwrap();
        assert!(thumb.width <= 96 && thumb.height <= 96);
        assert!(thumb.pixels.chunks_exact(4).any(|p| p[3] == 255));
    }
}
