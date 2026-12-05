//! 帧序邮箱：解码回调线程 → 等待线程的单帧结果收集器。
//!
//! 纯 Rust、无 unsafe、无平台依赖 —— 顺序语义（D5）在这里单元测试，
//! 不需要 GPU。
//!
//! # 为什么需要它（D5：无 B 帧进一出一）
//! `VTDecompressionSessionDecodeFrame` 是**异步**的：提交立即返回，
//! 输出在 VideoToolbox 内部队列上的回调里到达。要保持「进一出一、
//! 输出顺序 == 输入顺序」，本项目的策略是**有界在途 + 帧号匹配**：
//!
//! 1. 每次提交带上单调帧号（`sourceFrameRefcon`），回调原样带回；
//! 2. 提交线程随后在邮箱上 `take(frame_id)` 等到**该帧**的回调才返回
//!    （有界等待，见 [`FrameMailbox::take`]），顺序由结构保证；
//! 3. 迟到输出（超时帧的回调在超时后才到达）留在邮箱里，在下一次
//!    `take()` 或 [`FrameMailbox::clear`] 时移出并在锁外丢弃释放。
//!
//! # Drop 屏障安全
//! [`FrameMailbox::post`] 在**持锁期间**调用 `cond.notify_one()`，配合
//! [`FrameMailbox::close_and_clear`] 置位 `closed = true`，确保任何回调线程
//! 一旦释放互斥锁就不再访问 `self.cond`，消除 Drop 析构 `Condvar` 时的 UAF 窗口。

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

struct MailboxState<T> {
    slots: VecDeque<(u64, T)>,
    closed: bool,
}

/// 一个 `(帧号, 载荷)` 槽位队列。
///
/// 回调线程只 [`post`](FrameMailbox::post)，提交线程只
/// [`take`](FrameMailbox::take) / [`clear`](FrameMailbox::clear) /
/// [`close_and_clear`](FrameMailbox::close_and_clear)。
/// 所有可变访问与关闭门控均在 `state` 互斥锁内完成。
pub(crate) struct FrameMailbox<T> {
    state: Mutex<MailboxState<T>>,
    cond: Condvar,
}

/// 锁获取：容忍中毒。回调线程绝不 panic（跨 C 边界 unwind 是未定义
/// 行为），中毒只可能来自等待线程的 bug，此时继续消费比 panic 传播更安全。
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl<T> FrameMailbox<T> {
    /// 新建空邮箱。
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(MailboxState {
                slots: VecDeque::new(),
                closed: false,
            }),
            cond: Condvar::new(),
        }
    }

    /// 回调线程投递一帧结果。绝不 panic、绝不锁内释放载荷：
    /// - 若邮箱已关闭（[`Self::close_and_clear`]），立即释锁并在锁外丢弃载荷；
    /// - 否则入队并在**持锁期间** `notify_one()`，杜绝释锁后访问 `self.cond` 的 Drop UAF 窗口。
    pub(crate) fn post(&self, frame_id: u64, value: T) {
        let mut guard = lock(&self.state);
        if guard.closed {
            drop(guard);
            drop(value);
            return;
        }
        guard.slots.push_back((frame_id, value));
        self.cond.notify_one();
    }

    /// 等待线程按帧号取件：等到 `deadline` 仍无该帧号或邮箱已关闭则返回 `None`。
    ///
    /// 其他帧号的结果：严格大于 `frame_id` 的结果留在邮箱里不动（按号取件不会误取），
    /// 严格小于 `frame_id` 的迟到残留会在同一次持锁中摘出并在**锁外**释放，防止早先超时帧的
    /// `CVPixelBuffer` 引用计数滞留且避免持锁执行 `CFRelease`。
    pub(crate) fn take(&self, frame_id: u64, deadline: Instant) -> Option<T> {
        let mut guard = lock(&self.state);
        loop {
            if let Some(pos) = guard.slots.iter().position(|(id, _)| *id == frame_id) {
                let value = guard.slots.remove(pos).map(|(_, value)| value);
                let mut stale: Vec<T> = Vec::new();
                if !guard.slots.is_empty() {
                    let mut i = 0;
                    while i < guard.slots.len() {
                        if guard.slots[i].0 < frame_id {
                            if let Some((_, old)) = guard.slots.remove(i) {
                                stale.push(old);
                            }
                        } else {
                            i += 1;
                        }
                    }
                }
                drop(guard);
                drop(stale);
                return value;
            }
            if guard.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .cond
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    /// 清空全部残留（迟到输出在锁外丢弃）。返回清掉的条数，供诊断。
    pub(crate) fn clear(&self) -> usize {
        let drained = {
            let mut guard = lock(&self.state);
            std::mem::take(&mut guard.slots)
        };
        let n = drained.len();
        drop(drained);
        n
    }

    /// 关闭邮箱并清空全部残留（Drop 屏障用）：
    /// 持锁置 `closed = true`、唤醒全部等待者、摘出残留并在**锁外**释放。
    pub(crate) fn close_and_clear(&self) -> usize {
        let drained = {
            let mut guard = lock(&self.state);
            guard.closed = true;
            let drained = std::mem::take(&mut guard.slots);
            self.cond.notify_all();
            drained
        };
        let n = drained.len();
        drop(drained);
        n
    }
}

#[cfg(test)]
#[path = "mailbox_tests.rs"]
mod tests;
