//! host — PinIt's hidden helper window and everything that needs one.
//!
//! One hidden top-level window on the UI thread receives what Windows sends
//! to an app rather than to a visible window: global hotkeys, the tray icon's
//! clicks, "Windows is shutting down", a second launch asking us to show
//! ourselves, and Explorer restarting (the tray icon must then be re-added).
//! Slint's event loop dispatches messages for every window on this thread, so
//! nothing here needs a loop or a thread of its own.
//!
//! It must be top-level, not message-only: message-only windows never see the
//! WM_QUERYENDSESSION broadcast.

use std::cell::RefCell;
use std::mem::size_of;

use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_NOSOUND, NIIF_USER,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{w, HSTRING, PCWSTR};

use crate::win::Hwnd;

/// What the helper window tells the app.
#[derive(Clone, Copy, Debug)]
pub enum Event {
    Hotkey(i32),
    TrayActivate,
    TrayMenu { x: i32, y: i32 },
    ShowRequested,
    ForegroundChanged,
    BordersNeedSync,
    SessionEnding,
    SessionEndCancelled,
    SessionEnded,
}

const WM_TRAY: u32 = WM_APP + 1;
const WM_SHOW_REQUEST: u32 = WM_APP + 2;
const TRAY_ID: u32 = 1;

type Handler = Box<dyn Fn(Event)>;

thread_local! {
    static HANDLER: RefCell<Option<Handler>> = const { RefCell::new(None) };
    static HOST: RefCell<HWND> = const { RefCell::new(HWND(std::ptr::null_mut())) };
    static TASKBAR_CREATED: RefCell<u32> = const { RefCell::new(0) };
    static TRAY: RefCell<Option<TrayState>> = const { RefCell::new(None) };
    static HOOK: RefCell<Option<HWINEVENTHOOK>> = const { RefCell::new(None) };
    static BORDER_HOOKS: RefCell<Vec<HWINEVENTHOOK>> = const { RefCell::new(Vec::new()) };
    static BORDER_SYNC_QUEUED: RefCell<bool> = const { RefCell::new(false) };
}

struct TrayState {
    icon: HICON,
    tip: String,
    visible: bool,
}

/// Deliver an event. Most go through the event loop so the app is never
/// re-entered from inside one of its own calls (a tray menu runs a modal
/// loop, for example). Session-end events are delivered at once: Windows
/// expects an answer before it moves on.
fn emit(event: Event, now: bool) {
    if now {
        HANDLER.with(|h| {
            if let Ok(h) = h.try_borrow()
                && let Some(h) = h.as_ref()
            {
                h(event);
            }
        });
    } else {
        let _ = slint::invoke_from_event_loop(move || {
            HANDLER.with(|h| {
                if let Some(h) = h.borrow().as_ref() {
                    h(event);
                }
            })
        });
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY => emit(Event::Hotkey(wp.0 as i32), false),
            WM_TRAY => {
                // NOTIFYICON_VERSION_4: the event is in LOWORD(lParam), the
                // anchor point in wParam.
                let event = (lp.0 & 0xffff) as u32;
                let (x, y) = ((wp.0 & 0xffff) as i16 as i32, ((wp.0 >> 16) & 0xffff) as i16 as i32);
                match event {
                    WM_CONTEXTMENU => emit(Event::TrayMenu { x, y }, false),
                    0x400 /* NIN_SELECT */ | 0x401 /* NIN_KEYSELECT */ => emit(Event::TrayActivate, false),
                    _ => {}
                }
            }
            WM_SHOW_REQUEST => emit(Event::ShowRequested, false),
            WM_QUERYENDSESSION => {
                emit(Event::SessionEnding, true);
                return LRESULT(1);
            }
            WM_ENDSESSION => {
                emit(if wp.0 != 0 { Event::SessionEnded } else { Event::SessionEndCancelled }, true);
                return LRESULT(0);
            }
            _ => {
                if msg != 0 && msg == TASKBAR_CREATED.with(|t| *t.borrow()) {
                    readd_tray();
                }
            }
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

fn class_name() -> HSTRING {
    HSTRING::from(format!("PinItHost{}", crate::instance_suffix()))
}

/// Another PinIt is already running in this session: ask it to show itself.
/// Returns true if this process should exit.
pub fn hand_off_to_running_instance() -> bool {
    let name = HSTRING::from(format!("PinIt_SingleInstance_v2{}", crate::instance_suffix()));
    unsafe {
        // Kept for the life of the process; the installer uses it as AppMutex.
        let mutex: windows::core::Result<HANDLE> = CreateMutexW(None, false, &name);
        if mutex.is_ok() && GetLastError() != ERROR_ALREADY_EXISTS {
            std::mem::forget(mutex);
            return false;
        }
        if let Ok(other) = FindWindowW(&class_name(), PCWSTR::null()) {
            let mut pid = 0;
            GetWindowThreadProcessId(other, Some(&mut pid));
            let _ = AllowSetForegroundWindow(pid);
            let _ = PostMessageW(Some(other), WM_SHOW_REQUEST, WPARAM(0), LPARAM(0));
        }
        true
    }
}

pub fn create(handler: impl Fn(Event) + 'static) -> Hwnd {
    HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(handler)));
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = class_name();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: PCWSTR(class.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            &class,
            w!("PinIt"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .expect("could not create PinIt's helper window");
        HOST.with(|h| *h.borrow_mut() = hwnd);
        TASKBAR_CREATED.with(|t| *t.borrow_mut() = RegisterWindowMessageW(w!("TaskbarCreated")));
        hwnd.0 as Hwnd
    }
}

fn host() -> HWND {
    HOST.with(|h| *h.borrow())
}

// ---- Hotkeys ---------------------------------------------------------------

/// Register (or replace) hotkey `id`. False if another app owns the combination.
pub fn register_hotkey(id: i32, mods: u32, vk: u32) -> bool {
    unsafe {
        let _ = UnregisterHotKey(Some(host()), id);
        RegisterHotKey(Some(host()), id, HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT, vk).is_ok()
    }
}

pub fn unregister_hotkey(id: i32) {
    unsafe {
        let _ = UnregisterHotKey(Some(host()), id);
    }
}

// ---- Foreground changes ----------------------------------------------------

unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    emit(Event::ForegroundChanged, false);
}

