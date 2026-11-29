//! Focus-scoped capture of the remote viewer's physical keyboard.
//!
//! The hook has no effect until the viewer enables it, ignores this program's
//! own injected input, and fails open for another foreground window. F8 always
//! remains local and disarms capture until the viewer explicitly arms it again.
//! Events live only in a small in-memory queue; nothing is recorded or logged.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HHOOK,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const UPDATE_HOOK: u32 = WM_APP + 23;
const WAKE_VIEWER: u32 = WM_APP + 24;
const MAX_QUEUED_EVENTS: usize = 512;
const VK_F8: u16 = 0x77;
const LOCAL_REPLAY_MARKER: usize = 0x5453_524b;
/// Distinguishes our remote injection from a local software/remote keyboard.
/// Those other keyboards must obey the viewer's shortcut capture too.
pub const REMOTE_INPUT_MARKER: usize = 0x5453_5249;

fn capture_key_source(vk: u32, marker: usize) -> bool {
    marker != LOCAL_REPLAY_MARKER && marker != REMOTE_INPUT_MARKER && vk != 0xe7
}

fn owns_foreground(owner: usize, foreground: usize, owner_pid: u32, foreground_pid: u32) -> bool {
    owner != 0 && owner == foreground && owner_pid == foreground_pid
}

/// One physical virtual-key transition, ready to send to the remote agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    pub vk: u16,
    pub down: bool,
}

struct CaptureState {
    accepting: bool,
    disarmed: bool,
    /// The exact viewer window armed by its UI thread, never the whole process.
    owner_window: usize,
    captured: [bool; 255],
    forwarded: [bool; 255],
    queue: VecDeque<KeyEvent>,
    local_shortcuts: u8,
    local_replay: Vec<KeyEvent>,
    /// Ctrl+Alt+F was pressed: the viewer toggles its picture-only window.
    fullscreen_requested: bool,
}

impl Default for CaptureState {
    fn default() -> Self {
        Self {
            accepting: false,
            disarmed: false,
            owner_window: 0,
            captured: [false; 255],
            forwarded: [false; 255],
            queue: VecDeque::new(),
            local_shortcuts: 0,
            local_replay: Vec::new(),
            fullscreen_requested: false,
        }
    }
}

impl CaptureState {
    fn set_local_shortcuts(&mut self, shortcuts: &[u16]) {
        self.local_shortcuts = shortcuts.iter().fold(0, |enabled, vk| {
            enabled
                | match vk {
                    0x09 => 1, // Alt+Tab
                    0x73 => 2, // Alt+F4
                    0x1b => 4, // Ctrl+Shift+Esc
                    _ => 0,
                }
        });
    }

    fn is_local_shortcut(&self, vk: u16) -> bool {
        let held = |keys: &[usize]| keys.iter().any(|key| self.captured[*key]);
        let control = held(&[0x11, 0xa2, 0xa3]);
        let shift = held(&[0x10, 0xa0, 0xa1]);
        let alt = held(&[0x12, 0xa4, 0xa5]);
        let windows = held(&[0x5b, 0x5c]);
        match vk {
            0x09 => self.local_shortcuts & 1 != 0 && alt && !control && !windows,
            0x73 => self.local_shortcuts & 2 != 0 && alt && !control && !windows,
            0x1b => self.local_shortcuts & 4 != 0 && control && shift && !alt && !windows,
            _ => false,
        }
    }

    /// Ctrl+Alt+F belongs to the viewer itself: it switches the picture-only
    /// window and must never reach the remote desktop or the local shell.
    fn is_fullscreen_chord(&self, vk: u16) -> bool {
        let held = |keys: &[usize]| keys.iter().any(|key| self.captured[*key]);
        vk == 0x46
            && held(&[0x11, 0xa2, 0xa3])
            && held(&[0x12, 0xa4, 0xa5])
            && !held(&[0x10, 0xa0, 0xa1])
            && !held(&[0x5b, 0x5c])
    }

    fn replay_locally(&mut self, vk: u16) {
        let modifiers: Vec<u16> = [0x11, 0xa2, 0xa3, 0x10, 0xa0, 0xa1, 0x12, 0xa4, 0xa5]
            .into_iter()
            .filter(|modifier| self.captured[usize::from(*modifier)])
            .collect();
        // The original modifier downs were suppressed on this computer.
        // Release remote ownership, then replay one complete local chord.
        // Disarming is essential: Alt+Tab/Task Manager changes focus and
        // Alt+F4 can close the viewer before the GUI gets its next frame.
        self.deactivate(true);
        self.local_replay.extend(
            modifiers
                .iter()
                .copied()
                .chain([vk])
                .map(|vk| KeyEvent { vk, down: true }),
        );
        self.local_replay.push(KeyEvent { vk, down: false });
        self.local_replay.extend(
            modifiers
                .into_iter()
                .rev()
                .map(|vk| KeyEvent { vk, down: false }),
        );
    }

