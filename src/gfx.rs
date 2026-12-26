//! Pixel buffers, a thin GDI+ wrapper, and the annotation model.
use crate::zeroed;
use alloc::{rc::Rc, vec::Vec};
use core::ptr::{null, null_mut};
use windows_sys::{
    w,
    Win32::{
        Foundation::*,
        Graphics::{Gdi::*, GdiPlus::*},
    },
};

pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}
pub fn wd(r: &RECT) -> i32 {
    r.right - r.left
}
pub fn ht(r: &RECT) -> i32 {
    r.bottom - r.top
}
pub fn is_empty(r: &RECT) -> bool {
    r.right <= r.left || r.bottom <= r.top
}
pub fn inflate(r: &RECT, d: i32) -> RECT {
    rect(r.left - d, r.top - d, r.right + d, r.bottom + d)
}
pub fn shift(r: &RECT, dx: i32, dy: i32) -> RECT {
    rect(r.left + dx, r.top + dy, r.right + dx, r.bottom + dy)
}
pub fn intersect(a: &RECT, b: &RECT) -> RECT {
    rect(a.left.max(b.left), a.top.max(b.top), a.right.min(b.right), a.bottom.min(b.bottom))
}
pub fn contains(r: &RECT, p: POINT) -> bool {
    p.x >= r.left && p.x < r.right && p.y >= r.top && p.y < r.bottom
}
/// Both corner pixels are part of the result, so what sits under the cursor is always captured.
pub fn span(a: POINT, b: POINT) -> RECT {
    rect(a.x.min(b.x), a.y.min(b.y), a.x.max(b.x) + 1, a.y.max(b.y) + 1)
}

/// 32-bit top-down bitmap with a memory DC and direct pixel access.
pub struct Dib {
    pub dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u32,
    pub w: i32,
    pub h: i32,
}

impl Dib {
    pub unsafe fn new(w: i32, h: i32) -> Option<Dib> {
        let mut bi: BITMAPINFO = zeroed();
        bi.bmiHeader.biSize = 40;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let mut bits = null_mut();
        let dc = CreateCompatibleDC(null_mut());
        let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        Some(Dib { dc, bmp, old, bits: bits as _, w, h })
    }

    /// Copies a rectangle of the live desktop.
    pub unsafe fn grab(r: &RECT) -> Option<Dib> {
        let d = Dib::new(wd(r), ht(r))?;
        d.copy_screen(r).then_some(d)
    }
    /// Fills the bitmap with the screen contents at the top-left of `r`.
    pub unsafe fn copy_screen(&self, r: &RECT) -> bool {
        let screen = GetDC(null_mut());
        let ok = BitBlt(self.dc, 0, 0, self.w, self.h, screen, r.left, r.top, SRCCOPY);
        ReleaseDC(null_mut(), screen);
        ok != 0
    }

    pub fn bounds(&self) -> RECT {
        rect(0, 0, self.w, self.h)
    }

    /// Pixels `[x0, x1)` of row `y`. The caller keeps them in bounds.
    pub unsafe fn row<'a>(&self, y: i32, x0: i32, x1: i32) -> &'a mut [u32] {
        debug_assert!(y >= 0 && y < self.h && x0 >= 0 && x1 <= self.w);
        let p = self.bits.offset(y as isize * self.w as isize + x0 as isize);
        core::slice::from_raw_parts_mut(p, (x1 - x0).max(0) as usize)
    }

    pub unsafe fn fill(&self, r: &RECT, clip: &RECT, color: u32) {
        let r = intersect(r, clip);
        for y in r.top..r.bottom {
            self.row(y, r.left, r.right).fill(color);
        }
    }

