//! Black-box end-to-end test for glint.exe. Usage: `glint-e2e [path\to\glint.exe]`
//!
//! Exit code: 0 all passed, 1 something failed, 2 timed out, 3 refused to start.
//! Drives Glint with window messages only; the real mouse and keyboard are never touched.
//! The clipboard, the registry and the foreground window are put back on every way out.
use std::{
    os::windows::io::AsRawHandle,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    process::{exit, Child, Command},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering::SeqCst},
        mpsc, Mutex, OnceLock,
    },
    thread::{sleep, spawn, JoinHandle},
    time::{Duration, Instant},
};
use windows_sys::{
    core::{GUID, PCWSTR},
    w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Media::Audio::*,
        System::{
            DataExchange::*, JobObjects::*, LibraryLoader::GetModuleHandleW, Memory::*,
            ProcessStatus::*, Registry::*, Threading::*,
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
};

type R<T> = Result<T, String>;
const MAIN: PCWSTR = w!("GlintMain");
const OVERLAY: PCWSTR = w!("GlintOverlay");
const BUBBLE: PCWSTR = w!("GlintToast");
const RECORDER: PCWSTR = w!("GlintRecord");
const WM_ACTION: u32 = WM_APP + 2;
const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;
/// Prefix of failures caused by the desktop rather than by Glint; such checks are repeated.
const ENV: &str = "environment: ";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn wait(limit: u64, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    loop {
        if f() {
            return true;
        }
        if t.elapsed() > ms(limit) {
            return false;
        }
        sleep(ms(5));
    }
}

fn last_input() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: 8, dwTime: 0 };
    unsafe { GetLastInputInfo(&mut l) };
    l.dwTime
}

// ---- ground truth ---------------------------------------------------------------------------

