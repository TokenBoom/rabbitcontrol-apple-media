//! 移动端 FFI 边界 panic 防护辅助函数：杜绝任何 Rust unwind 跨越 `extern "C"` 边界触发进程中止。

use std::any::Any;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};

use rc_client_core::ui_error::codes;

use crate::ui_error::FfiError;

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// 保护返回 JSON C 字符串的 `extern "C"` 入口：捕获任何 panic 并转换为标准 iOS `ui_error` 错误信封。
pub(crate) fn catch_unwind_json(f: impl FnOnce() -> *mut c_char) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(ptr) => ptr,
        Err(payload) => {
            let msg = panic_payload_message(payload);
            catch_unwind(AssertUnwindSafe(|| {
                FfiError::resolved(codes::COMMON_UNKNOWN, format!("FFI internal panic: {msg}"))
                    .into_c_string()
            }))
            .unwrap_or(std::ptr::null_mut())
        }
    }
}

/// 保护返回 `i32` 状态码的 `extern "C"` 入口：捕获任何 panic 并返回 `0`。
pub(crate) fn catch_unwind_i32(f: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(0)
}

/// 保护无返回值 `extern "C"` 入口：吞掉任何 panic，杜绝跨 ABI 展开。
pub(crate) fn catch_unwind_void(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}
