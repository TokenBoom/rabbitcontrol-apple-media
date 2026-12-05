use std::sync::Mutex;

use super::*;
use rc_session::{ClipboardAction, ClipboardChannel, ClipboardConfig};

static CLIPBOARD_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn write_text_increments_change_count_without_clobbering_pending_send() {
    let mut backend = Backend(Slot::default());
    lock_board(&backend.0).pending_send = Some("local".into());
    let before = backend.change_count().unwrap();
    backend.write_text("remote").unwrap();
    assert_eq!(
        backend.change_count().unwrap(),
        before + 1,
        "ClipboardBackend contract requires write_text to increment change_count"
    );
    assert_eq!(backend.read_text().unwrap().as_deref(), Some("local"));
    assert_eq!(lock_board(&backend.0).received.as_deref(), Some("remote"));
}

#[test]
fn incoming_text_after_sent_local_causes_zero_echo_in_clipboard_channel() {
    let slot = Slot::default();
    let mut backend = Backend(Arc::clone(&slot));
    let mut channel = ClipboardChannel::new(ClipboardConfig::default());

    // 1) Baseline tick
    assert_eq!(
        channel.pump_local(&mut backend, 0).unwrap(),
        ClipboardAction::Idle
    );

    // 2) User explicitly sends "local"
    {
        let mut board = lock_board(&slot);
        board.count = board.count.wrapping_add(1);
        board.pending_send = Some("local".into());
    }
    assert_eq!(
        channel.pump_local(&mut backend, 10_000).unwrap(),
        ClipboardAction::SendToPeer("local".into())
    );
    assert_eq!(channel.stats().sent, 1);

    // 3) Peer sends "remote" -> write_text increments change_count and stores received
    assert_eq!(
        channel.on_peer_text(&mut backend, "remote").unwrap(),
        ClipboardAction::WrittenLocal("remote".into())
    );
    assert_eq!(lock_board(&slot).received.as_deref(), Some("remote"));

    // 4) Next pump_local observes incremented change_count, reads "remote" == last_written -> echo suppressed, ZERO resend!
    assert_eq!(
        channel.pump_local(&mut backend, 500_000).unwrap(),
        ClipboardAction::Idle
    );
    assert_eq!(channel.stats().sent, 1);
    assert_eq!(channel.stats().echo_suppressed, 1);
}

#[test]
fn reset_clears_active_boards_without_nested_locks_and_prunes_dead_entries() {
    let _guard = CLIPBOARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let live = Slot::default();
    {
        let mut b = lock_board(&live);
        b.ready = true;
        b.count = 7;
        b.pending_send = Some("draft".into());
        b.received = Some("peer".into());
    }
    let dead = Slot::default();
    {
        let mut list = lock_boards();
        list.push(Arc::downgrade(&live));
        list.push(Arc::downgrade(&dead));
    }
    drop(dead);

    rc_apple_clipboard_reset();
    let b = lock_board(&live);
    assert!(!b.ready);
    assert_eq!(b.count, 0);
    assert!(b.pending_send.is_none());
    assert!(b.received.is_none());
    drop(b);
    assert!(
        lock_boards().is_empty(),
        "reset must detach old board weak refs so future sessions are never wedged"
    );
    drop(live);
    rc_apple_clipboard_reset();
}

#[test]
fn overlapping_reaping_session_and_new_session_routes_to_newest_board() {
    let _guard = CLIPBOARD_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    rc_apple_clipboard_reset();
    let old_slot = Slot::default();
    let new_slot = Slot::default();
    {
        let mut list = lock_boards();
        list.push(Arc::downgrade(&old_slot));
        list.push(Arc::downgrade(&new_slot));
    }
    lock_board(&new_slot).ready = true;

    let msg = std::ffi::CString::new(r#""hello-new-session""#).unwrap();
    assert_eq!(unsafe { rc_apple_clipboard_send(msg.as_ptr()) }, 1);
    assert_eq!(
        lock_board(&new_slot).pending_send.as_deref(),
        Some("hello-new-session")
    );
    assert!(lock_board(&old_slot).pending_send.is_none());

    lock_board(&new_slot).received = Some("from-peer".into());
    let taken = rc_apple_clipboard_take();
    assert!(!taken.is_null());
    let s = unsafe { std::ffi::CStr::from_ptr(taken) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { crate::rc_apple_media_string_free(taken) };
    assert_eq!(s, r#""from-peer""#);

    drop(old_slot);
    drop(new_slot);
    rc_apple_clipboard_reset();
}