/// Hear about every foreground change while windows are pinned. Out of
/// context: nothing is injected into other apps; Windows queues the event to
/// this thread.
pub fn watch_foreground(on: bool) {
    HOOK.with(|hook| {
        let mut hook = hook.borrow_mut();
        match (on, hook.is_some()) {
            (true, false) => unsafe {
                let h = SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(on_foreground),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
                if !h.is_invalid() {
                    *hook = Some(h);
                }
            },
            (false, true) => unsafe {
                let _ = UnhookWinEvent(hook.take().unwrap());
            },
            _ => {}
        }
    });
}

// WinEvent constants used for persistent border tracking.
const EV_MINIMIZE_START: u32 = 0x0016; // EVENT_SYSTEM_MINIMIZESTART
const EV_MINIMIZE_END: u32 = 0x0017; // EVENT_SYSTEM_MINIMIZEEND
const EV_OBJECT_SHOW: u32 = 0x8002; // EVENT_OBJECT_SHOW
const EV_OBJECT_HIDE: u32 = 0x8003; // EVENT_OBJECT_HIDE
const EV_OBJECT_LOCATIONCHANGE: u32 = 0x800B; // EVENT_OBJECT_LOCATIONCHANGE
const EV_OBJECT_CLOAKED: u32 = 0x8017; // EVENT_OBJECT_CLOAKED
const EV_OBJECT_UNCLOAKED: u32 = 0x8018; // EVENT_OBJECT_UNCLOAKED

unsafe extern "system" fn on_border_window_event(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _: u32,
    _: u32,
) {
    // Ignore child widgets (carets, scrollbars, etc.) and unpinned windows.
    if id_object != 0 || id_child != 0 || (hwnd.0 as Hwnd) == 0 {
        return;
    }
    if !crate::flash::is_persistent(hwnd.0 as Hwnd) {
        return;
    }
    let queued = BORDER_SYNC_QUEUED.with(|flag| {
        if let Ok(mut f) = flag.try_borrow_mut()
            && !*f
        {
            *f = true;
            return true;
        }
        false
    });
    if queued {
        emit(Event::BordersNeedSync, false);
    }
}

pub fn clear_border_sync_queued() {
    BORDER_SYNC_QUEUED.with(|flag| {
        if let Ok(mut f) = flag.try_borrow_mut() {
            *f = false;
        }
    });
}

