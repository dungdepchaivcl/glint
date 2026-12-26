//! Shortcuts and start-up options: registry storage plus a small native window.
use crate::{gfx::*, register_class, startup, ui_font, window_dpi, ACTIONS, MAIN, PANEL_REF};
use alloc::vec::Vec;
use core::ptr::{null, null_mut};
use windows_sys::{
    core::PCWSTR,
    w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        System::{Diagnostics::Debug::MessageBeep, LibraryLoader::*, Registry::*},
        UI::{
            Controls::SetWindowTheme, HiDpi::AdjustWindowRectExForDpi, Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
};

const REG_KEY: PCWSTR = w!("Software\\Glint");
const VALUES: [PCWSTR; 5] =
    [w!("Region"), w!("Annotate"), w!("Screen"), w!("Window"), w!("Record")];

/// Shortcuts as `modifiers << 8 | virtual key`; 0 means off.
/// Alt+PrtSc is left alone because Windows already uses it.
pub static mut KEYS: [u32; 5] = {
    let p = VK_SNAPSHOT as u32;
    [
        p,
        p | MOD_SHIFT << 8,
        p | MOD_CONTROL << 8,
        p | (MOD_CONTROL | MOD_SHIFT) << 8,
        p | (MOD_CONTROL | MOD_ALT) << 8,
    ]
};
/// Bit n is set when Windows refused shortcut n.
static mut TAKEN: u32 = 0;
static mut WND: HWND = null_mut();
static mut RECORDING: Option<usize> = None;

/// Returns true when nothing was stored yet.
pub unsafe fn load() -> bool {
    let mut first = true;
    for (key, &name) in KEYS.iter_mut().zip(&VALUES) {
        let (mut v, mut n) = (0u32, 4u32);
        let p = &mut v as *mut u32 as _;
        if RegGetValueW(HKEY_CURRENT_USER, REG_KEY, name, RRF_RT_REG_DWORD, null_mut(), p, &mut n) == 0
        {
            *key = v;
            first = false;
        }
    }
    first
}

pub unsafe fn store() {
    for (key, &name) in KEYS.iter().zip(&VALUES) {
        RegSetKeyValueW(HKEY_CURRENT_USER, REG_KEY, name, REG_DWORD, key as *const u32 as _, 4);
    }
}

/// Registers one shortcut and makes sure it is real. While Windows keeps PrtSc for Snipping Tool it
/// reports success without handing the key over; only a genuine registration refuses a second one.
unsafe fn claim(id: i32, k: u32) -> bool {
    const PROBE: i32 = 50;
    let (mods, vk) = (k >> 8 | MOD_NOREPEAT, k & 255);
    if RegisterHotKey(MAIN, id, mods, vk) == 0 {
        return false;
    }
    let fake = RegisterHotKey(MAIN, PROBE, mods, vk) != 0;
    if fake {
        UnregisterHotKey(MAIN, PROBE);
    }
    !fake
}

unsafe fn register() {
    TAKEN = 0;
    for (i, &k) in KEYS.iter().enumerate() {
        UnregisterHotKey(MAIN, i as i32);
        if k != 0 && !claim(i as i32, k) {
            TAKEN |= 1 << i;
        }
    }
}

static mut TRIES: u32 = 0;

/// Registers all shortcuts, with a few more attempts over the next seconds for refused ones:
/// Windows and other apps need a moment to let go of a key.
pub unsafe fn claim_keys() {
    TRIES = 20;
    retry();
}

pub unsafe fn retry() {
    if RECORDING.is_some() {
        return;
    }
    register();
    // Waiting is pointless while the user leaves PrtSc to Snipping Tool, and no reason to nag.
    if TAKEN != 0 && !startup::snipping_owns_prtsc() {
        if TRIES > 0 {
            TRIES -= 1;
            SetTimer(MAIN, crate::TIMER_KEYS, 250, None);
        } else {
            let s = "A Glint shortcut is used by another app. See its settings.";
            crate::output::toast(&crate::wide(s), 5000);
        }
    }
    if !WND.is_null() {
        refresh();
    }
}

/// Null-terminated display name such as `Ctrl+Shift+PrtSc`.
pub unsafe fn key_name(k: u32) -> Vec<u16> {
    let mut s = Vec::new();
    if k == 0 {
        s.extend("Off".encode_utf16());
    } else {
        for (bit, name) in
            [(MOD_CONTROL, "Ctrl+"), (MOD_ALT, "Alt+"), (MOD_SHIFT, "Shift+"), (MOD_WIN, "Win+")]
        {
            if k >> 8 & bit != 0 {
                s.extend(name.encode_utf16());
            }
        }
        if k & 255 == VK_SNAPSHOT as u32 {
            s.extend("PrtSc".encode_utf16());
        } else {
            // Pause has a two-part scan code that would be read as Right Ctrl.
            let pause = k & 255 == VK_PAUSE as u32;
            let sc = if pause { 0x45 } else { MapVirtualKeyW(k & 255, MAPVK_VK_TO_VSC_EX) };
            let ext = (sc >> 8 != 0) as u32;
            let mut b = [0u16; 32];
            let n = GetKeyNameTextW(((sc & 255) << 16 | ext << 24) as i32, b.as_mut_ptr(), 32);
            s.extend(&b[..n as usize]);
        }
    }
    s.push(0);
    s
}

/// A shortcut must not swallow ordinary typing, so plain keys need Ctrl, Alt or Win.
pub fn allowed(vk: u32, mods: u32) -> bool {
    mods & (MOD_CONTROL | MOD_ALT | MOD_WIN) != 0
        || vk == VK_SNAPSHOT as u32
        || vk == VK_PAUSE as u32
        || vk == VK_SCROLL as u32
        || (VK_F1 as u32..=VK_F24 as u32).contains(&vk)
}

const ID_BUTTON: usize = 200;
const ID_LABEL: usize = 100;
const ID_HINT: usize = 300;
/// The shortcuts, then two switches.
const ROWS: usize = ACTIONS.len() + 2;
const AUTOSTART: usize = ACTIONS.len();
const SNIPPING: usize = ACTIONS.len() + 1;
/// Top of the text below the rows, at 100 %.
const HINT_Y: i32 = 32 + ROWS as i32 * 42;

pub unsafe fn open() {
    if !WND.is_null() {
        SetForegroundWindow(WND);
        return;
    }
    store();
    let class = w!("GlintSettings");
    static mut REGISTERED: bool = false;
    if !REGISTERED {
        REGISTERED = true;
        register_class(class, Some(proc), CreateSolidBrush(PANEL_REF));
    }
    let inst = GetModuleHandleW(null());
    let style = WS_CAPTION | WS_SYSMENU | WS_CLIPCHILDREN;
    let nul = null_mut();
    // Create it at its final place, so Windows does not rescale it on the way there.
    let (m, dpi) = crate::cursor_monitor();
    let mut r = rect(0, 0, 400 * dpi / 96, (HINT_Y + 74) * dpi / 96);
    AdjustWindowRectExForDpi(&mut r, style, 0, 0, dpi as u32);
    let (w, h) = (wd(&r), ht(&r));
    let (x, y) = ((m.left + m.right - w) / 2, (m.top + m.bottom - h) / 2);
    WND = CreateWindowExW(0, class, w!("Glint"), style, x, y, w, h, nul, nul, inst, null());
    let dark = 1u32;
    DwmSetWindowAttribute(WND, DWMWA_USE_IMMERSIVE_DARK_MODE as _, &dark as *const _ as _, 4);
    let child = |class, text, style, id: usize| {
        let s = WS_CHILD | WS_VISIBLE | style;
        let h = CreateWindowExW(0, class, text, s, 0, 0, 0, 0, WND, id as _, inst, null());
        SetWindowTheme(h, w!("DarkMode_Explorer"), null());
    };
    for i in 0..ROWS {
        let name = match i {
            AUTOSTART => w!("Start with Windows"),
            SNIPPING => w!("PrtSc opens Snipping Tool"),
            _ => ACTIONS[i],
        };
        child(w!("STATIC"), name, SS_CENTERIMAGE_, ID_LABEL + i);
        child(w!("BUTTON"), w!(""), WS_TABSTOP, ID_BUTTON + i);
    }
    let hint = w!("Click a shortcut, then press the new keys. Backspace turns it off.\nGlint waits in the notification area.");
    child(w!("STATIC"), hint, 0, ID_HINT);

    layout();
    refresh();
    ShowWindow(WND, SW_SHOW);
    SetForegroundWindow(WND);
    SetFocus(GetDlgItem(WND, ID_BUTTON as i32));
}
const SS_CENTERIMAGE_: u32 = 0x200;

unsafe fn layout() {
    let dpi = window_dpi(WND);
    let s = |v: i32| v * dpi / 96;
    let font = ui_font(dpi, 10);
    let place = |id: usize, x, y, w, h| {
        let c = GetDlgItem(WND, id as i32);
        let old = SendMessageW(c, WM_GETFONT, 0, 0);
        SendMessageW(c, WM_SETFONT, font as usize, 1);
        MoveWindow(c, s(x), s(y), s(w), s(h), 1);
        old
    };
    let mut old = 0;
    for i in 0..ROWS {
        let y = 22 + i as i32 * 42;
        old = place(ID_LABEL + i, 24, y, 168, 32);
        place(ID_BUTTON + i, 196, y, 180, 32);
    }
    place(ID_HINT, 24, HINT_Y, 352, 60);
    // All children shared the previous font.
    DeleteObject(old as _);
}

unsafe fn refresh() {
    for i in 0..ROWS {
        let mut t = [0u16; 96];
        let s = if RECORDING == Some(i) {
            w!("Press keys\u{2026}")
        } else if i >= ACTIONS.len() {
            let on = if i == AUTOSTART { startup::enabled() } else { startup::snipping_owns_prtsc() };
            if on { w!("On") } else { w!("Off") }
        } else {
            let fmt = if TAKEN >> i & 1 != 0 { w!("%s (in use)") } else { w!("%s") };
            wsprintfW(t.as_mut_ptr(), fmt, key_name(KEYS[i]).as_ptr());
            t.as_ptr()
        };
        SetDlgItemTextW(WND, (ID_BUTTON + i) as i32, s);
    }
}

unsafe fn stop_recording() {
    if RECORDING.take().is_some() {
        claim_keys();
    }
}

/// Sees every message before dispatch. Returns true when it was consumed.
pub unsafe fn filter(m: &MSG) -> bool {
    if WND.is_null() {
        return false;
    }
    if let Some(i) = RECORDING {
        let vk = m.wParam as u32 & 0xFFFF;
        let key = match m.message {
            WM_KEYDOWN | WM_SYSKEYDOWN => vk != VK_SNAPSHOT as u32,
            // PrtSc only ever reports its release.
            WM_KEYUP | WM_SYSKEYUP if vk == VK_SNAPSHOT as u32 => true,
            WM_KEYUP | WM_SYSKEYUP | WM_CHAR | WM_SYSCHAR => return true,
            _ => return false,
        };
        if key {
            record(i, vk);
        }
        return true;
    }
    IsDialogMessageW(WND, m) != 0
}

unsafe fn record(i: usize, vk: u32) {
    let down = |k: VIRTUAL_KEY| GetKeyState(k as i32) < 0;
    let mut mods = 0;
    for (k, bit) in [
        (VK_CONTROL, MOD_CONTROL),
        (VK_MENU, MOD_ALT),
        (VK_SHIFT, MOD_SHIFT),
        (VK_LWIN, MOD_WIN),
        (VK_RWIN, MOD_WIN),
    ] {
        if down(k) {
            mods |= bit;
        }
    }
    match vk as u16 {
        VK_CONTROL | VK_MENU | VK_SHIFT | VK_LWIN | VK_RWIN => return,
        VK_ESCAPE if mods == 0 => {}
        VK_BACK if mods == 0 => KEYS[i] = 0,
        _ if allowed(vk, mods) => {
            let new = vk | mods << 8;
            // The keys move here if another action had them.
            for k in KEYS.iter_mut().filter(|k| **k == new) {
                *k = 0;
            }
            KEYS[i] = new;
        }
        _ => {
            MessageBeep(0);
            return;
        }
    }
    store();
    stop_recording();
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_COMMAND => {
            let i = (wp & 0xFFFF).wrapping_sub(ID_BUTTON);
            if wp & 0xFFFF == IDCANCEL as usize {
                DestroyWindow(h);
            } else if i == AUTOSTART {
                if !startup::set_enabled(!startup::enabled()) {
                    startup::autostart_failed();
                }
                refresh();
            } else if i == SNIPPING {
                startup::give_prtsc_to_snipping(!startup::snipping_owns_prtsc());
                refresh();
            } else if i < ACTIONS.len() {
                RECORDING = Some(i);
                // Free the current shortcuts so they can be pressed here.
                for k in 0..ACTIONS.len() {
                    UnregisterHotKey(MAIN, k as i32);
                }
                refresh();
            }
            0
        }
        WM_ACTIVATE => {
            if wp & 0xFFFF == 0 {
                stop_recording();
            }
            DefWindowProcW(h, m, wp, lp)
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let dim = GetDlgCtrlID(lp as _) as usize == ID_HINT;
            SetTextColor(wp as _, if dim { 0xA8A4A0 } else { 0xF2F2F2 });
            SetBkColor(wp as _, PANEL_REF);
            GetClassLongPtrW(h, GCLP_HBRBACKGROUND) as _
        }
        WM_DPICHANGED => {
            let r = &*(lp as *const RECT);
            SetWindowPos(h, null_mut(), r.left, r.top, wd(r), ht(r), SWP_NOZORDER);
            layout();
            0
        }
        WM_DESTROY => {
            stop_recording();
            let font = SendDlgItemMessageW(h, ID_HINT as i32, WM_GETFONT, 0, 0);
            DeleteObject(font as _);
            WND = null_mut();
            crate::trim();
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
