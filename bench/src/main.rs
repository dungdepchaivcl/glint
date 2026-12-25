//! Black-box benchmark: drives the shipped glint.exe with posted messages and watches it from
//! outside. `glint-bench [path\to\glint.exe] [phase...]`, all phases by default.
//! Never sends real input. Takes the shared desktop lock for each phase, under a minute at a time.
use std::{
    fs, mem::zeroed, path::{Path, PathBuf}, ptr::{null, null_mut}, slice,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    time::{Duration, Instant},
};
use windows_sys::{
    core::{BOOL, PCWSTR},
    w,
    Wdk::System::SystemInformation::NtQuerySystemInformation,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{
            Console::SetConsoleCtrlHandler, DataExchange::*, JobObjects::*, Memory::*, Registry::*,
            Threading::*, WindowsProgramming::QueryProcessCycleTime,
        },
        UI::{HiDpi::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
};

const PHASES: [&str; 10] =
    ["probe", "start", "overlay", "typical", "full", "region", "screen", "drag", "idle", "idle10"];
const MAIN: PCWSTR = w!("GlintMain");
const OVERLAY: PCWSTR = w!("GlintOverlay");
const ACTION: u32 = WM_APP + 2;
const CF_DIB: u32 = 8;
const IDLE_S: u64 = 30;

// ---- waiting --------------------------------------------------------------------------------

/// Set by Ctrl+C. The next wait panics, so every guard below still cleans up.
static STOP: AtomicBool = AtomicBool::new(false);
unsafe extern "system" fn on_ctrl(_: u32) -> BOOL {
    STOP.store(true, Relaxed);
    1
}
fn check_stop() {
    if STOP.load(Relaxed) && !std::thread::panicking() {
        panic!("interrupted");
    }
}
/// Polls every 20 us without sleeping, because the result is timed. The pause keeps this loop from
/// fighting the measured process for the window manager's lock.
fn until(limit_ms: u64, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while !f() {
        check_stop();
        if t.elapsed() > Duration::from_millis(limit_ms) {
            return false;
        }
        let pause = Instant::now();
        while pause.elapsed() < Duration::from_micros(20) {
            std::hint::spin_loop();
        }
    }
    true
}
fn nap(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        check_stop();
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}
fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

// ---- things that must be put back -----------------------------------------------------------

/// Desktop lock plus registry values that keep the first-run window closed.
struct Desk {
    lock: PathBuf,
    /// (we wrote the values, the key itself is ours too)
    reg: (bool, bool),
}
const REG_KEY: PCWSTR = w!("Software\\Glint");
const VALUES: [PCWSTR; 4] = [w!("Region"), w!("Annotate"), w!("Screen"), w!("Window")];

impl Desk {
    unsafe fn take() -> Result<Desk, String> {
        let lock = Path::new(env!("CARGO_MANIFEST_DIR")).join("..\\target\\desktop.lock");
        while let Err(e) = fs::create_dir(&lock) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(format!("{}: {e}", lock.display()));
            }
            let age = fs::metadata(&lock).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a.as_secs() > 300) {
                let _ = fs::remove_dir(&lock);
            }
            nap(2000);
        }
        let mut d = Desk { lock, reg: (false, false) };
        if !FindWindowW(MAIN, null()).is_null() {
            return Err("Glint is already running. Exit it first; this will not touch it.".into());
        }
        let missing = |&v: &PCWSTR| {
            RegGetValueW(HKEY_CURRENT_USER, REG_KEY, v, RRF_RT_REG_DWORD, null_mut(), null_mut(), null_mut()) != 0
        };
        if VALUES.iter().all(missing) {
            let mut k = null_mut();
            let no_key = RegOpenKeyExW(HKEY_CURRENT_USER, REG_KEY, 0, KEY_READ, &mut k) != 0;
            RegCloseKey(k);
            d.reg = (true, no_key);
            for (i, &v) in VALUES.iter().enumerate() {
                // Ctrl+Alt+Shift+Win+F21..F24: same start-up work as the defaults, without
                // taking PrtSc away from whoever is using this PC.
                let key = 15u32 << 8 | VK_F21 as u32 + i as u32;
                RegSetKeyValueW(HKEY_CURRENT_USER, REG_KEY, v, REG_DWORD, &key as *const _ as _, 4);
            }
        }
        Ok(d)
    }
}
impl Drop for Desk {
    fn drop(&mut self) {
        unsafe {
            if self.reg.0 {
                for v in VALUES {
                    RegDeleteKeyValueW(HKEY_CURRENT_USER, REG_KEY, v);
                }
            }
            if self.reg.1 {
                RegDeleteKeyW(HKEY_CURRENT_USER, REG_KEY);
            }
        }
        let _ = fs::remove_dir(&self.lock);
    }
}

