//! Glint: a screenshot and screen recording tool that sleeps until a hotkey is pressed.
#![cfg_attr(not(test), no_std, no_main)]
#![allow(static_mut_refs, non_upper_case_globals, clippy::missing_safety_doc)]
extern crate alloc;

mod gfx;
mod output;
mod overlay;
mod record;
mod settings;
mod startup;

use alloc::{string::String, vec::Vec};
use core::ptr::{null, null_mut};
use gfx::Dib;
use windows_sys::{
    core::PCWSTR,
    w,
    Win32::{
        Foundation::*,
        Globalization::lstrlenW,
        Graphics::{Dwm::*, Gdi::*},
        System::{Environment::GetCommandLineW, LibraryLoader::*, Threading::*},
        UI::{HiDpi::*, Shell::*, WindowsAndMessaging::*},
    },
};

#[cfg(not(test))]
mod rt {
    use core::alloc::{GlobalAlloc, Layout};
    use windows_sys::Win32::System::{Memory::*, Threading::ExitProcess};

    struct Heap;
    #[global_allocator]
    static HEAP: Heap = Heap;
    // SAFETY: the process heap returns 16-byte aligned blocks; nothing here needs more.
    unsafe impl GlobalAlloc for Heap {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            HeapAlloc(GetProcessHeap(), 0, l.size()) as _
        }
        unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
            HeapFree(GetProcessHeap(), 0, p as _);
        }
        unsafe fn realloc(&self, p: *mut u8, _: Layout, n: usize) -> *mut u8 {
            HeapReAlloc(GetProcessHeap(), 0, p as _, n) as _
        }
    }

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo) -> ! {
        unsafe { ExitProcess(101) }
    }

    /// The MSVC linker wants this symbol in any image that uses floats.
    #[no_mangle]
    static _fltused: i32 = 0;

    // The SDK import library leaves these out, but every ntdll.dll exports them.
    #[allow(dead_code)] // called by compiler-generated code
    #[link(name = "ntdll.dll", kind = "raw-dylib", modifiers = "+verbatim")]
    extern "C" {
        fn memcpy(d: *mut u8, s: *const u8, n: usize) -> *mut u8;
        fn memmove(d: *mut u8, s: *const u8, n: usize) -> *mut u8;
        fn memset(d: *mut u8, c: i32, n: usize) -> *mut u8;
        fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
        fn __chkstk();
    }

    // What the C runtime would provide for the linker's delay-load helper.

    /// IMAGE_LOAD_CONFIG_DIRECTORY64: its size, and DependentLoadFlags (offset 0x4E) set to
    /// LOAD_LIBRARY_SEARCH_SYSTEM32, so imports never resolve to a DLL lying next to the exe.
    #[no_mangle]
    #[used]
    static _load_config_used: [u64; 40] = {
        let mut c = [0; 40];
        c[0] = 40 * 8;
        c[9] = 0x800 << 48;
        c
    };
    /// Indirect call through rax; there is no control-flow-guard table to check against.
    #[unsafe(naked)]
    extern "C" fn call_rax() {
        core::arch::naked_asm!("jmp rax")
    }
    #[no_mangle]
    static __guard_dispatch_icall_fptr: extern "C" fn() = call_rax;

    #[no_mangle]
    extern "system" fn start() -> ! {
        unsafe {
            super::run();
            ExitProcess(0)
        }
    }
}

pub const PANEL_REF: COLORREF = 0x262220; // 0x00BBGGRR of the toolbar colour
const WM_TRAY: u32 = WM_APP + 1;
/// Posted by a second launch; wParam is an `ACTIONS` index.
const WM_ACTION: u32 = WM_APP + 2;
const CLASS: PCWSTR = w!("GlintMain");

pub static mut MAIN: HWND = null_mut();
static mut TASKBAR_CREATED: u32 = 0;

pub const ACTIONS: [PCWSTR; 5] = [
    w!("Copy a region"),
    w!("Annotate a region"),
    w!("Copy the screen"),
    w!("Copy the active window"),
    w!("Record a region"),
];
const RECORD: usize = 4;
const MENU_SETTINGS: usize = 10;
const MENU_EXIT: usize = 11;
const MENU_AUTOSTART: usize = 12;
const MENU_SETUP: usize = 13;
const TIMER_TRAY: usize = 99;
pub const TIMER_KEYS: usize = 98;

