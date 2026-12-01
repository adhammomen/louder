//! The icon beside the clock, and the rule that only one Louder runs.
//!
//! A hidden ordinary window owns the icon. It must not be a message-only window: those are never told that Windows is
//! shutting down, and shutting down is when volumes have to be given back.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::SeqCst};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const CLASS: PCWSTR = w!("LouderTray");
const CLICK: u32 = WM_APP + 1;
const SHOW: u32 = WM_APP + 2;
const OPEN: usize = 1;
const FIX: usize = 2;
const QUIT: usize = 3;
const LOGIN: usize = 4;

/// The program's main window, once it exists.
static MAIN: AtomicIsize = AtomicIsize::new(0);
static TRAY: AtomicIsize = AtomicIsize::new(0);
/// The main window is out of sight.
static HIDDEN: AtomicBool = AtomicBool::new(false);
/// The window system has shown the window once.
static SETTLED: AtomicBool = AtomicBool::new(false);
static TOLD: AtomicBool = AtomicBool::new(false);
static REBORN: AtomicU32 = AtomicU32::new(0);
static ACTS: OnceLock<Acts> = OnceLock::new();

pub struct Acts {
    /// Takes every boost off and repairs what is stuck. Says how many were repaired.
    pub fix: Box<dyn Fn() -> usize + Send + Sync>,
    /// Gives every volume back and returns when that is done.
    pub end: Box<dyn Fn() + Send + Sync>,
}

/// False when another Louder is already running. Its window is brought forward instead, unless `quiet`.
pub fn only_one(quiet: bool) -> bool {
    unsafe {
        // Never closed: Windows drops it when this process ends, however it ends.
        let m = CreateMutexW(None, false, w!("Local\\Louder-one"));
        let taken = GetLastError() == ERROR_ALREADY_EXISTS;
        if m.is_err() || !taken {
            return true;
        }
        if quiet {
            return false;
        }
        // The other one may still be starting.
        for _ in 0..30 {
            if let Ok(h) = FindWindowW(CLASS, None) {
                let mut pid = 0;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                let _ = PostMessageW(Some(h), SHOW, WPARAM(0), LPARAM(0));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }
}

fn icon(px: i32) -> HICON {
    unsafe {
        let me = GetModuleHandleW(None).unwrap_or_default();
        match LoadImageW(Some(me.into()), PCWSTR(1 as _), IMAGE_ICON, px, px, LR_DEFAULTCOLOR) {
            Ok(h) => HICON(h.0),
            Err(_) => LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
        }
    }
}

/// Tells the tray which window to show and hide, and gives that window its icon.
pub fn main_window(hwnd: isize) {
    MAIN.store(hwnd, SeqCst);
    if hidden() {
        cloak(true);
    }
    unsafe {
        let h = HWND(hwnd as _);
        for (kind, metric) in [(ICON_SMALL, SM_CXSMICON), (ICON_BIG, SM_CXICON)] {
            let i = icon(GetSystemMetrics(metric));
            SendMessageW(h, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(i.0 as isize)));
        }
    }
}

/// Out of sight even while Windows counts it as visible.
fn cloak(yes: bool) {
    let v = windows::core::BOOL::from(yes);
    unsafe {
        let _ = DwmSetWindowAttribute(HWND(MAIN.load(SeqCst) as _), DWMWA_CLOAK, &v as *const _ as _, 4);
    }
}

/// The window system insists on showing every window once. True while that is not yet undone.
pub fn stay_hidden() -> bool {
    let h = HWND(MAIN.load(SeqCst) as _);
    if !hidden() || h.is_invalid() {
        return false;
    }
    if unsafe { IsWindowVisible(h).as_bool() } {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
        cloak(false);
        SETTLED.store(true, SeqCst);
    }
    !SETTLED.load(SeqCst)
}

/// Is there an icon to come back from?
pub fn ready() -> bool {
    TRAY.load(SeqCst) != 0
}

pub fn hidden() -> bool {
    HIDDEN.load(SeqCst)
}

/// From now on the window is out of sight and nobody needs to be told.
pub fn start_hidden() {
    HIDDEN.store(true, SeqCst);
    TOLD.store(true, SeqCst);
}

/// Hides the main window. The first time, says where it went.
pub fn hide() {
    HIDDEN.store(true, SeqCst);
    unsafe {
        let _ = ShowWindow(HWND(MAIN.load(SeqCst) as _), SW_HIDE);
    }
    if !TOLD.swap(true, SeqCst) {
        say("Louder is still running", "Boosts stay on. Right-click this icon to quit.");
    }
}

pub fn show() {
    unsafe {
        let h = HWND(MAIN.load(SeqCst) as _);
        HIDDEN.store(false, SeqCst);
        if !h.is_invalid() {
            cloak(false);
            let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
            let _ = SetForegroundWindow(h);
        }
    }
}

fn data() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: HWND(TRAY.load(SeqCst) as _),
        uID: 1,
        ..Default::default()
    }
}