    fn set_active(&mut self, active: bool) {
        if active {
            self.accepting = !self.disarmed;
        } else {
            self.deactivate(false);
            // F8/overflow requires an inactive -> active transition.
            self.disarmed = false;
        }
    }

    fn deactivate(&mut self, disarm: bool) {
        self.accepting = false;
        self.disarmed |= disarm;
        self.captured.fill(false);
        // Undelivered typing must not arrive after focus was lost. Only
        // release keys whose down transition the caller actually drained.
        self.queue.clear();
        self.local_replay.clear();
        for (vk, held) in self.forwarded.iter().enumerate().rev() {
            if *held {
                self.queue.push_back(KeyEvent {
                    vk: vk as u16,
                    down: false,
                });
            }
        }
    }

    /// Returns whether this event must be suppressed on the local desktop.
    fn key(&mut self, vk: u16, down: bool) -> bool {
        if !self.accepting || !(1..=0xfe).contains(&vk) {
            return false;
        }
        if vk == VK_F8 {
            self.deactivate(true);
            return false;
        }
        if down && self.is_fullscreen_chord(vk) {
            // The chord is consumed here: no local replay is needed, because
            // the viewer polls this flag, and nothing reaches the remote.
            self.fullscreen_requested = true;
            return true;
        }
        if down && self.is_local_shortcut(vk) {
            self.replay_locally(vk);
            return true;
        }
        let index = usize::from(vk);
        if !down && !self.captured[index] {
            // A key held before capture started still belongs locally.
            return false;
        }
        // Capture ordinary letters together with modifiers. Letting letters
        // enter the local IME while swallowing Shift/Ctrl splits a single
        // keyboard between two input methods, loses Chinese typing and can
        // leak system shortcuts locally. The remote IME receives the complete
        // ordered physical stream; injected Unicode still uses window events.
        if self.queue.len() >= MAX_QUEUED_EVENTS {
            self.deactivate(true);
            return true;
        }
        self.captured[index] = down;
        self.queue.push_back(KeyEvent { vk, down });
        true
    }

    fn take_events(&mut self) -> Vec<KeyEvent> {
        self.queue
            .drain(..)
            .inspect(|event| self.forwarded[usize::from(event.vk)] = event.down)
            .collect()
    }

    fn take_fullscreen_request(&mut self) -> bool {
        std::mem::take(&mut self.fullscreen_requested)
    }
}

struct Shared {
    state: Mutex<CaptureState>,
    readiness: Condvar,
    thread_id: AtomicU32,
    installed: AtomicBool,
    failed: AtomicBool,
    stopping: AtomicBool,
    process_id: u32,
    wake: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    wake_pending: AtomicBool,
}

