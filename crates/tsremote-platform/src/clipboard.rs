//! The text clipboard of the session the calling process runs in.
//!
//! Used by the desktop agent (controlled device) and the window (controlling
//! device) to keep both clipboards in step while a screen is shared. Only
//! plain text is handled; pictures and copied files are left alone.

use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, CountClipboardFormats, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows::core::w;

use crate::error::{PlatformError, Result};

/// Another program may hold the clipboard for a moment.
const OPEN_ATTEMPTS: u32 = 10;
const OPEN_RETRY: Duration = Duration::from_millis(15);

/// A number that changes whenever the content of the clipboard changes.
pub fn sequence() -> u32 {
    // SAFETY: no preconditions.
    unsafe { GetClipboardSequenceNumber() }
}

/// Whether the clipboard holds nothing at all.
pub fn is_empty() -> bool {
    // SAFETY: no preconditions.
    unsafe { CountClipboardFormats() == 0 }
}

/// The open clipboard; closed on drop.
struct Open(HWND);

impl Open {
    fn try_new() -> Result<Self> {
        Self::open_clipboard(1, OPEN_RETRY)
    }

    fn fast() -> Result<Self> {
        Self::open_clipboard(2, Duration::from_millis(5))
    }

    fn new() -> Result<Self> {
        Self::open_clipboard(OPEN_ATTEMPTS, OPEN_RETRY)
    }

    fn open_clipboard(attempts: u32, retry_delay: Duration) -> Result<Self> {
        // EmptyClipboard assigns ownership to the HWND passed to
        // OpenClipboard. NULL ownership can make SetClipboardData fail and
        // also lets independent OpenClipboard(NULL) callers share one lock.
        // This message-only built-in window needs no registration or UI.
        let owner = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("TS Remote clipboard"),
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .map_err(PlatformError::win32("CreateWindowExW(clipboard owner)"))?;
        let mut last = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                std::thread::sleep(retry_delay);
            }
            // SAFETY: this thread owns the live message-only window.
            match unsafe { OpenClipboard(Some(owner)) } {
                Ok(()) => return Ok(Self(owner)),
                Err(e) => last = Some(e),
            }
        }
        // SAFETY: opening failed; this thread still owns its unused window.
        let _ = unsafe { DestroyWindow(owner) };
        Err(PlatformError::Win32 {
            context: "OpenClipboard",
            source: last.unwrap_or_else(windows::core::Error::from_thread),
        })
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard in `new`.
        let _ = unsafe { CloseClipboard() };
        // SAFETY: the clipboard is closed and this thread created the window.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// Empties the clipboard.
pub fn clear() -> Result<()> {
    let _open = Open::new()?;
    // SAFETY: the clipboard is open.
    unsafe { EmptyClipboard() }.map_err(PlatformError::win32("EmptyClipboard"))
}

/// Reads the text on the clipboard.
///
/// Returns `None` when the clipboard holds no text, or more than `max_bytes`
/// of it (as UTF-8).
pub fn read_text(max_bytes: usize) -> Result<Option<String>> {
    read_text_with(max_bytes, Open::new)
}

fn read_text_with(max_bytes: usize, open: fn() -> Result<Open>) -> Result<Option<String>> {
    let _open = open()?;
    let format = u32::from(CF_UNICODETEXT.0);
    // SAFETY: the clipboard is open and its contents cannot change here.
    if unsafe { IsClipboardFormatAvailable(format) }.is_err() {
        return Ok(None);
    }
    // SAFETY: the clipboard is open. The handle stays owned by the clipboard
    // and is valid until it is closed.
    let handle =
        unsafe { GetClipboardData(format) }.map_err(PlatformError::win32("GetClipboardData"))?;
    let memory = HGLOBAL(handle.0);
    // SAFETY: `memory` is a global memory object of the clipboard.
    let (pointer, bytes) = unsafe { (GlobalLock(memory), GlobalSize(memory)) };
    if pointer.is_null() {
        return Err(PlatformError::Win32 {
            context: "GlobalLock",
            source: windows::core::Error::from_thread(),
        });
    }
    let units = bytes / 2;
    // SAFETY: the locked block is `bytes` long and holds UTF-16 text; it is
    // not modified while the clipboard is open.
    let text = unsafe { std::slice::from_raw_parts(pointer.cast::<u16>(), units) };
    let length = text.iter().position(|unit| *unit == 0).unwrap_or(units);
    // Every UTF-16 unit becomes at least one byte of UTF-8.
    let result = (length <= max_bytes)
        .then(|| String::from_utf16_lossy(&text[..length]))
        .filter(|text| text.len() <= max_bytes);
    // SAFETY: balances the lock above. The call reports "no longer locked"
    // as an error, which is the expected outcome.
    let _ = unsafe { GlobalUnlock(memory) };
    Ok(result)
}