/// The user's clipboard: every memory-backed format, which includes text, HTML, files and images.
struct Clip {
    seq: u32,
    items: Vec<(u32, Vec<u8>)>,
}
unsafe fn open_clipboard(h: HWND) -> bool {
    until(500, || OpenClipboard(h) != 0)
}
impl Clip {
    unsafe fn new() -> Result<Clip, String> {
        let mut c = Clip { seq: !GetClipboardSequenceNumber(), items: Vec::new() };
        c.refresh().then_some(c).ok_or("cannot read the clipboard, so it could not be restored".into())
    }
    /// Reads it again if the user copied something since the last look.
    unsafe fn refresh(&mut self) -> bool {
        let seq = GetClipboardSequenceNumber();
        if seq == self.seq {
            return true;
        }
        if !open_clipboard(null_mut()) {
            return false;
        }
        self.items.clear();
        let mut f = EnumClipboardFormats(0);
        while f != 0 {
            let mut name = [0u16; 64];
            let n = GetClipboardFormatNameW(f, name.as_mut_ptr(), 64);
            let name = String::from_utf16_lossy(&name[..n as usize]);
            // GDI handles and live OLE pointers are not memory blocks.
            let skip = matches!(f, 2 | 3 | 9 | 14 | 0x80..=0x8E | 0x200..=0x3FF)
                || name == "DataObject" || name == "Ole Private Data";
            let mem = if skip { null_mut() } else { GetClipboardData(f) };
            let p = if mem.is_null() { null_mut() } else { GlobalLock(mem) };
            if !p.is_null() {
                self.items.push((f, slice::from_raw_parts(p as *const u8, GlobalSize(mem)).to_vec()));
                GlobalUnlock(mem);
            }
            f = EnumClipboardFormats(f);
        }
        CloseClipboard();
        self.seq = seq;
        true
    }
    /// Puts it back, unless the last writer was not our child.
    unsafe fn restore(&mut self, app: &App) {
        if pid_of(GetClipboardOwner()) != app.pid {
            return;
        }
        // The owner must be a window, and must be gone before the next program empties the clipboard.
        let nul = null_mut();
        let h = CreateWindowExW(0, w!("STATIC"), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, nul, nul, null());
        if open_clipboard(h) {
            EmptyClipboard();
            for (f, b) in &self.items {
                let mem = GlobalAlloc(GMEM_MOVEABLE, b.len());
                if !mem.is_null() {
                    std::ptr::copy_nonoverlapping(b.as_ptr(), GlobalLock(mem) as *mut u8, b.len());
                    GlobalUnlock(mem);
                    if SetClipboardData(*f, mem).is_null() {
                        GlobalFree(mem);
                    }
                }
            }
            CloseClipboard();
            self.seq = GetClipboardSequenceNumber();
        } else {
            eprintln!("WARNING: could not restore the clipboard");
        }
        DestroyWindow(h);
    }
}

// ---- the process under test -----------------------------------------------------------------

struct App {
    pid: u32,
    process: HANDLE,
    main: HWND,
}
unsafe fn pid_of(h: HWND) -> u32 {
    let mut pid = 0;
    GetWindowThreadProcessId(h, &mut pid);
    pid
}
/// True once the window's thread has answered, so everything sent or posted earlier is done.
unsafe fn ping(h: HWND) -> bool {
    let mut r = 0;
    SendMessageTimeoutW(h, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, 3000, &mut r) != 0
}
/// All pending input handled and all painting finished.
unsafe fn settle(h: HWND) -> bool {
    ping(h) && until(2000, || GetUpdateRect(h, null_mut(), 0) == 0) && ping(h)
}

