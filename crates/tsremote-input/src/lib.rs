//! Keyboard and mouse injection with `SendInput`.
//!
//! Runs in the desktop agent, in the session of the logged-on user. Limits
//! that come from Windows itself:
//!
//! * a process that is not elevated cannot send input to windows of
//!   elevated programs (UIPI); the installed SYSTEM desktop helper follows
//!   the active desktop on its dedicated input thread for UAC control;
//! * pointer positions refer to the primary display.

#[cfg(not(windows))]
compile_error!("TS Remote targets Windows 10/11 only");

use std::sync::OnceLock;

mod tracking;
pub use tracking::InputInjector;

use tsremote_platform::process::foreground_integrity;
use tsremote_protocol::input::{InputEvent, button};
use windows::Win32::Foundation::{GetLastError, SetLastError, WIN32_ERROR};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetSystemMetrics, IDC_APPSTARTING, IDC_ARROW,
    IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS,
    IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

/// Makes the process see real pixels instead of scaled coordinates. Call
/// once at start-up, before any window or capture is created. Without it,
/// pointer positions and screen sizes are wrong on scaled displays.
pub fn enable_dpi_awareness() {
    // SAFETY: no preconditions; fails harmlessly when already set.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// Keys that live on the "extended" part of the keyboard. Without the flag
/// Windows would treat, for example, the arrow keys as numeric keypad keys.
fn is_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x03 // Ctrl+Break (VK_CANCEL)
            | 0x21..=0x28 // Page Up/Down, End, Home, arrows
            | 0x2C // PrintScreen
            | 0x2D | 0x2E // Insert, Delete
            | 0x5B..=0x5D // Windows keys, Menu
            | 0x6F // numeric keypad divide
            | 0x90 // Num Lock
            | 0xA3 | 0xA5 // right Ctrl, right Alt
            | 0xA6..=0xB7 // browser and media keys
    )
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: tsremote_platform::keyboard::REMOTE_INPUT_MARKER,
            },
        },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: tsremote_platform::keyboard::REMOTE_INPUT_MARKER,
            },
        },
    }
}

/// Translates one event into the Windows input records that perform it.
/// Invalid events translate to nothing.
pub fn to_inputs(event: &InputEvent) -> Vec<INPUT> {
    if !event.is_valid() {
        return Vec::new();
    }
    match event {
        InputEvent::MouseMove { x, y } => {
            vec![mouse(
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                i32::from(*x),
                i32::from(*y),
                0,
            )]
        }
        InputEvent::MouseButton {
            button: which,
            down,
        } => {
            let flags = match (*which, *down) {
                (button::LEFT, true) => MOUSEEVENTF_LEFTDOWN,
                (button::LEFT, false) => MOUSEEVENTF_LEFTUP,
                (button::RIGHT, true) => MOUSEEVENTF_RIGHTDOWN,
                (button::RIGHT, false) => MOUSEEVENTF_RIGHTUP,
                (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                (_, false) => MOUSEEVENTF_MIDDLEUP,
            };
            vec![mouse(flags, 0, 0, 0)]
        }
        InputEvent::MouseWheel { dx, dy } => {
            let mut out = Vec::new();
            if *dy != 0 {
                out.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, i32::from(*dy)));
            }
            if *dx != 0 {
                out.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, i32::from(*dx)));
            }
            out
        }
        InputEvent::Key { vk, down } => {
            // SAFETY: no preconditions.
            let scan = unsafe { MapVirtualKeyW(u32::from(*vk), MAPVK_VK_TO_VSC) } as u16;
            let mut flags = KEYBD_EVENT_FLAGS(0);
            if !*down {
                flags |= KEYEVENTF_KEYUP;
            }
            if is_extended(*vk) {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            vec![key(*vk, scan, flags)]
        }
        InputEvent::Text { text } => text
            .encode_utf16()
            .flat_map(|unit| {
                [
                    key(0, unit, KEYEVENTF_UNICODE),
                    key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                ]
            })
            .collect(),
    }
}

