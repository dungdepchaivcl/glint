//! Records a region, and what the PC plays, to an MP4 in the Videos folder.
//!
//! This runs in a process of its own, `glint.exe /record left top right bottom`, which ends with the
//! recording. Video drivers leave tens of megabytes behind, and if one crashes Glint keeps running.
use crate::{
    com, gfx::*, monitor_info, output, overlay::clamp_move, register_class,
    startup::{release, Obj}, wide, zeroed,
};
use core::{
    arch::x86_64::*,
    ffi::c_void,
    ptr::{copy_nonoverlapping, null, null_mut, write_bytes},
};
use windows_sys::{
    core::{GUID, HRESULT, PCWSTR},
    w,
    Win32::{
        Foundation::*,
        Globalization::lstrcmpW,
        Graphics::{Dwm::*, Gdi::*},
        Storage::FileSystem::{DeleteFileW, GetDiskFreeSpaceExW},
        System::{
            Com::*, LibraryLoader::*, Performance::*, SystemInformation::GetTickCount64, Threading::*,
        },
        UI::{Shell::*, WindowsAndMessaging::*},
    },
};

const CLASS: PCWSTR = w!("GlintRecord");
/// The first picture is being taken.
const WM_STARTED: u32 = WM_APP;
const RED_REF: COLORREF = 0x303BFF;

// ---- in Glint itself ------------------------------------------------------------------------

pub unsafe fn is_on() -> bool {
    !FindWindowW(CLASS, null()).is_null()
}

pub unsafe fn stop() {
    PostMessageW(FindWindowW(CLASS, null()), WM_CLOSE, 0, 0);
}

pub unsafe fn start(r: &RECT) {
    let (mut exe, mut line) = ([0u16; 1024], [0u16; 128]);
    GetModuleFileNameW(null_mut(), exe.as_mut_ptr(), 1024);
    let fmt = w!("glint /record %d %d %d %d");
    wsprintfW(line.as_mut_ptr(), fmt, r.left, r.top, r.right, r.bottom);
    let mut si: STARTUPINFOW = zeroed();
    si.cb = size_of::<STARTUPINFOW>() as u32;
    // No busy pointer: it would end up in the video.
    si.dwFlags = STARTF_FORCEOFFFEEDBACK;
    let mut p: PROCESS_INFORMATION = zeroed();
    if CreateProcessW(exe.as_ptr(), line.as_mut_ptr(), null(), null(), 0, 0, null(), null(), &si, &mut p) == 0 {
        return output::toast(&wide(FAILED), 3000);
    }
    CloseHandle(p.hThread);
    CloseHandle(p.hProcess);
}

// ---- in the recording process ---------------------------------------------------------------

const FAILED: &str = "Windows could not record this region.";
static mut AREA: RECT = unsafe { zeroed() };
static mut FOLDER: [u16; 260] = [0; 260];
static mut PATH: [u16; 400] = [0; 400];
static mut BUTTON: HWND = null_mut();
static mut BORDER: HWND = null_mut();
static mut STOP: HANDLE = null_mut();
static mut WORKER: HANDLE = null_mut();
/// Tick count at the first picture, 0 before.
static mut SINCE: u64 = 0;

/// What the encoder accepts: even sizes from 48 pixels on.
pub fn fit(r: &RECT, lim: &RECT) -> RECT {
    let (w, h) = ((wd(r) & !1).max(48), (ht(r) & !1).max(48));
    clamp_move(&rect(r.left, r.top, r.left + w, r.top + h), 0, 0, lim)
}

pub unsafe fn run(args: &str) {
    let mut n = args.split(' ').map(|v| v.parse().unwrap_or(0));
    let mut next = || n.next().unwrap_or(0);
    AREA = fit(&rect(next(), next(), next(), next()), &crate::screen_rect());

    let (id, mut name) = ((CSIDL_MYVIDEO | CSIDL_FLAG_CREATE) as i32, [0u16; 300]);
    SHGetFolderPathW(null_mut(), id, null_mut(), 0, FOLDER.as_mut_ptr());
    wsprintfW(name.as_mut_ptr(), w!("%s\\Recording"), FOLDER.as_ptr());
    output::dated(PATH.as_mut_ptr(), name.as_ptr(), w!(".mp4"));

    show();
    STOP = CreateEventW(null(), 1, 0, null());
    WORKER = CreateThread(null(), 0, Some(work), null(), 0, null_mut());
    let mut m: MSG = zeroed();
    while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
        DispatchMessageW(&m);
    }
    // The bubble outlives the recording.
    while !output::TOAST.is_null() && GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
        DispatchMessageW(&m);
    }
}

