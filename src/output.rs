//! Where captures go: clipboard and files. Also the bubble that reports failures.
use crate::{cursor_monitor, gfx::*, zeroed, MAIN};
use alloc::vec::Vec;
use core::ptr::{copy_nonoverlapping, null, null_mut};
use windows_sys::{
    core::PCWSTR,
    w,
    Win32::{
        Foundation::*,
        Graphics::{Dwm::*, Gdi::*},
        Storage::FileSystem::*,
        System::{
            DataExchange::*, LibraryLoader::GetModuleHandleW, Memory::*,
            SystemInformation::GetLocalTime, Threading::Sleep,
        },
        UI::{Controls::Dialogs::*, Shell::DROPFILES, WindowsAndMessaging::*},
    },
};

const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

/// Another program may hold the clipboard for a moment, so retry briefly.
unsafe fn open_clipboard() -> bool {
    for _ in 0..40 {
        if OpenClipboard(MAIN) != 0 {
            return true;
        }
        Sleep(5);
    }
    false
}

/// Places a complete 24-bit copy on the clipboard. Windows owns the data from then on, so it
/// survives this process. 24-bit has no alpha channel for other programs to misread.
pub unsafe fn copy(d: &Dib) -> bool {
    let stride = (d.w as usize * 3 + 3) & !3;
    let size = stride * d.h as usize;
    // One spare byte: the last pixel is written as a whole u32.
    let mem = GlobalAlloc(GHND, 40 + size + 4);
    if mem.is_null() {
        return false;
    }
    let p = GlobalLock(mem) as *mut u8;
    let mut h: BITMAPINFOHEADER = zeroed();
    h.biSize = 40;
    h.biWidth = d.w;
    h.biHeight = d.h;
    h.biPlanes = 1;
    h.biBitCount = 24;
    h.biSizeImage = size as u32;
    copy_nonoverlapping(&h, p as _, 1);
    for y in 0..d.h {
        let mut q = p.add(40 + y as usize * stride);
        for &px in d.row(d.h - 1 - y, 0, d.w).iter() {
            (q as *mut u32).write_unaligned(px & 0xFFFFFF);
            q = q.add(3);
        }
    }
    GlobalUnlock(mem);
    put(CF_DIB, mem)
}

/// Puts a file on the clipboard, as if it had been copied in Explorer. `path` ends with a 0.
pub unsafe fn copy_file(path: &[u16]) -> bool {
    // Zeroed, so the list of names is terminated.
    let mem = GlobalAlloc(GHND, size_of::<DROPFILES>() + path.len() * 2 + 2);
    if mem.is_null() {
        return false;
    }
    let p = GlobalLock(mem) as *mut DROPFILES;
    (*p).pFiles = size_of::<DROPFILES>() as u32;
    (*p).fWide = 1;
    copy_nonoverlapping(path.as_ptr() as *const u8, p.add(1) as *mut u8, path.len() * 2);
    GlobalUnlock(mem);
    put(CF_HDROP, mem)
}

unsafe fn put(format: u32, mem: HGLOBAL) -> bool {
    if open_clipboard() {
        EmptyClipboard();
        let ok = !SetClipboardData(format, mem).is_null();
        CloseClipboard();
        if ok {
            return true;
        }
    }
    GlobalFree(mem);
    false
}

pub enum Paste {
    Text(Vec<u16>),
    Image(Img, f32, f32),
    Nothing,
}

pub unsafe fn paste() -> Paste {
    let mut out = Paste::Nothing;
    if !open_clipboard() {
        return out;
    }
    let text = GetClipboardData(CF_UNICODETEXT);
    if !text.is_null() {
        let p = GlobalLock(text) as *const u16;
        if !p.is_null() {
            // Plenty for a label; megabytes of text would freeze the overlay.
            let max = (GlobalSize(text) / 2).min(4096);
            let all = core::slice::from_raw_parts(p, max);
            let s = all.iter().take_while(|&&c| c != 0).copied().filter(|&c| c != 13).collect();
            GlobalUnlock(text);
            out = Paste::Text(s);
        }
    } else {
        let b = GetClipboardData(CF_BITMAP);
        if !b.is_null() {
            if let Some((i, w, h)) = Img::from_hbitmap(b as _) {
                out = Paste::Image(i, w, h);
            }
        }
    }
    CloseClipboard();
    out
}

#[derive(PartialEq)]
pub enum Saved {
    Yes,
    No,
    Failed,
}

