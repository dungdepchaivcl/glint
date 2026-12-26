//! The frozen-screen overlay: pick a region, optionally annotate it, then copy or save.
//! Coordinates are physical pixels relative to the top-left of the virtual desktop.
use crate::{gfx::*, monitor_info, output, register_class, wide, zeroed};
use alloc::{boxed::Box, rc::Rc, vec, vec::Vec};
use core::ptr::{null, null_mut};
use windows_sys::{
    core::PCWSTR,
    w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*, GdiPlus::PointF},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

const ACCENT: u32 = 0xFF4C8DFF;
const PANEL: u32 = 0xF5202226;
const INK: u32 = 0xFFF2F2F2;
const FAINT: u32 = 0xFF6E7076;
const RED: u32 = 0xFFFF3B30;
const COLORS: [u32; 6] = [RED, 0xFFFFCC00, 0xFF34C759, 0xFF0A84FF, 0xFF1C1C1E, 0xFFFFFFFF];
const WIDTHS: [f32; 3] = [2.5, 5.0, 10.0];

// Toolbar ids. The high nibble is the group; tools use their enum value.
const COLOR: u8 = 0x20;
const SIZE: u8 = 0x30;
const UNDO: u8 = 0x40;
const REDO: u8 = 0x41;
const SAVE: u8 = 0x50;
const COPY: u8 = 0x51;
const CLOSE: u8 = 0x52;

/// id, icon-font glyph (0 = drawn by hand), tooltip, tool.
const BAR: [(u8, u16, &str, Tool); 25] = [
    (0, 0xE8B0, "Move  V", Tool::Select),
    (1, 0xED63, "Pen  P", Tool::Pen),
    (2, 0xE7E6, "Highlighter  H", Tool::Marker),
    (3, 0, "Line  L", Tool::Line),
    (4, 0, "Arrow  A", Tool::Arrow),
    (5, 0, "Rectangle  R", Tool::Rect),
    (6, 0, "Ellipse  E", Tool::Ellipse),
    (7, 0, "Black out  B", Tool::Block),
    (8, 0, "Mosaic  M", Tool::Mosaic),
    (9, 0xE8D2, "Text  T", Tool::Text),
    (10, 0, "Number  N", Tool::Number),
    (COLOR, 0, "Red  1", Tool::Select),
    (COLOR + 1, 0, "Yellow  2", Tool::Select),
    (COLOR + 2, 0, "Green  3", Tool::Select),
    (COLOR + 3, 0, "Blue  4", Tool::Select),
    (COLOR + 4, 0, "Black  5", Tool::Select),
    (COLOR + 5, 0, "White  6", Tool::Select),
    (SIZE, 0, "Thin  wheel", Tool::Select),
    (SIZE + 1, 0, "Medium  wheel", Tool::Select),
    (SIZE + 2, 0, "Thick  wheel", Tool::Select),
    (UNDO, 0xE7A7, "Undo  Ctrl+Z", Tool::Select),
    (REDO, 0xE7A6, "Redo  Ctrl+Y", Tool::Select),
    (SAVE, 0xE74E, "Save  Ctrl+S", Tool::Select),
    (COPY, 0xE8C8, "Copy  Ctrl+C", Tool::Select),
    (CLOSE, 0xE711, "Close  Esc", Tool::Select),
];
const TOOL_KEYS: &[u8; 11] = b"VPHLAREBMTN";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Drag {
    None,
    Region,
    MoveRegion,
    /// Edges being dragged: 1 left, 2 top, 4 right, 8 bottom.
    Resize(u8),
    Draw,
    /// Index, and whether it has moved yet.
    MoveAnnot(usize, bool),
    Button(usize),
}

type Annots = Vec<Rc<Annot>>;

struct Overlay {
    hwnd: HWND,
    prev: HWND,
    shot: Dib,
    back: Dib,
    /// Virtual-desktop position of pixel (0, 0).
    origin: POINT,
    windows: Vec<RECT>,
    /// Region gets a toolbar instead of being copied on release.
    annotate: bool,
    /// The region is for a video. `video` is set once it is chosen, in screen coordinates.
    record: bool,
    video: Option<RECT>,
    editing: bool,
    done: bool,
    hinted: bool,
    sel: RECT,
    hover: RECT,
    mouse: POINT,
    anchor: POINT,
    before: RECT,
    drag: Drag,
    tool: Tool,
    hot: Option<usize>,
    annots: Annots,
    undo: Vec<Annots>,
    redo: Vec<Annots>,
    cur: Option<Annot>,
    typing: bool,
    mon: RECT,
    dpi: i32,
    bar: RECT,
    /// Started after the first frame is on screen, dropped with the overlay.
    gdip: Option<GdiPlus>,
}

static mut OPEN: *mut Overlay = null_mut();
/// Set while the save dialog pumps messages. Not a field: writes through `&mut self` that nobody
/// reads back before the call returns may be optimised away.
static mut MODAL: bool = false;
// Remembered between captures.
static mut LAST_COLOR: usize = 0;
static mut LAST_SIZE: usize = 1;

pub unsafe fn is_open() -> bool {
    !OPEN.is_null()
}