/// A red border around the region and a button below it. Neither is part of the video.
unsafe fn show() {
    let (m, dpi) = monitor_info(MonitorFromRect(&AREA, MONITOR_DEFAULTTONEAREST));
    let px = |v: i32| v * dpi / 96;
    let window = |class, title, ex, r: &RECT| {
        let ex = ex | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
        let (inst, nul) = (GetModuleHandleW(null()), null_mut());
        let h = CreateWindowExW(ex, class, title, WS_POPUP, r.left, r.top, wd(r), ht(r), nul, nul, inst, null());
        SetLayeredWindowAttributes(h, 0, 255, LWA_ALPHA);
        SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
        h
    };

    let t = px(3);
    let out = inflate(&AREA, t);
    register_class(w!("GlintBorder"), Some(DefWindowProcW), CreateSolidBrush(RED_REF));
    BORDER = window(w!("GlintBorder"), w!(""), WS_EX_TRANSPARENT, &out);
    let ring = CreateRectRgn(0, 0, wd(&out), ht(&out));
    CombineRgn(ring, ring, CreateRectRgn(t, t, wd(&out) - t, ht(&out) - t), RGN_DIFF);
    SetWindowRgn(BORDER, ring, 0);

    let (w, h, gap) = (px(116), px(34), px(10));
    let x = ((AREA.left + AREA.right - w) / 2).min(m.right - w - gap).max(m.left + gap);
    let mut y = AREA.bottom + gap;
    if y + h > m.bottom {
        y = AREA.top - gap - h;
    }
    if y < m.top {
        // The region fills the screen: stay clear of the taskbar.
        y = AREA.bottom.min(m.bottom) - px(58) - h;
    }
    register_class(CLASS, Some(proc), null_mut());
    BUTTON = window(CLASS, w!("Stop recording"), 0, &rect(x, y, x + w, y + h));
    let round = DWMWCP_ROUND;
    DwmSetWindowAttribute(BUTTON, DWMWA_WINDOW_CORNER_PREFERENCE as _, &round as *const _ as _, 4);
    // Owns the clipboard while the finished video is put there.
    crate::MAIN = BUTTON;
    ShowWindow(BORDER, SW_SHOWNOACTIVATE);
    ShowWindow(BUTTON, SW_SHOWNOACTIVATE);
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_PAINT => paint(h),
        WM_STARTED => {
            SINCE = GetTickCount64();
            SetTimer(h, 1, 500, None);
            InvalidateRect(h, null(), 0);
        }
        WM_TIMER => {
            InvalidateRect(h, null(), 0);
        }
        WM_LBUTTONUP | WM_CLOSE => finish(),
        // Signing out, or going to sleep.
        WM_ENDSESSION if wp != 0 => finish(),
        WM_POWERBROADCAST if wp == PBT_APMSUSPEND as usize => finish(),
        _ => return DefWindowProcW(h, m, wp, lp),
    }
    0
}

