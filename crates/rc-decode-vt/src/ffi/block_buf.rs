//! 零拷贝 `CMBlockBuffer`（`CMBlockBufferCustomBlockSource` + 缓冲池回收）与
//! 运行期 `dlsym` 解码器输出池与动态分辨率属性设置（Step 2 / Stage 3B）。

#![allow(unsafe_code)]

use std::ffi::{c_char, c_void, CStr};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use objc2_core_foundation::{CFBoolean, CFNumber, CFRetained, CFString};
use objc2_core_media::{CMBlockBuffer, CMBlockBufferCustomBlockSource};

use super::{raw, OSStatus};

/// 回收池最大保留的 `Box<OwnedBlock>` 数量（覆盖 2-deep 在途 + 暂存富余，防止无限堆积）。
const MAX_POOLED_BUFFERS: usize = 4;
/// 超过 4 MiB 的极端异常帧缓冲不入池，避免长驻高内存占用。
const MAX_POOLED_CAPACITY: usize = 4 * 1024 * 1024;
/// Darwin `RTLD_DEFAULT`（`<dlfcn.h>`）。
const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;

// SAFETY: `dlsym` 为 libSystem 标准 C 运行时符号，macOS 13+ / iOS 16+ 均可用。
extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// 池化的单帧 sample 缓冲外壳：与内部 `Vec<u8>` 一同由 `FreeBlock` 自动回收，
/// 消除热路径每帧 `Box::new` 与 `Arc::new(AtomicBool)` 两次堆分配。
pub(crate) struct OwnedBlock {
    /// 可复用的 AVCC/HVCC/AV1 sample 字节缓冲。
    pub(crate) buf: Vec<u8>,
    /// 仅在移交 CoreMedia 在途期间持有 `Some(Arc)`；入池前必须 `.take()` 置为 `None`，杜绝 `Arc` 循环引用。
    pool: Option<AvccBufferPool>,
    /// 仅在 `CMBlockBuffer::create_with_memory_block` 同步调用期间指向调用方栈上 `AtomicBool`；
    /// 成功返回前即清零（`Ordering::Release`），绝不悬垂。
    sync_freed: AtomicPtr<AtomicBool>,
}

/// 可复用的 AVCC/HVCC/AV1 sample 内存池（交由 `CMBlockBufferCustomBlockSource::FreeBlock` 自动回收）。
pub(crate) type AvccBufferPool = Arc<Mutex<Vec<Box<OwnedBlock>>>>;

/// 创建一条空的 [`AvccBufferPool`]。
pub(crate) fn new_buffer_pool() -> AvccBufferPool {
    Arc::new(Mutex::new(Vec::with_capacity(MAX_POOLED_BUFFERS)))
}

/// 创建一块新的空闲 [`OwnedBlock`] 外壳（冷启动或池空时使用）。
pub(crate) fn new_scratch_block() -> Box<OwnedBlock> {
    Box::new(OwnedBlock {
        buf: Vec::new(),
        pool: None,
        sync_freed: AtomicPtr::new(std::ptr::null_mut()),
    })
}

/// 从回收池借出一块可复用 `Box<OwnedBlock>`（稳态零堆分配；池空时才新分配一次）。
pub(crate) fn take_scratch_block(pool: &AvccBufferPool) -> Box<OwnedBlock> {
    let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
    g.pop().unwrap_or_else(new_scratch_block)
}

/// 将 `Box<OwnedBlock>` 拆掉 `pool` 引用（防 `Arc` 环）、清空 `buf` 并归还 `pool`（超容或池满则锁外释放）。
fn return_block_to_pool(pool: &AvccBufferPool, mut boxed: Box<OwnedBlock>) {
    boxed.pool = None;
    boxed.buf.clear();
    boxed
        .sync_freed
        .store(std::ptr::null_mut(), Ordering::Relaxed);
    if boxed.buf.capacity() == 0 || boxed.buf.capacity() > MAX_POOLED_CAPACITY {
        return;
    }
    let overflow = {
        let mut g = pool.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() < MAX_POOLED_BUFFERS {
            g.push(boxed);
            None
        } else {
            Some(boxed)
        }
    };
    drop(overflow);
}

/// 从在途 `Box<OwnedBlock>` 中取回其所属回收池并归还（先拆 `pool` 字段断环）。
fn return_owned_block(mut boxed: Box<OwnedBlock>) {
    let Some(pool) = boxed.pool.take() else {
        return;
    };
    return_block_to_pool(&pool, boxed);
}

/// CoreMedia `FreeBlock` 回调：在最后一个 `CMBlockBuffer` / `CMSampleBuffer` 引用释放时归还 `Box<OwnedBlock>`。
///
/// # Safety
/// `refcon` 必须是由 `Box::into_raw` 创建的唯一 `*mut OwnedBlock` 指针，且 CoreMedia 仅调用一次。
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
    let flag_ptr = boxed
        .sync_freed
        .swap(std::ptr::null_mut(), Ordering::AcqRel);
    if !flag_ptr.is_null() {
        // SAFETY: 仅在 `create_block_buffer_owned` 同步失败回调期间非空，此时调用方栈上的 `AtomicBool` 存活。
        unsafe {
            (*flag_ptr).store(true, Ordering::Release);
        }
    }
    return_owned_block(boxed);
}

/// 用池化的自有 `Box<OwnedBlock>` 零拷贝、零热路径堆分配构造 `CMBlockBuffer`，释放时自动回收到 `pool`。
///
/// 当 `block.buf` 为空时直接回收并返回 `Err(-12700)`，不触发空指针或零长段 UB。
pub(crate) fn create_block_buffer_owned(
    mut block: Box<OwnedBlock>,
    pool: &AvccBufferPool,
) -> Result<CFRetained<CMBlockBuffer>, OSStatus> {
    let len = block.buf.len();
    if len == 0 {
        return_block_to_pool(pool, block);
        return Err(-12700);
    }
    let freed = AtomicBool::new(false);
    block.pool = Some(Arc::clone(pool));
    block.sync_freed.store(
        std::ptr::addr_of!(freed) as *mut AtomicBool,
        Ordering::Release,
    );
    let refcon = Box::into_raw(block);
    // SAFETY: `refcon` 刚通过 `Box::into_raw` 移入堆指针，仅取内部 `Vec` 独立堆缓冲首地址，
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
        // 仅当 CoreMedia 未同步调用 `free_vec_block` 时由调用方回收，彻底杜绝失败路径双重释放。
        if !freed.load(Ordering::Acquire) {
            // SAFETY: `freed` 为 false 证明 `free_vec_block` 未取得 `refcon` 所有权，此处安全回收。
            let boxed = unsafe { Box::from_raw(refcon) };
            return_owned_block(boxed);
        }
        return Err(if status != 0 { status } else { -12700 });
    }
    // SAFETY: `status == 0 && !block_out.is_null()`，当前函数独占 +1 `CMBlockBuffer` 引用，
    // `free_vec_block` 尚未被调用；通过 `addr_of!` 仅投影至 `AtomicPtr` 字段并置空（Release），
    // 确保 happens-before 任何后续释放回调，彻底断开对栈变量 `freed` 的指针。
    unsafe {
        (*std::ptr::addr_of!((*refcon).sync_freed)).store(std::ptr::null_mut(), Ordering::Release);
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