/// Replaces the content of the clipboard with `text`.
pub fn write_text(text: &str) -> Result<()> {
    write_text_with(text, Open::new)
}

fn write_text_with(text: &str, open: fn() -> Result<Open>) -> Result<()> {
    if text.contains('\0') {
        return Err(PlatformError::InvalidArgument(
            "clipboard text contains a NUL character".to_owned(),
        ));
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = std::mem::size_of_val(wide.as_slice());
    // SAFETY: plain allocation; freed below unless the clipboard takes it.
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
        .map_err(PlatformError::win32("GlobalAlloc"))?;
    let free = || {
        // SAFETY: `memory` was allocated above and is not owned by anyone else.
        let _ = unsafe { GlobalFree(Some(memory)) };
    };
    // SAFETY: `memory` is a fresh block of `bytes` bytes.
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        free();
        return Err(PlatformError::Win32 {
            context: "GlobalLock",
            source: windows::core::Error::from_thread(),
        });
    }
    // SAFETY: the block is `bytes` long and exclusively ours; the source is
    // a live slice of the same length.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), pointer.cast::<u8>(), bytes);
        let _ = GlobalUnlock(memory);
    }
    let open = match open() {
        Ok(open) => open,
        Err(e) => {
            free();
            return Err(e);
        }
    };
    // SAFETY: the clipboard is open. After a successful SetClipboardData the
    // system owns `memory`; otherwise it is freed here.
    let stored = unsafe {
        EmptyClipboard()
            .and_then(|()| SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(memory.0))))
    };
    drop(open);
    match stored {
        Ok(_) => Ok(()),
        Err(source) => {
            free();
            Err(PlatformError::Win32 {
                context: "SetClipboardData",
                source,
            })
        }
    }
}

/// Follows the text clipboard for synchronisation with another device.
///
/// [`poll`](Self::poll) reports text that was copied locally since the last
/// call; text put there by [`apply`](Self::apply) (it came from the other
/// device) is not reported back.
pub struct TextWatcher {
    seen: u32,
    /// The text both devices have: the last one reported or applied.
    synced: Option<String>,
    max_bytes: usize,
}