unsafe fn paint(h: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(h, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(h, &mut r);
    let fill = |r: &RECT, c| {
        let b = CreateSolidBrush(c);
        FillRect(dc, r, b);
        DeleteObject(b);
    };
    fill(&r, crate::PANEL_REF);
    let (side, mid) = (ht(&r) / 3, ht(&r) / 2);
    let x = ht(&r) * 2 / 5;
    if SINCE != 0 {
        fill(&rect(x, mid - side / 2, x + side, mid - side / 2 + side), RED_REF);
    }
    let mut s = [0u16; 32];
    let secs = ((GetTickCount64() - SINCE) / 1000) as i32;
    let fmt = if SINCE == 0 { w!("Starting\u{2026}") } else { w!("Stop  %d:%02d") };
    wsprintfW(s.as_mut_ptr(), fmt, secs / 60, secs % 60);
    let font = crate::ui_font(crate::window_dpi(h), 10);
    let old = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT as _);
    SetTextColor(dc, 0xF2F2F2);
    if SINCE != 0 {
        r.left = x + side;
    }
    DrawTextW(dc, s.as_ptr(), -1, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    SelectObject(dc, old);
    DeleteObject(font);
    EndPaint(h, &ps);
}

/// Completes the file before returning, because Windows may end the process right afterwards.
unsafe fn finish() {
    ShowWindow(BORDER, SW_HIDE);
    ShowWindow(BUTTON, SW_HIDE);
    SetEvent(STOP);
    WaitForSingleObject(WORKER, 20_000);
    let mut code = 0;
    GetExitCodeThread(WORKER, &mut code);
    let s = match code {
        COMPLETE if output::copy_file(&PATH) => "Video saved in your Videos folder. Ctrl+V pastes it.",
        COMPLETE => "Video saved in your Videos folder.",
        CUT_SHORT => "Recording stopped early. The video so far is in your Videos folder.",
        _ => {
            DeleteFileW(PATH.as_ptr());
            FAILED
        }
    };
    output::toast(&wide(s), 3000);
    DestroyWindow(BUTTON);
    PostQuitMessage(0);
}

// ---- capturing and encoding, on a second thread ---------------------------------------------

const COMPLETE: u32 = 1;
const CUT_SHORT: u32 = 2;
/// Media Foundation counts in 100 ns.
const SECOND: i64 = 10_000_000;
const FPS: i64 = 30;
/// Sound is 16-bit stereo, so one frame has 4 bytes.
const HZ: i64 = 48_000;

const fn guid(v: u128) -> GUID {
    GUID::from_u128(v)
}
const fn format(v: u32) -> GUID {
    guid((v as u128) << 96 | 0x0010_8000_00aa00389b71)
}
const MAJOR_TYPE: GUID = guid(0x48eba18e_f8c9_4687_bf11_0a74c9f96a8f);
const SUBTYPE: GUID = guid(0xf7e34c9a_42e8_4714_b74b_cb29d72c35e5);
const AVG_BITRATE: GUID = guid(0x20332624_fb0d_4d9e_bd0d_cbf6786c102e);
const INTERLACE_MODE: GUID = guid(0xe2724bb8_e676_4806_b4b2_a8d6efb44ccd);
const FRAME_SIZE: GUID = guid(0x1652c33d_d6b2_4012_b834_72030849a37d);
const FRAME_RATE: GUID = guid(0xc459a2e8_3d2c_4e44_b132_fee5156c7bb0);
const PIXEL_ASPECT: GUID = guid(0xc6376a1e_8d0a_4027_be45_6d9a0ad39bb6);
const H264_PROFILE: GUID = guid(0xad76a80b_2d5c_4e0b_b375_64e520137036);
const YUV_MATRIX: GUID = guid(0x3e23d450_2c75_4d25_a00e_b91670d12327);
const PRIMARIES: GUID = guid(0xdbfbe4d7_0740_4ee0_8192_850ab0e21935);
const TRANSFER: GUID = guid(0x5fb0fce9_be5c_4935_a811_ec838f8eed93);
const RANGE: GUID = guid(0xc21b8ee5_b956_4071_8daf_325edf5cab11);
const USE_GPU: GUID = guid(0xa634a91c_822b_41b9_a494_4de4643612b0);
const RATE_CONTROL: GUID = guid(0x1c0608e9_370c_4710_8a58_cb6181c42423);
const QUALITY: GUID = guid(0xfcbf57a3_7ea5_4b0c_9644_69b40c39c391);
const VIDEO: GUID = format(0x73646976);
const H264: GUID = format(0x34363248);
const NV12: GUID = format(0x3231564E);
const AUDIO: GUID = format(0x73647561);
const AAC: GUID = format(0x1610);
const PCM: GUID = format(1);
const CHANNELS: GUID = guid(0x37e48bf5_645e_4c5b_89de_ada9e29b696a);
const SAMPLE_RATE: GUID = guid(0x5faeeae7_0290_4c31_9e8a_c534f68d9dba);
const BYTES_PER_SECOND: GUID = guid(0x1aab75c8_cfef_451c_ab95_ac034b8e1731);
const BLOCK: GUID = guid(0x322de230_9eeb_43bd_ab7a_ff412251541d);
const BITS: GUID = guid(0xf2deb57f_40fa_4764_aa33_ed4f2d1ff669);

#[link(name = "mfplat")]
extern "system" {
    fn MFStartup(version: u32, flags: u32) -> HRESULT;
    fn MFCreateAttributes(out: *mut Obj, size: u32) -> HRESULT;
    fn MFCreateMediaType(out: *mut Obj) -> HRESULT;
    fn MFCreateSample(out: *mut Obj) -> HRESULT;
    fn MFCreateMemoryBuffer(bytes: u32, out: *mut Obj) -> HRESULT;
}
#[link(name = "mfreadwrite")]
extern "system" {
    fn MFCreateSinkWriterFromURL(url: PCWSTR, stream: Obj, opts: Obj, out: *mut Obj) -> HRESULT;
}
#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(id: *const GUID, out: *mut Obj) -> HRESULT;
}
#[link(name = "d3d11")]
extern "system" {
    fn D3D11CreateDevice(
        adapter: Obj, kind: i32, software: HMODULE, flags: u32, levels: *const i32, n: u32, sdk: u32,
        device: *mut Obj, level: *mut i32, context: *mut Obj,
    ) -> HRESULT;
}

