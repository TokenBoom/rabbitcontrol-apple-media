//! Apple 平台（macOS / iOS）硬件与系统版本指纹采集，用于 `HardwareCapsCache` 失效判定。
//!
//! Apple GPU 与 VideoToolbox 编解码驱动严格随硬件机型与 OS Build 版本升级：
//! - `gpu_id`：`<hw.model|hw.machine>-<arch>[-sim]`；
//! - `driver_version`：`<kern.osversion>-<kern.osrelease>`（并实时附加 `RC_FORCE_HEVC` /
//!   `RC_DISABLE_HEVC` / `RC_DISABLE_AV1` 覆盖标记，确保切换环境变量或系统升级后自动失效旧缓存）；
//! - 静态机型与 OS 版本通过 `OnceLock` 缓存一次，零锁竞争、零子进程派生、微秒级开销。

use std::ffi::CStr;
use std::sync::OnceLock;

/// 返回 `(gpu_id, driver_version)` 硬件探测缓存指纹。
pub fn apple_hardware_cache_fingerprint() -> (String, String) {
    static STATIC_BASE: OnceLock<(String, String)> = OnceLock::new();
    let (gpu_id, os_ver) = STATIC_BASE.get_or_init(query_static_base);

    let mut driver = os_ver.clone();
    if std::env::var_os("RC_FORCE_HEVC").is_some() {
        driver.push_str(":force-hevc");
    }
    if std::env::var_os("RC_DISABLE_HEVC").is_some() {
        driver.push_str(":no-hevc");
    }
    if std::env::var_os("RC_DISABLE_AV1").is_some() {
        driver.push_str(":no-av1");
    }
    (gpu_id.clone(), driver)
}

fn query_static_base() -> (String, String) {
    let model = query_sysctl_string(c"hw.model")
        .or_else(|| query_sysctl_string(c"hw.machine"))
        .unwrap_or_else(|| "apple-unknown".to_string());
    let sim_suffix = if cfg!(target_abi = "sim") { "-sim" } else { "" };
    let gpu_id = format!("{model}-{}{sim_suffix}", std::env::consts::ARCH);

    let os_build = query_sysctl_string(c"kern.osversion");
    let os_release = query_sysctl_string(c"kern.osrelease");
    let driver = match (os_build, os_release) {
        (Some(b), Some(r)) => format!("{b}-{r}"),
        (Some(b), None) => b,
        (None, Some(r)) => r,
        (None, None) => std::env::consts::OS.to_string(),
    };
    (gpu_id, driver)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn query_sysctl_string(name: &CStr) -> Option<String> {
    let name_ptr = name.as_ptr();
    let mut len: libc::size_t = 0;
    // SAFETY: `name` 为编译期保证 NUL 终止且无内嵌 NUL 的 `CStr`；首次调用传空指针仅查询所需长度。
    let rc1 = unsafe {
        libc::sysctlbyname(
            name_ptr,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc1 != 0 || len == 0 || len > 256 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` 长度严格等于 `len`，由 `sysctlbyname` 写入并在长度上限内截断。
    let rc2 = unsafe {
        libc::sysctlbyname(
            name_ptr,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc2 != 0 || len == 0 {
        return None;
    }
    let actual_len = len.min(buf.len());
    let slice = &buf[..actual_len];
    let nul_pos = slice.iter().position(|&b| b == 0).unwrap_or(actual_len);
    let s = std::str::from_utf8(&slice[..nul_pos]).ok()?.trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
fn query_sysctl_string(_name: &CStr) -> Option<String> {
    None
}