impl TextWatcher {
    /// Starts watching. What is on the clipboard now is not reported: only
    /// text copied from here on leaves this device.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            seen: sequence(),
            synced: None,
            max_bytes,
        }
    }

    /// Text copied on this device since the last call, if any.
    pub fn poll(&mut self) -> Option<String> {
        self.poll_with(Open::new)
    }

    /// Polls once without sleeping while another program owns the clipboard.
    /// A failed read remains pending for the next poll.
    pub fn try_poll(&mut self) -> Option<String> {
        self.poll_with(Open::try_new)
    }

    /// Explicit paste must include text copied before this viewer gained
    /// focus, even when no sequence change was observed by this watcher.
    /// Unlike polling, this may briefly retry a busy clipboard.
    pub fn snapshot(&mut self) -> Result<Option<String>> {
        self.snapshot_with(Open::new)
    }

    /// Fast snapshot for interactive GUI paste so the paint loop never stalls.
    pub fn try_snapshot(&mut self) -> Result<Option<String>> {
        self.snapshot_with(Open::fast)
    }

    fn snapshot_with(&mut self, open: fn() -> Result<Open>) -> Result<Option<String>> {
        let seen = sequence();
        let text = read_text_with(self.max_bytes, open)?;
        // A writer may replace the clipboard as soon as our read closes it.
        // Keeping the earlier sequence makes that replacement observable.
        self.seen = seen;
        self.synced = text.clone();
        Ok(text)
    }

    fn poll_with(&mut self, open: fn() -> Result<Open>) -> Option<String> {
        let now = sequence();
        if now == self.seen {
            return None;
        }
        let text = read_text_with(self.max_bytes, open).ok()?;
        // A busy clipboard must not consume this change: retry the same
        // sequence after the other program has closed it.
        self.seen = now;
        let Some(text) = text else {
            self.synced = None;
            return None;
        };
        // Text the other device already has is not sent again. This also
        // ends the exchange when both ends happen to share one clipboard.
        if text.is_empty() || self.synced.as_deref() == Some(text.as_str()) {
            return None;
        }
        self.synced = Some(text.clone());
        Some(text)
    }

    /// Puts text from the other device on the clipboard.
    pub fn apply(&mut self, text: &str) -> Result<()> {
        self.apply_with(text, Open::new)
    }

    /// Attempts a write once, leaving retry scheduling to the caller.
    pub fn try_apply(&mut self, text: &str) -> Result<()> {
        self.apply_with(text, Open::try_new)
    }

    fn apply_with(&mut self, text: &str, open: fn() -> Result<Open>) -> Result<()> {
        if text.len() > self.max_bytes {
            return Err(PlatformError::InvalidArgument(
                "clipboard text is too long".to_owned(),
            ));
        }
        let seen = sequence();
        write_text_with(text, open)?;
        self.synced = Some(text.to_owned());
        // Poll the completed write once instead of sampling after unlock and
        // accidentally consuming another program's following copy operation.
        self.seen = seen;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// The clipboard is shared by the whole session.
    static CLIPBOARD: Mutex<()> = Mutex::new(());

    #[test]
    fn nul_characters_are_refused() {
        assert!(matches!(
            write_text("a\0b"),
            Err(PlatformError::InvalidArgument(_))
        ));
    }

    /// Writes and reads the real clipboard, then puts back what was there.
    /// Skipped when the clipboard holds something that is not text (a
    /// picture, copied files): that could not be restored.
    #[test]
    fn text_round_trips_through_the_real_clipboard() {
        let _guard = CLIPBOARD.lock().unwrap_or_else(|p| p.into_inner());
        let before = read_text(16 * 1024 * 1024).unwrap();
        if before.is_none() && !is_empty() {
            eprintln!("skipped: the clipboard holds something that is not text");
            return;
        }

        let text = "TS Remote clipboard test: 你好, καλημέρα, 🙂\r\nsecond line";
        let first = sequence();
        write_text(text).unwrap();
        assert_ne!(sequence(), first, "the sequence number must change");
        assert_eq!(read_text(1024).unwrap().as_deref(), Some(text));
        // Text above the limit is not returned at all.
        assert_eq!(read_text(10).unwrap(), None);

        // A watcher reports what is copied locally, but not what it put on
        // the clipboard itself.
        let mut watcher = TextWatcher::new(1024);
        assert_eq!(watcher.poll(), None, "existing content is not reported");
        write_text("copied locally").unwrap();
        assert_eq!(watcher.poll().as_deref(), Some("copied locally"));
        assert_eq!(watcher.poll(), None);
        // Copying the same text again changes nothing for the other device.
        write_text("copied locally").unwrap();
        assert_eq!(watcher.poll(), None);
        watcher.apply("from the other device").unwrap();
        assert_eq!(watcher.poll(), None, "applied text must not echo");
        assert_eq!(
            read_text(1024).unwrap().as_deref(),
            Some("from the other device")
        );
        // Another program setting the same text again is still not an echo.
        write_text("from the other device").unwrap();
        assert_eq!(watcher.poll(), None);
        write_text("copied again").unwrap();
        assert_eq!(watcher.poll().as_deref(), Some("copied again"));
        assert!(watcher.apply(&"x".repeat(2000)).is_err());

        match before {
            Some(previous) => write_text(&previous).unwrap(),
            None => clear().unwrap(),
        }
    }
}
