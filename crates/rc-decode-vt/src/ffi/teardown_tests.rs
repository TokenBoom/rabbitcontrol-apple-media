use super::*;
use std::sync::atomic::AtomicBool;

struct DropWatch(Arc<AtomicBool>);

impl Drop for DropWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[test]
fn bounded_teardown_completes_synchronously_and_releases_permit() {
    let gate = Arc::new(VtTeardownGate::new(2));
    let dropped = Arc::new(AtomicBool::new(false));
    let outcome = run_bounded_teardown(
        &gate,
        Duration::from_millis(500),
        DropWatch(Arc::clone(&dropped)),
        drop,
    );
    assert_eq!(outcome, TeardownOutcome::Completed);
    assert!(dropped.load(Ordering::SeqCst), "载荷应在销毁线程内释放");
    assert_eq!(gate.in_flight(), 0, "完成后必须归还并发令牌");
}

#[test]
fn bounded_teardown_detaches_on_stuck_session_and_leaks_at_cap_to_prevent_uaf() {
    let gate = Arc::new(VtTeardownGate::new(1));
    let unblock = Arc::new((Mutex::new(false), Condvar::new()));
    let unblock_bg = Arc::clone(&unblock);
    let stuck_dropped = Arc::new(AtomicBool::new(false));

    let started = Instant::now();
    let outcome1 = run_bounded_teardown(
        &gate,
        Duration::from_millis(30),
        DropWatch(Arc::clone(&stuck_dropped)),
        move |payload| {
            let mut flag = unblock_bg.0.lock().unwrap();
            while !*flag {
                flag = unblock_bg.1.wait(flag).unwrap();
            }
            drop(payload);
        },
    );
    let elapsed = started.elapsed();
    assert_eq!(outcome1, TeardownOutcome::DetachedTimeout);
    assert!(
        elapsed < Duration::from_secs(2),
        "超时销毁必须有界返回而非永久卡死，实际 {elapsed:?}"
    );
    assert_eq!(gate.in_flight(), 1, "后台未完成前必须占用并发槽位");
    assert!(
        !stuck_dropped.load(Ordering::SeqCst),
        "后台未完成前载荷必须保持存活（零 UAF）"
    );

    // 达到上限（1/1）时再次销毁：不得阻塞、不得新开线程、载荷刻意 forget 保活防 UAF。
    let capped_dropped = Arc::new(AtomicBool::new(false));
    let outcome2 = run_bounded_teardown(
        &gate,
        Duration::from_millis(30),
        DropWatch(Arc::clone(&capped_dropped)),
        |_| panic!("at-cap teardown must not run"),
    );
    assert_eq!(outcome2, TeardownOutcome::SkippedAtCap);
    assert!(
        !capped_dropped.load(Ordering::SeqCst),
        "满上限跳过时载荷必须 mem::forget 保活防止悬垂指针"
    );

    // 解除第一个后台线程的阻塞，验证令牌归还且载荷最终安全释放。
    {
        let mut flag = unblock.0.lock().unwrap();
        *flag = true;
        unblock.1.notify_all();
    }
    let wait_end = Instant::now() + Duration::from_secs(2);
    while gate.in_flight() > 0 && Instant::now() < wait_end {
        std::thread::yield_now();
    }
    assert_eq!(gate.in_flight(), 0, "后台线程解锁退出后令牌必须归还");
    assert!(stuck_dropped.load(Ordering::SeqCst), "解锁后载荷应正常释放");
}
