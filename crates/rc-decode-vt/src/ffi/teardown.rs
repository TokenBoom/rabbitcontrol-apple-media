//! VideoToolbox 解码会话有界异步销毁（防看门狗恢复/会话释放时 XPC 永久阻塞）。
//!
//! 对齐 `rc-encode-vt` 的成熟模式：在全局并发闸门约束下，将 `VTDecompressionSessionInvalidate`
//! 与 `CFRelease` 卸载到独立线程 `"rc-vt-dec-teardown"` 中执行，最多同步等待
//! [`VT_DECODE_TEARDOWN_SYNC_WAIT`]；正常会话 < 1ms 完成并同步 `join` 回收，异常卡死会话在
//! 超时后 detach 返回且由后台线程继续保活 `CallbackContext` 直到 OS 解锁，彻底杜绝进程挂死与 UAF。

#![deny(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// 解码会话销毁同步等待上限（正常会话 < 1ms 完成；异常卡死 XPC 最多等 200ms 即 detach）。
pub(super) const VT_DECODE_TEARDOWN_SYNC_WAIT: Duration = Duration::from_millis(200);
/// 全局允许并发滞留的异步销毁线程上限（防极端持续卡死场景下无限派生 OS 线程）。
pub(super) const MAX_IN_FLIGHT_VT_TEARDOWNS: usize = 8;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// VideoToolbox 异步销毁并发闸门（无锁 CAS 计数，上限 `max_in_flight`）。
pub(super) struct VtTeardownGate {
    in_flight: AtomicUsize,
    max_in_flight: usize,
}

pub(super) struct TeardownPermit {
    gate: Arc<VtTeardownGate>,
}

impl Drop for TeardownPermit {
    fn drop(&mut self) {
        self.gate.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

impl VtTeardownGate {
    pub(super) const fn new(max_in_flight: usize) -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            max_in_flight,
        }
    }

    pub(super) fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    /// 无锁 CAS 申请一枚并发销毁令牌；达到上限时返回 `None`。
    pub(super) fn try_acquire(self: &Arc<Self>) -> Option<TeardownPermit> {
        let mut cur = self.in_flight.load(Ordering::Acquire);
        loop {
            if cur >= self.max_in_flight {
                return None;
            }
            match self.in_flight.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(TeardownPermit {
                        gate: Arc::clone(self),
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

/// 全局默认 VideoToolbox 解码会话异步销毁并发闸门。
pub(super) fn global_vt_teardown_gate() -> &'static Arc<VtTeardownGate> {
    static GATE: OnceLock<Arc<VtTeardownGate>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(VtTeardownGate::new(MAX_IN_FLIGHT_VT_TEARDOWNS)))
}

/// 有界异步销毁的执行结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TeardownOutcome {
    /// 销毁线程在超时窗口内完成并已 `join` 回收。
    Completed,
    /// 销毁线程超过同步等待上限，已分离为后台线程继续等待 OS 解锁。
    DetachedTimeout,
    /// 已达到并发销毁上限，未派生新线程（载荷已 `mem::forget` 保活，零 UAF）。
    SkippedAtCap,
    /// 派生销毁线程失败（载荷已 `mem::forget` 保活，零 UAF）。
    SpawnFailed,
}

/// 销毁线程退出守卫：无论正常完成或 unwind，先归还并发令牌再通知等待方。
struct TeardownCompletionGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    permit: Option<TeardownPermit>,
}

impl Drop for TeardownCompletionGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        let mut finished = lock(&self.done.0);
        *finished = true;
        self.done.1.notify_all();
    }
}

/// 在并发闸门约束下于独立线程 `"rc-vt-dec-teardown"` 中执行销毁闭包，最多同步等待 `sync_wait`：
/// - 在窗口内完成：锁外 `join` 后返回 [`TeardownOutcome::Completed`]；
/// - 超时未完成：分离销毁线程并立即返回 [`TeardownOutcome::DetachedTimeout`]；
/// - 达到并发上限或 `spawn` 失败：刻意 `std::mem::forget(payload)` 守住零 UAF 安全底线，
///   绝不回退到调用线程同步阻塞。
pub(super) fn run_bounded_teardown<T, F>(
    gate: &Arc<VtTeardownGate>,
    sync_wait: Duration,
    payload: T,
    teardown_fn: F,
) -> TeardownOutcome
where
    T: Send + 'static,
    F: FnOnce(T) + Send + 'static,
{
    let Some(permit) = gate.try_acquire() else {
        std::mem::forget(payload);
        return TeardownOutcome::SkippedAtCap;
    };

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_thread = Arc::clone(&done);
    let payload_slot = Arc::new(Mutex::new(Some(payload)));
    let thread_slot = Arc::clone(&payload_slot);

    let spawn_res = std::thread::Builder::new()
        .name("rc-vt-dec-teardown".to_string())
        .spawn(move || {
            let _guard = TeardownCompletionGuard {
                done: done_thread,
                permit: Some(permit),
            };
            let maybe_payload = lock(&thread_slot).take();
            if let Some(p) = maybe_payload {
                teardown_fn(p);
            }
        });

    let handle = match spawn_res {
        Ok(h) => {
            drop(payload_slot);
            h
        }
        Err(err) => {
            if let Some(p) = lock(&payload_slot).take() {
                std::mem::forget(p);
            }
            eprintln!(
                "[rc-decode-vt] failed to spawn rc-vt-dec-teardown thread ({err}); \
                 leaking stuck session payload to prevent UAF"
            );
            return TeardownOutcome::SpawnFailed;
        }
    };

    let deadline = Instant::now()
        .checked_add(sync_wait)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
    let mut finished = lock(&done.0);
    while !*finished {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next_guard, _) = done
            .1
            .wait_timeout_while(finished, deadline - now, |done_flag| !*done_flag)
            .unwrap_or_else(|e| e.into_inner());
        finished = next_guard;
    }
    let is_done = *finished;
    drop(finished);

    if is_done {
        let _ = handle.join();
        TeardownOutcome::Completed
    } else {
        drop(handle);
        TeardownOutcome::DetachedTimeout
    }
}

#[cfg(test)]
#[path = "teardown_tests.rs"]
mod tests;