    pub unsafe fn frame(&self, r: &RECT, t: i32, clip: &RECT, color: u32) {
        let o = inflate(r, t);
        self.fill(&rect(o.left, o.top, o.right, r.top), clip, color);
        self.fill(&rect(o.left, r.bottom, o.right, o.bottom), clip, color);
        self.fill(&rect(o.left, r.top, r.left, r.bottom), clip, color);
        self.fill(&rect(r.right, r.top, o.right, r.bottom), clip, color);
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

pub fn pt(x: f32, y: f32) -> PointF {
    PointF { X: x, Y: y }
}

pub fn sqrt(v: f32) -> f32 {
    use core::arch::x86_64::*;
    // SAFETY: SSE is part of the x86-64 baseline.
    unsafe { _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(v))) }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Face {
    Ui,
    Bold,
    Icon,
}

/// GDI+ drawing context.
pub struct G(*mut GpGraphics);

impl G {
    pub unsafe fn new(dc: HDC, clip: &RECT) -> G {
        let mut g = null_mut();
        GdipCreateFromHDC(dc, &mut g);
        GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
        GdipSetTextRenderingHint(g, TextRenderingHintAntiAliasGridFit);
        let g = G(g);
        g.clip(clip);
        g
    }
    pub unsafe fn clip(&self, r: &RECT) {
        GdipSetClipRectI(self.0, r.left, r.top, wd(r).max(0), ht(r).max(0), CombineModeReplace);
    }
    pub unsafe fn translate(&self, dx: i32, dy: i32) {
        GdipTranslateWorldTransform(self.0, dx as f32, dy as f32, MatrixOrderPrepend);
    }
    unsafe fn with_pen(&self, color: u32, w: f32, f: impl FnOnce(*mut GpPen)) {
        let mut p = null_mut();
        GdipCreatePen1(color, w, UnitPixel, &mut p);
        GdipSetPenLineCap197819(p, LineCapRound, LineCapRound, DashCapRound);
        GdipSetPenLineJoin(p, LineJoinRound);
        f(p);
        GdipDeletePen(p);
    }
    unsafe fn with_brush(&self, color: u32, f: impl FnOnce(*mut GpBrush)) {
        let mut b = null_mut();
        GdipCreateSolidFill(color, &mut b);
        f(b as _);
        GdipDeleteBrush(b as _);
    }
    pub unsafe fn line(&self, a: PointF, b: PointF, w: f32, color: u32) {
        self.with_pen(color, w, |p| {
            GdipDrawLine(self.0, p, a.X, a.Y, b.X, b.Y);
        });
    }
    pub unsafe fn curve(&self, pts: &[PointF], w: f32, color: u32) {
        if let [a] = pts {
            // A click without movement leaves a dot.
            return self.disc(*a, w / 2.0, color);
        }
        self.with_pen(color, w, |p| {
            GdipDrawCurve(self.0, p, pts.as_ptr(), pts.len() as i32);
        });
    }
    pub unsafe fn outline(&self, r: &RectF, ellipse: bool, w: f32, color: u32) {
        let f = if ellipse { GdipDrawEllipse } else { GdipDrawRectangle };
        self.with_pen(color, w, |p| {
            f(self.0, p, r.X, r.Y, r.Width, r.Height);
        });
    }
    pub unsafe fn disc(&self, c: PointF, rad: f32, color: u32) {
        self.with_brush(color, |b| {
            GdipFillEllipse(self.0, b, c.X - rad, c.Y - rad, rad * 2.0, rad * 2.0);
        });
    }
    pub unsafe fn bar(&self, r: &RectF, color: u32) {
        self.with_brush(color, |b| {
            GdipFillRectangle(self.0, b, r.X, r.Y, r.Width, r.Height);
        });
    }
    pub unsafe fn poly(&self, pts: &[PointF], color: u32) {
        self.with_brush(color, |b| {
            GdipFillPolygon(self.0, b, pts.as_ptr(), pts.len() as i32, FillModeAlternate);
        });
    }
    pub unsafe fn panel(&self, r: &RECT, rad: f32, color: u32) {
        let (x, y, w, h, d) =
            (r.left as f32, r.top as f32, wd(r) as f32 - 1.0, ht(r) as f32 - 1.0, rad * 2.0);
        let mut p = null_mut();
        GdipCreatePath(FillModeAlternate, &mut p);
        for (ax, ay, a) in
            [(x, y, 180.0), (x + w - d, y, 270.0), (x + w - d, y + h - d, 0.0), (x, y + h - d, 90.0)]
        {
            GdipAddPathArc(p, ax, ay, d, d, a, 90.0);
        }
        GdipClosePathFigure(p);
        self.with_brush(color, |b| {
            GdipFillPath(self.0, b, p);
        });
        GdipDeletePath(p);
    }

