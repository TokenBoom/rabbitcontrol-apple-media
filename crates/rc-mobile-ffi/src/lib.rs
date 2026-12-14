//! RabbitControl 移动端 FFI 边界。
//!
//! 设计约定:
//! - 全部函数为 C ABI;结构化数据以 JSON 字符串跨边界交换,移动端用原生 JSON 解码。
//! - 返回的 `*mut c_char` 由 Rust 侧分配,调用方必须经 [`rc_string_free`] 释放。
//! - 句柄类对象(局域网发现等)由 Rust 侧持有单例,移动端只调用过程式 API;
//!   后续会话/渲染等需要对象语义的接口再引入不透明指针句柄。
//!
//! 本 crate 是全 workspace 唯一允许 `unsafe` 的 crate,unsafe 严格限制在 FFI 边界层。

use std::ffi::{CStr, CString};
use std::net::SocketAddr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use rc_client_core::lan_discovery::{ExternalLanPeer, LanDiscoveryConfig, LanDiscoveryHandle};
use serde::Deserialize;

pub mod auth;
pub(crate) mod ffi_guard;
pub mod runtime;
pub mod session;
#[cfg(test)]
pub(crate) mod test_mtls;
pub mod tools;
pub mod ui_error;

use crate::ffi_guard::{catch_unwind_i32, catch_unwind_json, catch_unwind_void};

pub use runtime::{
    rc_proxy_set_config_json, rc_signal_request_wol, rc_signal_wol_capable_snapshot_json,
};
pub use session::{rc_session_codec_choice_snapshot_json, rc_session_tool_permissions_json};
pub use ui_error::rc_ui_error_resolve;

/// 保护进程级调试日志目录显式标记与 `core` 覆盖值的叶子锁（严禁嵌套持有 `RUNTIME` 或 `signal` 锁）。
static DEBUG_LOG_DIR_EXPLICIT: Mutex<bool> = Mutex::new(false);

pub(crate) fn resolve_runtime_debug_log_dir(
    logs_dir: Option<&str>,
    data_dir: &Path,
    explicit_already_set: bool,
    has_env_config_dir: bool,
) -> Option<(PathBuf, bool)> {
    if let Some(trimmed) = logs_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return Some((PathBuf::from(trimmed), true));
    }
    if explicit_already_set || has_env_config_dir || data_dir.as_os_str().is_empty() {
        return None;
    }
    Some((data_dir.join("logs"), false))
}

pub(crate) fn set_explicit_debug_log_dir(dir: Option<PathBuf>) {
    let mut explicit = DEBUG_LOG_DIR_EXPLICIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let is_set = dir.is_some();
    rc_client_core::debug_log::set_debug_log_dir_override(dir);
    *explicit = is_set;
}