fn ok(r: HRESULT) -> Option<()> {
    (r >= 0).then_some(())
}

unsafe fn now() -> i64 {
    let (mut t, mut f) = (0, 0);
    QueryPerformanceCounter(&mut t);
    QueryPerformanceFrequency(&mut f);
    (t as f64 * SECOND as f64 / f as f64) as i64
}

unsafe extern "system" fn work(_: *mut c_void) -> u32 {
    CoInitializeEx(null(), COINIT_MULTITHREADED as u32);
    let code = match record() {
        Some(true) => COMPLETE,
        Some(false) => CUT_SHORT,
        None => 0,
    };
    // Ends the recording if it was not the user who did.
    PostMessageW(BUTTON, WM_CLOSE, 0, 0);
    code
}

/// None: there is no usable file. False: it ends before the user wanted it to.
unsafe fn record() -> Option<bool> {
    // The N editions of Windows come without it.
    if LoadLibraryW(w!("mfreadwrite.dll")).is_null() {
        return None;
    }
    ok(MFStartup(0x20070, 1))?;
    let mut eye = Eye::new()?;
    let mut ear = Ear { tap: Tap::follow(None), done: 0, check: SECOND };
    let sink = open_sink(true).or_else(|| open_sink(false))?;
    let tick = CreateWaitableTimerExW(
        null(), null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS,
    );
    SetWaitableTimer(tick, &0, (1000 / FPS) as i32, None, null(), 0);
    let zero = now();
    PostMessageW(BUTTON, WM_STARTED, 0, 0);
    let (mut last, mut good, mut stop) = (-SECOND, true, false);
    while good && !stop {
        stop = WaitForMultipleObjects(2, [STOP, tick].as_ptr(), 0, INFINITE) == WAIT_OBJECT_0;
        let t = now() - zero;
        good = ear.pass_on(sink, zero, t, stop).is_some();
        // A still screen needs few pictures; the one at the end fixes the length of the video.
        if good && eye.look(stop || t - last >= SECOND / 2) {
            let (w, h) = (eye.pic.w as usize, eye.pic.h as usize);
            let fill = |p| nv12(eye.pic.bits, w, h, p);
            good = write(sink, 0, t, SECOND / FPS, w * h * 3 / 2, fill).is_some() && has_room();
            last = t;
        }
    }
    let r = com!(sink, 11, ()); // Finalize
    // Closes the file, so a useless one can be deleted.
    release(sink);
    ok(r)?;
    Some(good)
}

/// An MP4 is lost if its index at the end cannot be written, so stop while there is space for it.
unsafe fn has_room() -> bool {
    let mut free = u64::MAX;
    GetDiskFreeSpaceExW(FOLDER.as_ptr(), &mut free, null_mut(), null_mut());
    free > 100 << 20
}

unsafe fn set(o: Obj, key: &GUID, v: u32) {
    com!(o, 21, (*const GUID, u32), key, v);
}
unsafe fn set_pair(o: Obj, key: &GUID, a: u32, b: u32) {
    com!(o, 22, (*const GUID, u64), key, (a as u64) << 32 | b as u64);
}

unsafe fn media_type(kind: &GUID, sub: &GUID, values: &[(&GUID, u32)]) -> Option<Obj> {
    let mut t = null_mut();
    ok(MFCreateMediaType(&mut t))?;
    for (key, v) in [(&MAJOR_TYPE, kind), (&SUBTYPE, sub)] {
        com!(t, 24, (*const GUID, *const GUID), key, v);
    }
    for &(key, v) in values {
        set(t, key, v);
    }
    Some(t)
}

unsafe fn picture_type(sub: &GUID) -> Option<Obj> {
    // Progressive; BT.709 with 16 to 235, as `nv12` writes it and every player expects it.
    let look = [(&INTERLACE_MODE, 2), (&YUV_MATRIX, 1), (&PRIMARIES, 2), (&TRANSFER, 5), (&RANGE, 2)];
    let t = media_type(&VIDEO, sub, &look)?;
    set_pair(t, &FRAME_SIZE, wd(&AREA) as u32, ht(&AREA) as u32);
    set_pair(t, &FRAME_RATE, FPS as u32, 1);
    set_pair(t, &PIXEL_ASPECT, 1, 1);
    Some(t)
}

