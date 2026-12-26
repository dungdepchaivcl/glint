//! Headless checks: plain geometry plus drawing into memory bitmaps. No window, no clipboard.
use super::*;
use crate::settings::{allowed, KEYS};
use windows_sys::Win32::Graphics::GdiPlus::*;

const SIZES: [f32; 5] = [2.5, 5.0, 10.0, 15.0, 30.0]; // WIDTHS at 100 % up to 300 % scaling
const GREY: u32 = 0x808080;
const HERE: POINT = POINT { x: 0, y: 0 };

fn p(x: i32, y: i32) -> POINT {
    POINT { x, y }
}
fn t(r: &RECT) -> (i32, i32, i32, i32) {
    (r.left, r.top, r.right, r.bottom)
}
fn within(a: &RECT, b: &RECT) -> bool {
    t(&intersect(a, b)) == t(a)
}
fn rnd(s: &mut u32) -> i32 {
    *s ^= *s << 13;
    *s ^= *s >> 17;
    *s ^= *s << 5;
    (*s >> 1) as i32
}
unsafe fn canvas(w: i32, h: i32, f: impl Fn(i32, i32) -> u32) -> Dib {
    let d = Dib::new(w, h).unwrap();
    for y in 0..h {
        for (x, q) in d.row(y, 0, w).iter_mut().enumerate() {
            *q = f(x as i32, y);
        }
    }
    d
}
fn noise(x: i32, y: i32) -> u32 {
    let mut s = (x * 7919 + y * 104729 + 1) as u32;
    rnd(&mut s);
    rnd(&mut s) as u32 & 0xFFFFFF
}
unsafe fn px(d: &Dib, x: i32, y: i32) -> u32 {
    d.row(y, x, x + 1)[0] & 0xFFFFFF
}
fn annot(tool: Tool, size: f32, pts: &[(i32, i32)]) -> Annot {
    let pts = pts.iter().map(|q| pt(q.0 as f32, q.1 as f32)).collect();
    let color = if tool == Tool::Block { 0xFF000000 } else { 0xFFFF3B30 };
    Annot { tool, color, size, pts, text: Vec::new(), img: None }
}
/// Text box measured the way `type_text` does it.
unsafe fn text(size: f32, s: &str) -> Annot {
    let mut a = annot(Tool::Text, size, &[(0, 0), (0, 0)]);
    a.text = wide(s);
    let d = Dib::new(1, 1).unwrap();
    let mut m = a.text.clone();
    m.push(b'|' as u16);
    let (w, h) = G::new(d.dc, &d.bounds()).measure(&m, a.font_px(), Face::Bold);
    a.pts[1] = pt(w, h);
    a
}
/// Every tool in the shapes that stress its bounds.
unsafe fn samples(size: f32) -> Vec<Annot> {
    let ends: [&[(i32, i32)]; 9] = [
        &[(0, 0), (120, 0)],
        &[(0, 0), (0, -120)],
        &[(0, 0), (90, 90)],
        &[(0, 0), (-120, 7)],
        &[(0, 0), (7, 120)],
        &[(0, 0), (3, -2)],
        &[(0, 0), (1, 0)],
        &[(0, 0), (0, 0)],
        &[(0, 0), (-60, 40)],
    ];
    let mut v = Vec::new();
    for e in ends {
        use Tool::*;
        for tool in [Line, Arrow, Rect, Ellipse, Block, Mosaic] {
            v.push(annot(tool, size, e));
        }
    }
    for tool in [Tool::Pen, Tool::Marker] {
        v.push(annot(tool, size, &[(5, 5)]));
        // A flick that stops dead, a hairpin, and a zig-zag.
        v.push(annot(tool, size, &[(0, 0), (300, 0), (301, 0), (301, 1)]));
        v.push(annot(tool, size, &[(0, 0), (250, 0), (250, 1), (0, 1)]));
        v.push(annot(tool, size, &[(0, 0), (20, 200), (40, 0), (60, 200), (61, 200), (80, 0)]));
        let mut s = 99;
        for _ in 0..12 {
            let mut one = || (rnd(&mut s) % 300 - 150, rnd(&mut s) % 300 - 150);
            let q: Vec<_> = (0..8).map(|_| one()).collect();
            v.push(annot(tool, size, &q));
        }
    }
    for s in ["1", "42", "888"] {
        let mut a = annot(Tool::Number, size, &[(0, 0), (0, 0)]);
        a.text = wide(s);
        v.push(a);
    }
    v.extend([text(size, "jWgfy Ấỹ"), text(size, "f\nÂWj\n")]);
    v
}