pub(crate) fn apply_runtime_debug_log_dir(logs_dir: Option<&str>, data_dir: &Path) {
    let has_env_config_dir = std::env::var_os(rc_client_core::config_paths::ENV_CONFIG_DIR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    let mut explicit = DEBUG_LOG_DIR_EXPLICIT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((dir, next_explicit)) =
        resolve_runtime_debug_log_dir(logs_dir, data_dir, *explicit, has_env_config_dir)
    {
        rc_client_core::debug_log::set_debug_log_dir_override(Some(dir));
        *explicit = next_explicit;
    }
}

/// Toggle native session logging for the current process.
#[no_mangle]
pub extern "C" fn rc_debug_log_set_enabled(enabled: bool) {
    catch_unwind_void(|| {
        rc_client_core::debug_log::set_debug_log_enabled(enabled);
    });
}

/// 线程安全地覆盖进程级调试日志目录（可早于 `rc_debug_log_set_enabled` 与 `rc_runtime_init` 调用）。
///
/// - 传入 `NULL` 或空白字符串：清除进程级目录覆盖，回落默认 `config_paths::logs_dir()`，返回 `1`；
/// - 传入合法非空 UTF-8 路径：覆盖调试日志目录并标记为宿主显式配置，返回 `1`；
/// - 传入非法 UTF-8：不修改现有状态，返回 `0`。
///
/// # Safety
/// `dir` 必须为空指针或指向有效 NUL 结尾 C 字符串。
#[no_mangle]
pub unsafe extern "C" fn rc_debug_log_set_dir(dir: *const c_char) -> i32 {
    catch_unwind_i32(|| {
        if dir.is_null() {
            set_explicit_debug_log_dir(None);
            return 1;
        }
        // SAFETY: 调用方保证 `dir` 非空时指向有效 NUL 结尾 C 字符串。
        let Ok(raw) = unsafe { CStr::from_ptr(dir) }.to_str() else {
            return 0;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            set_explicit_debug_log_dir(None);
        } else {
            set_explicit_debug_log_dir(Some(PathBuf::from(trimmed)));
        }
        1
    })
}

/// 返回核心库版本字符串(调用方负责用 `rc_string_free` 释放)。
#[no_mangle]
pub extern "C" fn rc_core_version() -> *mut c_char {
    catch_unwind_json(|| to_c_string(rc_client_core::version::core_version().to_string()))
}

/// 返回核心库完整构建与协议版本元数据 JSON 字符串(调用方负责用 `rc_string_free` 释放)。
///
/// 字段与 `rc_client_core::version::CoreBuildInfo` 一致(camelCase):
/// `coreVersion` / `gitCommit` / `buildTimestamp` / `sessionProtocolVersion` /
/// `punchVersion` / `beaconVersion` / `abiVersion`。
#[no_mangle]
pub extern "C" fn rc_core_build_info_json() -> *mut c_char {
    catch_unwind_json(|| {
        let info = rc_client_core::version::core_build_info();
        to_c_string(serde_json::to_string(&info).unwrap_or_else(|_| "{}".to_string()))
    })
}

/// 释放 Rust 侧分配的字符串。传入空指针安全无操作。
///
/// # Safety
/// `ptr` 必须为本 crate 函数返回的字符串指针,且只能释放一次。
#[no_mangle]
pub unsafe extern "C" fn rc_string_free(ptr: *mut c_char) {
    catch_unwind_void(|| {
        if ptr.is_null() {
            return;
        }
        unsafe {
            drop(CString::from_raw(ptr));
        }
    });
}

fn to_c_string(s: String) -> *mut c_char {
    match CString::new(s) {
        Ok(cs) => cs.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

fn read_c_str<'a>(ptr: *const c_char) -> Option<&'a str> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}

// ─────────────────────────────────────────────────────────────
// 局域网发现:
// - iOS 默认采用纯被动融合模式(`LanDiscoveryConfig::passive_only()`),绝不打开原始 UDP 多播/5353
//   套接字,无需 `com.apple.developer.networking.multicast` 授权;由 Swift 侧通过系统 Bonjour API
//   (`NWBrowser` + `dnssd`)发现 `_rabbitcontrol._udp` 并经 `rc_lan_upsert_external_peer` 注入。
// - 非 iOS 目标默认保持多播 + mDNS 双栈可用。
// ─────────────────────────────────────────────────────────────

static LAN_DISCOVERY: OnceLock<Mutex<Option<LanDiscoveryHandle>>> = OnceLock::new();

fn lan_slot() -> &'static Mutex<Option<LanDiscoveryHandle>> {
    LAN_DISCOVERY.get_or_init(|| Mutex::new(None))
}

fn lock_lan() -> std::sync::MutexGuard<'static, Option<LanDiscoveryHandle>> {
    lan_slot().lock().unwrap_or_else(|e| e.into_inner())
}

fn default_lan_config_for_target() -> LanDiscoveryConfig {
    #[cfg(target_os = "ios")]
    {
        LanDiscoveryConfig::passive_only()
    }
    #[cfg(not(target_os = "ios"))]
    {
        LanDiscoveryConfig::default()
    }
}

