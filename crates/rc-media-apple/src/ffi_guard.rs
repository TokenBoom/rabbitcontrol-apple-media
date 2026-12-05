//! FFI 边界 panic 防护辅助函数：杜绝任何 Rust unwind 跨越 `extern "C"` 边界触发进程中止。

use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[inline]
pub(crate) fn catch_unwind_i32(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(0)
}

#[inline]
pub(crate) fn catch_unwind_bool(f: impl FnOnce() -> bool) -> bool {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(false)
}

#[inline]
pub(crate) fn catch_unwind_c_str(f: impl FnOnce() -> *mut c_char) -> *mut c_char {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(std::ptr::null_mut())
}

#[inline]
pub(crate) fn catch_unwind_void(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}
