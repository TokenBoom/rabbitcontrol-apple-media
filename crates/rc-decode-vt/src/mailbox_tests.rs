use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// D5 顺序保持：回调乱序到达（先 2 后 1），提交线程按提交顺序取件，
/// 每次拿到的都是**自己那帧**的载荷；未知帧号有界等待后超时返回
/// None；clear 丢弃迟到残留。
#[test]
fn mailbox_delivers_in_submit_order_despite_out_of_order_posts() {
    let mbox = Arc::new(FrameMailbox::new());

    // 回调线程：帧 2 先到、帧 1 后到（乱序投递的防御假设）。
    let poster = Arc::clone(&mbox);
    let callback_thread = thread::spawn(move || {
        poster.post(2, "frame-2");
        poster.post(1, "frame-1");
    });

    // 提交线程按提交顺序取件：先取 1 再取 2，各得各的载荷。
    let deadline = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        mbox.take(1, deadline),
        Some("frame-1"),
        "按号取件不得张冠李戴"
    );
    assert_eq!(mbox.take(2, deadline), Some("frame-2"));
    callback_thread.join().expect("回调线程绝不 panic");

    // 未知帧号：有界等待（近零预算）立即超时，不无限阻塞。
    assert_eq!(mbox.take(42, Instant::now()), None);

    // 迟到残留：clear 清空并报告条数。
    mbox.post(3, "late-frame-3");
    mbox.post(4, "late-frame-4");
    assert_eq!(mbox.clear(), 2);
    assert_eq!(mbox.clear(), 0, "清空后无残留");
    assert_eq!(mbox.take(3, Instant::now() + Duration::from_secs(1)), None);
}

#[test]
fn mailbox_take_drops_older_late_entries_without_touching_newer_entries() {
    struct DropWatch(Arc<AtomicBool>);
    impl Drop for DropWatch {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let mbox = FrameMailbox::new();
    let late_dropped = Arc::new(AtomicBool::new(false));
    let newer_dropped = Arc::new(AtomicBool::new(false));

    // 模拟帧 1 超时后在帧 2 完成前迟到，同时帧 3 也已先到。
    mbox.post(1, (1u64, DropWatch(Arc::clone(&late_dropped))));
    mbox.post(3, (3u64, DropWatch(Arc::clone(&newer_dropped))));
    mbox.post(2, (2u64, DropWatch(Arc::new(AtomicBool::new(false)))));

    let deadline = Instant::now() + Duration::from_secs(1);
    let got2 = mbox.take(2, deadline).expect("frame 2 present");
    assert_eq!(got2.0, 2);
    assert!(
        late_dropped.load(Ordering::SeqCst),
        "严格小于 frame_id=2 的迟到残留必须在同一次 take 锁内被摘出并释放"
    );
    assert!(
        !newer_dropped.load(Ordering::SeqCst),
        "大于 frame_id=2 的帧必须保留"
    );

    let got3 = mbox.take(3, deadline).expect("frame 3 still present");
    assert_eq!(got3.0, 3);
    drop(got3);
    assert!(newer_dropped.load(Ordering::SeqCst));
    assert_eq!(mbox.clear(), 0, "邮箱应已完全清空");
}

#[test]
fn mailbox_close_and_clear_wakes_waiter_and_drops_late_posts() {
    struct CountDrop(Arc<AtomicUsize>);
    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let mbox = Arc::new(FrameMailbox::new());
    let dropped = Arc::new(AtomicUsize::new(0));

    // 预放一条滞留条目，close_and_clear 须将其清空并释放。
    mbox.post(10, CountDrop(Arc::clone(&dropped)));

    // 并发等待帧 99 的线程：close_and_clear 应立即将其唤醒返回 None（无需干等到 5 秒 deadline）。
    let ready = Arc::new(std::sync::Barrier::new(2));
    let waiter_ready = Arc::clone(&ready);
    let waiter_mbox = Arc::clone(&mbox);
    let waiter = thread::spawn(move || {
        waiter_ready.wait();
        let start = Instant::now();
        let res = waiter_mbox.take(99, start + Duration::from_secs(5));
        (res.is_none(), start.elapsed())
    });

    ready.wait();
    assert_eq!(mbox.close_and_clear(), 1);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);

    let (got_none, elapsed) = waiter.join().expect("waiter should not panic");
    assert!(got_none, "关闭后等待线程应立即返回 None");
    assert!(
        elapsed < Duration::from_secs(2),
        "close_and_clear 应立即唤醒等待者而非等到 5s deadline，实际 {elapsed:?}"
    );

    // 关闭后的迟到 post：立即丢弃释放，绝不入队。
    mbox.post(11, CountDrop(Arc::clone(&dropped)));
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    assert_eq!(mbox.clear(), 0);
}