#[test]
fn span_includes_both_corner_pixels() {
    for (a, b) in [((3, 4), (9, 7)), ((9, 7), (3, 4)), ((3, 7), (9, 4)), ((9, 4), (3, 7))] {
        assert_eq!(t(&span(p(a.0, a.1), p(b.0, b.1))), (3, 4, 10, 8));
    }
    assert_eq!(t(&span(p(5, 5), p(5, 5))), (5, 5, 6, 6));
}

#[test]
fn intersect_of_disjoint_rects_is_empty() {
    let a = rect(0, 0, 10, 10);
    for b in [rect(10, 0, 20, 10), rect(0, 10, 10, 20), rect(-9, -9, 0, 0), rect(50, 50, 60, 60)] {
        assert!(is_empty(&intersect(&a, &b)) && is_empty(&intersect(&b, &a)));
    }
    assert_eq!(t(&intersect(&a, &rect(9, 9, 20, 20))), (9, 9, 10, 10));
}

#[test]
fn resize_crosses_over_and_stays_inside() {
    let lim = rect(0, 0, 100, 80);
    let r = rect(10, 20, 40, 50);
    for (edges, dx, dy, want) in [
        (1, -4, 99, (6, 20, 40, 50)),     // only the grabbed edge moves
        (12, 5, 6, (10, 20, 45, 56)),
        (1, 45, 0, (40, 20, 55, 50)),     // left edge pulled past the right one
        (8, 0, -40, (10, 10, 40, 20)),    // bottom edge pulled past the top one
        (4, -30, 0, (10, 20, 11, 50)),    // edges meet: one pixel stays
        (3, -500, -500, (0, 0, 40, 50)),
        (12, 500, 500, (10, 20, 100, 80)),
    ] {
        assert_eq!(t(&resize(&r, edges, dx, dy, &lim)), want, "edges {edges} by {dx},{dy}");
    }
    // Every rectangle in a tiny desktop, every handle, far beyond every border.
    let lim = rect(0, 0, 5, 5);
    for n in 0..5 * 5 * 5 * 5 {
        let r = rect(n % 5, n / 5 % 5, n / 25 % 5 + 1, n / 125 + 1);
        if is_empty(&r) {
            continue;
        }
        for edges in [1, 2, 4, 8, 3, 6, 9, 12] {
            for d in 0..17 * 17 {
                let (dx, dy) = (d % 17 - 8, d / 17 - 8);
                let o = resize(&r, edges, dx, dy, &lim);
                assert!(
                    !is_empty(&o) && within(&o, &lim),
                    "{:?} edges {edges} by {dx},{dy} -> {:?}", t(&r), t(&o)
                );
            }
        }
    }
}

#[test]
fn clamp_move_stops_at_every_border() {
    let (lim, r) = (rect(-50, -20, 100, 80), rect(10, 20, 40, 50));
    for (dx, dy, want) in [
        (5, -6, (15, 14, 45, 44)),
        (-999, 0, (-50, 20, -20, 50)),
        (999, 0, (70, 20, 100, 50)),
        (0, -999, (10, -20, 40, 10)),
        (0, 999, (10, 50, 40, 80)),
        (999, -999, (70, -20, 100, 10)),
    ] {
        assert_eq!(t(&clamp_move(&r, dx, dy, &lim)), want);
    }
    assert_eq!(t(&clamp_move(&lim, 7, -7, &lim)), t(&lim));
}

#[test]
fn hit_edges_on_tiny_and_normal_rects() {
    let one = rect(100, 100, 101, 101);
    assert_eq!(hit_edges(&one, p(100, 100), 6), 12); // right and bottom win
    assert_eq!(hit_edges(&one, p(94, 94), 6), 3);
    assert_eq!(hit_edges(&one, p(93, 100), 6), 0);
    let big = rect(100, 100, 200, 180);
    for (x, y, want) in [
        (100, 140, 1),
        (150, 100, 2),
        (200, 140, 4),
        (150, 180, 8),
        (100, 100, 3),
        (199, 100, 6),
        (100, 179, 9),
        (150, 140, 0),
    ] {
        assert_eq!(hit_edges(&big, p(x, y), 6), want, "{x},{y}");
    }
    for r in [one, rect(100, 100, 104, 160), big] {
        let o = inflate(&r, 8);
        for y in o.top..o.bottom {
            for x in o.left..o.right {
                let e = hit_edges(&r, p(x, y), 6);
                assert!(e & 5 != 5 && e & 10 != 10, "opposite edges at {x},{y}");
                // The whole band around the region is a handle.
                let band = contains(&inflate(&r, 6), p(x, y)) && !contains(&r, p(x, y));
                assert!(e != 0 || !band, "dead spot at {x},{y}");
            }
        }
    }
}