unsafe fn sound_type(sub: &GUID, bytes: u32) -> Option<Obj> {
    let hz = HZ as u32;
    let form = [(&BITS, 16), (&CHANNELS, 2), (&BLOCK, 4), (&SAMPLE_RATE, hz), (&BYTES_PER_SECOND, bytes)];
    media_type(&AUDIO, sub, &form)
}

/// An MP4 writer with pictures as stream 0 and sound as stream 1, encoding on the graphics card or in software.
unsafe fn open_sink(gpu: bool) -> Option<Obj> {
    let (mut opts, mut how, mut sink) = (null_mut(), null_mut(), null_mut());
    ok(MFCreateAttributes(&mut opts, 1))?;
    set(opts, &USE_GPU, gpu as u32);
    let (to, from) = (picture_type(&H264)?, picture_type(&NV12)?);
    // 160 kbit/s.
    let (to_sound, from_sound) = (sound_type(&AAC, 20_000)?, sound_type(&PCM, HZ as u32 * 4)?);
    set(to, &H264_PROFILE, 100);
    // Required, but only a hint: constant quality keeps text sharp and a still screen tiny.
    set(to, &AVG_BITRATE, (wd(&AREA) * ht(&AREA) * 4).max(1_000_000) as u32);
    ok(MFCreateAttributes(&mut how, 2))?;
    set(how, &RATE_CONTROL, 3);
    set(how, &QUALITY, 85);
    ok(MFCreateSinkWriterFromURL(PATH.as_ptr(), null_mut(), opts, &mut sink))?;
    let mut n = 0;
    if com!(sink, 3, (Obj, *mut u32), to, &mut n) < 0
        || com!(sink, 3, (Obj, *mut u32), to_sound, &mut n) < 0
        || com!(sink, 4, (u32, Obj, Obj), 0, from, how) < 0
        || com!(sink, 4, (u32, Obj, Obj), 1, from_sound, null_mut()) < 0
        || com!(sink, 5, ()) < 0
    {
        release(sink);
        return None;
    }
    Some(sink)
}

/// Adds `size` bytes, written by `fill`, that are shown or heard from `at` on.
unsafe fn write(
    sink: Obj, stream: u32, at: i64, long: i64, size: usize, fill: impl FnOnce(*mut u8),
) -> Option<()> {
    let (mut buf, mut sample, mut p) = (null_mut(), null_mut(), null_mut());
    ok(MFCreateMemoryBuffer(size as u32, &mut buf))?;
    ok(com!(buf, 3, (*mut *mut u8, *mut u32, *mut u32), &mut p, null_mut(), null_mut()))?;
    fill(p);
    com!(buf, 4, ());
    com!(buf, 6, (u32), size as u32);
    ok(MFCreateSample(&mut sample))?;
    com!(sample, 42, (Obj), buf);
    com!(sample, 36, (i64), at);
    com!(sample, 38, (i64), long);
    let r = com!(sink, 6, (u32, Obj), stream, sample);
    release(buf);
    release(sample);
    ok(r)
}

/// Weighted sums of four pixels: 14-bit factors for blue, green and red.
#[inline(always)]
unsafe fn mix(px: __m128i, b: i16, g: i16, r: i16, offset: i32) -> __m128i {
    let (zero, k) = (_mm_setzero_si128(), _mm_set_epi16(0, r, g, b, 0, r, g, b));
    let lo = _mm_castsi128_ps(_mm_madd_epi16(_mm_unpacklo_epi8(px, zero), k));
    let hi = _mm_castsi128_ps(_mm_madd_epi16(_mm_unpackhi_epi8(px, zero), k));
    let bg = _mm_castps_si128(_mm_shuffle_ps::<0x88>(lo, hi));
    let r = _mm_castps_si128(_mm_shuffle_ps::<0xDD>(lo, hi));
    let half = _mm_set1_epi32((offset << 14) + (1 << 13));
    _mm_srai_epi32::<14>(_mm_add_epi32(_mm_add_epi32(bg, r), half))
}

