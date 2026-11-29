//! An owned Windows notification icon, with a private hidden message window.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_SETVERSION, NIN_SELECT,
    NINF_KEY, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, HMENU, IDI_APPLICATION, KillTimer, LoadIconW,
    MF_STRING, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, TranslateMessage, WINDOW_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_NULL, WM_QUIT, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
};
use windows::core::{PCWSTR, w};

use crate::{PlatformError, Result};

const CALLBACK: u32 = WM_APP + 41;
const RETRY_TIMER: usize = 1;
const SHOW: usize = 1;
const QUIT: usize = 2;

/// User actions from the notification icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    Show,
    Quit,
}

struct Shared {
    thread_id: AtomicU32,
    stopping: AtomicBool,
}

/// Dropping the owner removes the icon and closes its native worker.
pub struct TrayIcon {
    events: mpsc::Receiver<TrayEvent>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl TrayIcon {
    /// Does not hide any app window. Callers may hide only after this succeeds.
    pub fn new(waker: impl Fn() + Send + Sync + 'static) -> Result<Self> {
        let (send_event, events) = mpsc::channel();
        let (ready, startup) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared {
            thread_id: AtomicU32::new(0),
            stopping: AtomicBool::new(false),
        });
        let worker = shared.clone();
        let thread = std::thread::Builder::new()
            .name("tsremote-tray".to_owned())
            .spawn(move || run(worker, send_event, Arc::new(waker), ready))
            .map_err(PlatformError::io("start notification icon"))?;
        let mut icon = Self {
            events,
            shared,
            thread: Some(thread),
        };
        match startup.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(icon),
            Ok(Err(error)) => {
                icon.stop();
                Err(error)
            }
            Err(_) => {
                icon.stop();
                Err(PlatformError::Timeout(
                    "prepare notification icon".to_owned(),
                ))
            }
        }
    }

    pub fn try_event(&self) -> Option<TrayEvent> {
        self.events.try_recv().ok()
    }

    fn stop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        let thread_id = self.shared.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            // SAFETY: the worker creates its message queue before publishing
            // this id. No pointers or borrowed data cross the thread boundary.
            let _ = unsafe { PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.stop();
    }
}

struct State {
    notify: NOTIFYICONDATAW,
    menu: HMENU,
    taskbar_created: u32,
    events: mpsc::Sender<TrayEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    installed: bool,
}

impl State {
    fn install(&mut self) -> bool {
        // SAFETY: notify is initialized with the worker-owned live window,
        // a shared stock icon and the exact ABI size.
        self.installed = unsafe { Shell_NotifyIconW(NIM_ADD, &self.notify) }.as_bool();
        if self.installed {
            self.notify.Anonymous = NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            };
            // SAFETY: the icon has just been added using these identifiers.
            let _ = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &self.notify) };
            // SAFETY: only this window's retry timer is removed.
            let _ = unsafe { KillTimer(Some(self.notify.hWnd), RETRY_TIMER) };
        }
        self.installed
    }

    fn emit(&self, event: TrayEvent) {
        let _ = self.events.send(event);
        (self.wake)();
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: these native resources belong to this worker. Deleting an
        // icon after an Explorer restart is harmless if it no longer exists.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.notify);
            let _ = KillTimer(Some(self.notify.hWnd), RETRY_TIMER);
            let _ = DestroyMenu(self.menu);
            let _ = DestroyWindow(self.notify.hWnd);
        }
    }
}

thread_local! {
    // Window procedures execute on the worker that owns their hidden window.
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn prepare(events: mpsc::Sender<TrayEvent>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<State> {
    // SAFETY: querying the current executable module handle has no preconditions.
    let module = unsafe { GetModuleHandleW(None) }
        .map(|h| HINSTANCE(h.0))
        .unwrap_or_default();
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: module,
        lpszClassName: w!("TSRemoteNotificationWindow"),
        ..Default::default()
    };
    // SAFETY: class and its static procedure remain valid for the process;
    // registering an already registered identical class is supported below.
    if unsafe { RegisterClassW(&class) } == 0 {
        // SAFETY: called immediately after the failed registration.
        if unsafe { GetLastError() } != ERROR_CLASS_ALREADY_EXISTS {
            return Err(PlatformError::win32("register notification window")(
                windows::core::Error::from_thread(),
            ));
        }
    }
    // SAFETY: the registered class uses our static procedure. This hidden
    // top-level tool window receives Explorer's TaskbarCreated broadcast;
    // a message-only window would never receive that broadcast.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("TS Remote"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module),
            None,
        )
    }
    .map_err(PlatformError::win32("create notification window"))?;
    // SAFETY: resource ID 1 is the embedded TS Remote icon when running inside
    // `tsremote.exe`; fallback stock icon is shared and must not be destroyed.
    let tray_icon = unsafe { LoadIconW(Some(module), PCWSTR(std::ptr::without_provenance(1))) }
        .or_else(|_| unsafe { LoadIconW(None, IDI_APPLICATION) });
    let stock_icon = match tray_icon {
        Ok(icon) => icon,
        Err(error) => {
            // SAFETY: this is the newly created worker-owned hidden window.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(PlatformError::win32("load notification icon")(error));
        }
    };
    // SAFETY: a popup menu has no additional creation preconditions.
    let menu = match unsafe { CreatePopupMenu() } {
        Ok(menu) => menu,
        Err(error) => {
            // SAFETY: this is the newly created worker-owned hidden window.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(PlatformError::win32("create notification menu")(error));
        }
    };
    let mut state = State {
        notify: NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: CALLBACK,
            hIcon: stock_icon,
            ..Default::default()
        },
        menu,
        // SAFETY: this is the documented Explorer broadcast name.
        taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
        events,
        wake,
        installed: false,
    };
    let tip: Vec<u16> = "TS Remote · 双击打开主界面，右键退出"
        .encode_utf16()
        .collect();
    state.notify.szTip[..tip.len()].copy_from_slice(&tip);
    // SAFETY: menu is owned here; all labels are static terminated strings.
    unsafe {
        AppendMenuW(menu, MF_STRING, SHOW, w!("打开主界面"))
            .map_err(PlatformError::win32("add notification menu item"))?;
        AppendMenuW(menu, MF_STRING, QUIT, w!("退出软件"))
            .map_err(PlatformError::win32("add notification menu item"))?;
    }
    if !state.install() {
        // Explorer's notification area may not be ready yet (e.g. at logon);
        // retry via timer instead of failing tray creation permanently.
        // SAFETY: hwnd is a live worker-owned window.
        unsafe {
            SetTimer(Some(hwnd), RETRY_TIMER, 2000, None);
        }
    }
    Ok(state)
}

