//! Starting with Windows, and taking PrtSc over from Snipping Tool. Both only with consent.
//!
//! Autostart is a per-user sign-in task rather than the `Run` key: Explorer works through that key
//! late and one entry at a time, which can take minutes. The task needs no administrator rights.
use crate::{settings, wide, zeroed};
use alloc::vec::Vec;
use core::{
    mem::transmute_copy,
    ptr::{null, null_mut},
};
use windows_sys::{
    core::{GUID, HRESULT, PCWSTR},
    w,
    Win32::{
        System::{Com::*, Environment::*, LibraryLoader::*, Registry::*, SystemInformation::GetVersion},
        UI::{Controls::*, WindowsAndMessaging::*},
    },
};

/// Tells an instance started by the sign-in task to stay completely silent.
pub const BACKGROUND: &str = "/background";

const TASK_SERVICE: GUID = GUID::from_u128(0x0f87369f_a4e5_4cfc_bd3e_73e6154572dd);
const ITASK_SERVICE: GUID = GUID::from_u128(0x2faba4c7_4da9_4013_9697_20cc3fd40f85);
const CREATE_OR_UPDATE: i32 = 6;
const INTERACTIVE_TOKEN: i32 = 3;

/// COM object seen as a pointer to its method table (indices from the C headers). No object used
/// here is asked for a method beyond its own table.
pub type Obj = *mut *const [usize; 48];
/// Calls method number `$i`: `com!(object, index, (argument types), arguments...)`.
#[macro_export]
macro_rules! com {
    ($o:expr, $i:expr, ($($t:ty),*) $(, $a:expr)*) => {
        $crate::startup::method::<unsafe extern "system" fn($crate::startup::Obj $(, $t)*) -> i32>($o, $i)($o $(, $a)*)
    };
}
/// An empty VARIANT.
#[repr(C)]
#[derive(Clone, Copy)]
struct Empty([u64; 3]);
const NONE: Empty = Empty([0; 3]);

pub unsafe fn method<F: Copy>(o: Obj, i: usize) -> F {
    transmute_copy(&(**o)[i])
}
pub unsafe fn release(o: Obj) {
    method::<unsafe extern "system" fn(Obj) -> u32>(o, 2)(o);
}

/// BSTR layout: byte length, characters, terminator. The callee only reads it.
struct Bstr(Vec<u16>);
impl Bstr {
    fn new(s: &[u16]) -> Bstr {
        let bytes = s.len() as u32 * 2;
        let mut v = Vec::with_capacity(s.len() + 3);
        v.extend([bytes as u16, (bytes >> 16) as u16]);
        v.extend(s);
        v.push(0);
        Bstr(v)
    }
    fn ptr(&self) -> *const u16 {
        self.0[2..].as_ptr()
    }
}

/// Runs `f` on the root folder of the Task Scheduler. False if any step fails.
unsafe fn with_tasks(f: impl FnOnce(Obj, *const u16) -> bool) -> bool {
    CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
    let (mut svc, mut root): (Obj, Obj) = (null_mut(), null_mut());
    let mut ok = false;
    let ptr = &mut svc as *mut Obj as _;
    if CoCreateInstance(&TASK_SERVICE, null_mut(), CLSCTX_INPROC_SERVER, &ITASK_SERVICE, ptr) == 0 {
        type Connect = unsafe extern "system" fn(Obj, Empty, Empty, Empty, Empty) -> HRESULT;
        type GetFolder = unsafe extern "system" fn(Obj, *const u16, *mut Obj) -> HRESULT;
        let slash = Bstr::new(&[b'\\' as u16]);
        if method::<Connect>(svc, 10)(svc, NONE, NONE, NONE, NONE) == 0
            && method::<GetFolder>(svc, 7)(svc, slash.ptr(), &mut root) == 0
        {
            ok = f(root, Bstr::new(&wide("Glint")).ptr());
            release(root);
        }
        release(svc);
    }
    CoUninitialize();
    ok
}

pub unsafe fn enabled() -> bool {
    with_tasks(|root, name| {
        type GetTask = unsafe extern "system" fn(Obj, *const u16, *mut Obj) -> HRESULT;
        let mut task: Obj = null_mut();
        let found = method::<GetTask>(root, 13)(root, name, &mut task) == 0;
        if found {
            release(task);
        }
        found
    })
}

pub unsafe fn set_enabled(on: bool) -> bool {
    let xml = Bstr::new(&task_xml());
    with_tasks(|root, name| {
        type Delete = unsafe extern "system" fn(Obj, *const u16, i32) -> HRESULT;
        type Register = unsafe extern "system" fn(
            Obj, *const u16, *const u16, i32, Empty, Empty, i32, Empty, *mut Obj,
        ) -> HRESULT;
        if !on {
            return method::<Delete>(root, 15)(root, name, 0) == 0;
        }
        let mut task: Obj = null_mut();
        let ok = method::<Register>(root, 16)(
            root, name, xml.ptr(), CREATE_OR_UPDATE, NONE, NONE, INTERACTIVE_TOKEN, NONE, &mut task,
        ) == 0;
        if ok {
            release(task);
        }
        ok
    })
}