impl App {
    /// Also returns ms until: window exists, answers WM_NULL, message loop waits for input.
    unsafe fn launch(exe: &Path, job: HANDLE) -> Result<(App, [f64; 3]), String> {
        let mut cmd: Vec<u16> = format!("\"{}\" /background\0", exe.display()).encode_utf16().collect();
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = zeroed();
        let t = Instant::now();
        if CreateProcessW(null(), cmd.as_mut_ptr(), null(), null(), 0, 0, null(), null(), &si, &mut pi) == 0 {
            return Err(format!("cannot start {}: {}", exe.display(), std::io::Error::last_os_error()));
        }
        let mut app = App { pid: pi.dwProcessId, process: pi.hProcess, main: null_mut() };
        CloseHandle(pi.hThread);
        let found = until(5000, || {
            app.main = FindWindowW(MAIN, null());
            !app.main.is_null()
        });
        let exists = ms(t);
        if !found || pid_of(app.main) != app.pid {
            app.main = null_mut();
            return Err("no GlintMain window from our own process".into());
        }
        let ok = ping(app.main);
        let answers = ms(t);
        let ok = ok && WaitForInputIdle(app.process, 5000) == 0;
        let idle = ms(t);
        // If this program dies, Windows ends the child too.
        AssignProcessToJobObject(job, app.process);
        if ok { Ok((app, [exists, answers, idle])) } else { Err("glint did not become ready".into()) }
    }
    unsafe fn cycles(&self) -> u64 {
        let mut c = 0;
        QueryProcessCycleTime(self.process, &mut c);
        c
    }
    unsafe fn post(&self, h: HWND, m: u32, wp: WPARAM, x: i32, y: i32) {
        PostMessageW(h, m, wp, (x & 0xFFFF | y << 16) as LPARAM);
    }
    /// Triggers a region capture. ms until: window created, shown but cloaked, uncloaked, chrome painted.
    unsafe fn open(&self) -> Option<(HWND, [f64; 4])> {
        let mut h = null_mut();
        let t = Instant::now();
        self.post(self.main, ACTION, 0, 0, 0);
        if !until(3000, || {
            h = FindWindowW(OVERLAY, null());
            !h.is_null()
        }) {
            return None;
        }
        let created = ms(t);
        let shown = until(3000, || IsWindowVisible(h) != 0);
        let cloaked = ms(t);
        let shown = shown && until(3000, || {
            let mut cloaked = 1u32;
            IsWindowVisible(h) != 0
                && DwmGetWindowAttribute(h, DWMWA_CLOAKED as _, &mut cloaked as *mut _ as _, 4) == 0
                && cloaked == 0
        });
        let visible = ms(t);
        let painted = settle(h);
        let done = ms(t);
        (shown && painted).then_some((h, [created, cloaked, visible, done]))
    }
    unsafe fn cancel(&self) {
        for _ in 0..10 {
            let h = FindWindowW(OVERLAY, null());
            if h.is_null() || pid_of(h) != self.pid {
                break;
            }
            self.post(h, WM_KEYDOWN, VK_ESCAPE as _, 0, 0);
            until(300, || IsWindow(h) == 0);
        }
        ping(self.main);
    }
    /// ms from `t` until: clipboard sequence changed, picture complete and clipboard closed, `h` gone.
    unsafe fn copied(&self, t: Instant, seq: u32, size: (i32, i32), h: HWND) -> Option<[f64; 3]> {
        let changed = until(3000, || GetClipboardSequenceNumber() != seq);
        let a = ms(t);
        let ready = until(3000, || IsClipboardFormatAvailable(CF_DIB) != 0 && GetOpenClipboardWindow() != self.main);
        let b = ms(t);
        let gone = until(3000, || IsWindow(h) == 0);
        let c = ms(t);
        (changed && ready && gone && clipboard_dib() == Some(size)).then_some([a, b, c])
    }
}
impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            if !self.main.is_null() {
                PostMessageW(self.main, WM_CLOSE, 0, 0);
            }
            if WaitForSingleObject(self.process, 2000) != WAIT_OBJECT_0 {
                TerminateProcess(self.process, 1);
            }
            CloseHandle(self.process);
        }
    }
}