pub(crate) fn lookup_discovered_lan_addrs(device_id: &str) -> Vec<SocketAddr> {
    let guard = lock_lan();
    guard
        .as_ref()
        .map(|h| h.lookup_lan_addrs(device_id))
        .unwrap_or_default()
}

/// 启动局域网发现实例。重复调用幂等(已启动则直接返回 1)。
///
/// - `instance_id`:本机随机实例 ID(过滤自身回环包)。
/// - `device_name`:UTF-8 设备可读名称。
///
/// 在 iOS 目标上默认以纯被动融合模式启动(不打开原始多播套接字),搭配宿主 Bonjour
/// (`NWBrowser` + `dnssd`) 外部注入接口使用。返回 1=已启动,0=参数非法。
#[no_mangle]
pub extern "C" fn rc_lan_discovery_start(instance_id: u64, device_name: *const c_char) -> i32 {
    catch_unwind_i32(|| {
        let Some(name) = read_c_str(device_name) else {
            return 0;
        };
        let mut guard = lock_lan();
        if guard.is_some() {
            return 1;
        }
        *guard = Some(LanDiscoveryHandle::spawn_with_config(
            instance_id,
            name.to_string(),
            default_lan_config_for_target(),
        ));
        1
    })
}

#[derive(Deserialize)]
struct LanStartOptionsReq {
    instance_id: u64,
    device_name: String,
    #[serde(default)]
    enable_multicast: Option<bool>,
    #[serde(default)]
    enable_mdns: Option<bool>,
    #[serde(default)]
    enable_active_probe: Option<bool>,
}

#[cfg(test)]
pub(crate) static LAN_TEST_LOCK: Mutex<()> = Mutex::new(());
#[cfg(test)]
pub(crate) static RUNTIME_TEST_LOCK: Mutex<()> = Mutex::new(());

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct ExternalLanPeerWire {
    instance_id: u64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    name: String,
    #[serde(default)]
    addr: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    addrs: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    requires_password: bool,
    #[serde(default)]
    device_id: Option<String>,
}

/// 按显式配置启动局域网发现(幂等,已启动直接返回 1)。
///
/// JSON 参数:`{"instance_id": u64, "device_name": "...", "enable_multicast"?: bool,
/// "enable_mdns"?: bool, "enable_active_probe"?: bool}`。
/// 在 `#[cfg(target_os = "ios")]` 上为 100% 遵守 Apple 无多播授权红线，固定强制使用
/// `LanDiscoveryConfig::passive_only()`（忽略 JSON 中开启多播/内置 mDNS 的请求）。返回 1=成功,0=参数非法。
#[no_mangle]
pub extern "C" fn rc_lan_discovery_start_with_options(json: *const c_char) -> i32 {
    catch_unwind_i32(|| {
        let Some(raw) = read_c_str(json) else {
            return 0;
        };
        let Ok(req) = serde_json::from_str::<LanStartOptionsReq>(raw) else {
            return 0;
        };
        let mut guard = lock_lan();
        if guard.is_some() {
            return 1;
        }
        #[cfg(target_os = "ios")]
        let cfg = {
            let _ = (
                req.enable_multicast,
                req.enable_mdns,
                req.enable_active_probe,
            );
            LanDiscoveryConfig::passive_only()
        };
        #[cfg(not(target_os = "ios"))]
        let cfg = {
            let defaults = default_lan_config_for_target();
            LanDiscoveryConfig {
                enable_legacy_multicast: req
                    .enable_multicast
                    .unwrap_or(defaults.enable_legacy_multicast),
                enable_mdns: req.enable_mdns.unwrap_or(defaults.enable_mdns),
                enable_active_probe: req
                    .enable_active_probe
                    .unwrap_or(defaults.enable_active_probe),
            }
        };
        *guard = Some(LanDiscoveryHandle::spawn_with_config(
            req.instance_id,
            req.device_name,
            cfg,
        ));
        1
    })
}