/// Colour of the test pattern. The two lowest bits differ between all 8 neighbours. Most pixels are
/// dark so opening the dimmed overlay again and again does not make the whole screen flash.
fn truth(x: i32, y: i32) -> u32 {
    let mut h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
    h = (h ^ h >> 15).wrapping_mul(0x2C1B_3C6D);
    h = (h ^ h >> 12).wrapping_mul(0x297A_2D39);
    h ^= h >> 15;
    let c = if h >> 28 == 0 { h & 0xFF_FFFF } else { h & 0x3F_3F3F };
    c & !3 | x as u32 & 1 | (y as u32 & 1) << 1
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Area {
    /// Both corner pixels belong to the region.
    fn span(a: (i32, i32), b: (i32, i32)) -> Area {
        let (x, y) = (a.0.min(b.0), a.1.min(b.1));
        Area { x, y, w: (a.0 - b.0).abs() + 1, h: (a.1 - b.1).abs() + 1 }
    }
    fn grow(self, d: i32) -> Area {
        Area { x: self.x - d, y: self.y - d, w: self.w + 2 * d, h: self.h + 2 * d }
    }
    fn holds(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(PartialEq)]
struct Shot {
    w: i32,
    h: i32,
    px: Vec<u32>,
}

impl Shot {
    fn at(&self, x: i32, y: i32) -> u32 {
        self.px[(y * self.w + x) as usize]
    }
    /// Virtual-desktop positions that differ from the pattern when the image shows `a`.
    fn diffs(&self, a: Area) -> Vec<(i32, i32)> {
        let mut v = Vec::new();
        for y in 0..self.h {
            for x in 0..self.w {
                if self.at(x, y) != truth(a.x + x, a.y + y) {
                    v.push((a.x + x, a.y + y));
                }
            }
        }
        v
    }
    fn must_be(&self, a: Area) -> R<()> {
        if (self.w, self.h) != (a.w, a.h) {
            return Err(format!("size is {}x{}, expected {}x{}", self.w, self.h, a.w, a.h));
        }
        let d = self.diffs(a);
        match d.first() {
            None => Ok(()),
            Some(&(x, y)) => Err(format!(
                "{} of {} pixels differ from the screen, first at {x},{y}: {:06X} instead of {:06X}",
                d.len(),
                self.px.len(),
                self.at(x - a.x, y - a.y),
                truth(x, y)
            )),
        }
    }
}

fn bi32(w: i32, h: i32) -> BITMAPINFO {
    let mut b: BITMAPINFO = unsafe { std::mem::zeroed() };
    b.bmiHeader.biSize = 40;
    b.bmiHeader.biWidth = w;
    b.bmiHeader.biHeight = -h;
    b.bmiHeader.biPlanes = 1;
    b.bmiHeader.biBitCount = 32;
    b
}

unsafe fn bitmap_pixels(dc: HDC, bmp: HBITMAP, w: i32, h: i32) -> R<Shot> {
    let mut px = vec![0u32; (w * h) as usize];
    if GetDIBits(dc, bmp, 0, h as u32, px.as_mut_ptr() as _, &mut bi32(w, h), DIB_RGB_COLORS) != h {
        return Err("GetDIBits failed".into());
    }
    px.iter_mut().for_each(|p| *p &= 0xFF_FFFF);
    Ok(Shot { w, h, px })
}

/// This program's own view of the screen, to tell Glint's faults from a disturbed desktop.
unsafe fn grab(a: Area) -> R<Shot> {
    let screen = GetDC(null_mut());
    let dc = CreateCompatibleDC(screen);
    let bmp = CreateCompatibleBitmap(screen, a.w, a.h);
    let old = SelectObject(dc, bmp);
    BitBlt(dc, 0, 0, a.w, a.h, screen, a.x, a.y, SRCCOPY);
    SelectObject(dc, old);
    let r = bitmap_pixels(dc, bmp, a.w, a.h);
    DeleteObject(bmp);
    DeleteDC(dc);
    ReleaseDC(null_mut(), screen);
    r
}

// ---- windows of this program ------------------------------------------------------------------

static PATTERN: OnceLock<(i32, i32, Vec<u32>)> = OnceLock::new();
/// Plain black instead of the pattern, for the checks with many quick cycles.
static DARK: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn pattern_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(h, &mut ps);
            if DARK.load(SeqCst) {
                FillRect(dc, &ps.rcPaint, GetStockObject(BLACK_BRUSH));
            } else if let Some((w, h, px)) = PATTERN.get() {
                let (bi, bits) = (bi32(*w, *h), px.as_ptr() as _);
                SetDIBitsToDevice(dc, 0, 0, *w as u32, *h as u32, 0, 0, 0, *h as u32, bits, &bi, DIB_RGB_COLORS);
            }
            EndPaint(h, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

/// Pattern window over the whole desktop, and an ordinary window that plays the user's active app.
fn start_windows(v: Area) -> (HWND, HWND) {
    let _ = PATTERN.set((v.w, v.h, (0..v.h).flat_map(|y| (0..v.w).map(move |x| truth(v.x + x, v.y + y))).collect()));
    let (tx, rx) = mpsc::channel();
    spawn(move || unsafe {
        let inst = GetModuleHandleW(null());
        let mut c: WNDCLASSW = std::mem::zeroed();
        c.hInstance = inst;
        c.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        c.lpfnWndProc = Some(pattern_proc);
        c.lpszClassName = w!("GlintE2ePattern");
        RegisterClassW(&c);
        c.lpfnWndProc = Some(DefWindowProcW);
        c.lpszClassName = w!("GlintE2eActive");
        c.hbrBackground = GetStockObject(BLACK_BRUSH);
        RegisterClassW(&c);
        let nul = null_mut();
        let ex = WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let pat = CreateWindowExW(ex, w!("GlintE2ePattern"), w!("Glint test pattern"), WS_POPUP, v.x, v.y, v.w, v.h, nul, nul, inst, null());
        let act = CreateWindowExW(
            WS_EX_TOOLWINDOW, w!("GlintE2eActive"), w!("Glint test"), WS_OVERLAPPEDWINDOW,
            v.x + 151, v.y + 133, 641, 423, nul, nul, inst, null(),
        );
        ShowWindow(pat, SW_SHOWNOACTIVATE);
        ShowWindow(act, SW_SHOWNOACTIVATE);
        let _ = tx.send((pat as isize, act as isize));
        let mut m: MSG = std::mem::zeroed();
        while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    });
    let (p, a) = rx.recv().expect("window thread");
    (p as _, a as _)
}

// ---- clipboard ----------------------------------------------------------------------------------

struct Clip;
impl Clip {
    fn open(owner: HWND) -> R<Clip> {
        if wait(2000, || unsafe { OpenClipboard(owner) } != 0) {
            Ok(Clip)
        } else {
            Err(format!("{ENV}the clipboard stayed locked by another program for 2 s"))
        }
    }
    unsafe fn bytes(&self, format: u32) -> R<Vec<u8>> {
        let h = GetClipboardData(format);
        if h.is_null() {
            return Err(format!("clipboard format {format} is missing"));
        }
        let p = GlobalLock(h) as *const u8;
        if p.is_null() {
            return Err(format!("clipboard format {format} cannot be locked"));
        }
        let v = std::slice::from_raw_parts(p, GlobalSize(h)).to_vec();
        GlobalUnlock(h);
        Ok(v)
    }
}
impl Drop for Clip {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

fn parse_dib(b: &[u8]) -> R<Shot> {
    let u = |o: usize| b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap()));
    let (head, w, h, bpp, comp, used) = (u(0) as usize, u(4) as i32, u(8) as i32, u(12) >> 16, u(16), u(32));
    if head < 40 || w <= 0 || h == 0 || !matches!(bpp, 24 | 32) || !matches!(comp, 0 | 3) {
        return Err(format!("unexpected DIB: header {head}, {w}x{h}, {bpp} bpp, compression {comp}"));
    }
    if comp == 3 && (u(40), u(44), u(48)) != (0xFF_0000, 0xFF00, 0xFF) {
        return Err("unexpected DIB colour masks".into());
    }
    let start = head + if head == 40 && comp == 3 { 12 } else { 0 } + used as usize * 4;
    let (n, rows) = (bpp as usize / 8, h.unsigned_abs() as usize);
    let stride = (w as usize * n + 3) & !3;
    if b.len() < start + stride * rows {
        return Err(format!("DIB has {} bytes, needs {}", b.len(), start + stride * rows));
    }
    let mut px = Vec::with_capacity(w as usize * rows);
    for y in 0..rows {
        let row = start + stride * if h > 0 { rows - 1 - y } else { y };
        px.extend(b[row..row + w as usize * n].chunks(n).map(|p| u32::from_le_bytes([p[0], p[1], p[2], 0])));
    }
    Ok(Shot { w, h: rows as i32, px })
}

fn clip_image(format: u32) -> R<Shot> {
    unsafe {
        let c = Clip::open(null_mut())?;
        if format != CF_BITMAP {
            return parse_dib(&c.bytes(format)?);
        }
        let h = GetClipboardData(CF_BITMAP);
        let mut b: BITMAP = std::mem::zeroed();
        if h.is_null() || GetObjectW(h, size_of::<BITMAP>() as i32, &mut b as *mut _ as _) == 0 {
            return Err("CF_BITMAP is missing".into());
        }
        let dc = GetDC(null_mut());
        let r = bitmap_pixels(dc, h, b.bmWidth, b.bmHeight);
        ReleaseDC(null_mut(), dc);
        r
    }
}

fn clip_seq() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// Keeps the clipboard open on another thread until told to stop or `limit` ms have passed.
fn hold_clipboard(limit: u64) -> R<(mpsc::Sender<()>, JoinHandle<()>)> {
    let ((ready, is_ready), (stop, stopped)) = (mpsc::channel(), mpsc::channel());
    let t = spawn(move || {
        let c = Clip::open(null_mut());
        let _ = ready.send(c.as_ref().map(|_| ()).map_err(|e| e.clone()));
        let _ = stopped.recv_timeout(ms(limit));
        drop(c);
    });
    is_ready.recv().unwrap()?;
    Ok((stop, t))
}

// ---- things to put back -----------------------------------------------------------------------

const REG_KEY: PCWSTR = w!("Software\\Glint");
/// Glint's own defaults, so nothing changes for the user even if this program is killed.
const REG_VALUES: [(PCWSTR, u32); 4] =
    [(w!("Region"), 0x2C), (w!("Annotate"), 0x42C), (w!("Screen"), 0x22C), (w!("Window"), 0x62C)];

struct Undo {
    clip: Vec<(u32, Vec<u8>)>,
    values: Vec<usize>,
    new_key: bool,
    foreground: isize,
    /// Holds every process this program starts, and nothing else.
    job: isize,
    windows: Option<(isize, isize)>,
}
static UNDO: Mutex<Option<Undo>> = Mutex::new(None);
static CHILD_PID: AtomicU32 = AtomicU32::new(0);

unsafe fn save_state() -> R<Undo> {
    // Everything people commonly copy. Images may come as CF_DIB, CF_DIBV5 or both.
    let known = [
        CF_UNICODETEXT, CF_HDROP, CF_DIB, CF_DIBV5,
        RegisterClipboardFormatW(w!("HTML Format")),
        RegisterClipboardFormatW(w!("Rich Text Format")),
        RegisterClipboardFormatW(w!("PNG")),
        RegisterClipboardFormatW(w!("Preferred DropEffect")),
    ];
    let c = Clip::open(null_mut())?;
    let (mut clip, mut f) = (Vec::new(), 0);
    loop {
        f = EnumClipboardFormats(f);
        if f == 0 {
            break;
        }
        if known.contains(&f) {
            clip.push((f, c.bytes(f)?));
        }
    }
    drop(c);

    let mut key = null_mut();
    let new_key = RegOpenKeyExW(HKEY_CURRENT_USER, REG_KEY, 0, KEY_READ, &mut key) != 0;
    RegCloseKey(key);
    let mut values = Vec::new();
    for (i, (name, v)) in REG_VALUES.iter().enumerate() {
        if RegGetValueW(HKEY_CURRENT_USER, REG_KEY, *name, RRF_RT_REG_DWORD, null_mut(), null_mut(), null_mut()) != 0 {
            RegSetKeyValueW(HKEY_CURRENT_USER, REG_KEY, *name, REG_DWORD, v as *const u32 as _, 4);
            values.push(i);
        }
    }

    let job = CreateJobObjectW(null(), null());
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let n = size_of_val(&info) as u32;
    SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as _, n);
    Ok(Undo { clip, values, new_key, foreground: GetForegroundWindow() as _, job: job as _, windows: None })
}

/// Runs once, no matter how the test ends.
fn cleanup() {
    let Some(u) = UNDO.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    unsafe {
        // Ask first, so the tray icon is removed properly.
        let ours = || {
            let (h, mut pid) = (FindWindowW(MAIN, null()), 0);
            GetWindowThreadProcessId(h, &mut pid);
            (pid != 0 && pid == CHILD_PID.load(SeqCst)).then_some(h)
        };
        if let Some(h) = ours() {
            PostMessageW(h, WM_CLOSE, 0, 0);
            wait(1000, || ours().is_none());
        }
        TerminateJobObject(u.job as _, 1);
        let mut owner = null_mut();
        if let Some((pat, act)) = u.windows {
            if GetForegroundWindow() as isize == act {
                SetForegroundWindow(u.foreground as _);
            }
            ShowWindow(pat as _, SW_HIDE);
            ShowWindow(act as _, SW_HIDE);
            owner = act as _;
        }
        let restored = Clip::open(owner).map(|_c| {
            EmptyClipboard();
            u.clip.iter().all(|(f, b)| {
                let m = GlobalAlloc(GMEM_MOVEABLE, b.len().max(1));
                let p = GlobalLock(m) as *mut u8;
                if p.is_null() {
                    return false;
                }
                p.copy_from_nonoverlapping(b.as_ptr(), b.len());
                GlobalUnlock(m);
                !SetClipboardData(*f, m).is_null()
            })
        });
        if restored != Ok(true) {
            println!("WARNING: the clipboard could not be restored completely");
        }
        for &i in &u.values {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, REG_KEY, REG_VALUES[i].0);
        }
        if u.new_key {
            RegDeleteKeyW(HKEY_CURRENT_USER, REG_KEY);
        }
    }
}