/// Watch move/resize, visibility, minimize, and cloak changes for persistent
/// borders. Installed only while persistent borders are enabled and active.
pub fn watch_border_windows(on: bool) {
    BORDER_HOOKS.with(|hooks| {
        let mut hooks = hooks.borrow_mut();
        match (on, hooks.is_empty()) {
            (true, true) => {
                let ranges = [
                    (EV_OBJECT_LOCATIONCHANGE, EV_OBJECT_LOCATIONCHANGE),
                    (EV_OBJECT_SHOW, EV_OBJECT_HIDE),
                    (EV_OBJECT_CLOAKED, EV_OBJECT_UNCLOAKED),
                    (EV_MINIMIZE_START, EV_MINIMIZE_END),
                ];
                for (min, max) in ranges {
                    let h = unsafe {
                        SetWinEventHook(
                            min,
                            max,
                            None,
                            Some(on_border_window_event),
                            0,
                            0,
                            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                        )
                    };
                    if !h.is_invalid() {
                        hooks.push(h);
                    }
                }
            }
            (false, false) => {
                for h in hooks.drain(..) {
                    unsafe {
                        let _ = UnhookWinEvent(h);
                    }
                }
                clear_border_sync_queued();
            }
            _ => {}
        }
    });
}

// ---- Tray icon --------------------------------------------------------------

fn copy_wide(dst: &mut [u16], s: &str) {
    let src: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..src.len()].copy_from_slice(&src);
    dst[src.len()] = 0;
}

fn tray_data() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: host(),
        uID: TRAY_ID,
        ..Default::default()
    }
}

pub fn add_tray(tip: &str, visible: bool) {
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let size = GetSystemMetrics(SM_CXSMICON);
        let icon = LoadImageW(Some(instance.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
            .map(|h| HICON(h.0))
            .unwrap_or_default();
        TRAY.with(|t| *t.borrow_mut() = Some(TrayState { icon, tip: tip.to_string(), visible }));
    }
    if visible {
        readd_tray();
    }
}

pub fn set_tray_visible(visible: bool) {
    let changed = TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(state) = t.as_mut() else { return false };
        if state.visible == visible {
            return false;
        }
        state.visible = visible;
        true
    });
    if !changed {
        return;
    }
    if visible {
        readd_tray();
    } else {
        remove_tray();
    }
}

fn readd_tray() {
    TRAY.with(|t| {
        let t = t.borrow();
        let Some(state) = t.as_ref() else { return };
        if !state.visible {
            return;
        }
        let mut data = tray_data();
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = state.icon;
        copy_wide(&mut data.szTip, &state.tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &data);
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &data);
        }
    });
}

pub fn set_tray_tip(tip: &str) {
    let visible = TRAY.with(|t| {
        let mut t = t.borrow_mut();
        let Some(state) = t.as_mut() else { return false };
        state.tip = tip.to_string();
        state.visible
    });
    if !visible {
        return;
    }
    let mut data = tray_data();
    data.uFlags = NIF_TIP | NIF_SHOWTIP;
    copy_wide(&mut data.szTip, tip);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

/// A notification from the tray icon. Windows 10/11 shows it as a toast.
pub fn notify(title: &str, message: &str) {
    let icon = TRAY.with(|t| {
        let t = t.borrow();
        let state = t.as_ref()?;
        state.visible.then_some(state.icon)
    });
    let Some(icon) = icon else { return };
    let mut data = tray_data();
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = NIIF_USER | NIIF_NOSOUND;
    data.hBalloonIcon = icon;
    copy_wide(&mut data.szInfoTitle, title);
    copy_wide(&mut data.szInfo, message);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

pub fn remove_tray() {
    let data = tray_data();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

pub enum MenuItem {
    Command { id: u32, text: String, checked: bool, enabled: bool },
    Separator,
}

/// Show a native popup menu at (x, y); returns the chosen command id.
/// Blocks in a modal loop until the menu closes. `rtl` lays it out right to
/// left, for Arabic and Urdu.
pub fn popup_menu(items: &[MenuItem], x: i32, y: i32, default_id: u32, rtl: bool) -> Option<u32> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for item in items {
            match item {
                MenuItem::Separator => {
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                }
                MenuItem::Command { id, text, checked, enabled } => {
                    let mut flags = MF_STRING;
                    if *checked {
                        flags |= MF_CHECKED;
                    }
                    if !*enabled {
                        flags |= MF_GRAYED;
                    }
                    // "&" marks an access key in menus; show it literally.
                    let label = HSTRING::from(text.replace('&', "&&"));
                    let _ = AppendMenuW(menu, flags, *id as usize, &label);
                }
            }
        }
        let _ = SetMenuDefaultItem(menu, default_id, 0);
        // Without this the menu won't close when the user clicks elsewhere.
        let _ = SetForegroundWindow(host());
        let mut flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN;
        if rtl {
            flags |= TPM_LAYOUTRTL;
        }
        let chosen = TrackPopupMenuEx(
            menu,
            flags.0,
            x,
            y,
            host(),
            None,
        );
        let _ = PostMessageW(Some(host()), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        (chosen.0 != 0).then_some(chosen.0 as u32)
    }
}

pub fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

pub fn open_url(url: &str) {
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    }
}