fn run(
    shared: Arc<Shared>,
    events: mpsc::Sender<TrayEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
    ready: mpsc::SyncSender<Result<()>>,
) {
    let mut message = MSG::default();
    // SAFETY: creates this worker's message queue before its id is published.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: querying this worker's id has no preconditions.
    shared
        .thread_id
        .store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    match prepare(events, wake) {
        Ok(state) => STATE.with(|slot| *slot.borrow_mut() = Some(state)),
        Err(error) => {
            let _ = ready.send(Err(error));
            shared.thread_id.store(0, Ordering::Release);
            return;
        }
    }
    let _ = ready.send(Ok(()));
    while !shared.stopping.load(Ordering::Acquire) {
        // SAFETY: message is a live worker-owned output buffer.
        if unsafe { GetMessageW(&mut message, None, 0, 0) }.0 <= 0 {
            break;
        }
        // SAFETY: dispatches only messages retrieved by this worker.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    // Take before dropping: DestroyWindow may re-enter the procedure.
    let state = STATE.with(|slot| slot.borrow_mut().take());
    drop(state);
    shared.thread_id.store(0, Ordering::Release);
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = STATE.with(|slot| {
        let Ok(mut slot) = slot.try_borrow_mut() else {
            return false;
        };
        let Some(state) = slot.as_mut() else {
            return false;
        };
        if msg == state.taskbar_created && state.taskbar_created != 0 {
            state.installed = false;
            if !state.install() {
                // SAFETY: this retry belongs to the live worker window and
                // is removed on successful reinstall or owner teardown.
                unsafe {
                    SetTimer(Some(hwnd), RETRY_TIMER, 2000, None);
                }
            }
            return true;
        }
        if msg == WM_TIMER && wparam.0 == RETRY_TIMER {
            if !state.installed {
                state.install();
            }
            return true;
        }
        if msg != CALLBACK {
            return false;
        }
        let event = lparam.0 as u32 & 0xffff;
        if event == NIN_SELECT
            || event == NIN_SELECT | NINF_KEY
            || matches!(event, WM_LBUTTONUP | WM_LBUTTONDBLCLK)
        {
            state.emit(TrayEvent::Show);
        } else if matches!(event, WM_CONTEXTMENU | WM_RBUTTONUP) {
            let mut point = POINT::default();
            // SAFETY: the output buffer and the worker-owned menu/window
            // are live. Foreground ownership lets the menu dismiss normally.
            unsafe {
                if GetCursorPos(&mut point).is_ok() {
                    let _ = SetForegroundWindow(hwnd);
                    let command = TrackPopupMenu(
                        state.menu,
                        TPM_RETURNCMD | TPM_RIGHTBUTTON,
                        point.x,
                        point.y,
                        None,
                        hwnd,
                        None,
                    )
                    .0 as usize;
                    if command == SHOW {
                        state.emit(TrayEvent::Show);
                    }
                    if command == QUIT {
                        state.emit(TrayEvent::Quit);
                    }
                    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                }
            }
        }
        true
    });
    if handled {
        LRESULT(0)
    } else {
        // SAFETY: forward the original parameters to the default procedure.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the interactive Windows Explorer notification area"]
    fn native_icon_lifetime_joins_the_worker_and_can_be_created_again() {
        // Only a temporary icon is added. No foreground window, registry,
        // service or user input is touched; the icon is deleted on every exit.
        for _ in 0..3 {
            let mut icon = TrayIcon::new(|| {}).expect("create real notification icon");
            assert_ne!(icon.shared.thread_id.load(Ordering::Acquire), 0);
            assert!(icon.try_event().is_none());
            assert!(!icon.thread.as_ref().unwrap().is_finished());
            icon.stop();
            assert_eq!(icon.shared.thread_id.load(Ordering::Acquire), 0);
            assert!(icon.thread.is_none());
        }
    }
}