pub unsafe fn open(annotate: bool, record: bool) {
    let v = crate::screen_rect();
    let (Some(shot), Some(back)) = (Dib::grab(&v), Dib::new(wd(&v), ht(&v))) else {
        return output::toast(&wide("Windows did not allow a capture here."), 2500);
    };
    let class = w!("GlintOverlay");
    register_class(class, Some(proc), null_mut());
    let prev = crate::user_window();
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
        class,
        w!("Glint capture"),
        WS_POPUP,
        v.left,
        v.top,
        wd(&v),
        ht(&v),
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    let mut mouse: POINT = zeroed();
    GetCursorPos(&mut mouse);
    OPEN = Box::into_raw(Box::new(Overlay {
        hwnd,
        prev,
        shot,
        back,
        origin: POINT { x: v.left, y: v.top },
        windows: Vec::new(),
        annotate,
        record,
        video: None,
        editing: false,
        done: false,
        hinted: true,
        sel: zeroed(),
        hover: zeroed(),
        mouse: POINT { x: mouse.x - v.left, y: mouse.y - v.top },
        anchor: zeroed(),
        before: zeroed(),
        drag: Drag::None,
        tool: Tool::Select,
        hot: None,
        annots: Vec::new(),
        undo: Vec::new(),
        redo: Vec::new(),
        cur: None,
        typing: false,
        mon: zeroed(),
        dpi: 96,
        bar: zeroed(),
        gdip: None,
    }));
    // Paint while cloaked so the first visible frame is already complete.
    let on = 1u32;
    DwmSetWindowAttribute(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED as _, &on as *const _ as _, 4);
    DwmSetWindowAttribute(hwnd, DWMWA_CLOAK as _, &on as *const _ as _, 4);
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    let off = 0u32;
    DwmSetWindowAttribute(hwnd, DWMWA_CLOAK as _, &off as *const _ as _, 4);
    SetForegroundWindow(hwnd);
    // The frozen screen is visible; everything slower comes after it.
    if let Some(o) = OPEN.as_mut() {
        o.gdip = Some(GdiPlus::start());
        EnumWindows(Some(collect), o as *mut _ as LPARAM);
        o.track();
        InvalidateRect(hwnd, null(), 0);
    }
}

unsafe fn close() {
    let o = OPEN;
    OPEN = null_mut();
    if o.is_null() {
        return;
    }
    // Give focus back first, so an immediate Ctrl+V lands where the user was working.
    SetForegroundWindow((*o).prev);
    DestroyWindow((*o).hwnd);
    let (gdip, video) = ((*o).gdip.take(), (*o).video);
    drop(Box::from_raw(o));
    drop(gdip);
    if let Some(r) = video {
        crate::record::start(&r);
    }
    crate::trim();
}

unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> windows_sys::core::BOOL {
    let o = &mut *(lp as *mut Overlay);
    let click_through = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0;
    if h == o.hwnd || IsWindowVisible(h) == 0 || IsIconic(h) != 0 || click_through {
        return 1;
    }
    if !crate::is_cloaked(h) {
        if let Some(r) = crate::window_rect(h) {
            let r = intersect(&shift(&r, -o.origin.x, -o.origin.y), &o.shot.bounds());
            if !is_empty(&r) {
                o.windows.push(r);
            }
        }
    }
    1
}

fn hit_edges(r: &RECT, p: POINT, slop: i32) -> u8 {
    let o = inflate(r, slop);
    if !contains(&o, p) {
        return 0;
    }
    let near = |a: i32, b: i32| (a - b).abs() <= slop;
    let mut e = 0;
    // The right and bottom edges win on tiny regions, where dragging outwards is natural.
    if near(p.x, r.right) {
        e |= 4;
    } else if near(p.x, r.left) {
        e |= 1;
    }
    if near(p.y, r.bottom) {
        e |= 8;
    } else if near(p.y, r.top) {
        e |= 2;
    }
    e
}

/// Moves the chosen edges, keeping at least one pixel and staying inside `lim`.
fn resize(r: &RECT, edges: u8, dx: i32, dy: i32, lim: &RECT) -> RECT {
    let (mut l, mut t, mut rt, mut b) = (r.left, r.top, r.right, r.bottom);
    if edges & 1 != 0 {
        l += dx;
    }
    if edges & 2 != 0 {
        t += dy;
    }
    if edges & 4 != 0 {
        rt += dx;
    }
    if edges & 8 != 0 {
        b += dy;
    }
    let out = intersect(&rect(l.min(rt), t.min(b), l.max(rt), t.max(b)), lim);
    let (l, t) = (out.left.min(lim.right - 1), out.top.min(lim.bottom - 1));
    rect(l, t, out.right.max(l + 1), out.bottom.max(t + 1))
}

/// Offset that keeps `r` inside `lim`.
pub fn clamp_move(r: &RECT, dx: i32, dy: i32, lim: &RECT) -> RECT {
    let dx = dx.max(lim.left - r.left).min(lim.right - r.right);
    let dy = dy.max(lim.top - r.top).min(lim.bottom - r.bottom);
    shift(r, dx, dy)
}

/// Shift key: squares, circles, and lines locked to 45 degree steps.
fn constrain(tool: Tool, a: PointF, b: PointF) -> PointF {
    let (dx, dy) = (b.X - a.X, b.Y - a.Y);
    let (ax, ay) = (dx.abs(), dy.abs());
    let side = ax.max(ay);
    if matches!(tool, Tool::Line | Tool::Arrow | Tool::Marker | Tool::Pen) {
        if ax > ay * 2.4 {
            return pt(b.X, a.Y);
        }
        if ay > ax * 2.4 {
            return pt(a.X, b.Y);
        }
    }
    pt(a.X + if dx < 0.0 { -side } else { side }, a.Y + if dy < 0.0 { -side } else { side })
}