fn text(to: &mut [u16], s: &str) {
    let room = to.len() - 1;
    for (d, c) in to[..room].iter_mut().zip(s.encode_utf16()) {
        *d = c;
    }
}

fn say(title: &str, body: &str) {
    let mut d = data();
    d.uFlags = NIF_INFO;
    text(&mut d.szInfoTitle, title);
    text(&mut d.szInfo, body);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
    }
}

fn add() -> bool {
    let mut d = data();
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    d.uCallbackMessage = CLICK;
    unsafe {
        d.hIcon = icon(GetSystemMetrics(SM_CXSMICON));
        text(&mut d.szTip, "Louder");
        let ok = Shell_NotifyIconW(NIM_ADD, &d).as_bool();
        d.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &d);
        ok
    }
}

fn remove() {
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data());
    }
}

fn menu(h: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, OPEN, w!("Open Louder"));
        let _ = AppendMenuW(m, MF_STRING, FIX, w!("Fix my sound"));
        let tick = if crate::login::on() { MF_CHECKED } else { MF_UNCHECKED };
        let _ = AppendMenuW(m, MF_STRING | tick, LOGIN, w!("Start with Windows"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(m, MF_STRING, QUIT, w!("Quit"));
        let _ = SetMenuDefaultItem(m, OPEN as u32, 0);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Without this the menu stays open when the user clicks elsewhere.
        let _ = SetForegroundWindow(h);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, None, h, None);
        let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }
}

fn quit() -> ! {
    if let Some(a) = ACTS.get() {
        (a.end)();
    }
    remove();
    std::process::exit(0)
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        CLICK => match (lp.0 as u32) & 0xffff {
            NIN_SELECT => show(),
            x if x == NIN_SELECT | NINF_KEY => show(),
            WM_CONTEXTMENU => menu(h),
            _ => {}
        },
        SHOW => show(),
        WM_COMMAND => match wp.0 & 0xffff {
            OPEN => show(),
            FIX => {
                let n = ACTS.get().map_or(0, |a| (a.fix)());
                let t = if n > 0 { format!("Every boost is off. Repaired {n}.") } else { "Every boost is off.".into() };
                say("Fix my sound", &t);
            }
            LOGIN => {
                if !crate::login::set(!crate::login::on()) {
                    say("Start with Windows", "Windows did not allow the change.");
                }
            }
            QUIT => quit(),
            _ => {}
        },
        WM_QUERYENDSESSION => return LRESULT(1),
        // Signing out or shutting down: this is the last moment anything can be given back.
        WM_ENDSESSION if wp.0 != 0 => quit(),
        // An installer or Task Manager asking politely.
        WM_CLOSE => quit(),
        m if m != 0 && m == REBORN.load(SeqCst) => {
            // Explorer restarted and forgot every icon.
            add();
        }
        _ => return unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
    LRESULT(0)
}

/// Starts the icon on a thread of its own.
pub fn start(acts: Acts) {
    let _ = ACTS.set(acts);
    std::thread::spawn(|| unsafe {
        let me = GetModuleHandleW(None).unwrap_or_default();
        let c = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: me.into(), lpszClassName: CLASS, ..Default::default() };
        RegisterClassW(&c);
        REBORN.store(RegisterWindowMessageW(w!("TaskbarCreated")), SeqCst);
        let Ok(h) = CreateWindowExW(WS_EX_TOOLWINDOW, CLASS, w!("Louder"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(me.into()), None)
        else {
            return;
        };
        TRAY.store(h.0 as isize, SeqCst);
        // Right after signing in, Explorer may not be there yet.
        for _ in 0..20 {
            if add() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    });
}

/// Takes the icon away.
pub fn stop() {
    remove();
}

/// Ends every copy of this program's window that is running: for tests and installers.
pub fn close_running() -> bool {
    unsafe {
        match FindWindowW(CLASS, None) {
            Ok(h) => PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok(),
            Err(_) => false,
        }
    }
}