/// Screen pixels to the encoder's format: brightness per pixel, colour per 2x2 block. Windows' own
/// converter needs about four times the CPU time. `w` and `h` are even, `w` is at least 8.
pub unsafe fn nv12(src: *const u32, w: usize, h: usize, dst: *mut u8) {
    let load = |p: *const u32| _mm_loadu_si128(p as _);
    for y in 0..h {
        for x in (0..w).step_by(8) {
            // The last step overlaps the one before if the width is not a multiple of 8.
            let x = x.min(w - 8);
            let s = src.add(y * w + x);
            let (a, b) = (load(s), load(s.add(4)));
            let l = _mm_packs_epi32(mix(a, 1016, 10064, 2992, 16), mix(b, 1016, 10064, 2992, 16));
            _mm_storel_epi64(dst.add(y * w + x) as _, _mm_packus_epi16(l, l));
            if y % 2 == 0 {
                let a = _mm_castsi128_ps(_mm_avg_epu8(a, load(s.add(w))));
                let b = _mm_castsi128_ps(_mm_avg_epu8(b, load(s.add(w + 4))));
                let left = _mm_castps_si128(_mm_shuffle_ps::<0x88>(a, b));
                let right = _mm_castps_si128(_mm_shuffle_ps::<0xDD>(a, b));
                let m = _mm_avg_epu8(left, right);
                let (u, v) = (mix(m, 7196, -5547, -1649, 128), mix(m, -660, -6536, 7196, 128));
                let uv = _mm_or_si128(u, _mm_slli_epi32::<16>(v));
                _mm_storel_epi64(dst.add((h + y / 2) * w + x) as _, _mm_packus_epi16(uv, uv));
            }
        }
    }
}

/// Writes what the PC plays, and silence for the rest: Windows delivers nothing while all is quiet.
struct Ear {
    tap: Option<Tap>,
    /// Frames written so far, which also is the time of the next one.
    done: i64,
    /// When to look for the default device again.
    check: i64,
}

/// Silent frames to insert before a packet of `n` that belongs at `start` when `done` are written,
/// and how many of its own to leave out. Small differences are jitter: correcting them would click.
pub fn place(done: i64, start: i64, n: i64) -> (i64, i64) {
    const JITTER: i64 = HZ / 25;
    match start - done {
        d if d > JITTER => (d, 0),
        d if d < -JITTER => (0, n.min(-d)),
        _ => (0, 0),
    }
}

impl Ear {
    /// Brings the sound up to `t`, counted from `zero`.
    unsafe fn pass_on(&mut self, sink: Obj, zero: i64, t: i64, stop: bool) -> Option<()> {
        while let Some(capture) = self.tap.as_ref().map(|t| t.capture) {
            let (mut data, mut n, mut flags, mut at) = (null_mut(), 0, 0, 0);
            let r = com!(
                capture, 3, (*mut *mut u8, *mut u32, *mut u32, *mut u64, *mut i64),
                &mut data, &mut n, &mut flags, null_mut(), &mut at
            );
            if r < 0 {
                // The device is gone; see at once what took its place.
                self.tap = None;
                self.check = t;
            }
            if r != 0 {
                break;
            }
            // Bit 1: silence. Bit 2: the time is not known.
            let start = if flags & 4 != 0 { self.done } else { (at - zero) * HZ / SECOND };
            let (gap, skip) = place(self.done, start, n as i64);
            let from = if flags & 2 != 0 { null() } else { data.add(skip as usize * 4) as *const u8 };
            self.put(sink, null(), gap)?;
            self.put(sink, from, n as i64 - skip)?;
            com!(capture, 4, (u32), n);
        }
        // Packets arrive within a few milliseconds; after a fifth of a second there are none.
        let end = t * HZ / SECOND - if stop { 0 } else { HZ / 5 };
        self.put(sink, null(), end - self.done)?;
        if t >= self.check {
            self.check = t + SECOND;
            self.tap = Tap::follow(self.tap.take());
        }
        Some(())
    }

    /// `n` frames, silent ones if `from` is null.
    unsafe fn put(&mut self, sink: Obj, from: *const u8, n: i64) -> Option<()> {
        if n > 0 {
            let (time, size) = (|frames: i64| frames * SECOND / HZ, n as usize * 4);
            write(sink, 1, time(self.done), time(n), size, |p| {
                if from.is_null() { write_bytes(p, 0, size) } else { copy_nonoverlapping(from, p, size) }
            })?;
            self.done += n;
        }
        Some(())
    }
}

/// A copy of everything that goes to one pair of speakers or headphones.
struct Tap {
    client: Obj,
    capture: Obj,
    id: *mut u16,
}