/// Writes `<start> 2026-12-31 235959<end>`.
pub unsafe fn dated(to: *mut u16, start: PCWSTR, end: PCWSTR) {
    let mut t: SYSTEMTIME = zeroed();
    GetLocalTime(&mut t);
    wsprintfW(
        to,
        w!("%s %04d-%02d-%02d %02d%02d%02d%s"),
        start,
        t.wYear as i32,
        t.wMonth as i32,
        t.wDay as i32,
        t.wHour as i32,
        t.wMinute as i32,
        t.wSecond as i32,
        end,
    );
}

pub unsafe fn save(owner: HWND, d: &Dib) -> Saved {
    let mut path = [0u16; 1024];
    dated(path.as_mut_ptr(), w!("Screenshot"), w!(""));
    let mut o: OPENFILENAMEW = zeroed();
    o.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    o.hwndOwner = owner;
    o.lpstrFilter = w!("PNG image\0*.png\0JPEG image\0*.jpg;*.jpeg\0Bitmap\0*.bmp\0");
    o.lpstrFile = path.as_mut_ptr();
    o.nMaxFile = path.len() as u32 - 8;
    o.lpstrDefExt = w!("png");
    o.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY;
    if GetSaveFileNameW(&mut o) == 0 {
        return Saved::No;
    }
    // Write next to the target first, so a full disk cannot destroy the file being replaced.
    let n = path.iter().position(|&c| c == 0).unwrap_or(0);
    let mut tmp = path;
    for (t, c) in tmp[n..].iter_mut().zip(".part\0".encode_utf16()) {
        *t = c;
    }
    if encode(d, &path, &tmp)
        && MoveFileExW(tmp.as_ptr(), path.as_ptr(), MOVEFILE_REPLACE_EXISTING) != 0
    {
        return Saved::Yes;
    }
    DeleteFileW(tmp.as_ptr());
    Saved::Failed
}

/// The bubble on screen, if any.
pub static mut TOAST: HWND = null_mut();
static mut TOAST_TEXT: [u16; 128] = [0; 128];

/// Small click-through bubble for problems only; successful captures stay silent. It is excluded
/// from captures and destroys itself, so nothing keeps running afterwards.
pub unsafe fn toast(s: &[u16], ms: u32) {
    if !TOAST.is_null() {
        DestroyWindow(TOAST);
    }
    let n = s.len().min(127);
    TOAST_TEXT[..n].copy_from_slice(&s[..n]);
    TOAST_TEXT[n] = 0;

    let (m, dpi) = cursor_monitor();
    let sc = |v: i32| v * dpi / 96;
    let dc = GetDC(null_mut());
    let font = crate::ui_font(dpi, 10);
    let old = SelectObject(dc, font);
    let mut r: RECT = zeroed();
    DrawTextW(dc, s.as_ptr(), n as i32, &mut r, DT_CALCRECT | DT_SINGLELINE);
    SelectObject(dc, old);
    DeleteObject(font);
    ReleaseDC(null_mut(), dc);
    let (w, h) = (wd(&r) + sc(36), sc(40));

    let class = w!("GlintToast");
    crate::register_class(class, Some(toast_proc), null_mut());
    TOAST = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        class,
        TOAST_TEXT.as_ptr(),
        WS_POPUP,
        (m.left + m.right - w) / 2,
        m.bottom - h - sc(96),
        w,
        h,
        null_mut(),
        null_mut(),
        GetModuleHandleW(null()),
        null(),
    );
    SetLayeredWindowAttributes(TOAST, 0, 244, LWA_ALPHA);
    let round = DWMWCP_ROUND;
    DwmSetWindowAttribute(TOAST, DWMWA_WINDOW_CORNER_PREFERENCE as _, &round as *const _ as _, 4);
    SetWindowDisplayAffinity(TOAST, WDA_EXCLUDEFROMCAPTURE);
    SetTimer(TOAST, 1, ms, None);
    ShowWindow(TOAST, SW_SHOWNOACTIVATE);
}

unsafe extern "system" fn toast_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(h, &mut ps);
            let mut r: RECT = zeroed();
            GetClientRect(h, &mut r);
            let bg = CreateSolidBrush(crate::PANEL_REF);
            FillRect(dc, &r, bg);
            DeleteObject(bg);
            let font = crate::ui_font(crate::window_dpi(h), 10);
            let old = SelectObject(dc, font);
            SetBkMode(dc, TRANSPARENT as _);
            SetTextColor(dc, 0xF2F2F2);
            DrawTextW(dc, TOAST_TEXT.as_ptr(), -1, &mut r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            SelectObject(dc, old);
            DeleteObject(font);
            EndPaint(h, &ps);
            0
        }
        WM_TIMER => {
            DestroyWindow(h);
            TOAST = null_mut();
            crate::trim();
            0
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}