#[test]
fn constrain_in_all_quadrants() {
    let c = |tool, x: i32, y: i32| {
        let q = constrain(tool, pt(50.0, 60.0), pt(50.0 + x as f32, 60.0 + y as f32));
        (q.X as i32 - 50, q.Y as i32 - 60)
    };
    for (sx, sy) in [(1, 1), (1, -1), (-1, 1), (-1, -1)] {
        for tool in [Tool::Rect, Tool::Ellipse, Tool::Block, Tool::Mosaic] {
            assert_eq!(c(tool, 30 * sx, 4 * sy), (30 * sx, 30 * sy)); // square
        }
        for tool in [Tool::Line, Tool::Arrow, Tool::Pen, Tool::Marker] {
            assert_eq!(c(tool, 30 * sx, 4 * sy), (30 * sx, 0));
            assert_eq!(c(tool, 4 * sx, 30 * sy), (0, 30 * sy));
            assert_eq!(c(tool, 30 * sx, 20 * sy), (30 * sx, 30 * sy)); // 45 degrees
        }
    }
}

/// Repaint regions and `draw`'s own clip both rely on `bounds`. As `draw` clips to it, ink that
/// would leave the bounds shows up as ink on their outermost pixels, which must stay clean.
#[test]
fn bounds_contain_every_drawn_pixel() {
    unsafe {
        let _gdip = GdiPlus::start();
        let shot = canvas(900, 900, |_, _| 0xFFFFFF);
        let mut bad = Vec::new();
        for size in SIZES {
            for a in samples(size) {
                for at in [0.0, 400.0] {
                    let a = a.moved(at, at); // around the origin, so also negative coordinates
                    let b = a.bounds();
                    let o = inflate(&b, 5);
                    let d = canvas(wd(&o), ht(&o), |_, _| GREY);
                    a.draw(&d, &shot, p(o.left, o.top), &d.bounds());
                    let mut ink = rect(i32::MAX, i32::MAX, i32::MIN, i32::MIN);
                    for y in 0..d.h {
                        for x in 0..d.w {
                            if px(&d, x, y) != GREY {
                                let q = p(x + o.left, y + o.top);
                                ink.left = ink.left.min(q.x);
                                ink.top = ink.top.min(q.y);
                                ink.right = ink.right.max(q.x + 1);
                                ink.bottom = ink.bottom.max(q.y + 1);
                            }
                        }
                    }
                    // Flat shapes may draw nothing, mosaic shows nothing outside the capture.
                    let (q, n) = (&a.pts, a.pts.len());
                    let flat = n == 2 && (q[0].X == q[1].X || q[0].Y == q[1].Y);
                    let blank_ok = flat || a.tool == Tool::Mosaic;
                    if if is_empty(&ink) { !blank_ok } else { !within(&ink, &inflate(&b, -1)) } {
                        let q: Vec<_> = q.iter().map(|q| (q.X as i32, q.Y as i32)).collect();
                        let (ink, b) = (t(&ink), t(&b));
                        bad.push(format!("{:?} size {size} {q:?}: ink {ink:?} bounds {b:?}", a.tool));
                    }
                }
            }
        }
        assert!(bad.is_empty(), "{} clipped:\n{}", bad.len(), bad.join("\n"));
    }
}