/// All-zero value of a plain Win32 struct.
pub const unsafe fn zeroed<T>() -> T {
    core::mem::zeroed()
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

pub unsafe fn register_class(name: PCWSTR, proc: WNDPROC, bg: HBRUSH) {
    let mut c: WNDCLASSW = zeroed();
    c.lpfnWndProc = proc;
    c.hInstance = GetModuleHandleW(null());
    c.hIcon = LoadIconW(c.hInstance, 1 as _);
    c.hbrBackground = bg;
    c.lpszClassName = name;
    c.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
    RegisterClassW(&c);
}

pub unsafe fn ui_font(dpi: i32, points: i32) -> HFONT {
    let h = -(points * dpi + 36) / 72;
    CreateFontW(h, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, w!("Segoe UI"))
}

pub unsafe fn window_dpi(h: HWND) -> i32 {
    GetDpiForWindow(h) as i32
}

pub unsafe fn monitor_info(m: HMONITOR) -> (RECT, i32) {
    let mut i: MONITORINFO = zeroed();
    i.cbSize = size_of::<MONITORINFO>() as u32;
    GetMonitorInfoW(m, &mut i);
    let (mut x, mut y) = (96, 96);
    GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y);
    (i.rcMonitor, x as i32)
}

/// Bounds and DPI of the monitor under the mouse pointer.
pub unsafe fn cursor_monitor() -> (RECT, i32) {
    let mut p: POINT = zeroed();
    GetCursorPos(&mut p);
    monitor_info(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST))
}

/// Visible bounds of a window, without the invisible resize border and drop shadow.
pub unsafe fn window_rect(h: HWND) -> Option<RECT> {
    let mut r: RECT = zeroed();
    let ok = DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS as _, &mut r as *mut _ as _, 16);
    (ok == 0 && !gfx::is_empty(&r)).then_some(r)
}

pub unsafe fn screen_rect() -> RECT {
    let m = |i| GetSystemMetrics(i);
    let (x, y) = (m(SM_XVIRTUALSCREEN), m(SM_YVIRTUALSCREEN));
    gfx::rect(x, y, x + m(SM_CXVIRTUALSCREEN), y + m(SM_CYVIRTUALSCREEN))
}

/// Hands unused pages back to Windows once there is nothing left to do.
pub unsafe fn trim() {
    SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
}

/// The window the user works in. Opening the tray menu focuses `MAIN`, so look below it then.
pub unsafe fn user_window() -> HWND {
    let mut h = GetForegroundWindow();
    if h != MAIN {
        return h;
    }
    h = GetTopWindow(null_mut());
    while !h.is_null() {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let tool = ex & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) != 0;
        if !tool && IsWindowVisible(h) != 0 && IsIconic(h) == 0 && !is_cloaked(h) {
            break;
        }
        h = GetWindow(h, GW_HWNDNEXT);
    }
    h
}

/// Cloaked windows count as visible but are not on screen, e.g. on another virtual desktop.
pub unsafe fn is_cloaked(h: HWND) -> bool {
    let mut c = 0u32;
    DwmGetWindowAttribute(h, DWMWA_CLOAKED as _, &mut c as *mut _ as _, 4);
    c != 0
}

unsafe fn grab_and_copy(r: &RECT) {
    match Dib::grab(&gfx::intersect(r, &screen_rect())) {
        // Success is silent: the picture is ready to paste and nothing gets in the way.
        Some(d) if output::copy(&d) => {
            drop(d);
            trim();
        }
        Some(_) => output::toast(&wide("Another app is blocking the clipboard. Try again."), 2500),
        None => output::toast(&wide("Windows did not allow a capture here."), 2500),
    }
}

unsafe fn act(id: usize) {
    if id == RECORD && record::is_on() {
        return record::stop();
    }
    if overlay::is_open() {
        return;
    }
    match id {
        0 | 1 | RECORD => overlay::open(id == 1, id == RECORD),
        2 => grab_and_copy(&cursor_monitor().0),
        3 => {
            if let Some(r) = window_rect(user_window()) {
                grab_and_copy(&r);
            }
        }
        MENU_SETTINGS => settings::open(),
        MENU_SETUP => startup::setup(),
        MENU_AUTOSTART => {
            if !startup::set_enabled(!startup::enabled()) {
                startup::autostart_failed();
            }
            trim();
        }
        MENU_EXIT => {
            DestroyWindow(MAIN);
        }
        _ => {}
    }
}

unsafe fn tray(op: NOTIFY_ICON_MESSAGE) {
    let mut n: NOTIFYICONDATAW = zeroed();
    n.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    n.hWnd = MAIN;
    n.uID = 1;
    n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    n.uCallbackMessage = WM_TRAY;
    let sz = GetSystemMetrics(SM_CXSMICON);
    let icon = LoadImageW(GetModuleHandleW(null()), 1 as _, IMAGE_ICON, sz, sz, 0);
    n.hIcon = icon;
    for (d, c) in n.szTip.iter_mut().zip("Glint \u{2013} click to capture".encode_utf16()) {
        *d = c;
    }
    let ok = Shell_NotifyIconW(op, &n) != 0;
    // Explorer can be too busy to answer right after signing in, so try a few more times. Without
    // a taskbar there is nothing to retry: `TaskbarCreated` arrives once there is one.
    static mut RETRIES: u32 = 5;
    if !ok && op == NIM_ADD && RETRIES > 0 && !FindWindowW(w!("Shell_TrayWnd"), null()).is_null() {
        RETRIES -= 1;
        SetTimer(MAIN, TIMER_TRAY, 2000, None);
    }
    DestroyIcon(icon);
}