impl Shared {
    fn wake_viewer(&self) {
        let wake = self.wake.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn post_wake(&self) {
        if !self.wake_pending.swap(true, Ordering::AcqRel) {
            let thread_id = self.thread_id.load(Ordering::Acquire);
            if thread_id != 0 {
                // SAFETY: this id belongs to our message thread, whose queue
                // was created before publishing the id.
                let _ = unsafe { PostThreadMessageW(thread_id, WAKE_VIEWER, WPARAM(0), LPARAM(0)) };
            }
        }
    }
    fn set_installed(&self, installed: bool) {
        let _state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        self.installed.store(installed, Ordering::Release);
        self.readiness.notify_all();
    }

    fn update(&self) {
        let thread_id = self.thread_id.load(Ordering::Acquire);
        if thread_id != 0 {
            // SAFETY: this id belongs to our thread, whose queue is created
            // before publishing the id. No pointer crosses the boundary.
            let _ = unsafe { PostThreadMessageW(thread_id, UPDATE_HOOK, WPARAM(0), LPARAM(0)) };
        }
    }
}

thread_local! {
    // A low-level hook is invoked on its installing message thread. Each
    // viewer therefore has its own state, without a global keyboard buffer.
    static HOOK_STATE: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

/// Physical keyboard capture while a remote picture owns keyboard focus.
///
/// Physical keys are suppressed before the local IME and drained here.
/// Software virtual keys are captured too. Unicode (VK_PACKET) keeps using
/// the normal window stream; our own remote injection cannot loop back.
/// Always send release events to the current remote peer before changing
/// peers or closing the view. Drop unhooks the local keyboard; the agent's
/// existing session teardown releases input if the peer is already gone.
pub struct KeyboardCapture {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Default for KeyboardCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyboardCapture {
    pub fn new() -> Self {
        // SAFETY: querying the current process id has no preconditions.
        let process_id = unsafe { GetCurrentProcessId() };
        let shared = Arc::new(Shared {
            state: Mutex::new(CaptureState::default()),
            readiness: Condvar::new(),
            thread_id: AtomicU32::new(0),
            installed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            process_id,
            wake: Mutex::new(None),
            wake_pending: AtomicBool::new(false),
        });
        let state = shared.clone();
        let thread = std::thread::Builder::new()
            .name("tsremote-viewer-keys".to_owned())
            .spawn(move || message_thread(state))
            .ok();
        if thread.is_none() {
            shared.failed.store(true, Ordering::Release);
        }
        Self { shared, thread }
    }

    /// Wake the viewer when suppressed input is ready, avoiding a repaint poll.
    pub fn set_waker(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self.shared.wake.lock().unwrap_or_else(|p| p.into_inner()) = Some(wake);
    }

    /// Keep only explicitly configured system chords on this computer.
    /// Accepted triggers are Tab (Alt+Tab), F4 (Alt+F4), and Escape
    /// (Ctrl+Shift+Esc); unknown values cannot bypass keyboard capture.
    pub fn set_local_shortcuts(&self, shortcuts: &[u16]) {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_local_shortcuts(shortcuts);
    }

    /// Arm only for an enabled control session, a focused viewer window,
    /// and a remote picture that owns keyboard focus with no local popup.
    /// Activation waits at most 20 ms for hook readiness. The GUI can show
    /// an arming state if the hook thread has not acknowledged by then.
    pub fn set_active(&self, active: bool) {
        let mut state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
        let previous = state.accepting;
        if active && !previous && !state.disarmed {
            // SAFETY: the foreground query and its process-id output are
            // valid for any calling GUI thread. The handle is only compared,
            // never dereferenced or used after the window loses foreground.
            let (foreground, foreground_pid) = unsafe {
                let foreground = GetForegroundWindow();
                let mut foreground_pid = 0;
                GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
                (foreground.0 as usize, foreground_pid)
            };
            state.owner_window = if foreground_pid == self.shared.process_id {
                foreground
            } else {
                0
            };
        } else if !active {
            state.owner_window = 0;
        }
        state.set_active(active && !self.failed());
        let changed = previous != state.accepting;
        drop(state);
        if changed {
            self.shared.update();
        }
        if active && !self.shared.installed.load(Ordering::Acquire) {
            let state = self.shared.state.lock().unwrap_or_else(|p| p.into_inner());
            let _ = self.shared.readiness.wait_timeout_while(
                state,
                Duration::from_millis(20),
                |state| {
                    state.accepting
                        && !self.shared.installed.load(Ordering::Acquire)
                        && !self.failed()
                        && !self.shared.stopping.load(Ordering::Acquire)
                },
            );
        }
    }

    /// The native hook acknowledged installation and is accepting events.
    pub fn is_active(&self) -> bool {
        self.shared.installed.load(Ordering::Acquire) && self.is_requested()
    }

    /// Whether physical capture was requested, including its brief
    /// asynchronous installation handoff.
    pub fn is_requested(&self) -> bool {
        !self.failed()
            && self
                .shared
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .accepting
    }

    /// Capture released itself through F8, focus loss, or queue overflow.
    /// The GUI must surrender the picture's keyboard focus instead of
    /// falling back to ordinary typing until the user arms it again.
    pub fn is_disarmed(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .disarmed
    }

    /// Hook installation failed; the explicit Send keys menu remains usable.
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }

    pub fn take_events(&self) -> Vec<KeyEvent> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_events()
    }

    /// Ctrl+Alt+F was pressed while physical keys were captured. The viewer
    /// toggles its picture-only window; the chord never reached this computer's
    /// shell or the remote desktop.
    pub fn take_fullscreen_request(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take_fullscreen_request()
    }

    /// Disarm and return releases for only keys already sent by this hook.
    pub fn release(&self) -> Vec<KeyEvent> {
        self.set_active(false);
        self.take_events()
    }
}

impl Drop for KeyboardCapture {
    fn drop(&mut self) {
        self.set_active(false);
        self.shared.stopping.store(true, Ordering::Release);
        self.shared.update();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn update_hook(shared: &Shared, hook: &mut Option<HHOOK>) {
    let requested = shared
        .state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .accepting;
    if requested && hook.is_none() {
        // SAFETY: querying our executable module handle has no preconditions.
        let module = unsafe { GetModuleHandleW(None) }
            .map(|h| HINSTANCE(h.0))
            .ok();
        // SAFETY: the callback has system ABI, stays loaded for this thread's
        // lifetime, and this dedicated thread pumps the required messages.
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_hook), module, 0) } {
            Ok(value) => {
                *hook = Some(value);
                shared.set_installed(true);
            }
            Err(_) => {
                shared.failed.store(true, Ordering::Release);
                shared
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .deactivate(true);
                shared.readiness.notify_all();
            }
        }
    } else if !requested && let Some(value) = hook.take() {
        shared.set_installed(false);
        // SAFETY: this is the hook installed by this thread, removed once.
        let _ = unsafe { UnhookWindowsHookEx(value) };
    }
}