impl Overlay {
    fn px(&self, v: i32) -> i32 {
        v * self.dpi / 96
    }
    fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }

    // ---- layout -------------------------------------------------------------------------

    /// The bright rectangle: the chosen region, or the window under the pointer.
    fn lit(&self) -> RECT {
        if self.editing || self.drag == Drag::Region { self.sel } else { self.hover }
    }

    unsafe fn use_monitor(&mut self, r: &RECT) {
        let r = shift(r, self.origin.x, self.origin.y);
        let (m, dpi) = monitor_info(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST));
        self.mon = shift(&m, -self.origin.x, -self.origin.y);
        self.dpi = dpi;
    }

    fn cell(&self, i: usize) -> RECT {
        let mut x = self.bar.left + self.px(6);
        for (k, b) in BAR.iter().enumerate() {
            let w = self.px(if matches!(b.0 >> 4, 2 | 3) { 26 } else { 34 });
            if k > 0 && BAR[k - 1].0 >> 4 != b.0 >> 4 {
                x += self.px(9);
            }
            if k == i {
                return rect(x, self.bar.top + self.px(5), x + w, self.bar.bottom - self.px(5));
            }
            x += w;
        }
        rect(x, 0, x, 0)
    }

    unsafe fn place_bar(&mut self) {
        self.use_monitor(&self.sel.clone());
        self.bar = zeroed();
        let m = inflate(&self.mon, -self.px(8));
        let full = self.cell(BAR.len()).left + self.px(6);
        if full > wd(&m) {
            // Portrait or small screens: shrink the toolbar until it fits.
            self.dpi = self.dpi * wd(&m) / full - 1;
        }
        let (w, h, gap) = (self.cell(BAR.len()).left + self.px(6), self.px(44), self.px(10));
        let x = (self.sel.right - w).min(m.right - w).max(m.left);
        let mut y = self.sel.bottom + gap;
        if y + h > m.bottom {
            y = self.sel.top - gap - h;
        }
        if y < m.top {
            y = self.sel.bottom.min(m.bottom) - gap - h;
        }
        self.bar = rect(x, y, x + w, y + h);
    }

    fn bar_visible(&self) -> bool {
        self.editing && !matches!(self.drag, Drag::Region | Drag::MoveRegion | Drag::Resize(_))
    }

    fn loupe_visible(&self) -> bool {
        !self.editing || matches!(self.drag, Drag::Resize(_))
    }

    fn loupe(&self) -> RECT {
        let (s, off) = (LOUPE * self.zoom() + 4, self.px(22));
        let (mut x, mut y) = (self.mouse.x + off, self.mouse.y + off);
        if x + s > self.mon.right {
            x = self.mouse.x - off - s;
        }
        if y + s > self.mon.bottom {
            y = self.mouse.y - off - s;
        }
        rect(x, y, x + s, y + s)
    }
    fn zoom(&self) -> i32 {
        self.px(7).max(4)
    }

    fn size_label(&self) -> RECT {
        let r = self.lit();
        let (w, h) = (self.px(104), self.px(24));
        let x = r.left.min(self.mon.right - w).max(self.mon.left);
        let mut y = r.top - h - self.px(8);
        if y < self.mon.top {
            y = r.top + self.px(8);
        }
        rect(x, y, x + w, y + h)
    }

    fn hint(&self) -> RECT {
        let (w, h) = (self.px(650), self.px(36));
        let x = (self.mon.left + self.mon.right - w) / 2;
        rect(x, self.mon.top + self.px(28), x + w, self.mon.top + self.px(28) + h)
    }

    // ---- invalidation -------------------------------------------------------------------

    unsafe fn dirty(&self, r: &RECT) {
        InvalidateRect(self.hwnd, r, 0);
    }
    unsafe fn dirty_region(&self) {
        self.dirty(&inflate(&self.lit(), self.px(6)));
        self.dirty(&self.size_label());
    }
    unsafe fn dirty_bar(&self) {
        let p = self.px(36);
        self.dirty(&rect(self.bar.left, self.bar.top - p, self.bar.right, self.bar.bottom + p));
    }
    unsafe fn dirty_all(&self) {
        InvalidateRect(self.hwnd, null(), 0);
    }

    // ---- painting -----------------------------------------------------------------------

    unsafe fn paint(&self, clip: &RECT) {
        let lit = intersect(&self.lit(), clip);
        for y in clip.top..clip.bottom {
            let (src, dst) =
                (self.shot.row(y, clip.left, clip.right), self.back.row(y, clip.left, clip.right));
            let (mut a, mut b) = (0, 0);
            if y >= lit.top && y < lit.bottom && lit.left < lit.right {
                a = (lit.left - clip.left) as usize;
                b = (lit.right - clip.left) as usize;
                dst[a..b].copy_from_slice(&src[a..b]);
            }
            dim(&mut dst[..a], &src[..a]);
            dim(&mut dst[b..], &src[b..]);
        }
        if self.gdip.is_none() {
            return;
        }
        let here = POINT { x: 0, y: 0 };
        for a in self.annots.iter().map(|a| &**a).chain(&self.cur) {
            a.draw(&self.back, &self.shot, here, &lit);
        }
        self.paint_chrome(clip);
    }

    unsafe fn paint_chrome(&self, clip: &RECT) {
        let (d, lit) = (&self.back, self.lit());
        if !is_empty(&lit) {
            d.frame(&lit, self.px(1).max(1), clip, if self.record { RED } else { ACCENT });
        }
        if self.loupe_visible() {
            self.paint_loupe(clip);
        }
        let g = G::new(d.dc, clip);
        let font = self.px(12) as f32;
        if self.editing {
            let (cx, cy) = ((lit.left + lit.right) / 2, (lit.top + lit.bottom) / 2);
            for (x, y) in [
                (lit.left, lit.top),
                (cx, lit.top),
                (lit.right, lit.top),
                (lit.right, cy),
                (lit.right, lit.bottom),
                (cx, lit.bottom),
                (lit.left, lit.bottom),
                (lit.left, cy),
            ] {
                let c = pt(x as f32 - 0.5, y as f32 - 0.5);
                g.disc(c, self.scale() * 5.0, 0xFFFFFFFF);
                g.disc(c, self.scale() * 3.6, ACCENT);
            }
        }
        if !is_empty(&lit) {
            let r = self.size_label();
            let mut b = [0u16; 32];
            let n = wsprintfW(b.as_mut_ptr(), w!("%d \u{d7} %d"), wd(&lit), ht(&lit));
            g.panel(&r, self.scale() * 6.0, PANEL);
            g.text(&b[..n as usize], &rf(&r), font, Face::Ui, true, INK);
        }
        if !self.editing && self.hinted && !contains(&self.hint(), self.mouse) {
            let r = self.hint();
            let s = if self.record {
                "Drag to record  \u{b7}  Click a window  \u{b7}  Ctrl+A whole screen  \u{b7}  Esc"
            } else if self.annotate {
                "Drag to annotate  \u{b7}  Click a window  \u{b7}  Ctrl+A whole screen  \u{b7}  Esc"
            } else {
                "Drag to copy  \u{b7}  Shift+drag to annotate  \u{b7}  R to record  \u{b7}  Click a window  \u{b7}  Ctrl+A whole screen  \u{b7}  Esc"
            };
            g.panel(&r, self.scale() * 9.0, PANEL);
            g.text(&wide(s), &rf(&r), font, Face::Ui, true, INK);
        }
        if let (true, Some(a)) = (self.typing, &self.cur) {
            // Caret after the last character.
            let last = a.text.rsplit(|&c| c == 10).next().unwrap_or(&[]);
            let (w, _) = if last.is_empty() { (0.0, 0.0) } else { g.measure(last, a.font_px(), Face::Bold) };
            let (x, bottom, line) = (a.pts[0].X + w.max(4.0), a.pts[1].Y, a.font_px());
            g.line(pt(x, bottom - line * 1.15), pt(x, bottom - line * 0.2), self.scale() * 1.5, a.color);
        }
        if self.bar_visible() && !is_empty(&intersect(&inflate(&self.bar, self.px(36)), clip)) {
            self.paint_bar(&g);
        }
    }

    unsafe fn paint_loupe(&self, clip: &RECT) {
        let (r, z, d) = (self.loupe(), self.zoom(), &self.back);
        d.fill(&r, clip, 0xFFFFFFFF);
        let half = LOUPE / 2;
        for j in 0..LOUPE {
            for i in 0..LOUPE {
                let p = POINT { x: self.mouse.x + i - half, y: self.mouse.y + j - half };
                let mut c = 0xFF101010;
                if contains(&self.shot.bounds(), p) {
                    c = self.shot.row(p.y, p.x, p.x + 1)[0];
                }
                // Tinted cross through the pixel that will be the corner of the region.
                if (i == half) != (j == half) {
                    c = (c >> 1 & 0x7F7F7F) + (ACCENT >> 1 & 0x7F7F7F);
                }
                let (x, y) = (r.left + 2 + i * z, r.top + 2 + j * z);
                d.fill(&rect(x, y, x + z, y + z), clip, c);
            }
        }
        let (x, y) = (r.left + 2 + half * z, r.top + 2 + half * z);
        d.frame(&rect(x, y, x + z, y + z), 1, clip, 0xFFFFFFFF);
    }

    unsafe fn paint_bar(&self, g: &G) {
        let s = self.scale();
        g.panel(&inflate(&self.bar, 1), s * 11.0, 0x40FFFFFF);
        g.panel(&self.bar, s * 10.0, PANEL);
        for (i, &(id, glyph, _, tool)) in BAR.iter().enumerate() {
            let r = self.cell(i);
            let f = rf(&r);
            let (cx, cy) = (f.X + f.Width / 2.0, f.Y + f.Height / 2.0);
            let group = id >> 4;
            let mut ink = INK;
            if group == 0 && tool == self.tool {
                g.panel(&r, s * 7.0, ACCENT);
            } else if self.hot == Some(i) {
                g.panel(&r, s * 7.0, 0x28FFFFFF);
            }
            if (id == UNDO && self.undo.is_empty()) || (id == REDO && self.redo.is_empty()) {
                ink = FAINT;
            }
            if glyph != 0 {
                g.text(&[glyph], &f, s * 16.0, Face::Icon, true, ink);
                continue;
            }
            let k = s * 6.0;
            let box_ = windows_sys::Win32::Graphics::GdiPlus::RectF {
                X: cx - k,
                Y: cy - k,
                Width: k * 2.0,
                Height: k * 2.0,
            };
            let (lo, hi) = (pt(cx - k, cy + k), pt(cx + k, cy - k));
            match (group, tool) {
                (2, _) => {
                    let n = (id - COLOR) as usize;
                    if n == LAST_COLOR {
                        g.disc(pt(cx, cy), s * 10.0, INK);
                        g.disc(pt(cx, cy), s * 8.4, PANEL | 0xFF000000);
                    }
                    g.disc(pt(cx, cy), s * 6.6, FAINT);
                    g.disc(pt(cx, cy), s * 6.0, COLORS[n]);
                }
                (3, _) => {
                    let n = (id - SIZE) as usize;
                    let c = if n == LAST_SIZE { ACCENT } else { INK };
                    g.disc(pt(cx, cy), s * (2.0 + n as f32 * 2.2), c);
                }
                (_, Tool::Line) => g.line(lo, hi, s * 1.6, ink),
                (_, Tool::Arrow) => {
                    g.line(lo, hi, s * 1.6, ink);
                    g.line(hi, pt(cx - k * 0.2, cy - k), s * 1.6, ink);
                    g.line(hi, pt(cx + k, cy + k * 0.2), s * 1.6, ink);
                }
                (_, Tool::Rect | Tool::Ellipse) => {
                    g.outline(&box_, tool == Tool::Ellipse, s * 1.6, ink)
                }
                (_, Tool::Block) => g.bar(&box_, ink),
                (_, Tool::Mosaic) => {
                    let c = k * 2.0 / 3.0;
                    for n in 0..9 {
                        let (x, y) = (cx - k + (n % 3) as f32 * c, cy - k + (n / 3) as f32 * c);
                        let shade = if n % 2 == 0 { ink } else { FAINT };
                        let mut q = box_;
                        (q.X, q.Y, q.Width, q.Height) = (x, y, c, c);
                        g.bar(&q, shade);
                    }
                }
                _ => {
                    g.outline(&box_, true, s * 1.4, ink);
                    g.text(&[b'1' as u16], &f, s * 9.5, Face::Bold, true, ink);
                }
            }
        }
        if let Some(i) = self.hot {
            let t = wide(BAR[i].2);
            let (c, h) = (self.cell(i), self.px(26));
            let w = g.measure(&t, s * 12.0, Face::Ui).0 as i32 + self.px(14);
            let x = ((c.left + c.right - w) / 2).min(self.bar.right - w).max(self.bar.left);
            let mut y = self.bar.bottom + self.px(6);
            if y + h > self.mon.bottom {
                y = self.bar.top - self.px(6) - h;
            }
            let r = rect(x, y, x + w, y + h);
            g.panel(&r, s * 6.0, PANEL);
            g.text(&t, &rf(&r), s * 12.0, Face::Ui, true, INK);
        }
    }

    // ---- output -------------------------------------------------------------------------

    unsafe fn flatten(&self) -> Option<Dib> {
        let (r, d) = (self.sel, Dib::new(wd(&self.sel), ht(&self.sel))?);
        BitBlt(d.dc, 0, 0, d.w, d.h, self.shot.dc, r.left, r.top, SRCCOPY);
        GdiFlush();
        for a in &self.annots {
            a.draw(&d, &self.shot, POINT { x: r.left, y: r.top }, &d.bounds());
        }
        Some(d)
    }

    unsafe fn copy(&mut self) {
        self.accept();
        if self.record {
            self.video = Some(shift(&self.sel, self.origin.x, self.origin.y));
            self.done = true;
            return;
        }
        match self.flatten() {
            Some(d) if output::copy(&d) => self.done = true,
            _ => {
                // Keep the picture on screen so nothing is lost.
                self.start_editing();
                output::toast(&wide("The clipboard is busy. Press Ctrl+C to retry."), 2500);
            }
        }
    }

    unsafe fn save(&mut self) {
        self.accept();
        self.start_editing();
        let Some(d) = self.flatten() else { return };
        MODAL = true;
        let r = output::save(self.hwnd, &d);
        MODAL = false;
        match r {
            output::Saved::Yes => self.done = true,
            output::Saved::Failed => output::toast(&wide("Could not write that file."), 2500),
            output::Saved::No => {}
        }
    }

    /// Finishes whatever is in progress so the region and annotations are final.
    unsafe fn accept(&mut self) {
        self.commit();
        if !self.editing && self.drag != Drag::Region {
            self.sel = if is_empty(&self.hover) { self.mon } else { self.hover };
        }
        self.drag = Drag::None;
    }

    unsafe fn start_editing(&mut self) {
        self.editing = true;
        self.place_bar();
        self.dirty_all();
    }

    // ---- annotations --------------------------------------------------------------------

    fn snapshot(&mut self) {
        self.undo.push(self.annots.clone());
        self.redo.clear();
    }

    unsafe fn step(&mut self, back: bool) {
        self.drag = Drag::None;
        if self.typing {
            // Undo while typing drops the unfinished text.
            self.typing = false;
            self.cur = None;
            return self.dirty_all();
        }
        self.cur = None;
        let (from, to) =
            if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        if let Some(a) = from.pop() {
            to.push(core::mem::replace(&mut self.annots, a));
            self.dirty_all();
        }
    }

    fn new_annot(&self, tool: Tool, p: PointF) -> Annot {
        let (color, size) = unsafe { (COLORS[LAST_COLOR], WIDTHS[LAST_SIZE] * self.scale()) };
        let color = if tool == Tool::Block { 0xFF000000 } else { color };
        Annot { tool, color, size, pts: vec![p, p], text: Vec::new(), img: None }
    }

    /// Stores the annotation being drawn or typed.
    unsafe fn commit(&mut self) {
        let typed = core::mem::take(&mut self.typing);
        let Some(a) = self.cur.take() else { return };
        self.dirty(&inflate(&a.bounds(), 8));
        if !typed || a.text.iter().any(|&c| c > 32) {
            self.snapshot();
            self.annots.push(Rc::new(a));
            self.dirty_bar();
        }
    }

    unsafe fn type_text(&mut self, s: &[u16]) {
        let g = G::new(self.back.dc, &self.back.bounds());
        let Some(a) = &mut self.cur else { return };
        let old = a.bounds();
        for &c in s {
            match c {
                8 => {
                    // Remove both halves of a surrogate pair.
                    if matches!(a.text.pop(), Some(0xDC00..=0xDFFF)) {
                        a.text.pop();
                    }
                }
                10 | 13 => a.text.push(10),
                9 => a.text.extend([32; 4]),
                32.. if c != 127 => a.text.push(c),
                _ => {}
            }
        }
        // Measure with a stand-in so empty text and trailing newlines still get a line.
        let mut t = a.text.clone();
        t.push(b'|' as u16);
        let (w, h) = g.measure(&t, a.font_px(), Face::Bold);
        a.pts[1] = pt(a.pts[0].X + w, a.pts[0].Y + h);
        let new = a.bounds();
        self.dirty(&inflate(&old, 8));
        self.dirty(&inflate(&new, 8));
    }

    unsafe fn start_text(&mut self, p: PointF) {
        self.cur = Some(self.new_annot(Tool::Text, p));
        self.typing = true;
        self.type_text(&[]);
    }

    unsafe fn paste(&mut self) {
        match output::paste() {
            output::Paste::Text(t) => {
                if !self.typing {
                    self.start_text(self.paste_point());
                }
                self.type_text(&t);
            }
            output::Paste::Image(img, w, h) => {
                self.commit();
                let p = self.paste_point();
                let mut a = self.new_annot(Tool::Image, p);
                a.pts[1] = pt(p.X + w, p.Y + h);
                a.img = Some(Rc::new(img));
                self.cur = Some(a);
                self.commit();
                self.tool = Tool::Select;
            }
            output::Paste::Nothing => {}
        }
        self.dirty_all();
    }

    fn paste_point(&self) -> PointF {
        let p = if contains(&self.sel, self.mouse) {
            self.mouse
        } else {
            POINT { x: self.sel.left + 8, y: self.sel.top + 8 }
        };
        pt(p.x as f32, p.y as f32)
    }

    /// Region edges that can be grabbed at `p`. Drawing tools keep the whole inside for drawing.
    fn edges_at(&self, p: POINT) -> u8 {
        if self.tool != Tool::Select && contains(&self.sel, p) {
            return 0;
        }
        hit_edges(&self.sel, p, self.px(6))
    }

    fn annot_at(&self, p: POINT) -> Option<usize> {
        self.annots.iter().rposition(|a| contains(&a.bounds(), p))
    }

    // ---- input --------------------------------------------------------------------------

    /// Updates what is under the pointer.
    unsafe fn track(&mut self) {
        if self.editing {
            let hot = (0..BAR.len())
                .find(|&i| self.bar_visible() && contains(&self.cell(i), self.mouse));
            if hot != self.hot {
                self.hot = hot;
                self.dirty_bar();
            }
            return;
        }
        let p = POINT { x: self.mouse.x + self.origin.x, y: self.mouse.y + self.origin.y };
        self.use_monitor(&rect(p.x - self.origin.x, p.y - self.origin.y, p.x - self.origin.x + 1, p.y - self.origin.y + 1));
        self.hover = self.windows.iter().find(|r| contains(r, self.mouse)).copied().unwrap_or(self.mon);
    }

    unsafe fn button(&mut self, i: usize) {
        let (id, _, _, tool) = BAR[i];
        match id {
            0..=10 => {
                self.commit();
                self.tool = tool;
            }
            COLOR..=0x25 => self.restyle((id - COLOR) as usize, LAST_SIZE),
            SIZE..=0x32 => self.restyle(LAST_COLOR, (id - SIZE) as usize),
            UNDO => self.step(true),
            REDO => self.step(false),
            SAVE => self.save(),
            COPY => self.copy(),
            _ => self.done = true,
        }
        self.dirty_bar();
    }

    /// Changes the current style, including text that is still being typed.
    unsafe fn restyle(&mut self, color: usize, size: usize) {
        (LAST_COLOR, LAST_SIZE) = (color, size);
        if self.typing {
            let new = self.new_annot(Tool::Text, pt(0.0, 0.0));
            self.dirty_all();
            if let Some(a) = &mut self.cur {
                (a.color, a.size) = (new.color, new.size);
            }
            self.type_text(&[]);
        }
        self.dirty_bar();
    }

    unsafe fn down(&mut self) {
        SetCapture(self.hwnd);
        let p = self.mouse;
        self.anchor = p;
        self.before = self.sel;
        if !self.editing {
            self.dirty(&self.hint());
            self.dirty_region();
            self.hinted = false;
            self.sel = span(p, p);
            self.drag = Drag::Region;
            return;
        }
        if contains(&self.bar, p) {
            if let Some(i) = self.hot {
                self.drag = Drag::Button(i);
            }
            return;
        }
        self.commit();
        let edges = self.edges_at(p);
        let inside = contains(&self.sel, p);
        if edges != 0 {
            self.drag = Drag::Resize(edges);
            self.dirty_all();
        } else if self.tool == Tool::Select {
            if let (true, Some(i)) = (inside, self.annot_at(p)) {
                self.drag = Drag::MoveAnnot(i, false);
            } else if inside {
                self.drag = Drag::MoveRegion;
                self.dirty_all();
            }
        } else if inside {
            let at = pt(p.x as f32, p.y as f32);
            match self.tool {
                Tool::Text => {
                    let half = self.new_annot(Tool::Text, at).font_px() * 0.65;
                    self.start_text(pt(at.X, at.Y - half));
                }
                Tool::Number => {
                    let n = self.annots.iter().filter(|a| a.tool == Tool::Number).count() + 1;
                    let mut a = self.new_annot(Tool::Number, at);
                    let mut b = [0u16; 12];
                    let len = wsprintfW(b.as_mut_ptr(), w!("%d"), n as i32);
                    a.text.extend(&b[..len as usize]);
                    self.cur = Some(a);
                    self.commit();
                }
                t => {
                    let mut a = self.new_annot(t, at);
                    a.pts.truncate(1);
                    self.cur = Some(a);
                    self.drag = Drag::Draw;
                    self.dirty(&self.cur.as_ref().unwrap_unchecked().bounds());
                }
            }
        }
    }

    unsafe fn moved(&mut self, p: POINT) {
        let b = self.shot.bounds();
        let p = POINT { x: p.x.max(0).min(b.right - 1), y: p.y.max(0).min(b.bottom - 1) };
        if p.x == self.mouse.x && p.y == self.mouse.y {
            return;
        }
        let shift_key = GetKeyState(VK_SHIFT as i32) < 0;
        let (dx, dy) = (p.x - self.anchor.x, p.y - self.anchor.y);
        let loupe = self.loupe_visible();
        if loupe {
            self.dirty(&self.loupe());
        }
        let was_hint = contains(&self.hint(), self.mouse);
        let step = (p.x - self.mouse.x, p.y - self.mouse.y);
        self.mouse = p;
        match self.drag {
            Drag::None => {
                let (old, mon) = (self.hover, self.mon);
                self.track();
                let same = |a: &RECT, b: &RECT| {
                    a.left == b.left && a.top == b.top && a.right == b.right && a.bottom == b.bottom
                };
                if !self.editing && !(same(&old, &self.hover) && same(&mon, &self.mon)) {
                    self.dirty_all();
                }
                if self.hinted && was_hint != contains(&self.hint(), p) {
                    self.dirty(&self.hint());
                }
            }
            Drag::Region => {
                self.dirty_region();
                self.sel = span(self.anchor, p);
                self.dirty_region();
            }
            Drag::MoveRegion => {
                self.dirty_region();
                self.sel = clamp_move(&self.before, dx, dy, &b);
                self.dirty_region();
            }
            Drag::Resize(e) => {
                self.dirty_region();
                self.sel = resize(&self.before, e, dx, dy, &b);
                self.dirty_region();
            }
            Drag::Draw => {
                if let Some(a) = &mut self.cur {
                    let old = a.bounds();
                    let end = pt(p.x as f32, p.y as f32);
                    let free = matches!(a.tool, Tool::Pen | Tool::Marker);
                    if shift_key {
                        let end = constrain(a.tool, a.pts[0], end);
                        a.pts.truncate(1);
                        a.pts.push(end);
                    } else if free {
                        a.pts.push(end);
                    } else {
                        a.pts.truncate(1);
                        a.pts.push(end);
                    }
                    let new = a.bounds();
                    self.dirty(&old);
                    self.dirty(&new);
                }
            }
            Drag::MoveAnnot(i, started) => {
                if !started {
                    // Only a real move becomes an undo step.
                    self.snapshot();
                    self.drag = Drag::MoveAnnot(i, true);
                }
                if let Some(a) = self.annots.get_mut(i) {
                    let new = Rc::new(a.moved(step.0 as f32, step.1 as f32));
                    let old = core::mem::replace(a, new);
                    let nb = a.bounds();
                    self.dirty(&old.bounds());
                    self.dirty(&nb);
                }
            }
            Drag::Button(_) => self.track(),
        }
        if loupe {
            self.dirty(&self.loupe());
        }
        self.cursor();
    }

    unsafe fn up(&mut self) {
        let drag = core::mem::replace(&mut self.drag, Drag::None);
        ReleaseCapture();
        match drag {
            Drag::Region => {
                let small = self.px(4);
                if wd(&self.sel) <= small && ht(&self.sel) <= small {
                    // A click picks the window under the pointer.
                    self.sel = if is_empty(&self.hover) { self.mon } else { self.hover };
                }
                self.editing = true;
                if self.annotate || !self.record && GetKeyState(VK_SHIFT as i32) < 0 {
                    self.start_editing();
                } else {
                    self.copy();
                }
            }
            Drag::MoveRegion | Drag::Resize(_) => self.start_editing(),
            Drag::Draw => {
                // Ignore stray clicks with shape tools; the pen still leaves a dot.
                let keep = self.cur.as_ref().is_some_and(|a| {
                    a.pts.len() > 1 || matches!(a.tool, Tool::Pen | Tool::Marker)
                });
                if !keep {
                    self.cur = None;
                }
                self.commit();
            }
            Drag::MoveAnnot(..) => self.dirty_bar(),
            Drag::Button(i) if self.hot == Some(i) => self.button(i),
            _ => {}
        }
        self.track();
        self.cursor();
    }

    unsafe fn cursor(&self) {
        let edges = match self.drag {
            Drag::Resize(e) => e,
            Drag::None if self.editing && !contains(&self.bar, self.mouse) => {
                self.edges_at(self.mouse)
            }
            _ => 0,
        };
        let id: PCWSTR = if !self.editing {
            IDC_CROSS
        } else if edges != 0 {
            match edges {
                1 | 4 => IDC_SIZEWE,
                2 | 8 => IDC_SIZENS,
                3 | 12 => IDC_SIZENWSE,
                _ => IDC_SIZENESW,
            }
        } else if self.hot.is_some() {
            IDC_HAND
        } else if contains(&self.bar, self.mouse) || !contains(&self.sel, self.mouse) {
            IDC_ARROW
        } else {
            match self.tool {
                Tool::Select => IDC_SIZEALL,
                Tool::Text => IDC_IBEAM,
                _ => IDC_CROSS,
            }
        };
        SetCursor(LoadCursorW(null_mut(), id));
    }

    unsafe fn key(&mut self, vk: u32) {
        // AltGr reports Ctrl+Alt and is used to type letters such as ą or €.
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0 && GetKeyState(VK_MENU as i32) >= 0;
        let shift_key = GetKeyState(VK_SHIFT as i32) < 0;
        let vk16 = vk as u16;
        if ctrl {
            match vk as u8 {
                b'C' => self.copy(),
                b'S' if !self.record => self.save(),
                b'Z' if self.editing => self.step(!shift_key),
                b'Y' if self.editing => self.step(false),
                b'V' if self.editing => self.paste(),
                b'A' if !self.typing => {
                    self.commit();
                    self.drag = Drag::None;
                    self.sel = self.mon;
                    if self.editing || self.annotate {
                        self.start_editing();
                    } else {
                        self.editing = true;
                        self.copy();
                    }
                }
                _ => {}
            }
            if vk16 < VK_LEFT || vk16 > VK_DOWN {
                return;
            }
        }
        if self.typing {
            if vk16 == VK_ESCAPE {
                self.commit();
            }
            return;
        }
        match vk16 {
            VK_ESCAPE if matches!(self.drag, Drag::Draw) => {
                self.cur = None;
                self.drag = Drag::None;
                self.dirty_all();
            }
            VK_ESCAPE => self.done = true,
            VK_RETURN => self.copy(),
            VK_DELETE | VK_BACK if self.editing && self.drag == Drag::None => {
                if let Some(i) = self.annot_at(self.mouse) {
                    self.snapshot();
                    self.annots.remove(i);
                    self.dirty_all();
                }
            }
            VK_LEFT | VK_UP | VK_RIGHT | VK_DOWN => {
                let n = if ctrl { 10 } else { 1 };
                let (dx, dy) = match vk16 {
                    VK_LEFT => (-n, 0),
                    VK_UP => (0, -n),
                    VK_RIGHT => (n, 0),
                    _ => (0, n),
                };
                if !self.editing {
                    let mut p: POINT = zeroed();
                    GetCursorPos(&mut p);
                    SetCursorPos(p.x + dx, p.y + dy);
                } else if self.drag == Drag::None {
                    let b = self.shot.bounds();
                    self.sel = if shift_key {
                        resize(&self.sel, 12, dx, dy, &b)
                    } else {
                        clamp_move(&self.sel, dx, dy, &b)
                    };
                    self.start_editing();
                }
            }
            VK_R if !self.editing => {
                self.record = !self.record;
                self.annotate = false;
                self.dirty_all();
            }
            VK_OEM_4 => self.restyle(LAST_COLOR, LAST_SIZE.saturating_sub(1)),
            VK_OEM_6 => self.restyle(LAST_COLOR, (LAST_SIZE + 1).min(2)),
            _ if self.editing && self.drag == Drag::None => {
                if let Some(i) = TOOL_KEYS.iter().position(|&k| k as u32 == vk) {
                    self.button(i);
                } else if (b'1' as u32..=b'6' as u32).contains(&vk) {
                    self.restyle((vk - b'1' as u32) as usize, LAST_SIZE);
                }
            }
            _ => {}
        }
    }
}