/// Names may contain `&`; `<` and `>` are not valid in user names or paths.
pub fn escape(s: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(s.len());
    for &c in s {
        out.push(c);
        if c == b'&' as u16 {
            out.extend("amp;".encode_utf16());
        }
    }
    out
}

unsafe fn task_xml() -> Vec<u16> {
    let (mut user, mut path) = ([0u16; 512], [0u16; 1024]);
    let n = ExpandEnvironmentStringsW(w!("%USERDOMAIN%\\%USERNAME%"), user.as_mut_ptr(), 512);
    let user = escape(&user[..(n as usize).clamp(1, 512) - 1]);
    let n = GetModuleFileNameW(null_mut(), path.as_mut_ptr(), 1024);
    let path = escape(&path[..n as usize]);
    // Naming the user in the trigger is what makes this allowed without elevation.
    // Priority 5 is normal; the default for tasks is below normal.
    [
        &wide("<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><Triggers><LogonTrigger><UserId>")[..],
        &user,
        &wide("</UserId></LogonTrigger></Triggers><Principals><Principal id=\"A\"><UserId>"),
        &user,
        &wide("</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>5</Priority></Settings><Actions><Exec><Command>"),
        &path,
        &wide("</Command><Arguments>"),
        &wide(BACKGROUND),
        &wide("</Arguments></Exec></Actions></Task>"),
    ]
    .concat()
}

const KEYBOARD: PCWSTR = w!("Control Panel\\Keyboard");
const SNIPPING: PCWSTR = w!("PrintScreenKeyForSnippingEnabled");

/// True when Windows itself sends PrtSc to Snipping Tool.
pub unsafe fn snipping_owns_prtsc() -> bool {
    // On by default since Windows 11 22H2.
    let mut v = (GetVersion() >> 16 >= 22621) as u32;
    let p = &mut v as *mut u32 as _;
    RegGetValueW(HKEY_CURRENT_USER, KEYBOARD, SNIPPING, RRF_RT_REG_DWORD, null_mut(), p, &mut 4);
    v != 0
}

/// The same switch as Settings > Accessibility > Keyboard > "Use the Print screen key...".
pub unsafe fn give_prtsc_to_snipping(on: bool) {
    let v = on as u32;
    let p = &v as *const u32 as _;
    RegSetKeyValueW(HKEY_CURRENT_USER, KEYBOARD, SNIPPING, REG_DWORD, p, 4);
    SendNotifyMessageW(HWND_BROADCAST, WM_SETTINGCHANGE, 0, KEYBOARD as _);
    settings::claim_keys();
}

/// One question, asked once on the first start and afterwards only from the tray menu.
pub unsafe fn setup() {
    static mut ASKING: bool = false;
    let conflict = snipping_owns_prtsc();
    if ASKING || (!conflict && enabled()) {
        return;
    }
    const YES: i32 = 100;
    let buttons = [TASKDIALOG_BUTTON {
        nButtonID: YES,
        pszButtonText: if conflict { w!("Use Glint for PrtSc") } else { w!("Start with Windows") },
    }, TASKDIALOG_BUTTON { nButtonID: IDCANCEL, pszButtonText: w!("Not now") }];
    let mut c: TASKDIALOGCONFIG = zeroed();
    c.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
    c.hInstance = GetModuleHandleW(null());
    c.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_VERIFICATION_FLAG_CHECKED;
    c.pszWindowTitle = w!("Glint");
    c.Anonymous1.pszMainIcon = 1 as _;
    c.pButtons = buttons.as_ptr();
    c.cButtons = 2;
    c.nDefaultButton = YES;
    if conflict {
        c.pszMainInstruction = w!("Let PrtSc open Glint?");
        c.pszContent = w!("Windows currently gives this key to Snipping Tool. Glint can switch that off for you.\n\nWin+Shift+S still opens Snipping Tool, and you can switch back in Glint\u{2019}s settings at any time.");
        c.pszVerificationText = w!("Start Glint when I sign in to Windows");
    } else {
        c.pszMainInstruction = w!("Start Glint with Windows?");
        c.pszContent = w!("Glint waits silently in the notification area, so your shortcuts work as soon as you sign in.");
    }
    let (mut button, mut checked) = (0, 1);
    ASKING = true;
    let shown = TaskDialogIndirect(&c, &mut button, null_mut(), &mut checked) == 0;
    ASKING = false;
    if shown && button == YES {
        if conflict {
            give_prtsc_to_snipping(false);
        }
        if checked != 0 && !set_enabled(true) {
            autostart_failed();
        }
    }
    crate::trim();
}

pub unsafe fn autostart_failed() {
    crate::output::toast(&wide("Windows did not allow Glint to start automatically."), 3000);
}