fn message_thread(shared: Arc<Shared>) {
    HOOK_STATE.with(|slot| *slot.borrow_mut() = Some(shared.clone()));
    let mut message = MSG::default();
    // SAFETY: the out pointer is valid; PeekMessage creates this thread's
    // queue before its id is exposed to the GUI. No message is removed.
    let _ = unsafe { PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE) };
    // SAFETY: querying this thread's id has no preconditions.
    shared
        .thread_id
        .store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    let mut hook = None;
    update_hook(&shared, &mut hook);
    while !shared.stopping.load(Ordering::Acquire) {
        // SAFETY: the out pointer is valid and this thread owns its queue.
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 || message.message == WM_QUIT {
            break;
        }
        if message.message == UPDATE_HOOK {
            update_hook(&shared, &mut hook);
        } else if message.message == WAKE_VIEWER {
            shared.wake_pending.store(false, Ordering::Release);
            shared.wake_viewer();
        }
    }
    if !shared.stopping.load(Ordering::Acquire) {
        shared.failed.store(true, Ordering::Release);
        shared
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .deactivate(true);
    }
    shared.set_installed(false);
    if let Some(hook) = hook {
        // SAFETY: the hook was installed by this thread and is still owned.
        let _ = unsafe { UnhookWindowsHookEx(hook) };
    }
    shared.thread_id.store(0, Ordering::Release);
    HOOK_STATE.with(|slot| *slot.borrow_mut() = None);
}