const LOUPE: i32 = 17;

/// Half brightness, four pixels per instruction once vectorised.
fn dim(dst: &mut [u32], src: &[u32]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = s >> 1 & 0x7F7F7F;
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(o) = OPEN.as_mut().filter(|o| o.hwnd == h) else {
        return DefWindowProcW(h, m, wp, lp);
    };
    let at = POINT { x: lp as i16 as i32, y: (lp >> 16) as i16 as i32 };
    match m {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(h, &mut ps);
            let r = intersect(&ps.rcPaint, &o.shot.bounds());
            if !is_empty(&r) {
                o.paint(&r);
                BitBlt(dc, r.left, r.top, wd(&r), ht(&r), o.back.dc, r.left, r.top, SRCCOPY);
            }
            EndPaint(h, &ps);
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_SETCURSOR => {
            o.cursor();
            return 1;
        }
        // The save dialog runs its own loop; ignore input until it closes.
        WM_CLOSE if MODAL => return 0,
        _ if MODAL => return DefWindowProcW(h, m, wp, lp),
        WM_MOUSEMOVE => o.moved(at),
        WM_LBUTTONDOWN => {
            o.moved(at);
            o.down();
        }
        WM_LBUTTONUP => {
            o.moved(at);
            o.up();
        }
        WM_RBUTTONUP if !o.editing => o.done = true,
        WM_MOUSEWHEEL if o.editing => {
            let up = (wp >> 16) as i16 > 0;
            let n = if up { (LAST_SIZE + 1).min(2) } else { LAST_SIZE.saturating_sub(1) };
            o.restyle(LAST_COLOR, n);
        }
        WM_KEYDOWN => o.key(wp as u32),
        WM_CHAR if o.typing => o.type_text(&[wp as u16]),
        // Focus moved elsewhere before a region was chosen.
        WM_ACTIVATE if wp & 0xFFFF == 0 && !o.editing => o.done = true,
        // Alt+F4, or the screen layout changed under the frozen picture.
        WM_CLOSE | WM_DISPLAYCHANGE => o.done = true,
        // Something took the mouse away mid-drag: finish as if the button had been released.
        WM_CAPTURECHANGED if o.editing && o.drag != Drag::None => o.up(),
        _ => return DefWindowProcW(h, m, wp, lp),
    }
    if o.done {
        close();
    }
    0
}