// ---- driving Glint ------------------------------------------------------------------------------

// ---- video ------------------------------------------------------------------------------------

struct Video {
    w: i32,
    h: i32,
    secs: f64,
    pictures: usize,
    /// Brightness of every pixel in the first and the last picture. Only for sizes divisible by 16.
    first: Vec<u8>,
    last: Vec<u8>,
    /// When the picture turned black.
    dark: Option<f64>,
    /// Level of the test tone in steps of 5 ms, 1.0 being as loud as it was played.
    tone: Vec<f64>,
}

const TONE: f64 = 700.0; // of 32767, hardly audible
const TONE_SECS: f64 = 0.5;

type Obj = *mut *const [usize; 48];
macro_rules! com {
    ($o:expr, $i:expr, ($($t:ty),*) $(, $a:expr)*) => {{
        let f: unsafe extern "system" fn(Obj $(, $t)*) -> i32 = std::mem::transmute((**$o)[$i]);
        f($o $(, $a)*)
    }};
}

/// Decodes one stream with the decoders that come with Windows: `f` gets time and bytes. Returns the
/// frame size of a video.
unsafe fn read(path: &std::path::Path, stream: u32, kind: u128, sub: u128, mut f: impl FnMut(f64, &[u8])) -> R<(usize, usize)> {
    const SUBTYPE: GUID = GUID::from_u128(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
    const MAJOR: GUID = GUID::from_u128(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
    const FRAME_SIZE: GUID = GUID::from_u128(0x1652c33d_d6b2_4012_b834_72030849a37d);
    #[link(name = "mfplat")]
    extern "system" {
        fn MFStartup(version: u32, flags: u32) -> i32;
        fn MFCreateMediaType(out: *mut Obj) -> i32;
    }
    #[link(name = "mfreadwrite")]
    extern "system" {
        fn MFCreateSourceReaderFromURL(url: PCWSTR, opts: Obj, out: *mut Obj) -> i32;
    }
    let ok = |r: i32, what: &str| if r < 0 { Err(format!("video: {what} failed with {r:#x}")) } else { Ok(()) };
    let format = |v: u128| GUID::from_u128(v << 96 | 0x0010_8000_00aa00389b71);
    let url: Vec<u16> = path.to_str().unwrap().encode_utf16().chain([0]).collect();
    let (mut reader, mut want, mut native) = (null_mut(), null_mut(), null_mut());
    ok(MFStartup(0x20070, 1), "MFStartup")?;
    ok(MFCreateSourceReaderFromURL(url.as_ptr(), null_mut(), &mut reader), "opening")?;
    com!(reader, 4, (u32, i32), 0xFFFF_FFFE, 0); // no stream but this one
    ok(com!(reader, 4, (u32, i32), stream, 1), "choosing the stream")?;
    ok(com!(reader, 5, (u32, u32, *mut Obj), stream, 0, &mut native), "GetNativeMediaType")?;
    let mut size = 0u64;
    com!(native, 8, (*const GUID, *mut u64), &FRAME_SIZE, &mut size);
    ok(MFCreateMediaType(&mut want), "MFCreateMediaType")?;
    com!(want, 24, (*const GUID, *const GUID), &MAJOR, &format(kind));
    com!(want, 24, (*const GUID, *const GUID), &SUBTYPE, &format(sub));
    ok(com!(reader, 7, (u32, *mut u32, Obj), stream, null_mut(), want), "choosing the format")?;
    loop {
        let (mut flags, mut at, mut sample): (u32, i64, Obj) = (0, 0, null_mut());
        let r = com!(reader, 9, (u32, u32, *mut u32, *mut u32, *mut i64, *mut Obj), stream, 0, null_mut(), &mut flags, &mut at, &mut sample);
        ok(r, "ReadSample")?;
        if !sample.is_null() {
            let (mut buf, mut p, mut len): (Obj, *mut u8, u32) = (null_mut(), null_mut(), 0);
            ok(com!(sample, 41, (*mut Obj), &mut buf), "ConvertToContiguousBuffer")?;
            ok(com!(buf, 3, (*mut *mut u8, *mut u32, *mut u32), &mut p, null_mut(), &mut len), "Lock")?;
            f(at as f64 / 1e7, std::slice::from_raw_parts(p, len as usize));
            com!(buf, 4, ());
            com!(buf, 2, ());
            com!(sample, 2, ());
        }
        if flags & 2 != 0 {
            com!(reader, 2, ());
            return Ok(((size >> 32) as usize, size as u32 as usize));
        }
    }
}

unsafe fn decode(path: &std::path::Path) -> R<Video> {
    let mut v = Video { w: 0, h: 0, secs: 0.0, pictures: 0, first: vec![], last: vec![], dark: None, tone: vec![] };
    let (w, h) = read(path, 0xFFFF_FFFC, 0x73646976, 0x3231564e, |at, nv12| {
        let luma = &nv12[..nv12.len() * 2 / 3];
        let mean = luma.iter().map(|&y| y as u64).sum::<u64>() / luma.len() as u64;
        if mean < 20 && v.dark.is_none() {
            v.dark = Some(at);
        }
        v.last = luma.to_vec();
        if v.pictures == 0 {
            v.first = v.last.clone();
        }
        v.pictures += 1;
        v.secs = at;
    })?;
    (v.w, v.h) = (w as i32, h as i32);
    // Left channel, placed by time stamp, so a gap in the stream shows up as silence.
    let mut left = Vec::new();
    read(path, 0xFFFF_FFFD, 0x73647561, 1, |at, pcm| {
        left.resize(((at * 48e3).round() as usize).max(left.len()), 0.0);
        left.extend(pcm.chunks_exact(4).map(|c| i16::from_le_bytes([c[0], c[1]]) as f64));
    })?;
    v.tone = left.chunks_exact(240).map(|c| {
        // At a quarter of the sampling rate the reference waves are just 1, 0, -1, 0.
        let part = |k: usize| c.iter().skip(k).step_by(4).sum::<f64>() - c.iter().skip(k + 2).step_by(4).sum::<f64>();
        part(0).hypot(part(1)) * 2.0 / 240.0 / TONE
    }).collect();
    Ok(v)
}

/// Keeps the default speakers open, so the tone starts without delay.
struct Speaker {
    out: HWAVEOUT,
    head: Box<WAVEHDR>,
    _pcm: Vec<i16>,
}
impl Speaker {
    fn open() -> Option<Speaker> {
        unsafe {
            // Stereo: Windows plays mono 3 dB quieter on two speakers.
            let mut pcm: Vec<i16> = (0..(96e3 * TONE_SECS) as usize).map(|i| [0.0, TONE, 0.0, -TONE][i / 2 % 4] as i16).collect();
            let form = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 192000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
            let (mut out, mut head) = (null_mut(), Box::new(std::mem::zeroed::<WAVEHDR>()));
            if waveOutOpen(&mut out, WAVE_MAPPER, &form, 0, 0, 0) != 0 {
                return None;
            }
            head.lpData = pcm.as_mut_ptr() as _;
            head.dwBufferLength = pcm.len() as u32 * 2;
            waveOutPrepareHeader(out, &mut *head, size_of::<WAVEHDR>() as u32);
            Some(Speaker { out, head, _pcm: pcm })
        }
    }
    fn play(&mut self) {
        unsafe { waveOutWrite(self.out, &mut *self.head, size_of::<WAVEHDR>() as u32) };
    }
}
impl Drop for Speaker {
    fn drop(&mut self) {
        unsafe {
            waveOutReset(self.out);
            waveOutUnprepareHeader(self.out, &mut *self.head, size_of::<WAVEHDR>() as u32);
            waveOutClose(self.out);
        }
    }
}

/// Mean brightness error of a decoded picture that should show `a`, 0 to 255.
fn error(luma: &[u8], a: Area) -> f64 {
    let sum: f64 = (0..a.w * a.h)
        .map(|i| {
            let c = truth(a.x + i % a.w, a.y + i / a.w);
            let [r, g, b] = [c >> 16, c >> 8, c].map(|v| (v & 255) as f64 / 255.0);
            (luma[i as usize] as f64 - 16.0 - 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b)).abs()
        })
        .sum();
    sum / (a.w * a.h) as f64
}

fn recorder() -> Option<HWND> {
    let h = unsafe { FindWindowW(RECORDER, null()) };
    (!h.is_null()).then_some(h)
}

/// The single file on the clipboard.
fn clip_file() -> R<PathBuf> {
    unsafe {
        if !wait(500, || OpenClipboard(null_mut()) != 0) {
            return Err("the clipboard stays locked".into());
        }
        let (d, mut b) = (GetClipboardData(CF_HDROP), [0u16; 1024]);
        let files = if d.is_null() { 0 } else { DragQueryFileW(d as _, u32::MAX, null_mut(), 0) };
        let n = if files == 1 { DragQueryFileW(d as _, 0, b.as_mut_ptr(), 1024) } else { 0 };
        CloseClipboard();
        if n == 0 { Err(format!("{files} files on the clipboard")) } else { Ok(String::from_utf16_lossy(&b[..n as usize]).into()) }
    }
}

struct Ctx {
    exe: PathBuf,
    child: Child,
    pid: u32,
    main: HWND,
    pattern: HWND,
    active: HWND,
    /// Whole virtual desktop.
    v: Area,
    /// 1.0 at 96 DPI.
    scale: f32,
    /// Whether Windows lets this program own the foreground at all.
    foreground: bool,
    failed: u32,
    passed: u32,
    skipped: u32,
}

/// `/background` is how the sign-in task starts Glint. A start by hand would also point the user's
/// own sign-in task at the exe under test.
fn start(exe: &PathBuf, args: &[&str]) -> R<Child> {
    let c = Command::new(exe).args(args).spawn().map_err(|e| format!("cannot start {}: {e}", exe.display()))?;
    if let Some(u) = &*UNDO.lock().unwrap() {
        unsafe { AssignProcessToJobObject(u.job as _, c.as_raw_handle()) };
    }
    Ok(c)
}

fn exited(c: &mut Child, limit: u64) -> Option<i32> {
    let mut code = None;
    wait(limit, || {
        code = c.try_wait().ok().flatten().map(|s| s.code().unwrap_or(-1));
        code.is_some()
    });
    code
}

unsafe fn class_at(x: i32, y: i32) -> String {
    let mut b = [0u16; 64];
    let n = GetClassNameW(WindowFromPoint(POINT { x, y }), b.as_mut_ptr(), 64);
    String::from_utf16_lossy(&b[..n as usize])
}

impl Ctx {
    /// Records for a while once `begin` has chosen a region, ends it with `end` and decodes the file.
    fn film(&mut self, time: u64, begin: impl Fn(&Ctx) -> R<()>, end: impl Fn(&Ctx, HWND) -> R<()>) -> R<(Video, u128)> {
        begin(self)?;
        self.closed()?;
        if !wait(3000, || recorder().is_some()) {
            return Err("no recorder after 3 s".into());
        }
        let h = recorder().unwrap();
        let mut pid = 0;
        let process = unsafe {
            GetWindowThreadProcessId(h, &mut pid);
            OpenProcess(PROCESS_SYNCHRONIZE, 0, pid)
        };
        if pid == self.pid {
            return Err("the recording runs inside Glint's own process".into());
        }
        sleep(ms(time));
        let (seq, t) = (clip_seq(), Instant::now());
        end(self, h)?;
        if !wait(3000, || recorder().is_none() && clip_seq() != seq) {
            return Err("no result 3 s after stopping".into());
        }
        let took = t.elapsed().as_millis();
        let path = clip_file()?;
        let v = unsafe { decode(&path) };
        // The clipboard named it, and only Glint writes such names.
        if path.file_name().is_some_and(|n| n.to_string_lossy().starts_with("Recording 20")) {
            let _ = std::fs::remove_file(&path);
        }
        // The bubble stays for 3 s, then nothing is left.
        let gone = unsafe { WaitForSingleObject(process, 6000) } == WAIT_OBJECT_0;
        unsafe { CloseHandle(process) };
        if !gone {
            return Err("the recorder keeps running".into());
        }
        Ok((v?, took))
    }

    fn launch(&mut self) -> R<()> {
        self.child = start(&self.exe, &["/background"])?;
        self.attach()
    }

    fn attach(&mut self) -> R<()> {
        self.pid = self.child.id();
        CHILD_PID.store(self.pid, SeqCst);
        if !wait(3000, || self.find(MAIN).is_some()) {
            return Err("GlintMain did not appear within 3 s".into());
        }
        self.main = self.find(MAIN).unwrap();
        // A message is answered only once start-up is over.
        self.send(self.main, WM_NULL, 0, 0)?;
        if self.find(w!("GlintSettings")).is_some() {
            return Err("the settings window opened although shortcuts are stored".into());
        }
        Ok(())
    }

    /// Window of the Glint under test.
    fn find(&self, class: PCWSTR) -> Option<HWND> {
        unsafe {
            let (h, mut pid) = (FindWindowW(class, null()), 0);
            GetWindowThreadProcessId(h, &mut pid);
            (!h.is_null() && pid == self.pid).then_some(h)
        }
    }
    fn overlay(&self) -> R<HWND> {
        self.find(OVERLAY).ok_or_else(|| "the overlay is not open".into())
    }
    fn closed(&self) -> R<()> {
        self.find(OVERLAY).map_or(Ok(()), |_| Err("the overlay is still open".into()))
    }

    fn send(&self, h: HWND, m: u32, wp: usize, lp: isize) -> R<()> {
        let mut out = 0;
        if unsafe { SendMessageTimeoutW(h, m, wp, lp, SMTO_NORMAL, 5000, &mut out) } == 0 {
            return Err(format!("message {m:#x} was not answered (error {})", unsafe { GetLastError() }));
        }
        Ok(())
    }

    fn mouse(&self, m: u32, p: (i32, i32)) -> R<()> {
        let (x, y) = (p.0 - self.v.x, p.1 - self.v.y);
        self.send(self.overlay()?, m, (m != WM_LBUTTONUP) as usize, (y << 16 | x & 0xFFFF) as isize)
    }
    fn key(&self, vk: u16) -> R<()> {
        self.send(self.overlay()?, WM_KEYDOWN, vk as usize, 0)
    }
    fn chars(&self, s: &[u16]) -> R<()> {
        s.iter().try_for_each(|&c| self.send(self.overlay()?, WM_CHAR, c as usize, 0))
    }

    /// Ctrl is state, not a message: share Glint's input queue, set it there, send the key.
    fn ctrl(&self, vk: u8) -> R<()> {
        let o = self.overlay()?;
        unsafe {
            let (me, glint) = (GetCurrentThreadId(), GetWindowThreadProcessId(o, null_mut()));
            let mut m: MSG = std::mem::zeroed();
            PeekMessageW(&mut m, null_mut(), 0, 0, PM_NOREMOVE); // attaching needs a queue here
            if AttachThreadInput(me, glint, 1) == 0 {
                return Err(format!("{ENV}AttachThreadInput failed, Ctrl cannot be faked"));
            }
            let mut old = [0u8; 256];
            GetKeyboardState(old.as_mut_ptr());
            let mut now = old;
            now[VK_CONTROL as usize] = 0x80;
            now[VK_LCONTROL as usize] = 0x80;
            SetKeyboardState(now.as_ptr());
            let seen = GetKeyState(VK_CONTROL as i32) < 0;
            let r = self.send(o, WM_KEYDOWN, vk as usize, 0);
            SetKeyboardState(old.as_ptr());
            AttachThreadInput(me, glint, 0);
            if !seen {
                return Err(format!("{ENV}SetKeyboardState had no effect, Ctrl cannot be faked"));
            }
            r
        }
    }

    fn drag(&self, a: (i32, i32), b: (i32, i32)) -> R<()> {
        self.press(a, b)?;
        self.mouse(WM_LBUTTONUP, b)
    }
    fn press(&self, a: (i32, i32), b: (i32, i32)) -> R<()> {
        self.mouse(WM_MOUSEMOVE, a)?;
        self.mouse(WM_LBUTTONDOWN, a)?;
        self.mouse(WM_MOUSEMOVE, ((a.0 + b.0) / 2, (a.1 + b.1) / 2))?;
        self.mouse(WM_MOUSEMOVE, b)
    }

    fn action(&self, id: usize) -> R<()> {
        // What a hotkey press gives Glint for free: the right to come to the front.
        unsafe { AllowSetForegroundWindow(self.pid) };
        self.send(self.main, WM_ACTION, id, 0)
    }

    fn take_foreground(&self) -> bool {
        wait(300, || unsafe {
            let fg = GetForegroundWindow();
            if fg == self.active {
                return true;
            }
            let (me, other) = (GetCurrentThreadId(), GetWindowThreadProcessId(fg, null_mut()));
            let shared = AttachThreadInput(me, other, 1) != 0;
            SetForegroundWindow(self.active);
            if shared {
                AttachThreadInput(me, other, 0);
            }
            sleep(ms(20));
            GetForegroundWindow() == self.active
        })
    }

    /// Known starting point: Glint runs, no overlay, the pattern is what the screen really shows.
    fn ready(&mut self) -> R<()> {
        if self.child.try_wait().ok().flatten().is_some() {
            self.launch()?;
        }
        for _ in 0..4 {
            if self.find(OVERLAY).is_some() {
                self.key(VK_ESCAPE)?;
            }
        }
        self.closed()?;
        if self.foreground && !self.take_foreground() {
            return Err(format!("{ENV}could not make the test window active"));
        }
        unsafe {
            let keep = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            SetWindowPos(self.pattern, HWND_TOPMOST, 0, 0, 0, 0, keep);
            let t = Instant::now();
            loop {
                let d = grab(self.v)?.diffs(self.v);
                let Some(&(x, y)) = d.first() else { return Ok(()) };
                if t.elapsed() > ms(1500) {
                    return Err(format!(
                        "{ENV}{} pixels of the screen do not show the pattern, first at {x},{y} (window class {})",
                        d.len(), class_at(x, y)
                    ));
                }
                sleep(ms(10));
            }
        }
    }

    fn open(&mut self, id: usize) -> R<HWND> {
        self.ready()?;
        self.action(id)?;
        // The new window makes Windows report the real pointer once; let that message pass.
        sleep(ms(15));
        self.overlay()
    }

    /// Copies a region and returns it with what it must look like.
    fn copy(&mut self, a: (i32, i32), b: (i32, i32)) -> R<(Shot, Area)> {
        let seq = clip_seq();
        self.open(0)?;
        self.drag(a, b)?;
        self.closed()?;
        if clip_seq() == seq {
            return Err("the clipboard was not touched".into());
        }
        Ok((clip_image(CF_DIB)?, Area::span(a, b)))
    }

    /// Runs one check from a known state. Real input during a check can spoil it, so such a
    /// failure is repeated; a failure on an undisturbed desktop never is.
    fn check(&mut self, name: &str, mut f: impl FnMut(&mut Ctx) -> R<String>) {
        for attempt in 1.. {
            let (input, t) = (last_input(), Instant::now());
            let r = self.ready().and_then(|_| f(self));
            DARK.store(false, SeqCst);
            unsafe { InvalidateRect(self.pattern, null(), 0) };
            match r {
                Ok(note) => {
                    self.passed += 1;
                    println!("PASS  {name}  {note}  [{} ms]", t.elapsed().as_millis());
                }
                Err(e) if attempt < 3 && (input != last_input() || e.starts_with(ENV)) => {
                    println!("  ..  {name}: disturbed from outside, repeating ({e})");
                    continue;
                }
                Err(mut e) => {
                    if let Some(c) = exited(&mut self.child, 0) {
                        e += &format!("; glint.exe exited with code {c:#x}");
                    }
                    self.failed += 1;
                    println!("FAIL  {name}  {e}");
                }
            }
            return;
        }
    }

    // ---- annotations ----

    fn region(&self) -> ((i32, i32), (i32, i32)) {
        let v = self.v;
        ((v.x + v.w / 8, v.y + v.h / 8), (v.x + v.w * 5 / 8, v.y + v.h * 5 / 8))
    }
    /// Corners of everything that is drawn, well inside the region.
    fn ink(&self) -> ((i32, i32), (i32, i32)) {
        let (a, b) = self.region();
        let (cx, cy, s) = ((a.0 + b.0) / 2, (a.1 + b.1) / 2, self.scale);
        let (dx, dy) = ((100.0 * s) as i32, (60.0 * s) as i32);
        ((cx - dx, cy - dy), (cx + dx, cy + dy))
    }

    /// Annotates the region with one tool, performs `then`, copies with Enter.
    fn annotate(&mut self, tool: u8, text: &[u16], then: &[&str]) -> R<Shot> {
        let ((a, b), (p, q)) = (self.region(), self.ink());
        self.open(1)?;
        self.drag(a, b)?;
        self.key(tool as u16)?;
        match tool {
            b'T' | b'N' => {
                self.mouse(WM_LBUTTONDOWN, p)?;
                self.mouse(WM_LBUTTONUP, p)?;
                if tool == b'T' {
                    self.chars(text)?;
                    self.key(VK_ESCAPE)?; // ends typing
                }
            }
            b'P' | b'H' => {
                // Capturing or releasing the mouse makes Windows report the real pointer once.
                // Let that pass first, or it becomes part of the stroke.
                sleep(ms(30));
                self.mouse(WM_LBUTTONDOWN, p)?;
                sleep(ms(30));
                self.mouse(WM_MOUSEMOVE, p)?;
                for i in 1..=8 {
                    let y = if i % 2 == 0 { p.1 } else { q.1 };
                    self.mouse(WM_MOUSEMOVE, (p.0 + (q.0 - p.0) * i / 8, y))?;
                }
                self.mouse(WM_LBUTTONUP, q)?;
            }
            _ => self.drag(p, q)?,
        }
        for &t in then {
            match t {
                "undo" => self.ctrl(b'Z')?,
                "redo" => self.ctrl(b'Y')?,
                _ => self.key(VK_DELETE)?,
            }
        }
        self.key(VK_RETURN)?;
        self.closed()?;
        clip_image(CF_DIB)
    }

    fn tool(&mut self, tool: u8) -> R<String> {
        let sel = Area::span(self.region().0, self.region().1);
        let (p, q) = self.ink();
        let text: Vec<u16> = "Glint".encode_utf16().collect();
        let reach = (20.0 * self.scale) as i32; // more than any stroke, arrow head or badge
        let mut allowed = Area::span(p, q).grow(reach);
        if tool == b'T' {
            allowed.y -= reach;
        }
        let drawn = self.annotate(tool, &text, &[])?;
        if (drawn.w, drawn.h) != (sel.w, sel.h) {
            return Err(format!("size is {}x{}, expected {}x{}", drawn.w, drawn.h, sel.w, sel.h));
        }
        let d = drawn.diffs(sel);
        if d.len() < 100 {
            return Err(format!("only {} pixels changed", d.len()));
        }
        if let Some((x, y)) = d.iter().find(|p| !allowed.holds(p.0, p.1)) {
            return Err(format!("pixel {x},{y} changed, outside of {allowed:?}"));
        }
        let step = |what: &'static str| move |e| format!("after {what}: {e}");
        self.annotate(tool, &text, &["undo"])?.must_be(sel).map_err(step("Ctrl+Z"))?;
        if self.annotate(tool, &text, &["undo", "redo"])? != drawn {
            return Err("Ctrl+Y did not bring back the same picture".into());
        }
        self.annotate(tool, &text, &["delete"])?.must_be(sel).map_err(step("Delete"))?;
        Ok(format!("{} pixels drawn", d.len()))
    }

    /// Pixels from corner to corner that still show something of the original.
    fn hidden(&mut self, tool: u8, leaks: impl Fn(u32, u32) -> bool, most: usize) -> R<String> {
        let sel = Area::span(self.region().0, self.region().1);
        let (p, q) = self.ink();
        let s = self.annotate(tool, &[], &[])?;
        let mut v = Vec::new();
        for y in p.1..=q.1 {
            for x in p.0..=q.0 {
                if leaks(s.at(x - sel.x, y - sel.y), truth(x, y)) {
                    v.push((x, y));
                }
            }
        }
        if v.len() <= most {
            return Ok(String::new());
        }
        let col = |c| v.iter().filter(|p| p.0 == c).count();
        let row = |r| v.iter().filter(|p| p.1 == r).count();
        Err(format!(
            "{} pixels show through between {p:?} and {q:?}: left column {}, top row {}, right column {}, bottom row {}; e.g. {:?} is {:06X}, original {:06X}",
            v.len(), col(p.0), row(p.1), col(q.0), row(q.1), v[0],
            s.at(v[0].0 - sel.x, v[0].1 - sel.y), truth(v[0].0, v[0].1)
        ))
    }

    // ---- resources ----

    fn usage(&self) -> [i64; 4] {
        let p = self.child.as_raw_handle();
        unsafe {
            let mut handles = 0;
            GetProcessHandleCount(p, &mut handles);
            let mut m: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
            K32GetProcessMemoryInfo(p, &mut m as *mut _ as _, size_of_val(&m) as u32);
            let gui = |k| GetGuiResources(p, k) as i64;
            [gui(GR_GDIOBJECTS), gui(GR_USEROBJECTS), handles as i64, m.PrivateUsage as i64 / 1024]
        }
    }

    fn cycles(&self, cancel: u32, copy: u32) -> R<[i64; 4]> {
        for _ in 0..cancel {
            self.action(0)?;
            self.key(VK_ESCAPE)?;
            self.closed()?;
        }
        let at = (self.v.x + 200, self.v.y + 200);
        for _ in 0..copy {
            self.action(0)?;
            self.drag(at, (at.0 + 299, at.1 + 199))?;
            self.closed()?;
        }
        // A failure bubble of an earlier check may still be there.
        if !wait(3000, || self.find(BUBBLE).is_none()) {
            return Err("the bubble did not go away".into());
        }
        sleep(ms(300));
        Ok(self.usage())
    }
}

fn run(c: &mut Ctx) {
    let v = c.v;
    let (r, b) = (v.x + v.w - 1, v.y + v.h - 1);
    let o = (v.x + 303, v.y + 207);

    let regions = [
        ("1 px wide", o, (o.0, o.1 + 59)),
        ("1 px high", o, (o.0 + 59, o.1)),
        ("width 101 (1 byte padding)", o, (o.0 + 100, o.1 + 32)),
        ("width 102 (2 bytes padding)", o, (o.0 + 101, o.1 + 32)),
        ("width 103 (3 bytes padding)", o, (o.0 + 102, o.1 + 32)),
        ("width 104 (no padding)", o, (o.0 + 103, o.1 + 32)),
        ("reversed drag", (o.0 + 400, o.1 + 300), o),
        ("drag up and right", (o.0, o.1 + 90), (o.0 + 70, o.1)),
        ("top-left corner of the screen", (v.x, v.y), (v.x + 36, v.y + 20)),
        ("bottom-right corner of the screen", (r - 36, b - 20), (r, b)),
        ("whole desktop, corner to corner", (v.x, v.y), (r, b)),
    ];
    for (name, from, to) in regions {
        c.check(&format!("1  region: {name}"), |c| {
            let (s, a) = c.copy(from, to)?;
            s.must_be(a)?;
            Ok(format!("{}x{}", a.w, a.h))
        });
    }

    let monitor = || unsafe {
        let (mut p, mut i): (POINT, MONITORINFO) = std::mem::zeroed();
        i.cbSize = size_of::<MONITORINFO>() as u32;
        GetCursorPos(&mut p);
        GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut i);
        let m = i.rcMonitor;
        Area { x: m.left, y: m.top, w: m.right - m.left, h: m.bottom - m.top }
    };
    c.check("2  copy the screen", |c| {
        let a = monitor();
        c.action(2)?;
        clip_image(CF_DIB)?.must_be(a)?;
        Ok(format!("{}x{}", a.w, a.h))
    });
    c.check("2  failure bubble appears and is not part of the next capture", |c| {
        let (stop, t) = hold_clipboard(6000)?;
        c.action(2)?;
        drop(stop);
        t.join().unwrap();
        c.find(BUBBLE).ok_or("no bubble although the clipboard was locked")?;
        sleep(ms(100));
        c.action(2)?;
        clip_image(CF_DIB)?.must_be(monitor())?;
        c.find(BUBBLE).ok_or(format!("{ENV}the bubble was gone too early to prove anything"))?;
        Ok(String::new())
    });
    c.check("2  copy the active window", |c| {
        // The pattern lies on top of that window, so its pixels prove the position as well.
        let mut f: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            let k = DWMWA_EXTENDED_FRAME_BOUNDS as u32;
            DwmGetWindowAttribute(GetForegroundWindow(), k, &mut f as *mut _ as _, 16);
        }
        c.action(3)?;
        let (x, y) = (f.left.max(v.x), f.top.max(v.y));
        let a = Area { x, y, w: f.right.min(v.x + v.w) - x, h: f.bottom.min(v.y + v.h) - y };
        clip_image(CF_DIB)?.must_be(a)?;
        Ok(format!("{}x{}", a.w, a.h))
    });

    for (what, id) in [("region", 0), ("screen", 2), ("window", 3)] {
        c.check(&format!("2  {what} copy is finished on return and shows no bubble"), |c| {
            if !wait(3000, || c.find(BUBBLE).is_none()) {
                return Err("an old failure bubble does not go away".into());
            }
            if id == 0 {
                c.open(0)?;
                c.press(o, (o.0 + 120, o.1 + 80))?;
            }
            let seq = clip_seq();
            if id == 0 {
                c.mouse(WM_LBUTTONUP, (o.0 + 120, o.1 + 80))?;
            } else {
                c.action(id)?;
            }
            let (now, open) = (clip_seq(), c.closed());
            open?;
            if now == seq {
                return Err("the clipboard sequence number has not changed yet".into());
            }
            if wait(100, || c.find(BUBBLE).is_some()) {
                return Err("a GlintToast window appeared after a successful copy".into());
            }
            Ok(String::new())
        });
    }

    c.check("3  clipboard survives TerminateProcess", |c| {
        let (s, a) = c.copy(o, (o.0 + 212, o.1 + 118))?;
        s.must_be(a)?;
        let _ = c.child.kill();
        exited(&mut c.child, 2000).ok_or("glint.exe did not die")?;
        unsafe {
            // Remove the tray icon the killed process could not remove itself.
            let mut n: NOTIFYICONDATAW = std::mem::zeroed();
            (n.cbSize, n.hWnd, n.uID) = (size_of_val(&n) as u32, c.main, 1);
            Shell_NotifyIconW(NIM_DELETE, &n);
        }
        clip_image(CF_DIB)?.must_be(a)?;
        clip_image(CF_BITMAP)?.must_be(a)?;
        Ok(String::new())
    });

    c.check("4  readable as CF_DIB, CF_BITMAP and CF_DIBV5", |c| {
        let (_, a) = c.copy(o, (o.0 + 212, o.1 + 118))?;
        for (f, name) in [(CF_DIB, "CF_DIB"), (CF_BITMAP, "CF_BITMAP"), (CF_DIBV5, "CF_DIBV5")] {
            clip_image(f).and_then(|s| s.must_be(a)).map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(String::new())
    });

    let to = (o.0 + 120, o.1 + 80);
    type Act = fn(&Ctx) -> R<()>;
    let esc: Act = |c| c.key(VK_ESCAPE);
    let right: Act = |c| c.mouse(WM_RBUTTONDOWN, (300, 300)).and_then(|_| c.mouse(WM_RBUTTONUP, (300, 300)));
    for (name, id, dragging, act) in [
        ("Escape", 0, 0, esc),
        ("right click", 0, 0, right),
        ("Escape in the middle of a drag", 0, 1, esc),
        ("right click in the middle of a drag", 0, 1, right),
        ("Escape while annotating", 1, 2, esc),
    ] {
        c.check(&format!("5  {name} closes, clipboard untouched"), |c| {
            let seq = clip_seq();
            c.open(id)?;
            match dragging {
                1 => c.press(o, to)?,
                2 => c.drag(o, to)?,
                _ => {}
            }
            act(c)?;
            c.closed()?;
            if clip_seq() != seq {
                return Err("the clipboard changed".into());
            }
            Ok(String::new())
        });
    }

    c.check("6  clipboard held by someone else for 100 ms", |c| {
        c.open(0)?;
        c.press(o, to)?;
        let (_stop, t) = hold_clipboard(100)?;
        let start = Instant::now();
        c.mouse(WM_LBUTTONUP, to)?;
        let took = start.elapsed();
        t.join().unwrap();
        c.closed()?;
        clip_image(CF_DIB)?.must_be(Area::span(o, to))?;
        if took < ms(80) {
            return Err(format!("{ENV}copy took {took:?}, so it never met the lock"));
        }
        Ok(format!("copied after {} ms", took.as_millis()))
    });
    c.check("6  clipboard held for longer: overlay stays, Enter retries", |c| {
        c.open(0)?;
        c.press(o, to)?;
        let (stop, t) = hold_clipboard(6000)?;
        let (start, seq) = (Instant::now(), clip_seq());
        c.mouse(WM_LBUTTONUP, to)?;
        let gave_up = start.elapsed();
        sleep(ms(600).saturating_sub(gave_up));
        let (open, bubble) = (c.overlay(), c.find(BUBBLE));
        drop(stop);
        t.join().unwrap();
        open.map_err(|_| "the overlay closed and the capture is lost")?;
        bubble.ok_or("no bubble explains the failure")?;
        if clip_seq() != seq {
            return Err("the clipboard changed although it was locked".into());
        }
        c.key(VK_RETURN)?;
        c.closed()?;
        clip_image(CF_DIB)?.must_be(Area::span(o, to))?;
        Ok(format!("gave up after {} ms", gave_up.as_millis()))
    });

    for (key, name) in [
        (b'P', "pen"), (b'H', "highlighter"), (b'L', "line"), (b'A', "arrow"), (b'R', "rectangle"),
        (b'E', "ellipse"), (b'B', "black out"), (b'M', "mosaic"), (b'T', "text"), (b'N', "number"),
    ] {
        c.check(&format!("7  {name}: draw, undo, redo, delete"), |c| c.tool(key));
    }
    c.check("7  black out hides every pixel from corner to corner", |c| c.hidden(b'B', |p, _| p != 0, 0));
    c.check("7  mosaic keeps no original pixel", |c| {
        // An average can equal one of its own pixels by chance.
        let (p, q) = c.ink();
        let n = (q.0 - p.0 + 1) * (q.1 - p.1 + 1);
        c.hidden(b'M', |p, t| p == t, n as usize / 200)
    });
    c.check("7  typing Vietnamese, emoji, backspace", |c| {
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let sel = Area::span(c.region().0, c.region().1);
        let plain = c.annotate(b'T', &u("Tiếng Việt ắ ộ ữ Đ"), &[])?;
        if plain.diffs(sel).len() < 100 {
            return Err("no text drawn".into());
        }
        if c.annotate(b'T', &u("Tiếng Việt ắ ộ ữ Đ😀"), &[])? == plain {
            return Err("the emoji was not drawn".into());
        }
        if c.annotate(b'T', &u("Tiếng Việt ắ ộ ữ Đ😀\u{8}"), &[])? != plain {
            return Err("one backspace did not remove exactly the emoji".into());
        }
        c.annotate(b'T', &u(&format!("ế😀\r{}", "\u{8}".repeat(9))), &[])?
            .must_be(sel)
            .map_err(|e| format!("everything erased again: {e}"))?;
        Ok(String::new())
    });

    let name = "8  previous window is active again";
    if c.foreground {
        for (how, id) in [("copy", 0), ("Escape", 0), ("right click", 0), ("annotate + Enter", 1)] {
            c.check(&format!("{name} after {how}"), |c| {
                let ov = c.open(id)?;
                if unsafe { GetForegroundWindow() } != ov {
                    return Err("the overlay did not become the active window".into());
                }
                match how {
                    "copy" => c.drag(o, to)?,
                    "Escape" => esc(c)?,
                    "right click" => right(c)?,
                    _ => c.drag(o, to).and_then(|_| c.key(VK_RETURN))?,
                }
                c.closed()?;
                let t = Instant::now();
                if !wait(500, || unsafe { GetForegroundWindow() } == c.active) {
                    return Err("another window is active".into());
                }
                Ok(format!("within {} ms", t.elapsed().as_millis()))
            });
        }
    } else {
        c.skipped += 1;
        println!("SKIP  {name}  Windows did not let this program take the foreground");
    }

    c.check("9  no leaks: 100 cancelled and 30 copied captures", |c| {
        DARK.store(true, SeqCst);
        unsafe { InvalidateRect(c.pattern, null(), 0) };
        let base = c.cycles(5, 5)?;
        let t = Instant::now();
        let mid = c.cycles(100, 0)?;
        let each = (t.elapsed().as_millis() as i64 - 300) / 100;
        let end = c.cycles(0, 30)?;
        let note = format!(
            "GDI/USER/handles/private KB: {base:?} warm, {mid:?} after 100 cancels, {end:?} after 30 copies; {each} ms per open+cancel"
        );
        // One leaked object per capture would show up as 30 or more.
        let limit = [3, 3, 10, 1024];
        if [mid, end].iter().any(|u| (0..4).any(|i| u[i] - base[i] > limit[i])) {
            return Err(note);
        }
        Ok(note)
    });

    c.check("10 second launch hands over to the first", |c| {
        let t = Instant::now();
        let mut second = start(&c.exe, &[])?;
        let code = exited(&mut second, 3000).ok_or("the second glint.exe keeps running")?;
        let took = t.elapsed().as_millis();
        if code != 0 {
            return Err(format!("the second glint.exe exited with {code}"));
        }
        if !wait(1000, || c.overlay().is_ok()) {
            return Err("no overlay in the first instance".into());
        }
        // Queued messages this time, as real input arrives.
        sleep(ms(100));
        let (ov, seq) = (c.overlay()?, clip_seq());
        for (m, p) in [(WM_MOUSEMOVE, o), (WM_LBUTTONDOWN, o), (WM_MOUSEMOVE, to), (WM_LBUTTONUP, to)] {
            let lp = ((p.1 - v.y) << 16 | (p.0 - v.x)) as isize;
            unsafe { PostMessageW(ov, m, (m != WM_LBUTTONUP) as usize, lp) };
        }
        if !wait(1000, || c.closed().is_ok() && clip_seq() != seq) {
            return Err("the capture was not copied".into());
        }
        clip_image(CF_DIB)?.must_be(Area::span(o, to))?;
        Ok(format!("exited after {took} ms"))
    });
    c.check("11 record a region, stop with the shortcut, file on the clipboard", |c| {
        let a = Area { x: o.0, y: o.1, w: 640, h: 480 };
        let begin = |c: &Ctx| {
            c.action(4)?;
            c.drag(o, (a.x + a.w - 1, a.y + a.h - 1))
        };
        let (v, took) = c.film(2000, begin, |c, _| c.action(4))?;
        if (v.w, v.h) != (a.w, a.h) {
            return Err(format!("the video is {}x{}", v.w, v.h));
        }
        // One pixel off would be an error of about 11.
        let (first, last) = (error(&v.first, a), error(&v.last, a));
        let note = format!(
            "{:.2} s, {} pictures, brightness off by {first:.1} at the start and {last:.1} at the end, ready {took} ms after stopping",
            v.secs, v.pictures
        );
        if first > 5.0 || last > 5.0 || !(1.0..2.2).contains(&v.secs) || took > 500 {
            return Err(note);
        }
        Ok(note)
    });
    c.check("11 sound: a tone lands where the picture changes", |c| {
        let Some(speaker) = Speaker::open() else { return Ok("no speakers, not tested".into()) };
        let speaker = std::cell::RefCell::new(speaker);
        let begin = |c: &Ctx| {
            c.action(4)?;
            c.drag(o, (o.0 + 639, o.1 + 479))
        };
        // Long quiet before and after, which Windows does not report at all.
        let (v, _) = c.film(2000, begin, |c, _| {
            DARK.store(true, SeqCst);
            speaker.borrow_mut().play();
            unsafe { RedrawWindow(c.pattern, null(), null_mut(), RDW_INVALIDATE | RDW_UPDATENOW) };
            sleep(ms(1300));
            c.action(4)
        })?;
        let on: Vec<usize> = (0..v.tone.len()).filter(|&i| v.tone[i] > 0.4).collect();
        let (Some(&a), Some(&b), Some(dark)) = (on.first(), on.last(), v.dark) else {
            return Err(format!("{} loud parts, dark at {:?}", on.len(), v.dark));
        };
        let (from, to, end) = (a as f64 * 0.005, (b + 1) as f64 * 0.005, v.tone.len() as f64 * 0.005);
        let off = (from - dark) * 1e3;
        let level = v.tone[(a + b) / 2];
        let note = format!(
            "tone {off:.0} ms after the picture, {:.0} ms long, {level:.2} of its level, sound {end:.2} s, pictures {:.2} s",
            (to - from) * 1e3, v.secs
        );
        let whole = on.len() >= (b - a + 1) * 9 / 10;
        if off.abs() > 100.0 || (to - from - TONE_SECS).abs() > 0.06 || !whole || (level - 1.0).abs() > 0.3 || (end - v.secs).abs() > 0.15 {
            return Err(note);
        }
        Ok(note)
    });
    c.check("11 R in the overlay records, odd size, stop with the button", |c| {
        let seq = clip_seq();
        let begin = |c: &Ctx| {
            c.action(0)?;
            c.key(b'R' as u16)?;
            c.drag(o, (o.0 + 100, o.1 + 76))
        };
        let (v, _) = c.film(800, begin, |c, h| {
            if clip_seq() != seq {
                return Err("something was copied when the recording began".into());
            }
            c.send(h, WM_LBUTTONUP, 0, 0)
        })?;
        if (v.w, v.h) != (100, 76) {
            return Err(format!("the video is {}x{}", v.w, v.h));
        }
        Ok(format!("{:.2} s, {} pictures", v.secs, v.pictures))
    });
    c.check("11 Esc records nothing", |c| {
        c.action(4)?;
        c.key(VK_ESCAPE)?;
        c.closed()?;
        if wait(300, || recorder().is_some()) { Err("a recorder started".into()) } else { Ok(String::new()) }
    });
    c.check("10 WM_CLOSE ends Glint with code 0, clipboard survives", |c| {
        let (_, a) = c.copy(o, to)?;
        let t = Instant::now();
        unsafe { PostMessageW(c.main, WM_CLOSE, 0, 0) };
        let code = exited(&mut c.child, 3000).ok_or("still running after 3 s")?;
        let took = t.elapsed().as_millis();
        if code != 0 {
            return Err(format!("exit code {code}"));
        }
        clip_image(CF_DIB)?.must_be(a)?;
        Ok(format!("exited after {took} ms"))
    });
}