fn replay_local_keys(keys: &[KeyEvent]) {
    if keys.is_empty() {
        return;
    }
    let input = |key: &KeyEvent| {
        // SAFETY: no preconditions.
        let scan = unsafe { MapVirtualKeyW(u32::from(key.vk), MAPVK_VK_TO_VSC) } as u16;
        let mut flags = if key.down {
            KEYBD_EVENT_FLAGS(0)
        } else {
            KEYEVENTF_KEYUP
        };
        if matches!(
            key.vk,
            0x03 | 0x21..=0x28 | 0x2c..=0x2e | 0x5b..=0x5d | 0x6f | 0x90 | 0xa3 | 0xa5 | 0xa6..=0xb7
        ) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(key.vk),
                    wScan: scan,
                    dwFlags: flags,
                    dwExtraInfo: LOCAL_REPLAY_MARKER,
                    ..Default::default()
                },
            },
        }
    };
    let inputs: Vec<INPUT> = keys.iter().map(input).collect();
    // SAFETY: every INPUT has the keyboard union variant initialized,
    // remains alive for this call, and uses the ABI's exact struct size.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // A blocked or partial insertion must not leave a local modifier
        // held. Releasing the chord is harmless if no input was inserted.
        let releases: Vec<INPUT> = keys.iter().filter(|key| !key.down).map(input).collect();
        // SAFETY: this is another initialized array with the same lifetime
        // and size requirements as the call above.
        let _ = unsafe { SendInput(&releases, std::mem::size_of::<INPUT>() as i32) };
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let down = match wparam.0 as u32 {
        WM_KEYDOWN | WM_SYSKEYDOWN => Some(true),
        WM_KEYUP | WM_SYSKEYUP => Some(false),
        _ => None,
    };
    if code >= 0
        && lparam.0 != 0
        && let Some(down) = down
    {
        // SAFETY: Windows supplies a live KBDLLHOOKSTRUCT for the duration
        // of this keyboard callback.
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if capture_key_source(key.vkCode, key.dwExtraInfo) {
            let suppress = HOOK_STATE.with(|slot| {
                let slot = slot.borrow();
                let Some(shared) = slot.as_ref() else {
                    return false;
                };
                // Check at event time too: focus can change before the next
                // GUI frame. Even another viewer or settings window in this
                // process must never have its keyboard captured by this view.
                let mut foreground_pid = 0;
                // SAFETY: foreground ownership queries have no preconditions;
                // the out pointer is a live local u32.
                let foreground = unsafe {
                    let foreground = GetForegroundWindow();
                    GetWindowThreadProcessId(foreground, Some(&mut foreground_pid));
                    foreground.0 as usize
                };
                let mut state = shared.state.lock().unwrap_or_else(|p| p.into_inner());
                if !owns_foreground(
                    state.owner_window,
                    foreground,
                    shared.process_id,
                    foreground_pid,
                ) {
                    if foreground_pid == shared.process_id && foreground != 0 {
                        // Focus moved to another window of this program (the
                        // device list, a settings window, a detached monitor).
                        // Keep swallowing the keys so nothing leaks into the
                        // local shell, and follow the window that now owns the
                        // focus. The viewer whose picture lost focus disarms
                        // itself on its next frame.
                        state.owner_window = foreground;
                    } else if foreground == 0 {
                        // Transient focus transition (window activation or IME
                        // handoff): let the event pass without tearing down
                        // capture on the next key.
                        return false;
                    } else {
                        // Another program is in front. Pause capture without
                        // latching the F8 disarm state, so returning to the
                        // viewer restores capture on the next click.
                        state.deactivate(false);
                        drop(state);
                        shared.update();
                        shared.post_wake();
                        return false;
                    }
                }
                let vk = match key.vkCode {
                    0x10 => {
                        if key.scanCode == 0x36 {
                            0xa1
                        } else {
                            0xa0
                        }
                    }
                    0x11 => {
                        if key.flags.0 & LLKHF_EXTENDED.0 != 0 {
                            0xa3
                        } else {
                            0xa2
                        }
                    }
                    0x12 => {
                        if key.flags.0 & LLKHF_EXTENDED.0 != 0 {
                            0xa5
                        } else {
                            0xa4
                        }
                    }
                    other => other as u16,
                };
                let suppress = state.key(vk, down);
                let replay = std::mem::take(&mut state.local_replay);
                let disarmed = !state.accepting;
                drop(state);
                replay_local_keys(&replay);
                if disarmed {
                    shared.update();
                }
                if suppress || disarmed {
                    shared.post_wake();
                }
                suppress
            });
            if suppress {
                return LRESULT(1);
            }
        }
    }
    // SAFETY: forwarding the original callback arguments is always allowed.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_shortcuts_are_captured_without_recapturing_remote_or_unicode_input() {
        for vk in [0x5b, 0x56, 0xa2, 0x43] {
            assert!(capture_key_source(vk, 0));
            assert!(capture_key_source(vk, 123));
            assert!(!capture_key_source(vk, REMOTE_INPUT_MARKER));
            assert!(!capture_key_source(vk, LOCAL_REPLAY_MARKER));
        }
        assert!(!capture_key_source(0xe7, 0));
        let mut state = CaptureState::default();
        state.set_active(true);
        for (vk, down) in [(0x5b, true), (0x56, true), (0x56, false), (0x5b, false)] {
            assert!(capture_key_source(vk, 123));
            assert!(state.key(vk as u16, down));
        }
        assert_eq!(state.take_events().len(), 4);
    }

    #[test]
    fn windows_chords_reach_the_remote_desktop_and_never_the_local_shell() {
        // The hook returns 1 for every captured key, so Win+V can only arrive
        // at the controlled computer. This is the regression for a chord that
        // opened the local clipboard while also opening the remote Start menu.
        let mut state = CaptureState::default();
        state.set_active(true);
        for (vk, down) in [(0x5b, true), (0x56, true), (0x56, false), (0x5b, false)] {
            assert!(state.key(vk, down), "Win+V must be swallowed locally");
        }
        assert_eq!(
            state.take_events(),
            [
                KeyEvent {
                    vk: 0x5b,
                    down: true
                },
                KeyEvent {
                    vk: 0x56,
                    down: true
                },
                KeyEvent {
                    vk: 0x56,
                    down: false
                },
                KeyEvent {
                    vk: 0x5b,
                    down: false
                },
            ]
        );
        assert!(!state.take_fullscreen_request());
    }

    #[test]
    fn the_fullscreen_chord_stays_local_and_plain_f_still_reaches_the_remote() {
        let mut state = CaptureState::default();
        state.set_active(true);
        assert!(state.key(0xa2, true));
        assert!(state.key(0xa4, true));
        assert!(state.key(0x46, true));
        assert!(state.take_fullscreen_request());
        // Only the modifiers already held for the chord are remote input; F
        // itself never leaves this computer.
        assert_eq!(
            state.take_events(),
            [
                KeyEvent {
                    vk: 0xa2,
                    down: true
                },
                KeyEvent {
                    vk: 0xa4,
                    down: true
                },
            ]
        );
        assert!(
            state.accepting,
            "the chord must not disarm keyboard capture"
        );
        // Releasing the modifiers ends the chord: F alone is ordinary input.
        assert!(state.key(0xa4, false));
        assert!(state.key(0xa2, false));
        assert!(state.key(0x46, true));
        assert!(!state.take_fullscreen_request());
        assert_eq!(
            state.take_events().last(),
            Some(&KeyEvent {
                vk: 0x46,
                down: true
            })
        );
    }

    #[test]
    fn losing_the_foreground_pauses_capture_without_latching_the_f8_disarm() {
        let mut state = CaptureState::default();
        state.set_active(true);
        assert!(state.accepting);
        // Another program came to the front: pause, but stay re-armable.
        state.deactivate(false);
        assert!(!state.accepting);
        assert!(!state.disarmed);
        state.set_active(true);
        assert!(state.accepting);
        // F8 keeps capture off until the viewer arms it again.
        state.key(VK_F8, true);
        assert!(state.disarmed);
        state.set_active(true);
        assert!(!state.accepting);
        state.set_active(false);
        state.set_active(true);
        assert!(state.accepting);
    }

    #[test]
    fn native_shortcut_hook_installs_and_stops_without_keyboard_injection() {
        // Exercise the actual Windows registration and message-thread path.
        // This test process owns no foreground window, so the hook fails
        // open for the user's keyboard and never sends any input.
        let capture = KeyboardCapture::new();
        capture.set_active(true);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !capture.shared.installed.load(Ordering::Acquire)
            && !capture.is_disarmed()
            && !capture.failed()
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!capture.failed(), "Windows refused the shortcut hook");
        assert!(
            capture.shared.installed.load(Ordering::Acquire) || capture.is_disarmed(),
            "the native hook thread did not acknowledge installation"
        );
        capture.release();
        assert!(!capture.is_requested());
        assert!(capture.take_events().is_empty());
        drop(capture);
    }

    #[test]
    fn local_alt_tab_releases_remote_modifiers_and_replays_a_complete_local_chord() {
        let mut state = CaptureState::default();
        state.set_local_shortcuts(&[0x09]);
        state.set_active(true);
        assert!(state.key(0xa4, true));
        assert_eq!(
            state.take_events(),
            [KeyEvent {
                vk: 0xa4,
                down: true
            }]
        );
        assert!(state.key(0x09, true));
        assert_eq!(
            state.take_events(),
            [KeyEvent {
                vk: 0xa4,
                down: false
            }]
        );
        assert_eq!(
            state.local_replay,
            [
                KeyEvent {
                    vk: 0xa4,
                    down: true
                },
                KeyEvent {
                    vk: 0x09,
                    down: true
                },
                KeyEvent {
                    vk: 0x09,
                    down: false
                },
                KeyEvent {
                    vk: 0xa4,
                    down: false
                },
            ]
        );
        assert!(!state.accepting);
        assert!(state.disarmed);
        assert!(!state.key(0x09, false));
        assert!(!state.key(0xa4, false));
        assert!(state.take_events().is_empty());
    }

    #[test]
    fn local_exception_drops_undelivered_modifiers_instead_of_leaking_them_remotely() {
        let mut state = CaptureState::default();
        state.set_local_shortcuts(&[0x73]);
        state.set_active(true);
        assert!(state.key(0xa5, true));
        assert!(state.key(0x73, true));
        assert!(state.take_events().is_empty());
        assert_eq!(
            state.local_replay.first(),
            Some(&KeyEvent {
                vk: 0xa5,
                down: true
            })
        );
        assert_eq!(
            state.local_replay.last(),
            Some(&KeyEvent {
                vk: 0xa5,
                down: false
            })
        );
    }

    #[test]
    fn ctrl_shift_escape_exception_needs_both_modifiers_and_releases_every_remote_key() {
        let mut state = CaptureState::default();
        state.set_local_shortcuts(&[0x1b]);
        state.set_active(true);
        state.key(0xa2, true);
        assert!(!state.is_local_shortcut(0x1b));
        state.key(0xa0, true);
        state.take_events();
        assert!(state.key(0x1b, true));
        let released = state.take_events();
        assert_eq!(released.len(), 2);
        assert!(
            released
                .iter()
                .all(|key| !key.down && matches!(key.vk, 0xa2 | 0xa0))
        );
        assert_eq!(
            state.local_replay,
            [
                KeyEvent {
                    vk: 0xa2,
                    down: true
                },
                KeyEvent {
                    vk: 0xa0,
                    down: true
                },
                KeyEvent {
                    vk: 0x1b,
                    down: true
                },
                KeyEvent {
                    vk: 0x1b,
                    down: false
                },
                KeyEvent {
                    vk: 0xa0,
                    down: false
                },
                KeyEvent {
                    vk: 0xa2,
                    down: false
                },
            ]
        );
    }

    #[test]
    fn configured_exceptions_do_not_change_other_remote_shortcuts_or_plain_keys() {
        for (modifiers, trigger) in [
            (vec![0x5b], 0x44),             // Win+D
            (vec![0xa2, 0xa4], 0x09),       // Ctrl+Alt+Tab
            (vec![0xa2], 0x73),             // Ctrl+F4
            (vec![0xa2, 0xa0, 0xa4], 0x1b), // Ctrl+Shift+Alt+Esc
        ] {
            let mut state = CaptureState::default();
            state.set_local_shortcuts(&[0x09, 0x73, 0x1b, 0x44]);
            state.set_active(true);
            for vk in modifiers {
                state.key(vk, true);
            }
            assert!(state.key(trigger, true));
            assert!(state.local_replay.is_empty());
            assert!(state.accepting);
            assert!(state.take_events().contains(&KeyEvent {
                vk: trigger,
                down: true
            }));
        }
        let mut state = CaptureState::default();
        state.set_local_shortcuts(&[0x09, 0x73, 0x1b]);
        state.set_active(true);
        for vk in [0x09, 0x73, 0x1b] {
            assert!(state.key(vk, true));
        }
        assert!(state.local_replay.is_empty());
    }

    #[test]
    fn exceptions_are_opt_in_and_f8_still_disarms_the_hook() {
        let mut state = CaptureState::default();
        state.set_active(true);
        state.key(0xa4, true);
        assert!(state.key(0x09, true));
        assert!(state.local_replay.is_empty());
        assert!(state.take_events().contains(&KeyEvent {
            vk: 0x09,
            down: true
        }));
        state.set_local_shortcuts(&[0x09, 0x73, 0x1b]);
        assert!(!state.key(VK_F8, true));
        assert!(state.disarmed);
        assert!(state.local_replay.is_empty());
        assert!(state.take_events().iter().all(|key| !key.down));
    }

    #[test]
    fn requesting_capture_is_not_reported_ready_before_the_hook_acknowledges() {
        // No hook thread or keyboard injection is needed to exercise the
        // GUI-visible handoff between a request and native installation.
        let mut state = CaptureState::default();
        state.set_active(true);
        let capture = KeyboardCapture {
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                readiness: Condvar::new(),
                thread_id: AtomicU32::new(0),
                installed: AtomicBool::new(false),
                failed: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                process_id: 0,
                wake: Mutex::new(None),
                wake_pending: AtomicBool::new(false),
            }),
            thread: None,
        };
        assert!(capture.is_requested());
        assert!(!capture.is_active());
        capture.shared.set_installed(true);
        assert!(capture.is_active());
        capture.release();
        assert!(!capture.is_requested());
        assert!(!capture.is_active());
    }

    #[test]
    fn windows_shortcuts_are_ordered_and_only_captured_when_armed() {
        let mut state = CaptureState::default();
        assert!(!state.key(0x5b, true));
        state.set_active(true);
        assert!(state.key(0x5b, true));
        assert!(state.key(0x44, true));
        assert!(state.key(0x44, false));
        assert!(state.key(0x5b, false));
        assert_eq!(
            state.take_events(),
            vec![
                KeyEvent {
                    vk: 0x5b,
                    down: true
                },
                KeyEvent {
                    vk: 0x44,
                    down: true
                },
                KeyEvent {
                    vk: 0x44,
                    down: false
                },
                KeyEvent {
                    vk: 0x5b,
                    down: false
                },
            ]
        );
        state.set_active(false);
        assert!(!state.key(0x41, true));
    }

    #[test]
    fn ordinary_typing_bypasses_the_local_ime_and_reaches_the_remote_as_physical_keys() {
        let mut state = CaptureState::default();
        state.set_active(true);
        let keys = [0x41, 0x31, 0x0d, 0x08, 0x25, 0x14, 0xa0, 0x4e, 0x49, 0x20];
        let mut expected = Vec::new();
        for vk in keys {
            assert!(
                state.key(vk, true),
                "physical down {vk:x} reached the local IME"
            );
            assert!(
                state.key(vk, false),
                "physical up {vk:x} reached the local IME"
            );
            expected.extend([KeyEvent { vk, down: true }, KeyEvent { vk, down: false }]);
        }
        assert_eq!(state.take_events(), expected);
    }

    #[test]
    fn another_viewer_or_settings_window_in_the_same_process_cannot_own_capture() {
        assert!(owns_foreground(42, 42, 7, 7));
        assert!(!owns_foreground(42, 43, 7, 7));
        assert!(!owns_foreground(42, 42, 7, 8));
        assert!(!owns_foreground(0, 0, 7, 7));
    }

    #[test]
    fn shift_ime_toggle_and_typing_share_one_ordered_stream_before_and_after_toggle() {
        let mut state = CaptureState::default();
        state.set_active(true);
        let keys = [0x4e, 0x49, 0xa0, 0x48, 0x41, 0xa0, 0x4f];
        let mut expected = Vec::new();
        for vk in keys {
            assert!(state.key(vk, true));
            assert!(state.key(vk, false));
            expected.extend([KeyEvent { vk, down: true }, KeyEvent { vk, down: false }]);
        }
        assert_eq!(state.take_events(), expected);
    }

    #[test]
    fn modifier_combinations_and_their_releases_use_one_ordered_stream() {
        let mut state = CaptureState::default();
        assert!(!state.key(0x41, true), "A was pressed before capture");
        state.set_active(true);
        assert!(state.key(0xa2, true));
        assert!(state.key(0x43, true));
        assert!(state.key(0xa2, false));
        assert!(state.key(0x43, false), "captured C still needs its release");
        assert!(
            !state.key(0x41, false),
            "uncaptured A belongs to the window"
        );
        assert_eq!(
            state.take_events(),
            vec![
                KeyEvent {
                    vk: 0xa2,
                    down: true
                },
                KeyEvent {
                    vk: 0x43,
                    down: true
                },
                KeyEvent {
                    vk: 0xa2,
                    down: false
                },
                KeyEvent {
                    vk: 0x43,
                    down: false
                },
            ]
        );
        assert!(state.key(0x42, true));
        state.set_active(false);
        assert!(state.take_events().is_empty());
    }

    #[test]
    fn f8_remains_local_releases_forwarded_keys_and_requires_rearming() {
        let mut state = CaptureState::default();
        state.set_active(true);
        assert!(state.key(0xa4, true));
        assert_eq!(
            state.take_events(),
            vec![KeyEvent {
                vk: 0xa4,
                down: true
            }]
        );
        assert!(!state.key(VK_F8, true));
        assert_eq!(
            state.take_events(),
            vec![KeyEvent {
                vk: 0xa4,
                down: false
            }]
        );
        state.set_active(true);
        assert!(!state.key(0x41, true));
        state.set_active(false);
        state.set_active(true);
        assert!(state.key(0xa2, true));
        assert!(state.key(0x41, true));
    }

    #[test]
    fn f8_disarm_is_visible_to_the_gui_even_if_its_key_event_is_not_consumed() {
        let capture = KeyboardCapture {
            shared: Arc::new(Shared {
                state: Mutex::new(CaptureState::default()),
                readiness: Condvar::new(),
                thread_id: AtomicU32::new(0),
                installed: AtomicBool::new(true),
                failed: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                process_id: 0,
                wake: Mutex::new(None),
                wake_pending: AtomicBool::new(false),
            }),
            thread: None,
        };
        capture.set_active(true);
        assert!(capture.is_active());
        assert!(!capture.is_disarmed());
        {
            let mut state = capture.shared.state.lock().unwrap();
            state.key(0x5b, true);
            state.take_events();
            assert!(!state.key(VK_F8, true));
        }
        assert!(capture.is_disarmed());
        assert!(!capture.is_requested());
        assert!(!capture.is_active());
        assert_eq!(
            capture.take_events(),
            vec![KeyEvent {
                vk: 0x5b,
                down: false
            }]
        );
        capture.set_active(true);
        assert!(capture.is_disarmed());
        assert!(!capture.is_requested());
        capture.set_active(false);
        capture.set_active(true);
        assert!(!capture.is_disarmed());
        assert!(capture.is_requested());
    }

    #[test]
    fn losing_focus_discards_undelivered_typing_and_releases_only_owned_keys() {
        let mut state = CaptureState::default();
        state.set_active(true);
        assert!(!state.key(0xa2, false));
        state.key(0x5b, true);
        state.take_events();
        state.key(0x44, true);
        state.deactivate(true);
        state.deactivate(true);
        assert_eq!(
            state.take_events(),
            vec![KeyEvent {
                vk: 0x5b,
                down: false
            }]
        );
        assert!(state.take_events().is_empty());
    }

    #[test]
    fn a_stalled_consumer_is_bounded_and_fails_open_without_held_keys() {
        let mut state = CaptureState::default();
        state.set_active(true);
        state.key(0xa2, true);
        state.take_events();
        for _ in 0..=MAX_QUEUED_EVENTS {
            state.key(0x41, true);
        }
        assert!(!state.accepting);
        assert_eq!(
            state.take_events(),
            vec![KeyEvent {
                vk: 0xa2,
                down: false
            }]
        );
        assert!(!state.key(0x41, true));
    }
}