unsafe fn menu() {
    // The option may have been changed in Windows Settings in the meantime.
    settings::claim_keys();
    let m = CreatePopupMenu();
    for (i, &name) in ACTIONS.iter().enumerate() {
        let mut b = [0u16; 128];
        let key = settings::key_name(settings::KEYS[i]);
        let name = if i == RECORD && record::is_on() { w!("Stop recording") } else { name };
        wsprintfW(b.as_mut_ptr(), w!("%s\t%s"), name, key.as_ptr());
        AppendMenuW(m, MF_STRING, i + 1, b.as_ptr());
    }
    AppendMenuW(m, MF_SEPARATOR, 0, null());
    if startup::snipping_owns_prtsc() {
        AppendMenuW(m, MF_STRING, MENU_SETUP + 1, w!("Use Glint for PrtSc\u{2026}"));
    }
    let on = if startup::enabled() { MF_CHECKED } else { MF_UNCHECKED };
    AppendMenuW(m, MF_STRING | on, MENU_AUTOSTART + 1, w!("Start with Windows"));
    AppendMenuW(m, MF_STRING, MENU_SETTINGS + 1, w!("Shortcuts and settings\u{2026}"));
    AppendMenuW(m, MF_STRING, MENU_EXIT + 1, w!("Exit"));
    let mut p: POINT = zeroed();
    GetCursorPos(&mut p);
    // Without this the menu would not close when clicking elsewhere.
    SetForegroundWindow(MAIN);
    let id = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, 0, MAIN, null());
    DestroyMenu(m);
    if id > 0 {
        after_fade(id as usize - 1);
    }
}

/// Lets the menu or tray flyout disappear before the screen is captured.
unsafe fn after_fade(action: usize) {
    SetTimer(MAIN, action + 1, 250, None);
}

unsafe extern "system" fn main_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_HOTKEY | WM_ACTION => act(wp),
        WM_TIMER => {
            KillTimer(h, wp);
            if wp == TIMER_TRAY {
                // The first attempt may have succeeded after its timeout.
                tray(NIM_DELETE);
                tray(NIM_ADD);
            } else if wp == TIMER_KEYS {
                settings::retry();
            } else {
                act(wp - 1);
            }
        }
        WM_TRAY => match lp as u32 {
            WM_LBUTTONUP if record::is_on() => record::stop(),
            WM_LBUTTONUP => after_fade(0),
            WM_RBUTTONUP => menu(),
            _ => {}
        },
        WM_DESTROY => {
            record::stop();
            tray(NIM_DELETE);
            PostQuitMessage(0);
        }
        // Explorer restarted and lost our icon.
        _ if m == TASKBAR_CREATED && m != 0 => tray(NIM_ADD),
        _ => return DefWindowProcW(h, m, wp, lp),
    }
    0
}

#[cfg_attr(test, allow(dead_code))]
unsafe fn run() {
    // Never pick up a DLL that happens to lie next to the exe, e.g. in Downloads.
    SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    let line = GetCommandLineW();
    let line = core::slice::from_raw_parts(line, lstrlenW(line) as usize);
    let background = line.ends_with(&wide(startup::BACKGROUND));
    if let Some((_, region)) = String::from_utf16_lossy(line).split_once(" /record ") {
        return record::run(region);
    }

    // One instance per session. Launching it again by hand simply starts a capture.
    let mutex = CreateMutexW(null(), 0, w!("GlintRunning"));
    if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
        let other = FindWindowW(CLASS, null());
        if !background && !other.is_null() {
            let mut pid = 0;
            GetWindowThreadProcessId(other, &mut pid);
            AllowSetForegroundWindow(pid);
            PostMessageW(other, WM_ACTION, 0, 0);
        }
        return;
    }
    register_class(CLASS, Some(main_proc), null_mut());
    let inst = GetModuleHandleW(null());
    let nul = null_mut();
    MAIN = CreateWindowExW(0, CLASS, w!("Glint"), WS_POPUP, 0, 0, 0, 0, nul, nul, inst, null());
    TASKBAR_CREATED = RegisterWindowMessageW(w!("TaskbarCreated"));
    // Shortcuts first: they must work even before the taskbar exists.
    let first_run = settings::load();
    settings::claim_keys();
    tray(NIM_ADD);
    if first_run && !background {
        settings::store();
        startup::setup();
    } else if !background && startup::enabled() {
        // The exe may have been moved since autostart was switched on.
        startup::set_enabled(true);
    }
    trim();

    let mut m: MSG = zeroed();
    while GetMessageW(&mut m, null_mut(), 0, 0) > 0 {
        if settings::filter(&m) {
            continue;
        }
        TranslateMessage(&m);
        DispatchMessageW(&m);
    }
}