    /// Runs `f` with a font and string format ready for DrawString/MeasureString.
    unsafe fn with_font(
        &self,
        px: f32,
        face: Face,
        center: bool,
        f: impl FnOnce(*mut GpFont, *mut GpStringFormat),
    ) {
        let mut fam = null_mut();
        if face == Face::Icon {
            if GdipCreateFontFamilyFromName(w!("Segoe Fluent Icons"), null_mut(), &mut fam) != 0 {
                GdipCreateFontFamilyFromName(w!("Segoe MDL2 Assets"), null_mut(), &mut fam);
            }
        } else {
            GdipCreateFontFamilyFromName(w!("Segoe UI"), null_mut(), &mut fam);
        }
        let (mut font, mut sf) = (null_mut(), null_mut());
        GdipCreateFont(fam, px, (face == Face::Bold) as i32, UnitPixel, &mut font);
        // NoClip | NoWrap | MeasureTrailingSpaces
        GdipCreateStringFormat(0x5800, 0, &mut sf);
        if center {
            GdipSetStringFormatAlign(sf, StringAlignmentCenter);
            GdipSetStringFormatLineAlign(sf, StringAlignmentCenter);
        }
        f(font, sf);
        GdipDeleteStringFormat(sf);
        GdipDeleteFont(font);
        GdipDeleteFontFamily(fam);
    }
    pub unsafe fn text(&self, s: &[u16], r: &RectF, px: f32, face: Face, center: bool, color: u32) {
        self.with_font(px, face, center, |font, sf| {
            self.with_brush(color, |b| {
                GdipDrawString(self.0, s.as_ptr(), s.len() as i32, font, r, sf, b);
            })
        });
    }
    pub unsafe fn measure(&self, s: &[u16], px: f32, face: Face) -> (f32, f32) {
        let mut out: RectF = zeroed();
        self.with_font(px, face, false, |font, sf| {
            let r = RectF { X: 0.0, Y: 0.0, Width: 1e5, Height: 1e5 };
            let (len, n) = (s.len() as i32, null_mut());
            GdipMeasureString(self.0, s.as_ptr(), len, font, &r, sf, &mut out, n, n);
        });
        (out.Width, out.Height)
    }
}

impl Drop for G {
    fn drop(&mut self) {
        unsafe {
            GdipDeleteGraphics(self.0);
            GdiFlush();
        }
    }
}

pub fn rf(r: &RECT) -> RectF {
    RectF { X: r.left as f32, Y: r.top as f32, Width: wd(r) as f32, Height: ht(r) as f32 }
}

/// Picture pasted from the clipboard.
pub struct Img(*mut GpBitmap);

impl Img {
    pub unsafe fn from_hbitmap(h: HBITMAP) -> Option<(Img, f32, f32)> {
        let mut b = null_mut();
        if GdipCreateBitmapFromHBITMAP(h, null_mut(), &mut b) != 0 {
            return None;
        }
        let (mut w, mut h) = (0, 0);
        GdipGetImageWidth(b as _, &mut w);
        GdipGetImageHeight(b as _, &mut h);
        Some((Img(b), w as f32, h as f32))
    }
}
impl Drop for Img {
    fn drop(&mut self) {
        unsafe {
            GdipDisposeImage(self.0 as _);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(u8)]
pub enum Tool {
    Select,
    Pen,
    Marker,
    Line,
    Arrow,
    Rect,
    Ellipse,
    Block,
    Mosaic,
    Text,
    Number,
    Image,
}

/// One annotation, in capture coordinates. Immutable once committed, so undo just swaps lists.
#[derive(Clone)]
pub struct Annot {
    pub tool: Tool,
    pub color: u32,
    pub size: f32,
    pub pts: Vec<PointF>,
    pub text: Vec<u16>,
    pub img: Option<Rc<Img>>,
}

impl Annot {
    fn ends(&self) -> (PointF, PointF) {
        (self.pts[0], self.pts[self.pts.len() - 1])
    }
    fn number_radius(&self) -> f32 {
        self.size * 1.6 + 8.0
    }
    pub fn font_px(&self) -> f32 {
        self.size * 3.0 + 10.0
    }

    /// Normalised rectangle between the first and last point.
    fn area(&self) -> RectF {
        let (a, b) = self.ends();
        let (x, y) = (a.X.min(b.X), a.Y.min(b.Y));
        RectF { X: x, Y: y, Width: a.X.max(b.X) - x, Height: a.Y.max(b.Y) - y }
    }

    /// Every pixel the annotation can touch.
    pub fn bounds(&self) -> RECT {
        let (mut l, mut t, mut r, mut b) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        let last = self.pts.len() - 1;
        for (i, p) in self.pts.iter().enumerate() {
            // GDI+ smooths strokes with Bezier handles at a sixth of the neighbour distance. The
            // handles enclose the curve, which can bulge well past the points themselves.
            let (q, n) = (self.pts[i.saturating_sub(1)], self.pts[(i + 1).min(last)]);
            let curved = matches!(self.tool, Tool::Pen | Tool::Marker) as u8 as f32 / 6.0;
            let (hx, hy) = ((n.X - q.X).abs() * curved, (n.Y - q.Y).abs() * curved);
            l = l.min(p.X - hx);
            t = t.min(p.Y - hy);
            r = r.max(p.X + hx);
            b = b.max(p.Y + hy);
        }
        let pad = match self.tool {
            Tool::Number => self.number_radius(),
            Tool::Arrow => self.size * 3.0 + 6.0,
            Tool::Marker => self.size * 2.0,
            _ => self.size,
        } + 2.0;
        rect((l - pad) as i32, (t - pad) as i32, (r + pad) as i32 + 1, (b + pad) as i32 + 1)
    }

    /// Draws onto `d`, whose top-left pixel is capture coordinate `org`.
    pub unsafe fn draw(&self, d: &Dib, shot: &Dib, org: POINT, clip: &RECT) {
        let clip = intersect(clip, &shift(&self.bounds(), -org.x, -org.y));
        if is_empty(&clip) {
            return;
        }
        let area = self.area();
        // Whole pixels, both corners included. Antialiased edges would let the content show through.
        let (r, b) = (area.X + area.Width, area.Y + area.Height);
        let cover = rect(area.X as i32, area.Y as i32, r as i32 + 1, b as i32 + 1);
        match self.tool {
            Tool::Block => return d.fill(&shift(&cover, -org.x, -org.y), &clip, self.color),
            Tool::Mosaic => return mosaic(d, shot, org, &clip, &cover, self.size as i32 * 2 + 6),
            _ => {}
        }
        let g = G::new(d.dc, &clip);
        g.translate(-org.x, -org.y);
        let (a, b) = self.ends();
        let (w, c) = (self.size, self.color);
        match self.tool {
            Tool::Pen => g.curve(&self.pts, w, c),
            Tool::Marker => g.curve(&self.pts, w * 4.0, c & 0xFFFFFF | 0x66000000),
            Tool::Line => g.line(a, b, w, c),
            Tool::Arrow => {
                let (dx, dy) = (b.X - a.X, b.Y - a.Y);
                let len = sqrt(dx * dx + dy * dy).max(1.0);
                let (ux, uy) = (dx / len, dy / len);
                let head = (w * 3.2 + 6.0).min(len);
                let neck = pt(b.X - ux * head, b.Y - uy * head);
                let half = head * 0.55;
                g.line(a, pt(neck.X + ux, neck.Y + uy), w, c);
                let left = pt(neck.X - uy * half, neck.Y + ux * half);
                let right = pt(neck.X + uy * half, neck.Y - ux * half);
                g.poly(&[b, left, right], c);
            }
            Tool::Rect | Tool::Ellipse => g.outline(&area, self.tool == Tool::Ellipse, w, c),
            Tool::Text => {
                GdipSetTextRenderingHint(g.0, TextRenderingHintAntiAlias);
                g.text(&self.text, &area, self.font_px(), Face::Bold, false, c);
            }
            Tool::Number => {
                let r = self.number_radius();
                g.disc(a, r, c);
                let box_ = RectF { X: a.X - r, Y: a.Y - r, Width: r * 2.0, Height: r * 2.0 };
                g.text(&self.text, &box_, r * 1.15, Face::Bold, true, contrast(c));
            }
            Tool::Image => {
                if let Some(i) = &self.img {
                    GdipDrawImageRect(g.0, i.0 as _, area.X, area.Y, area.Width, area.Height);
                }
            }
            Tool::Select | Tool::Block | Tool::Mosaic => {}
        }
    }

    pub fn moved(&self, dx: f32, dy: f32) -> Annot {
        let mut a = self.clone();
        for p in &mut a.pts {
            p.X += dx;
            p.Y += dy;
        }
        a
    }
}

/// Black or white, whichever reads better on `c`.
pub fn contrast(c: u32) -> u32 {
    let (r, g, b) = (c >> 16 & 255, c >> 8 & 255, c & 255);
    if r * 3 + g * 6 + b > 1500 { 0xFF1C1C1E } else { 0xFFFFFFFF }
}

/// Averages `cell`-sized blocks. Reads only the untouched capture, so the result does not depend
/// on which part of the window is being repainted.
unsafe fn mosaic(d: &Dib, shot: &Dib, org: POINT, clip: &RECT, a: &RECT, cell: i32) {
    let mut y = a.top;
    while y < a.bottom {
        let mut x = a.left;
        while x < a.right {
            let block = intersect(&rect(x, y, x + cell, y + cell), a);
            let dst = intersect(&shift(&block, -org.x, -org.y), clip);
            let src = intersect(&block, &shot.bounds());
            if !is_empty(&dst) && !is_empty(&src) {
                let (mut r, mut g, mut b, n) = (0, 0, 0, (wd(&src) * ht(&src)) as u32);
                for sy in src.top..src.bottom {
                    for &p in shot.row(sy, src.left, src.right).iter() {
                        r += p >> 16 & 255;
                        g += p >> 8 & 255;
                        b += p & 255;
                    }
                }
                d.fill(&dst, clip, 0xFF000000 | (r / n) << 16 | (g / n) << 8 | b / n);
            }
            x += cell;
        }
        y += cell;
    }
}

/// Starts GDI+ for the lifetime of the value.
pub struct GdiPlus(usize);
impl GdiPlus {
    pub unsafe fn start() -> GdiPlus {
        let mut token = 0;
        let mut input: GdiplusStartupInput = zeroed();
        input.GdiplusVersion = 1;
        GdiplusStartup(&mut token, &input, null_mut());
        GdiPlus(token)
    }
}
impl Drop for GdiPlus {
    fn drop(&mut self) {
        unsafe { GdiplusShutdown(self.0) }
    }
}

/// Writes `to` in the format given by the extension of `path`; PNG when it is unknown.
pub unsafe fn encode(d: &Dib, path: &[u16], to: &[u16]) -> bool {
    let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    let mut ext = [0u8; 4];
    for (e, &c) in ext.iter_mut().zip(&path[len.saturating_sub(4)..len]) {
        *e = (c as u8).to_ascii_lowercase();
    }
    // The built-in encoders differ only in the first field.
    let kind = match &ext {
        b".jpg" | b"jpeg" => 1,
        b".bmp" => 0,
        b".gif" => 2,
        b".tif" | b"tiff" => 5,
        _ => 6,
    };
    let clsid = windows_sys::core::GUID {
        data1: 0x557CF400 + kind,
        data2: 0x1A04,
        data3: 0x11D3,
        data4: [0x9A, 0x73, 0, 0, 0xF8, 0x1E, 0xF3, 0x2E],
    };
    let mut quality = 92u32;
    let mut ep: EncoderParameters = zeroed();
    ep.Count = 1;
    ep.Parameter[0].Guid = EncoderQuality;
    ep.Parameter[0].NumberOfValues = 1;
    ep.Parameter[0].Type = EncoderParameterValueTypeLong as u32;
    ep.Parameter[0].Value = &mut quality as *mut u32 as _;

    let mut bmp = null_mut();
    if GdipCreateBitmapFromScan0(d.w, d.h, d.w * 4, PixelFormat32bppRGB, d.bits as _, &mut bmp) != 0 {
        return false;
    }
    let params = if kind == 1 { &ep as *const _ } else { null() };
    let ok = GdipSaveImageToFile(bmp as _, to.as_ptr(), &clsid, params) == 0;
    GdipDisposeImage(bmp as _);
    ok
}
const PixelFormat32bppRGB: i32 = 0x22009;