impl Tap {
    /// Listens to the default device. Keeps `old` if that still is the one.
    unsafe fn follow(old: Option<Tap>) -> Option<Tap> {
        const ALL_DEVICES: GUID = guid(0xbcde0395_e52f_467c_8e3d_c4579291692e);
        const ENUMERATOR: GUID = guid(0xa95664d2_9614_4f35_a746_de8db63617e6);
        const CLIENT: GUID = guid(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);
        const CAPTURE: GUID = guid(0xc8adbd64_e71e_48a0_a4de_185c395cd317);
        let (mut all, mut device): (Obj, Obj) = (null_mut(), null_mut());
        let mut t = Tap { client: null_mut(), capture: null_mut(), id: null_mut() };
        let p = &mut all as *mut Obj as _;
        ok(CoCreateInstance(&ALL_DEVICES, null_mut(), CLSCTX_ALL, &ENUMERATOR, p))?;
        let r = com!(all, 4, (i32, i32, *mut Obj), 0, 0, &mut device);
        release(all);
        ok(r)?;
        com!(device, 5, (*mut *mut u16), &mut t.id);
        if let Some(old) = old.filter(|o| lstrcmpW(o.id, t.id) == 0) {
            release(device);
            return Some(old);
        }
        let r = com!(
            device, 3, (*const GUID, u32, *const u8, *mut Obj), &CLIENT, CLSCTX_ALL, null(), &mut t.client
        );
        release(device);
        ok(r)?;
        // WAVEFORMATEX. Loopback; Windows converts from whatever the device uses.
        let form = [1u16, 2, HZ as u16, 0, (HZ * 4) as u16, (HZ * 4 >> 16) as u16, 4, 16, 0];
        ok(com!(
            t.client, 3, (i32, u32, i64, i64, *const [u16; 9], *const GUID),
            0, 0x8802_0000, SECOND, 0, &form, null()
        ))?;
        ok(com!(t.client, 14, (*const GUID, *mut Obj), &CAPTURE, &mut t.capture))?;
        ok(com!(t.client, 10, ()))?; // Start
        Some(t)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        unsafe {
            for o in [self.capture, self.client] {
                if !o.is_null() {
                    release(o);
                }
            }
            CoTaskMemFree(self.id as _);
        }
    }
}

/// Keeps `pic` equal to the region, pointer included.
struct Eye {
    pic: Dib,
    dup: Option<Dup>,
    /// When to ask for `dup` again after losing it.
    retry: u64,
    /// Handle and position, or zeros while it is hidden or elsewhere.
    pointer: (usize, i32, i32),
}

impl Eye {
    unsafe fn new() -> Option<Eye> {
        let dup = Dup::new();
        let retry = if dup.is_some() { 0 } else { u64::MAX };
        Some(Eye { pic: Dib::new(wd(&AREA), ht(&AREA))?, dup, retry, pointer: (0, 0, 0) })
    }

    /// False if nothing has changed, unless `force` asks for a picture anyway.
    unsafe fn look(&mut self, force: bool) -> bool {
        if self.dup.is_none() && GetTickCount64() >= self.retry {
            self.retry = GetTickCount64() + 1000;
            self.dup = Dup::new();
        }
        let fresh = self.dup.as_mut().and_then(|d| d.poll());
        if fresh.is_none() {
            // Taken away, e.g. by a permission prompt or a new resolution.
            self.dup = None;
        }
        let was = core::mem::replace(&mut self.pointer, pointer());
        if fresh == Some(false) && !force && was == self.pointer {
            return false;
        }
        match &self.dup {
            Some(d) if d.seen => d.read(&self.pic),
            // Slower, but works everywhere, also across monitors.
            _ => {
                self.pic.copy_screen(&AREA);
            }
        }
        let (icon, x, y) = self.pointer;
        let mut i: ICONINFO = zeroed();
        if icon != 0 && GetIconInfo(icon as _, &mut i) != 0 {
            let (x, y) = (x - AREA.left - i.xHotspot as i32, y - AREA.top - i.yHotspot as i32);
            DrawIconEx(self.pic.dc, x, y, icon as _, 0, 0, 0, null_mut(), DI_NORMAL);
            DeleteObject(i.hbmMask);
            DeleteObject(i.hbmColor);
        }
        GdiFlush();
        true
    }
}

unsafe fn pointer() -> (usize, i32, i32) {
    let mut c: CURSORINFO = zeroed();
    c.cbSize = size_of::<CURSORINFO>() as u32;
    let p = &c.ptScreenPos as *const POINT;
    if GetCursorInfo(&mut c) == 0 || c.flags != CURSOR_SHOWING || !contains(&inflate(&AREA, 128), *p) {
        return (0, 0, 0);
    }
    (c.hCursor as usize, c.ptScreenPos.x, c.ptScreenPos.y)
}

/// The desktop as the graphics card sees it: about 2 ms per picture where GDI takes 20 to 30.
struct Dup {
    ctx: Obj,
    dup: Obj,
    tex: Obj,
    /// The region on this monitor: left, top, front, right, bottom, back.
    from: [u32; 6],
    /// `tex` holds a picture.
    seen: bool,
}

