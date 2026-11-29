//! 零拷贝 `CMBlockBuffer`（`CMBlockBufferCustomBlockSource` + 缓冲池回收）与
//! 运行期 `dlsym` 解码器输出池与动态分辨率属性设置（Step 2 / Stage 3B）。

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2_core_foundation::{CFBoolean, CFNumber, CFRetained, CFString};
use objc2_core_media::{CMBlockBuffer, CMBlockBufferCustomBlockSource};

use super::{raw, OSStatus};

/// 回收池最大保留的 `Vec<u8>` 数量（覆盖 2-deep 在途 + 暂存富余，防止无限堆积）。
const MAX_POOLED_BUFFERS: usize = 4;
/// 超过 4 MiB 的极端异常帧缓冲不入池，避免长驻高内存占用。
const MAX_POOLED_CAPACITY: usize = 4 * 1024 * 1024;
/// Darwin `RTLD_DEFAULT`（`<dlfcn.h>`）。
const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;

// SAFETY: `dlsym` 为 libSystem 标准 C 运行时符号，macOS 13+ / iOS 16+ 均可用。
extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// 可复用的 AVCC/HVCC/AV1 sample 内存池（交由 `CMBlockBufferCustomBlockSource::FreeBlock` 自动回收）。
pub(crate) type AvccBufferPool = Arc<Mutex<Vec<Vec<u8>>>>;

/// 创建一条空的 [`AvccBufferPool`]。
pub(crate) fn new_buffer_pool() -> AvccBufferPool {
    Arc::new(Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)))
}

/// 从回收池借出一块可复用 `Vec<u8>`（池空时分配新向量）。
pub(crate) fn take_scratch_buffer(pool: &AvccBufferPool) -> Vec<u8> {
    let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
    g.pop().unwrap_or_default()
}

/// 将 `Vec<u8>` 清空后归还回收池（超出容量上限或池满则直接丢弃释放）。
pub(crate) fn return_scratch_buffer(pool: &AvccBufferPool, mut buf: Vec<u8>) {
    buf.clear();
    if buf.capacity() == 0 || buf.capacity() > MAX_POOLED_CAPACITY {
        return;
    }
    let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() < MAX_POOLED_BUFFERS {
        g.push(buf);
    }
}

struct OwnedBlock {
    buf: Vec<u8>,
    pool: AvccBufferPool,
    freed: Arc<AtomicBool>,
}

/// CoreMedia `FreeBlock` 回调：在最后一个 `CMBlockBuffer` / `CMSampleBuffer` 引用释放时归还 `Vec<u8>`。
///
/// # Safety
/// `refcon` 必须是由 `Box::into_raw(Box::new(OwnedBlock { .. }))` 创建的唯一指针，且 CoreMedia 仅调用一次。
unsafe extern "C-unwind" fn free_vec_block(
    refcon: *mut c_void,
    _doomed_memory_block: NonNull<c_void>,
    _size_in_bytes: usize,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` 由 `create_block_buffer_owned` 通过 `Box::into_raw` 构造，且 CoreMedia 对成功创建的块仅调用一次 FreeBlock。
    let boxed = unsafe { Box::from_raw(refcon.cast::<OwnedBlock>()) };
    boxed.freed.store(true, Ordering::Release);
    return_scratch_buffer(&boxed.pool, boxed.buf);
}

/// 用自有 `Vec<u8>` 零拷贝构造 `CMBlockBuffer`，释放时自动回收到 `pool`。
///
/// 当 `buf` 为空时直接回收并返回 `Err(-12700)`，不触发空指针或零长段 UB。
pub(crate) fn create_block_buffer_owned(
    buf: Vec<u8>,
    pool: &AvccBufferPool,
) -> Result<CFRetained<CMBlockBuffer>, OSStatus> {
    let len = buf.len();
    if len == 0 {
        return_scratch_buffer(pool, buf);
        return Err(-12700);
    }
    let freed = Arc::new(AtomicBool::new(false));
    let refcon = Box::into_raw(Box::new(OwnedBlock {
        buf,
        pool: Arc::clone(pool),
        freed: Arc::clone(&freed),
    }));
    // SAFETY: `refcon` 刚通过 `Box::into_raw` 创建且未转交任何其他可变借用；在移入堆盒后取缓冲指针，
    // 遵循 Stacked Borrows provenance。
    let ptr = unsafe { (*refcon).buf.as_mut_ptr().cast::<c_void>() };
    let custom = CMBlockBufferCustomBlockSource {
        version: 0,
        AllocateBlock: None,
        FreeBlock: Some(free_vec_block),
        refCon: refcon.cast::<c_void>(),
    };

    let mut block_out: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: `ptr` 指向堆分配且在 `refcon` 被 `free_vec_block` 回收前保持稳定与独占有效；
    // `block_allocator` 传 `None` 以便由 `custom` 控制销毁，`custom` 与 `block_out` 在本调用栈帧有效。
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            ptr,
            len,
            None,
            &custom,
            0,
            len,
            0,
            NonNull::from(&mut block_out),
        )
    };
    if status != 0 || block_out.is_null() {
        // 仅当 CoreMedia 未调用 `free_vec_block` 时由调用方回收，彻底杜绝失败路径双重释放。
        if !freed.load(Ordering::Acquire) {
            // SAFETY: `freed` 为 false 证明 `free_vec_block` 未取得 `refcon` 所有权，此处安全回收。
            let boxed = unsafe { Box::from_raw(refcon) };
            return_scratch_buffer(&boxed.pool, boxed.buf);
        }
        return Err(if status != 0 { status } else { -12700 });
    }
    // SAFETY: `status == 0` 且 `block_out` 非空，为 +1 拥有型引用。
    Ok(unsafe { CFRetained::from_raw(NonNull::new_unchecked(block_out)) })
}

/// 通过 `dlsym(RTLD_DEFAULT, ...)` 运行期解析可选 `CFStringRef` 符号。
///
/// # Safety
/// `symbol` 必须是以 `\0` 结尾的 VideoToolbox 只读 `const CFStringRef` 导出符号名。
unsafe fn lookup_optional_vt_cfstring(symbol: &'static CStr) -> Option<*const CFString> {
    // SAFETY: `symbol` 以 `\0` 结尾；VideoToolbox 已通过 `#[link]` 加载。
    unsafe {
        let sym_addr = dlsym(RTLD_DEFAULT, symbol.as_ptr().cast::<c_char>());
        if sym_addr.is_null() {
            return None;
        }
        let cf_ptr = std::ptr::read_unaligned(sym_addr.cast::<*const CFString>());
        if cf_ptr.is_null() {
            None
        } else {
            Some(cf_ptr)
        }
    }
}