/// Size of the picture on the clipboard.
unsafe fn clipboard_dib() -> Option<(i32, i32)> {
    if !open_clipboard(null_mut()) {
        return None;
    }
    let mem = GetClipboardData(CF_DIB);
    let p = if mem.is_null() { null() } else { GlobalLock(mem) as *const BITMAPINFOHEADER };
    let r = if p.is_null() { None } else { Some(((*p).biWidth, (*p).biHeight)) };
    if r.is_some() {
        GlobalUnlock(mem);
    }
    CloseClipboard();
    r
}

/// True when the hint bubble, which only the second paint draws, is on the window surface.
unsafe fn chrome_on_surface(h: HWND) -> bool {
    let (dpi, w) = (GetDpiForWindow(h) as i32, GetSystemMetrics(SM_CXSCREEN));
    let px = |v: i32| v * dpi / 96;
    let origin = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
    let dc = GetDC(h);
    let c = GetPixel(dc, (w - px(560)) / 2 + px(10) - origin.0, px(28 + 18) - origin.1);
    ReleaseDC(h, dc);
    // 0x00BBGGRR of the panel colour, 96 % opaque.
    [(c >> 16, 0x26), (c >> 8, 0x22), (c, 0x20)].iter().all(|&(v, p)| (v as u8 as i32 - p as i32).abs() <= 6)
}

/// Kernel accounting of one process. Reading it runs no code in that process.
#[derive(Default, Clone)]
struct Snap {
    pid: u32,
    threads: u32,
    switches: u64,
    cycles: u64,
    cpu_ms: f64,
    user_ms: f64,
    faults: u32,
    hard: u32,
    private: usize,
    ws: usize,
    ws_private: usize,
    peak_private: usize,
    peak_ws: usize,
    handles: u32,
}
/// ponytail: SYSTEM_PROCESS_INFORMATION offsets for 64-bit Windows, stable since Windows 7.
unsafe fn snap(want: impl Fn(u32, &str) -> bool) -> Option<Snap> {
    let mut buf = vec![0u64; 1 << 17];
    while NtQuerySystemInformation(5, buf.as_mut_ptr() as _, buf.len() as u32 * 8, null_mut()) as u32 == 0xC0000004 {
        buf = vec![0; buf.len() * 2];
    }
    let mut p = buf.as_ptr() as *const u8;
    loop {
        let u4 = |o: usize| *(p.add(o) as *const u32);
        let u8_ = |o: usize| *(p.add(o) as *const u64);
        let name = u8_(64) as *const u16;
        let name = if name.is_null() { String::new() } else {
            String::from_utf16_lossy(slice::from_raw_parts(name, (u4(56) & 0xFFFF) as usize / 2))
        };
        if want(u8_(80) as u32, &name) {
            let n = u4(4);
            return Some(Snap {
                pid: u8_(80) as u32,
                threads: n,
                switches: (0..n as usize).map(|i| u4(256 + 80 * i + 64) as u64).sum(),
                cycles: u8_(24),
                user_ms: u8_(40) as f64 / 1e4,
                cpu_ms: (u8_(40) + u8_(48)) as f64 / 1e4,
                faults: u4(128),
                hard: u4(16),
                private: u8_(200) as usize,
                ws: u8_(144) as usize,
                ws_private: u8_(8) as usize,
                peak_private: u8_(192) as usize,
                peak_ws: u8_(136) as usize,
                handles: u4(96),
            });
        }
        if u4(0) == 0 {
            return None;
        }
        p = p.add(u4(0) as usize);
    }
}

// ---- statistics -----------------------------------------------------------------------------

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    if s.is_empty() { return f64::NAN; }
    (s[(s.len() - 1) / 2] + s[s.len() / 2]) / 2.0
}
/// Nearest rank, so with fewer than 20 samples this is the maximum.
fn p95(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    if s.is_empty() { return f64::NAN; }
    s[(s.len() * 95).div_ceil(100) - 1]
}
#[test]
fn stats() {
    let v: Vec<f64> = (1..=40).rev().map(f64::from).collect();
    assert_eq!((median(&v), p95(&v)), (20.5, 38.0));
    assert_eq!((median(&[3.0, 1.0, 2.0]), p95(&[3.0, 1.0, 2.0])), (2.0, 3.0));
}

