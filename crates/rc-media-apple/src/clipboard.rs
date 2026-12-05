//! An explicit text exchange. Only the iOS paste button reads the system
//! pasteboard; the network thread never reads a user's clipboard on its own.
use rc_session::ClipboardBackend;
use rc_types::Result;
use std::ffi::{c_char, CStr};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::ffi_guard;

#[derive(Default)]
struct Board {
    ready: bool,
    count: u64,
    /// Explicit local user send not yet consumed by `ClipboardBackend::read_text`.
    pending_send: Option<String>,
    /// Latest text observed/written by the clipboard channel (keeps `read_text` idempotent
    /// and aligned with `write_text` so `ClipboardChannel` suppresses echoes accurately).
    current_text: Option<String>,
    /// Latest incoming text from peer waiting for the iOS UI to take via `rc_apple_clipboard_take`.
    received: Option<String>,
}

type Slot = Arc<Mutex<Board>>;

fn boards() -> &'static Mutex<Vec<Weak<Mutex<Board>>>> {
    static ACTIVE: OnceLock<Mutex<Vec<Weak<Mutex<Board>>>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

fn lock_boards() -> std::sync::MutexGuard<'static, Vec<Weak<Mutex<Board>>>> {
    boards().lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_board(slot: &Slot) -> std::sync::MutexGuard<'_, Board> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// Selects the most recently registered live board so an asynchronously reaping
/// previous session (e.g., via `detach_and_abort`) cannot wedge the active session's clipboard.
fn active_board() -> Option<Slot> {
    let boards = lock_boards();
    boards.iter().rev().find_map(Weak::upgrade)
}

struct Backend(Slot);

impl ClipboardBackend for Backend {
    fn change_count(&mut self) -> Result<u64> {
        let mut board = lock_board(&self.0);
        board.ready = true;
        Ok(board.count)
    }

    fn read_text(&mut self) -> Result<Option<String>> {
        let mut board = lock_board(&self.0);
        if let Some(pending) = board.pending_send.take() {
            board.current_text = Some(pending.clone());
            Ok(Some(pending))
        } else {
            Ok(board.current_text.clone())
        }
    }

    fn write_text(&mut self, text: &str) -> Result<()> {
        let mut board = lock_board(&self.0);
        let owned = text.to_owned();
        board.received = Some(owned.clone());
        board.current_text = Some(owned);
        board.count = board.count.wrapping_add(1);
        Ok(())
    }
}

#[cfg(target_os = "ios")]
pub fn register() {
    let _ = rc_session::register_clipboard_provider(Arc::new(|| {
        let board = Slot::default();
        let mut boards = lock_boards();
        boards.retain(|w| w.strong_count() > 0);
        boards.push(Arc::downgrade(&board));
        Ok(Box::new(Backend(board)))
    }));
}

/// Detach previous workers and discard pending text at the session boundary.
#[no_mangle]
pub extern "C" fn rc_apple_clipboard_reset() {
    ffi_guard::catch_unwind_void(|| {
        let detached: Vec<Slot> = {
            let mut boards = lock_boards();
            std::mem::take(&mut *boards)
                .into_iter()
                .filter_map(|w| w.upgrade())
                .collect()
        };
        for slot in detached {
            *lock_board(&slot) = Board::default();
        }
    });
}

/// UTF-8 encoded JSON string. Does not read the system clipboard.
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_apple_clipboard_send(json: *const c_char) -> i32 {
    ffi_guard::catch_unwind_i32(|| {
        if json.is_null() {
            return 0;
        }
        let Ok(text) = serde_json::from_slice::<String>(unsafe { CStr::from_ptr(json) }.to_bytes())
        else {
            return 0;
        };
        if text.len() > u16::MAX as usize {
            return 0;
        }
        let Some(slot) = active_board() else { return 0 };
        let mut board = lock_board(&slot);
        if !board.ready {
            return 0;
        }
        board.count = board.count.wrapping_add(1);
        board.pending_send = Some(text);
        1
    })
}

#[no_mangle]
pub extern "C" fn rc_apple_clipboard_take() -> *mut c_char {
    ffi_guard::catch_unwind_c_str(|| {
        let Some(slot) = active_board() else {
            return std::ptr::null_mut();
        };
        let text = lock_board(&slot).received.take();
        text.and_then(|v| serde_json::to_string(&v).ok())
            .map(super::to_c_string)
            .unwrap_or(std::ptr::null_mut())
    })
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod tests;