/// Performs the events on the desktop of the calling process. Returns the
/// number of input records Windows accepted.
pub fn inject(events: &[InputEvent]) -> usize {
    inject_report(events).sent
}

/// Performs events and reports a Windows rejection without recording any
/// key, text, pointer position or other input content.
pub fn inject_report(events: &[InputEvent]) -> InjectionReport {
    let inputs: Vec<INPUT> = events.iter().flat_map(to_inputs).collect();
    send_report(&inputs)
}

/// Why Windows did not accept all input records. UIPI does not reliably set
/// GetLastError, so a higher-integrity foreground is reported separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectionFailure {
    /// The foreground process has higher integrity than this agent.
    HigherIntegrityForeground,
    /// Windows rejected input for another or an undetermined reason. Zero
    /// means Windows supplied no error code (including some UIPI failures).
    WindowsRejected { error: u32 },
}

impl InjectionFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::HigherIntegrityForeground => {
                "Windows 拒绝向更高权限的窗口发送输入。请在被控端启用管理员控制；远程操作 UAC 授权页面需要安装 Windows 服务。"
            }
            Self::WindowsRejected { .. } => {
                "Windows 拒绝远程输入。请检查被控端桌面状态和控制权限；远程操作 UAC 授权页面需要安装 Windows 服务。"
            }
        }
    }
}

/// Counts describe Windows INPUT records, not protocol events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InjectionReport {
    pub requested: usize,
    pub sent: usize,
    pub failure: Option<InjectionFailure>,
}

fn classify_failure(
    requested: usize,
    sent: usize,
    error: u32,
    higher_integrity: bool,
) -> Option<InjectionFailure> {
    if sent == requested {
        None
    } else if higher_integrity {
        Some(InjectionFailure::HigherIntegrityForeground)
    } else {
        Some(InjectionFailure::WindowsRejected { error })
    }
}

fn send_report(inputs: &[INPUT]) -> InjectionReport {
    if inputs.is_empty() {
        return InjectionReport {
            requested: 0,
            sent: 0,
            failure: None,
        };
    }
    // SAFETY: resetting this thread's error value has no preconditions.
    unsafe { SetLastError(WIN32_ERROR(0)) };
    // SAFETY: `inputs` is a slice of fully initialised INPUT records.
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) } as usize;
    // SAFETY: read immediately, before any query can overwrite the error.
    let error = unsafe { GetLastError() }.0;
    let higher_integrity = sent != inputs.len()
        && foreground_integrity()
            .ok()
            .flatten()
            .is_some_and(|target| target.blocked_by_uipi());
    InjectionReport {
        requested: inputs.len(),
        sent,
        failure: classify_failure(inputs.len(), sent, error, higher_integrity),
    }
}

/// A rectangle on the Windows desktop, in real pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopRect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

/// The rectangle that spans all displays.
pub fn virtual_desktop() -> DesktopRect {
    // SAFETY: no preconditions.
    let metric = |index| unsafe { GetSystemMetrics(index) };
    DesktopRect {
        left: metric(SM_XVIRTUALSCREEN),
        top: metric(SM_YVIRTUALSCREEN),
        width: metric(SM_CXVIRTUALSCREEN).max(1) as u32,
        height: metric(SM_CYVIRTUALSCREEN).max(1) as u32,
    }
}