static INPUTS: AtomicU32 = AtomicU32::new(0);
static LOST: AtomicU32 = AtomicU32::new(0);
unsafe fn last_input() -> u32 {
    let mut i = LASTINPUTINFO { cbSize: 8, dwTime: 0 };
    GetLastInputInfo(&mut i);
    i.dwTime
}
/// Runs `f` until it gave `n` results, at most n + 10 times. Counts failures and real user input.
unsafe fn collect<const K: usize>(n: usize, mut f: impl FnMut() -> Option<[f64; K]>) -> [Vec<f64>; K] {
    let mut out = [const { Vec::new() }; K];
    for _ in 0..n + 10 {
        if out[0].len() == n {
            break;
        }
        let input = last_input();
        match f() {
            Some(r) => out.iter_mut().zip(r).for_each(|(v, x)| v.push(x)),
            None => _ = LOST.fetch_add(1, Relaxed),
        }
        INPUTS.fetch_add((last_input() != input) as u32, Relaxed);
    }
    out
}
/// (idle, total) time of all processors.
unsafe fn system_times() -> (u64, u64) {
    let mut t: [FILETIME; 3] = zeroed();
    let [i, k, u] = &mut t;
    GetSystemTimes(i, k, u);
    let [i, k, u] = t.map(|f| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64);
    (i, k + u) // kernel time includes idle time
}

// ---- measurements ---------------------------------------------------------------------------

#[derive(Default)]
struct Report {
    rows: Vec<String>,
    columns: Vec<(&'static str, Vec<(&'static str, String)>)>,
    notes: Vec<String>,
}
impl Report {
    fn row(&mut self, name: &str, v: &[f64]) {
        self.rows.push(format!("| {name} | {:.2} | {:.2} | {} |", median(v), p95(v), v.len()));
    }
    unsafe fn column(&mut self, name: &'static str, app: &App, s: &Snap, idle: Option<[f64; 3]>) {
        let mb = |b: usize| format!("{:.2}", b as f64 / 1048576.0);
        let gui = |f| GetGuiResources(app.process, f);
        let i = |k: usize, d: usize| idle.map_or("-".into(), |v| format!("{:.*}", d, v[k]));
        self.columns.push((name, vec![
            ("CPU time in 30 s, ms (GetProcessTimes)", i(0, 2)),
            ("Cycles in 30 s (QueryProcessCycleTime)", i(1, 0)),
            ("Context switches in 30 s", i(2, 0)),
            ("Threads", s.threads.to_string()),
            ("Private bytes, MB", mb(s.private)),
            ("Working set, MB", mb(s.ws)),
            ("Private working set, MB", mb(s.ws_private)),
            ("Peak private bytes so far, MB", mb(s.peak_private)),
            ("Peak working set so far, MB", mb(s.peak_ws)),
            ("Handles", s.handles.to_string()),
            ("GDI / USER objects", format!("{} / {}", gui(GR_GDIOBJECTS), gui(GR_USEROBJECTS))),
        ]));
    }
}
unsafe fn idle(app: &App) -> (Snap, [f64; 3]) {
    let get = || snap(|p, _| p == app.pid).unwrap_or_default();
    let (a, c) = (get(), app.cycles());
    nap(IDLE_S * 1000);
    let (d, b) = (app.cycles() - c, get());
    let r = [b.cpu_ms - a.cpu_ms, d as f64, (b.switches as i64 - a.switches as i64).max(0) as f64];
    (b, r)
}

/// Selects (x, y)..=(x + w - 1, y + h - 1) by posted drag and times the release.
unsafe fn drag_copy(app: &App, clip: &mut Clip, r: (i32, i32, i32, i32)) -> Option<[f64; 3]> {
    clip.refresh();
    let run = || {
        let (h, _) = app.open()?;
        let (x1, y1) = (r.0 + r.2 - 1, r.1 + r.3 - 1);
        app.post(h, WM_LBUTTONDOWN, 1, r.0, r.1);
        app.post(h, WM_MOUSEMOVE, 1, x1, y1);
        if !settle(h) {
            return None;
        }
        let seq = GetClipboardSequenceNumber();
        let t = Instant::now();
        app.post(h, WM_LBUTTONUP, 0, x1, y1);
        app.copied(t, seq, (r.2, r.3), h)
    };
    let out = run();
    app.cancel();
    clip.restore(app);
    toast_gone();
    out
}
/// Also leaves time for the trim after a copy. Builds that confirm copies show a bubble first.
unsafe fn toast_gone() {
    nap(100);
    for _ in 0..60 {
        if FindWindowW(w!("GlintToast"), null()).is_null() {
            break;
        }
        nap(50);
    }
    nap(100);
}