fn refuse(why: String) -> ! {
    println!("REFUSED  {why}");
    cleanup();
    exit(3)
}

fn main() {
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let default = concat!(env!("CARGO_MANIFEST_DIR"), r"\..\target\release\glint.exe");
    let exe = PathBuf::from(std::env::args().nth(1).unwrap_or(default.into()));
    let Ok(exe) = std::path::absolute(&exe) else { refuse("bad path".into()) };
    if !exe.is_file() {
        refuse(format!("{} does not exist", exe.display()));
    }
    if !unsafe { FindWindowW(MAIN, null()) }.is_null() {
        refuse("Glint is already running; close it first".into());
    }
    let started = Instant::now();
    match unsafe { save_state() } {
        Ok(u) => *UNDO.lock().unwrap() = Some(u),
        Err(e) => refuse(e),
    }
    // Never leave a full-screen window behind if something hangs.
    spawn(|| {
        sleep(ms(110_000));
        println!("FAIL  the test did not finish within 110 s");
        cleanup();
        exit(2);
    });

    let m = |i| unsafe { GetSystemMetrics(i) };
    let v = Area { x: m(SM_XVIRTUALSCREEN), y: m(SM_YVIRTUALSCREEN), w: m(SM_CXVIRTUALSCREEN), h: m(SM_CYVIRTUALSCREEN) };
    let child = start(&exe, &["/background"]).unwrap_or_else(|e| refuse(e));
    CHILD_PID.store(child.id(), SeqCst);
    let (pattern, active) = start_windows(v);
    if let Some(u) = &mut *UNDO.lock().unwrap() {
        u.windows = Some((pattern as _, active as _));
    }
    let scale = unsafe { GetDpiForWindow(pattern) } as f32 / 96.0;
    println!("{} ({} bytes), desktop {}x{} at {},{}, scale {scale}", exe.display(), exe.metadata().map_or(0, |m| m.len()), v.w, v.h, v.x, v.y);
    let mut c = Ctx {
        exe, child, pid: 0, main: null_mut(), pattern, active, v, scale,
        foreground: false, failed: 0, passed: 0, skipped: 0,
    };
    let done = catch_unwind(AssertUnwindSafe(|| {
        if let Err(e) = c.attach() {
            c.failed += 1;
            return println!("FAIL  start: {e}");
        }
        c.foreground = c.take_foreground();
        run(&mut c)
    }));
    cleanup();
    c.failed += done.is_err() as u32;
    println!("{} passed, {} failed, {} skipped in {:.1} s", c.passed, c.failed, c.skipped, started.elapsed().as_secs_f32());
    exit((c.failed > 0) as i32);
}