/// Converts a pointer position inside `display` (0..=65535 on each axis) to
/// the units Windows uses for the whole desktop (0..=65535 across all
/// displays).
pub fn map_to_desktop(x: u16, y: u16, display: DesktopRect, desktop: DesktopRect) -> (i32, i32) {
    let axis = |value: u16, start: i32, size: u32, desk_start: i32, desk_size: u32| {
        let pixel =
            f64::from(start) + f64::from(value) / 65535.0 * f64::from(size.saturating_sub(1));
        let span = f64::from(desk_size.saturating_sub(1)).max(1.0);
        ((pixel - f64::from(desk_start)) / span * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as i32
    };
    (
        axis(x, display.left, display.width, desktop.left, desktop.width),
        axis(y, display.top, display.height, desktop.top, desktop.height),
    )
}

/// Like [`inject`], with pointer positions that refer to `display` instead
/// of the primary display.
pub fn inject_at(events: &[InputEvent], display: DesktopRect) -> usize {
    inject_at_report(events, display).sent
}

/// Like [`inject_at`], with a diagnostic when Windows rejects input.
pub fn inject_at_report(events: &[InputEvent], display: DesktopRect) -> InjectionReport {
    send_report(&inputs_at(events, display))
}

fn inputs_at(events: &[InputEvent], display: DesktopRect) -> Vec<INPUT> {
    let desktop = virtual_desktop();
    events
        .iter()
        .flat_map(|event| match event {
            InputEvent::MouseMove { x, y } => {
                let (dx, dy) = map_to_desktop(*x, *y, display, desktop);
                vec![mouse(
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    dx,
                    dy,
                    0,
                )]
            }
            other => to_inputs(other),
        })
        .collect()
}

/// The shape of the mouse pointer at the moment, as one of
/// [`tsremote_protocol::input::cursor`].
pub fn cursor_kind() -> u8 {
    use tsremote_protocol::input::cursor;
    // The handles of the standard pointers; they are the same in every
    // process of a session. Stored as numbers, since handles are not `Sync`.
    static STANDARD: OnceLock<Vec<(usize, u8)>> = OnceLock::new();
    let standard = STANDARD.get_or_init(|| {
        [
            (IDC_ARROW, cursor::ARROW),
            (IDC_IBEAM, cursor::TEXT),
            (IDC_HAND, cursor::HAND),
            (IDC_SIZEWE, cursor::SIZE_WE),
            (IDC_SIZENS, cursor::SIZE_NS),
            (IDC_SIZENWSE, cursor::SIZE_NWSE),
            (IDC_SIZENESW, cursor::SIZE_NESW),
            (IDC_SIZEALL, cursor::MOVE),
            (IDC_WAIT, cursor::WAIT),
            (IDC_APPSTARTING, cursor::PROGRESS),
            (IDC_CROSS, cursor::CROSS),
            (IDC_NO, cursor::NOT_ALLOWED),
            (IDC_HELP, cursor::HELP),
        ]
        .into_iter()
        .filter_map(|(name, kind)| {
            // SAFETY: loads a pointer that is built into Windows.
            let handle = unsafe { LoadCursorW(None, name) }.ok()?;
            Some((handle.0 as usize, kind))
        })
        .collect()
    });
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live structure with its size filled in.
    if unsafe { GetCursorInfo(&mut info) }.is_err() {
        return cursor::ARROW;
    }
    if info.flags.0 & CURSOR_SHOWING.0 == 0 {
        return cursor::HIDDEN;
    }
    let handle = info.hCursor.0 as usize;
    standard
        .iter()
        .find(|(standard, _)| *standard == handle)
        .map_or(cursor::OTHER, |(_, kind)| *kind)
}

/// Whether Windows currently considers the key with this virtual-key code
/// to be held down on the desktop of the calling process.
pub fn key_is_down(vk: u16) -> bool {
    // SAFETY: no preconditions.
    let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
    state < 0
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, SM_CXSCREEN, SM_CYSCREEN};

    use super::*;

    fn mouse_of(input: &INPUT) -> MOUSEINPUT {
        assert_eq!(input.r#type, INPUT_MOUSE);
        // SAFETY: the type tag says the union holds a mouse record.
        unsafe { input.Anonymous.mi }
    }

    fn key_of(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(input.r#type, INPUT_KEYBOARD);
        // SAFETY: the type tag says the union holds a keyboard record.
        unsafe { input.Anonymous.ki }
    }

    #[test]
    fn pointer_positions_map_to_any_display() {
        let rect = |left, top, width, height| DesktopRect {
            left,
            top,
            width,
            height,
        };
        // One display: its corners are the corners of the desktop.
        let only = rect(0, 0, 1920, 1080);
        assert_eq!(map_to_desktop(0, 0, only, only), (0, 0));
        assert_eq!(map_to_desktop(65535, 65535, only, only), (65535, 65535));
        // A second display to the right of the first one.
        let desktop = rect(0, 0, 3840, 1080);
        let second = rect(1920, 0, 1920, 1080);
        let (x, y) = map_to_desktop(0, 0, second, desktop);
        // Pixel 1920 of 0..=3839.
        assert_eq!((x, y), (32776, 0));
        assert_eq!(
            map_to_desktop(65535, 65535, second, desktop),
            (65535, 65535)
        );
        // A display to the left of and above the primary one (negative
        // coordinates) and smaller than it.
        let desktop = rect(-1280, -200, 1280 + 1920, 1280);
        let left = rect(-1280, -200, 1280, 1024);
        assert_eq!(map_to_desktop(0, 0, left, desktop), (0, 0));
        let (x, y) = map_to_desktop(65535, 65535, left, desktop);
        // Pixel 1279 of 0..=3199 and 1023 of 0..=1279.
        assert_eq!((x, y), (26202, 52418));
        // Degenerate sizes do not divide by zero.
        let point = rect(0, 0, 1, 1);
        assert_eq!(map_to_desktop(40000, 40000, point, point), (0, 0));
    }

    #[test]
    fn the_real_desktop_and_pointer_can_be_read() {
        let desktop = virtual_desktop();
        assert!(desktop.width >= 1 && desktop.height >= 1);
        // Whatever the pointer looks like right now, it is one of the
        // defined kinds.
        let kind = cursor_kind();
        assert!(
            kind <= tsremote_protocol::input::cursor::HIDDEN
                || kind == tsremote_protocol::input::cursor::OTHER,
            "{kind}"
        );
    }

    #[test]
    fn mouse_events_translate() {
        let moved = to_inputs(&InputEvent::MouseMove { x: 100, y: 65535 });
        let m = mouse_of(&moved[0]);
        assert_eq!((m.dx, m.dy), (100, 65535));
        assert_eq!(m.dwFlags, MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE);

        let cases = [
            (button::LEFT, true, MOUSEEVENTF_LEFTDOWN),
            (button::LEFT, false, MOUSEEVENTF_LEFTUP),
            (button::RIGHT, true, MOUSEEVENTF_RIGHTDOWN),
            (button::MIDDLE, false, MOUSEEVENTF_MIDDLEUP),
        ];
        for (which, down, flags) in cases {
            let inputs = to_inputs(&InputEvent::MouseButton {
                button: which,
                down,
            });
            assert_eq!(mouse_of(&inputs[0]).dwFlags, flags);
        }

        let wheel = to_inputs(&InputEvent::MouseWheel { dx: 120, dy: -240 });
        assert_eq!(wheel.len(), 2);
        assert_eq!(mouse_of(&wheel[0]).dwFlags, MOUSEEVENTF_WHEEL);
        assert_eq!(mouse_of(&wheel[0]).mouseData as i32, -240);
        assert_eq!(mouse_of(&wheel[1]).dwFlags, MOUSEEVENTF_HWHEEL);
        assert!(to_inputs(&InputEvent::MouseWheel { dx: 0, dy: 0 }).is_empty());
    }

    #[test]
    fn key_events_translate() {
        let a = key_of(
            &to_inputs(&InputEvent::Key {
                vk: 0x41,
                down: true,
            })[0],
        );
        assert_eq!(a.wVk, VIRTUAL_KEY(0x41));
        assert_eq!(a.wScan, 0x1E, "scan code of the A key");
        assert_eq!(a.dwFlags, KEYBD_EVENT_FLAGS(0));

        let up = key_of(
            &to_inputs(&InputEvent::Key {
                vk: 0x41,
                down: false,
            })[0],
        );
        assert_eq!(up.dwFlags, KEYEVENTF_KEYUP);

        // Arrow keys carry the extended flag.
        let left = key_of(
            &to_inputs(&InputEvent::Key {
                vk: 0x25,
                down: true,
            })[0],
        );
        assert_eq!(left.dwFlags, KEYEVENTF_EXTENDEDKEY);
    }

    #[test]
    fn text_becomes_unicode_key_strokes() {
        let inputs = to_inputs(&InputEvent::Text {
            text: "é你".into()
        });
        assert_eq!(inputs.len(), 4);
        let first = key_of(&inputs[0]);
        assert_eq!((first.wVk, first.wScan), (VIRTUAL_KEY(0), 'é' as u16));
        assert_eq!(first.dwFlags, KEYEVENTF_UNICODE);
        assert_eq!(
            key_of(&inputs[1]).dwFlags,
            KEYEVENTF_UNICODE | KEYEVENTF_KEYUP
        );
        assert_eq!(key_of(&inputs[2]).wScan, '你' as u16);
    }

    #[test]
    fn invalid_events_do_nothing() {
        assert!(to_inputs(&InputEvent::Key { vk: 0, down: true }).is_empty());
        assert!(
            to_inputs(&InputEvent::MouseButton {
                button: 9,
                down: true
            })
            .is_empty()
        );
        assert_eq!(
            inject(&[InputEvent::Text {
                text: String::new()
            }]),
            0
        );
        assert_eq!(inject(&[]), 0);
    }

    #[test]
    fn rejected_input_is_reported_even_without_a_windows_error() {
        assert_eq!(classify_failure(0, 0, 0, false), None);
        assert_eq!(classify_failure(2, 2, 5, true), None);
        assert_eq!(
            classify_failure(2, 0, 0, true),
            Some(InjectionFailure::HigherIntegrityForeground)
        );
        assert_eq!(
            classify_failure(2, 0, 0, false),
            Some(InjectionFailure::WindowsRejected { error: 0 })
        );
        assert_eq!(
            classify_failure(2, 1, 5, false),
            Some(InjectionFailure::WindowsRejected { error: 5 })
        );
    }

    /// Real injection, chosen to be harmless: the pointer is "moved" to the
    /// place where it already is.
    #[test]
    fn injecting_a_pointer_move_reaches_windows() {
        let mut before = POINT::default();
        // SAFETY: the out pointer refers to a live value.
        if unsafe { GetCursorPos(&mut before) }.is_err() {
            println!("skipped: no pointer in this session");
            return;
        }
        // SAFETY: no preconditions.
        let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        if w <= 1 || h <= 1 || before.x < 0 || before.y < 0 || before.x >= w || before.y >= h {
            println!("skipped: the pointer is not on the primary display");
            return;
        }
        let x = ((i64::from(before.x) * 65535 + i64::from(w - 1) / 2) / i64::from(w - 1)) as u16;
        let y = ((i64::from(before.y) * 65535 + i64::from(h - 1) / 2) / i64::from(h - 1)) as u16;
        assert_eq!(inject(&[InputEvent::MouseMove { x, y }]), 1);
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut after = POINT::default();
        // SAFETY: as above.
        unsafe { GetCursorPos(&mut after) }.unwrap();
        // The user may be moving the mouse; allow a small distance.
        let moved = (after.x - before.x).abs().max((after.y - before.y).abs());
        println!(
            "pointer at ({}, {}) -> ({}, {}) on {w}x{h}",
            before.x, before.y, after.x, after.y
        );
        assert!(moved <= 40, "the pointer jumped by {moved} pixels");
    }
}