fn optional_vt_key(
    cache: &'static OnceLock<Option<usize>>,
    symbol: &'static CStr,
) -> Option<*const CFString> {
    let cached = cache.get_or_init(|| {
        // SAFETY: `symbol` 来自本文件静态常量表，指向只读 `const CFStringRef`。
        unsafe { lookup_optional_vt_cfstring(symbol) }.map(|p| p as usize)
    });
    cached.map(|addr| addr as *const CFString)
}

/// `kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount`（Optional）。
pub(crate) fn optional_output_pool_min_buffers_key() -> Option<*const CFString> {
    static KEY: OnceLock<Option<usize>> = OnceLock::new();
    const SYM: &CStr = match CStr::from_bytes_with_nul(
        b"kVTDecompressionPropertyKey_OutputPoolRequestedMinimumBufferCount\0",
    ) {
        Ok(s) => s,
        Err(_) => panic!("valid CStr"),
    };
    optional_vt_key(&KEY, SYM)
}

/// `kVTDecompressionPropertyKey_AllowBitstreamToChangeFrameDimensions`（Optional）。
pub(crate) fn optional_allow_dim_change_key() -> Option<*const CFString> {
    static KEY: OnceLock<Option<usize>> = OnceLock::new();
    const SYM: &CStr = match CStr::from_bytes_with_nul(
        b"kVTDecompressionPropertyKey_AllowBitstreamToChangeFrameDimensions\0",
    ) {
        Ok(s) => s,
        Err(_) => panic!("valid CStr"),
    };
    optional_vt_key(&KEY, SYM)
}

/// best-effort 写入稳定输出池与动态分辨率适应解码会话属性，缺失符号或不支持时静默跳过。
/// 注意：严禁在此同时写入 `MaximizePowerEfficiency`（Apple 文档明确与 `RealTime = true` 互斥并属于 UB）。
pub(super) fn apply_best_effort_decoder_properties(session: *mut c_void) {
    if session.is_null() {
        return;
    }
    if let Some(key) = optional_output_pool_min_buffers_key() {
        let min_bufs = CFNumber::new_i32(4);
        // SAFETY: `session` 为合法会话；`min_bufs` 在本调用期间保持存活，VTSessionSetProperty 同步读取。
        let _ = unsafe {
            raw::VTSessionSetProperty(
                session,
                key,
                CFRetained::as_ptr(&min_bufs).as_ptr().cast::<c_void>(),
            )
        };
    }
    if let Some(key) = optional_allow_dim_change_key() {
        let val = CFBoolean::new(true);
        // SAFETY: `session` 为合法会话；`key` 与 `val` 均有效。
        let _ = unsafe {
            raw::VTSessionSetProperty(session, key, val as *const CFBoolean as *const c_void)
        };
    }
}