/// 停止局域网发现实例(幂等)。先摘除句柄释放全局锁再停止后台线程，杜绝持锁阻塞与潜在 AB-BA 死锁。
#[no_mangle]
pub extern "C" fn rc_lan_discovery_stop() {
    catch_unwind_void(|| {
        let handle = lock_lan().take();
        if let Some(mut handle) = handle {
            handle.stop();
        }
    });
}

/// 注入或刷新一条由宿主原生框架(如 iOS `NWBrowser` + `dnssd`)解析得到的局域网在线节点。
///
/// JSON 字段:`{"instance_id": u64, "name": "...", "addr"?: "ip:port", "addrs"?: ["ip:port", ...],
/// "requires_password"?: bool, "device_id"?: "9位设备码"}`（容忍 `"addrs": null`）。
/// 事件常驻租约不受 6s 多播心跳 TTL 淘汰;返回 1=已写入,0=未启动/参数非法/无合法地址。
#[no_mangle]
pub extern "C" fn rc_lan_upsert_external_peer(json: *const c_char) -> i32 {
    catch_unwind_i32(|| {
        let Some(raw) = read_c_str(json) else {
            return 0;
        };
        let Ok(wire) = serde_json::from_str::<ExternalLanPeerWire>(raw) else {
            return 0;
        };
        let peer = ExternalLanPeer {
            instance_id: wire.instance_id,
            name: wire.name,
            addr: wire.addr,
            addrs: wire.addrs,
            requires_password: wire.requires_password,
            device_id: wire.device_id,
        };
        let guard = lock_lan();
        let Some(handle) = guard.as_ref() else {
            return 0;
        };
        if handle.upsert_external_peer(peer) {
            1
        } else {
            0
        }
    })
}

/// 摘除一条由宿主外部注入的局域网节点(收到 Bonjour Goodbye / `NWBrowser` Remove 时调用)。
#[no_mangle]
pub extern "C" fn rc_lan_remove_external_peer(instance_id: u64) {
    catch_unwind_void(|| {
        let guard = lock_lan();
        if let Some(handle) = guard.as_ref() {
            handle.remove_external_peer(instance_id);
        }
    });
}

/// 切网后清空局域网发现缓存并刷新全部活跃通道(幂等)。
#[no_mangle]
pub extern "C" fn rc_lan_clear_and_refresh() {
    catch_unwind_void(|| {
        let guard = lock_lan();
        if let Some(handle) = guard.as_ref() {
            handle.clear_and_refresh();
        }
    });
}

/// 按 9 位设备码查询全部已发现的局域网候选直连地址,返回排序去重后的 JSON 字符串数组 `["ip:port", ...]`。
/// 调用方必须用 `rc_string_free` 释放返回字符串。
#[no_mangle]
pub extern "C" fn rc_lan_lookup_addrs_json(device_id: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let addrs: Vec<String> = read_c_str(device_id)
            .map(|did| {
                lookup_discovered_lan_addrs(did)
                    .into_iter()
                    .map(|a| a.to_string())
                    .collect()
            })
            .unwrap_or_default();
        to_c_string(serde_json::to_string(&addrs).unwrap_or_else(|_| "[]".to_string()))
    })
}

/// 获取当前在线局域网节点快照,JSON 数组字符串(字段与 `LanPeer` 一致:
/// `instance_id` / `name` / `addr` / `requires_password` / `device_id`)。
/// 未启动发现时返回空数组 `[]`。调用方负责释放字符串。
#[no_mangle]
pub extern "C" fn rc_lan_peers_json() -> *mut c_char {
    catch_unwind_json(|| {
        let peers = {
            let guard = lock_lan();
            guard.as_ref().map(|h| h.peers()).unwrap_or_default()
        };
        to_c_string(serde_json::to_string(&peers).unwrap_or_else(|_| "[]".to_string()))
    })
}

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;