/// A partial repaint, and the exported picture, must match the picture drawn in one go.
#[test]
fn drawing_in_pieces_equals_drawing_whole() {
    unsafe {
        let _gdip = GdiPlus::start();
        let shot = canvas(420, 420, noise);
        for size in [2.5, 10.0] {
            for a in samples(size) {
                let a = a.moved(200.0, 190.0);
                let (whole, tiles) = (canvas(420, 420, noise), canvas(420, 420, noise));
                a.draw(&whole, &shot, HERE, &whole.bounds());
                for y in (0..420).step_by(61) {
                    for x in (0..420).step_by(97) {
                        let clip = intersect(&rect(x, y, x + 97, y + 61), &tiles.bounds());
                        a.draw(&tiles, &shot, HERE, &clip);
                    }
                }
                let sel = rect(153, 141, 290, 260);
                let out = canvas(wd(&sel), ht(&sel), |x, y| noise(x + sel.left, y + sel.top));
                a.draw(&out, &shot, p(sel.left, sel.top), &out.bounds());
                for y in 0..420 {
                    for x in 0..420 {
                        let want = px(&whole, x, y);
                        assert_eq!(px(&tiles, x, y), want, "{:?} {size} tile at {x},{y}", a.tool);
                        if contains(&sel, p(x, y)) {
                            let got = px(&out, x - sel.left, y - sel.top);
                            assert_eq!(got, want, "{:?} {size} export at {x},{y}", a.tool);
                        }
                    }
                }
            }
        }
    }
}