unsafe fn run() -> Result<(), String> {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    SetConsoleCtrlHandler(Some(on_ctrl), 1);
    let mut exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("..\\target\\release\\glint.exe");
    let mut only = Vec::new();
    for a in std::env::args().skip(1) {
        if a.to_lowercase().ends_with(".exe") {
            exe = a.into();
        } else if PHASES.contains(&&*a) {
            only.push(a);
        } else {
            return Err(format!("unknown argument {a}; phases are {PHASES:?}"));
        }
    }
    let exe = fs::canonicalize(&exe).map_err(|e| format!("{}: {e}", exe.display()))?;
    let exe = PathBuf::from(exe.to_string_lossy().trim_start_matches(r"\\?\"));
    let size = fs::metadata(&exe).map_err(|e| e.to_string())?.len();

    let job = CreateJobObjectW(null(), null());
    let mut lim: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
    lim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    SetInformationJobObject(job, JobObjectExtendedLimitInformation, &lim as *const _ as _, size_of_val(&lim) as u32);

    // Cycle counters tick with the time-stamp counter, whatever the core clock is.
    let (t, c) = (Instant::now(), std::arch::x86_64::_rdtsc());
    until(100, || false);
    let per_ms = (std::arch::x86_64::_rdtsc() - c) as f64 / ms(t);

    let m = |i| GetSystemMetrics(i);
    let (vw, vh) = (m(SM_CXVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN));
    let mut rep = Report::default();
    for phase in PHASES {
        if !only.is_empty() && !only.iter().any(|o| o == phase) {
            continue;
        }
        eprintln!("{phase} ...");
        let _desk = Desk::take()?;
        let (inputs, lost) = (INPUTS.load(Relaxed), LOST.load(Relaxed));
        let (busy, t) = (system_times(), Instant::now());
        match phase {
            "probe" => {
                // The same GDI calls as Glint's grab, in this process, for comparison.
                let v = collect(30, || {
                    nap(50);
                    let mut bi: BITMAPINFO = zeroed();
                    bi.bmiHeader = BITMAPINFOHEADER { biSize: 40, biWidth: vw, biHeight: -vh, biPlanes: 1, biBitCount: 32, ..zeroed() };
                    let mut bits = null_mut();
                    let t = Instant::now();
                    let dc = CreateCompatibleDC(null_mut());
                    let bmp = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                    let old = SelectObject(dc, bmp);
                    let screen = GetDC(null_mut());
                    let blt = || BitBlt(dc, 0, 0, vw, vh, screen, m(SM_XVIRTUALSCREEN), m(SM_YVIRTUALSCREEN), SRCCOPY) != 0;
                    let ok = blt();
                    let first = ms(t);
                    let t = Instant::now();
                    let ok = blt() && ok;
                    let again = ms(t);
                    ReleaseDC(null_mut(), screen);
                    SelectObject(dc, old);
                    DeleteObject(bmp);
                    DeleteDC(dc);
                    ok.then_some([first, again])
                });
                rep.row("Reference: screen BitBlt into a new bitmap, in the bench process", &v[0]);
                rep.row("Reference: same BitBlt again into the same bitmap", &v[1]);
            }
            "start" => {
                let mut starts = [const { Vec::new() }; 3];
                let mut err = None;
                let first = collect(15, || {
                    if err.is_some() {
                        return None;
                    }
                    let (app, s) = match App::launch(&exe, job) {
                        Ok(x) => x,
                        Err(e) => {
                            err = Some(e);
                            return None;
                        }
                    };
                    starts.iter_mut().zip(s).for_each(|(v, x)| v.push(x));
                    nap(400);
                    let r = app.open().map(|x| x.1);
                    app.cancel();
                    nap(200);
                    r
                });
                if let Some(e) = err {
                    return Err(e);
                }
                for (v, what) in starts.iter().zip(["window exists", "window answers WM_NULL", "message loop idle, hotkeys live"]) {
                    rep.row(&format!("Process start -> {what}"), v);
                }
                rep.notes.push(format!("very first launch of the run: {:.2} ms to idle", starts[2][0]));
                for (v, what) in first.iter().zip(["window created", "shown, still cloaked", "visible and uncloaked", "full paint done"]) {
                    rep.row(&format!("First capture of a process -> overlay {what}"), v);
                }
            }
            "overlay" => {
                let (app, _) = App::launch(&exe, job)?;
                nap(500);
                app.open();
                app.cancel();
                let me = || snap(|p, _| p == app.pid).unwrap_or_default();
                let (mut seen, mut front) = (0, 0);
                let mut sample = |wait: u64| {
                    nap(wait);
                    let a = me();
                    let c = app.cycles();
                    let r = app.open();
                    let cpu = (app.cycles() - c) as f64 / per_ms;
                    let b = me();
                    if let Some((h, _)) = r {
                        seen += chrome_on_surface(h) as i32;
                        front += (GetForegroundWindow() == h) as i32;
                    }
                    app.cancel();
                    r.map(|(_, t)| [t[0], t[1], t[2], t[3], cpu, (b.faults - a.faults) as f64, (b.hard - a.hard) as f64])
                };
                let a = me();
                let later = collect(40, || sample(250));
                let b = me();
                rep.notes.push(format!(
                    "whole later capture incl. cancel and trim, mean CPU: {:.1} ms user + {:.1} ms kernel",
                    (b.user_ms - a.user_ms) / 40.0,
                    (b.cpu_ms - b.user_ms - a.cpu_ms + a.user_ms) / 40.0
                ));
                let slept = collect(6, || sample(5000));
                for (set, v) in [("Later capture", &later), ("Capture after 5 s idle", &slept)] {
                    for (v, what) in v.iter().zip([
                        "overlay window created", "overlay shown, still cloaked", "overlay visible and uncloaked", "overlay full paint done",
                        "CPU ms used by glint", "page faults (count)", "hard faults (count)",
                    ]) {
                        rep.row(&format!("{set} -> {what}"), v);
                    }
                }
                rep.notes.push(format!(
                    "of the 46 captures in this phase, the hint panel was on the window surface at \"full paint done\" in {seen}, the overlay was foreground in {front}"
                ));
            }
            "typical" | "full" | "region" => {
                let (app, _) = App::launch(&exe, job)?;
                let mut clip = Clip::new()?;
                nap(500);
                let (w, h) = match phase {
                    "typical" => (800, 500),
                    "full" => (vw, vh),
                    _ => (400, 300),
                };
                let r = ((vw - w) / 2, (vh - h) / 2, w, h);
                let v = collect(20, || drag_copy(&app, &mut clip, r));
                for (v, what) in v.iter().zip(["clipboard sequence changed", "clipboard readable", "overlay gone, focus returned"]) {
                    rep.row(&format!("Release {}x{} -> {what}", r.2, r.3), v);
                }
            }
            "screen" => {
                let (app, _) = App::launch(&exe, job)?;
                let mut clip = Clip::new()?;
                nap(500);
                let mut p: POINT = zeroed();
                GetCursorPos(&mut p);
                let mut mi: MONITORINFO = zeroed();
                mi.cbSize = size_of::<MONITORINFO>() as u32;
                GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut mi);
                let r = mi.rcMonitor;
                let v = collect(20, || {
                    clip.refresh();
                    let seq = GetClipboardSequenceNumber();
                    let t = Instant::now();
                    app.post(app.main, ACTION, 2, 0, 0);
                    let out = app.copied(t, seq, (r.right - r.left, r.bottom - r.top), null_mut());
                    clip.restore(&app);
                    toast_gone();
                    out
                });
                rep.row("Full-screen action -> clipboard sequence changed", &v[0]);
                rep.row("Full-screen action -> clipboard readable", &v[1]);
            }
            "drag" => {
                let (app, _) = App::launch(&exe, job)?;
                nap(1500);
                let dwm = snap(|_, n| n == "dwm.exe").map_or(0, |s| s.pid);
                let dwm_cycles = || snap(|p, _| p == dwm).map_or(0, |s| s.cycles);
                for (what, w, h, button) in [("full-screen region", vw, vh, true), ("400x300 region", 400, 300, true), ("hover, no button", 400, 300, false)] {
                    let mut open = None;
                    let v = collect(3, || {
                        nap(300);
                        let mut run = || {
                            let (h_, _) = app.open()?;
                            nap(200);
                            if open.is_none() {
                                open = snap(|p, _| p == app.pid);
                                if button && w == vw {
                                    rep.column("overlay open", &app, open.as_ref()?, None);
                                }
                            }
                            let d = dwm_cycles();
                            nap(1200);
                            let base = dwm_cycles() - d;
                            let (x, y) = if w == vw { (0, 0) } else { (vw / 2 - 200, vh / 2 - 150) };
                            app.post(h_, if button { WM_LBUTTONDOWN } else { WM_MOUSEMOVE }, button as _, x, y);
                            if !settle(h_) {
                                return None;
                            }
                            let (c, d, t) = (app.cycles(), dwm_cycles(), Instant::now());
                            for i in 1..=300 {
                                app.post(h_, WM_MOUSEMOVE, button as _, x + i * (w - 1) / 300, y + i * (h - 1) / 300);
                                let due = Duration::from_millis(4 * i as u64);
                                std::thread::sleep(due.saturating_sub(t.elapsed()));
                            }
                            let sent = ms(t);
                            if !settle(h_) {
                                return None;
                            }
                            let late = ms(t) - sent;
                            let cpu = |c: u64| c as f64 / per_ms / 300.0;
                            Some([cpu(app.cycles() - c), cpu((dwm_cycles() - d).saturating_sub(base)), late])
                        };
                        let r = run();
                        app.cancel();
                        r
                    });
                    rep.row(&format!("Mouse move, {what}: glint CPU ms per move"), &v[0]);
                    rep.row(&format!("Mouse move, {what}: added dwm.exe CPU ms per move"), &v[1]);
                    rep.row(&format!("Mouse move, {what}: backlog after move 300, ms"), &v[2]);
                }
            }
            "idle" => {
                let (app, _) = App::launch(&exe, job)?;
                nap(1000);
                let (s, v) = idle(&app);
                rep.column("idle after start", &app, &s, Some(v));
            }
            _ => {
                let (app, _) = App::launch(&exe, job)?;
                let mut clip = Clip::new()?;
                nap(500);
                collect(10, || drag_copy(&app, &mut clip, (0, 0, vw, vh)));
                nap(1000);
                let (s, v) = idle(&app);
                rep.column("idle after 10 captures", &app, &s, Some(v));
            }
        }
        let (i, all) = system_times();
        rep.notes.push(format!(
            "{phase}: {:.0} s, PC {:.0} % busy, {} samples with real mouse/keyboard input, {} samples discarded",
            t.elapsed().as_secs_f64(),
            100.0 - 100.0 * (i - busy.0) as f64 / (all - busy.1).max(1) as f64,
            INPUTS.load(Relaxed) - inputs,
            LOST.load(Relaxed) - lost
        ));
    }

    println!("glint.exe: {size} bytes. Desktop {vw}x{vh}. Times in ms unless stated; p95 is nearest rank (the maximum below 20 samples).\n");
    println!("| Measure | median | p95 | n |\n|---|---:|---:|---:|");
    rep.rows.iter().for_each(|r| println!("{r}"));
    rep.columns.sort_by_key(|c| c.0 == "overlay open");
    if let Some((_, first)) = rep.columns.first() {
        println!("\n| Resources | {} |\n|---|{}", rep.columns.iter().map(|c| c.0).collect::<Vec<_>>().join(" | "), "---:|".repeat(rep.columns.len()));
        for i in 0..first.len() {
            println!("| {} | {} |", rep.columns[0].1[i].0, rep.columns.iter().map(|c| &*c.1[i].1).collect::<Vec<_>>().join(" | "));
        }
    }
    println!();
    rep.notes.iter().for_each(|n| println!("- {n}"));
    Ok(())
}

fn main() {
    if let Err(e) = unsafe { run() } {
        eprintln!("{e}");
        std::process::exit(2);
    }
}