impl Dup {
    /// Only for a region on a single monitor that is not rotated.
    unsafe fn new() -> Option<Dup> {
        const FACTORY: GUID = guid(0x770aae78_f26f_4dba_a829_253c83d1b387);
        const OUTPUT1: GUID = guid(0x00cddea8_939b_4b83_a340_a685226666cc);
        /// DXGI_OUTPUT_DESC
        #[repr(C)]
        struct Desc {
            name: [u16; 32],
            at: RECT,
            attached: i32,
            rotation: i32,
            monitor: HMONITOR,
        }
        let mut factory = null_mut();
        ok(CreateDXGIFactory1(&FACTORY, &mut factory))?;
        for i in 0.. {
            let mut card = null_mut();
            ok(com!(factory, 12, (u32, *mut Obj), i, &mut card))?; // no more cards
            for j in 0.. {
                let (mut out, mut desc): (Obj, Desc) = (null_mut(), zeroed());
                if com!(card, 7, (u32, *mut Obj), j, &mut out) < 0 {
                    break;
                }
                com!(out, 7, (*mut Desc), &mut desc);
                let m = desc.at;
                let inside = AREA.left >= m.left && AREA.top >= m.top && AREA.right <= m.right && AREA.bottom <= m.bottom;
                if !inside || desc.rotation > 1 {
                    continue;
                }
                let (mut out1, mut dev, mut d) = (null_mut(), null_mut(), Dup {
                    ctx: null_mut(),
                    dup: null_mut(),
                    tex: null_mut(),
                    from: [
                        (AREA.left - m.left) as u32, (AREA.top - m.top) as u32, 0,
                        (AREA.right - m.left) as u32, (AREA.bottom - m.top) as u32, 1,
                    ],
                    seen: false,
                });
                // D3D11_TEXTURE2D_DESC: BGRA, readable by the CPU.
                let tex = [wd(&AREA) as u32, ht(&AREA) as u32, 1, 1, 87, 1, 0, 3, 0, 0x20000, 0];
                ok(com!(out, 0, (*const GUID, *mut Obj), &OUTPUT1, &mut out1))?;
                ok(D3D11CreateDevice(
                    card, 0, null_mut(), 0, null(), 0, 7, &mut dev, null_mut(), &mut d.ctx,
                ))?;
                ok(com!(dev, 5, (*const [u32; 11], *const u8, *mut Obj), &tex, null(), &mut d.tex))?;
                ok(com!(out1, 22, (Obj, *mut Obj), dev, &mut d.dup))?;
                return Some(d);
            }
        }
        None
    }

    /// Fetches what is new on the monitor, if anything. None: Windows ended the access.
    unsafe fn poll(&mut self) -> Option<bool> {
        const TEXTURE: GUID = guid(0x6f15aaf2_d208_4e89_9ab4_489535d34f9c);
        const TIMEOUT: HRESULT = 0x887A0027u32 as _;
        // DXGI_OUTDUPL_FRAME_INFO; the first field is 0 if only the pointer moved.
        let (mut info, mut res, mut tex) = ([0u64; 6], null_mut(), null_mut());
        let r = com!(self.dup, 8, (u32, *mut [u64; 6], *mut Obj), 0, &mut info, &mut res);
        if r == TIMEOUT {
            return Some(false);
        }
        ok(r)?;
        let fresh = info[0] != 0;
        if fresh && com!(res, 0, (*const GUID, *mut Obj), &TEXTURE, &mut tex) >= 0 {
            com!(
                self.ctx, 46, (Obj, u32, u32, u32, u32, Obj, u32, *const [u32; 6]),
                self.tex, 0, 0, 0, 0, tex, 0, &self.from
            );
            release(tex);
            self.seen = true;
        }
        release(res);
        com!(self.dup, 14, ());
        Some(fresh)
    }

    unsafe fn read(&self, to: &Dib) {
        // D3D11_MAPPED_SUBRESOURCE: address, bytes per row, bytes per slice.
        let mut map = [0usize; 2];
        if com!(self.ctx, 14, (Obj, u32, u32, u32, *mut [usize; 2]), self.tex, 0, 1, 0, &mut map) >= 0 {
            let (from, pitch) = (map[0] as *const u8, map[1] & 0xFFFF_FFFF);
            for y in 0..to.h {
                let row = to.row(y, 0, to.w);
                copy_nonoverlapping(from.add(y as usize * pitch), row.as_mut_ptr() as _, row.len() * 4);
            }
            com!(self.ctx, 15, (Obj, u32), self.tex, 0);
        }
    }
}

impl Drop for Dup {
    fn drop(&mut self) {
        for o in [self.dup, self.tex, self.ctx] {
            if !o.is_null() {
                unsafe { release(o) };
            }
        }
    }
}