/// Black-out and mosaic hide exactly the dragged pixels, both corners included, also when the
/// drag leaves the capture (`row` asserts its range in test builds).
#[test]
fn redaction_covers_the_dragged_pixels() {
    unsafe {
        let _gdip = GdiPlus::start();
        let shot = canvas(120, 90, |_, _| 0x204060);
        for size in SIZES {
            for (a, b) in [
                ((20, 10), (77, 50)),
                ((77, 50), (20, 10)),
                ((-30, -30), (500, 500)),
                ((119, 89), (100, 89)),
            ] {
                for (tool, want) in [(Tool::Block, 0), (Tool::Mosaic, 0x204060)] {
                    let d = canvas(120, 90, |_, _| 0xFFFFFF);
                    annot(tool, size, &[a, b]).draw(&d, &shot, HERE, &d.bounds());
                    let hidden = span(p(a.0, a.1), p(b.0, b.1));
                    for y in 0..90 {
                        for x in 0..120 {
                            let want = if contains(&hidden, p(x, y)) { want } else { 0xFFFFFF };
                            assert_eq!(px(&d, x, y), want, "{tool:?} {a:?}-{b:?} at {x},{y}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn shortcuts_never_swallow_typing() {
    let vk = |k: u16| k as u32;
    let typing = (b'A'..=b'Z').chain(b'0'..=b'9').map(u32::from);
    for k in typing.chain([VK_SPACE, VK_RETURN, VK_TAB, VK_OEM_1].map(vk)) {
        assert!(!allowed(k, 0) && !allowed(k, MOD_SHIFT), "{k:#x}");
        for m in [MOD_CONTROL, MOD_ALT, MOD_WIN, MOD_CONTROL | MOD_SHIFT] {
            assert!(allowed(k, m), "{k:#x} with {m}");
        }
    }
    for k in [VK_SNAPSHOT, VK_F1, VK_F12, VK_F24, VK_PAUSE, VK_SCROLL] {
        assert!(allowed(vk(k), 0) && allowed(vk(k), MOD_SHIFT));
    }
    for k in unsafe { KEYS } {
        assert!(allowed(k & 255, k >> 8), "default {k:#x}");
    }
}

#[test]
fn toolbar_matches_shortcuts() {
    for (i, &key) in TOOL_KEYS.iter().enumerate() {
        let (id, _, tip, tool) = BAR[i];
        assert_eq!((id as usize, tool as usize), (i, i), "{tip}");
        assert!(tip.ends_with(&format!("  {}", key as char)), "{tip} is on {}", key as char);
    }
    let group = |g: u8| BAR.iter().filter(move |b| b.0 >> 4 == g).enumerate();
    let counts = (group(0).count(), group(2).count(), group(3).count());
    assert_eq!(counts, (TOOL_KEYS.len(), COLORS.len(), WIDTHS.len()));
    for (i, b) in group(2) {
        assert!(b.0 == COLOR + i as u8 && b.2.ends_with(&format!("  {}", i + 1)), "{}", b.2);
    }
}

#[test]
fn encoded_files_have_the_right_format_and_pixels() {
    unsafe {
        let _gdip = GdiPlus::start();
        let d = canvas(37, 23, noise); // odd width: rows need padding
        for (ext, magic, exact) in [
            ("png", &b"\x89PNG"[..], true),
            ("BMP", b"BM", true),
            ("jpg", b"\xFF\xD8\xFF", false),
            ("jpeg", b"\xFF\xD8\xFF", false),
        ] {
            let file = std::env::temp_dir().join(format!("glint-test-{}.{ext}", std::process::id()));
            let mut path = wide(file.to_str().unwrap());
            path.push(0);
            assert!(encode(&d, &path, &path));
            let bytes = std::fs::read(&file).unwrap();
            assert!(bytes.starts_with(magic), "{ext}");
            let (mut b, mut w, mut h) = (null_mut(), 0, 0);
            assert_eq!(GdipCreateBitmapFromFile(path.as_ptr(), &mut b), 0);
            GdipGetImageWidth(b as _, &mut w);
            GdipGetImageHeight(b as _, &mut h);
            assert_eq!((w, h), (37, 23));
            for y in 0..h as i32 {
                for x in 0..w as i32 {
                    let mut c = 0;
                    GdipBitmapGetPixel(b, x, y, &mut c);
                    assert_eq!(c >> 24, 255, "{ext} is see-through");
                    assert!(!exact || c & 0xFFFFFF == px(&d, x, y), "{ext} at {x},{y}");
                }
            }
            GdipDisposeImage(b as _);
            std::fs::remove_file(&file).unwrap();
        }
        let bad = wide("Z:\\no such folder\\a.png\0");
        assert!(!encode(&d, &bad, &bad));
    }
}

#[test]
fn task_definition_survives_ampersands() {
    let esc = |t: &str| String::from_utf16(&crate::startup::escape(&wide(t))).unwrap();
    assert_eq!(esc(r"PC\Tom & Jo"), r"PC\Tom &amp; Jo");
    assert_eq!(esc(r"D:\a&&b\glint.exe"), r"D:\a&amp;&amp;b\glint.exe");
    assert_eq!(esc("Dũng"), "Dũng");
}

#[test]
fn video_regions_are_even_and_stay_on_screen() {
    let lim = rect(-1920, 0, 1920, 1200);
    let mut s = 77;
    for _ in 0..20_000 {
        let a = p(rnd(&mut s) % 3840 - 1920, rnd(&mut s) % 1200);
        let b = p(rnd(&mut s) % 3840 - 1920, rnd(&mut s) % 1200);
        let (r, f) = (span(a, b), crate::record::fit(&span(a, b), &lim));
        assert!(within(&f, &lim) && wd(&f) % 2 == 0 && ht(&f) % 2 == 0, "{:?}", t(&f));
        for (had, has) in [(wd(&r), wd(&f)), (ht(&r), ht(&f))] {
            assert!(has >= 48 && (had < 48 || had - has <= 1), "{had} became {has}");
        }
    }
}

/// Against the textbook BT.709 formula, for widths with and without a remainder.
#[test]
fn nv12_matches_the_standard() {
    for (w, h) in [(8, 2), (48, 48), (50, 6), (62, 4)] {
        unsafe {
            // Even blocks of one colour, so averaging them changes nothing.
            let d = canvas(w, h, |x, y| noise(x / 2, y / 2));
            let mut out = vec![0u8; (w * h * 3 / 2) as usize];
            crate::record::nv12(d.bits, w as usize, h as usize, out.as_mut_ptr());
            for y in 0..h {
                for x in 0..w {
                    let c = px(&d, x, y);
                    let [r, g, b] = [c >> 16, c >> 8, c].map(|v| (v & 255) as f64 / 255.0);
                    let l = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                    let uv = ((h + y / 2) * w + x / 2 * 2) as usize;
                    for (at, want) in [
                        ((y * w + x) as usize, 16.0 + 219.0 * l),
                        (uv, 128.0 + 224.0 * (b - l) / 1.8556),
                        (uv + 1, 128.0 + 224.0 * (r - l) / 1.5748),
                    ] {
                        let got = out[at] as f64;
                        assert!((got - want).abs() <= 1.0, "{w}x{h} at {x},{y}: {got}, not {want}");
                    }
                }
            }
        }
    }
}

#[test]
fn sound_stays_in_place_and_jitter_is_ignored() {
    let place = crate::record::place;
    assert_eq!(place(48_000, 48_000 + 480, 480), (0, 0)); // 10 ms late
    assert_eq!(place(48_000, 48_000 - 480, 480), (0, 0)); // 10 ms early
    assert_eq!(place(48_000, 96_000, 480), (48_000, 0)); // after a second of quiet
    assert_eq!(place(0, -9_600, 480), (0, 480)); // from before the recording
    assert_eq!(place(48_000, 45_000, 9_600), (0, 3_000)); // the rest continues where we are
}
