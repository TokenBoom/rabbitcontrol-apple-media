//! Apple（macOS / iOS）系统级网络代理探测（基于 `CFNetworkCopySystemProxySettings`）。
//!
//! - 遵循 CoreFoundation Copy Rule：非空 `CFDictionaryRef` 立即交由 `CFRetained` 接管，
//!   任何返回路径均保证零内存泄漏；
//! - 使用静态 `CFString` 键名（`"SOCKSEnable"` / `"HTTPSEnable"` / `"HTTPEnable"` 等），
//!   同时兼容 macOS 与 iOS（避免强链接在 iOS 上标记为 `NA` 的 `kCFNetworkProxiesHTTPSEnable` /
//!   `kCFNetworkProxiesSOCKSEnable` 符号）；
//! - 按 `SOCKS5 > HTTPS > HTTP` 优先级解析，并经 `ProxyConfig::validate()` 校验后返回。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use rc_client_core::proxy::ProxyConfig;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};

    #[link(name = "CFNetwork", kind = "framework")]
    extern "C" {
        fn CFNetworkCopySystemProxySettings() -> *const CFDictionary;
    }

    fn dict_value<'a>(dict: &'a CFDictionary, key_name: &'static str) -> Option<&'a CFType> {
        let key = CFString::from_static_str(key_name);
        let key_ptr: *const c_void = CFRetained::as_ptr(&key).as_ptr().cast();
        // SAFETY: `dict` 为有效 `CFDictionary` 引用，`key_ptr` 为本栈帧存活的 `CFString` 键；
        // 返回值借用生命期不超过 `dict`。
        let raw_val = unsafe { dict.value(key_ptr) };
        let val_ptr = NonNull::new(raw_val.cast_mut())?;
        // SAFETY: 非空字典值是合法 CoreFoundation 对象，且生命周期受 `dict` 保护。
        Some(unsafe { val_ptr.cast::<CFType>().as_ref() })
    }

    fn dict_bool_flag(dict: &CFDictionary, key_name: &'static str) -> bool {
        let Some(cf_val) = dict_value(dict, key_name) else {
            return false;
        };
        if let Some(b) = cf_val.downcast_ref::<CFBoolean>() {
            return b.as_bool();
        }
        if let Some(n) = cf_val.downcast_ref::<CFNumber>() {
            return n
                .as_i64()
                .map(|v| v != 0)
                .or_else(|| n.as_f64().map(|v| v != 0.0))
                .unwrap_or(false);
        }
        false
    }

    fn dict_string(dict: &CFDictionary, key_name: &'static str) -> Option<String> {
        let cf_val = dict_value(dict, key_name)?;
        let s = cf_val.downcast_ref::<CFString>()?;
        let trimmed = s.to_string().trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    fn dict_port(dict: &CFDictionary, key_name: &'static str) -> Option<u16> {
        let cf_val = dict_value(dict, key_name)?;
        if let Some(n) = cf_val.downcast_ref::<CFNumber>() {
            return n
                .as_i64()
                .and_then(|v| u16::try_from(v).ok())
                .filter(|&p| p > 0);
        }
        if let Some(s) = cf_val.downcast_ref::<CFString>() {
            return s.to_string().trim().parse::<u16>().ok().filter(|&p| p > 0);
        }
        None
    }

    pub(crate) fn parse_proxy_settings_dict(dict: &CFDictionary) -> Option<ProxyConfig> {
        const CANDIDATES: [(&str, &str, &str, ProxyProtocol); 3] = [
            (
                "SOCKSEnable",
                "SOCKSProxy",
                "SOCKSPort",
                ProxyProtocol::Socks5,
            ),
            (
                "HTTPSEnable",
                "HTTPSProxy",
                "HTTPSPort",
                ProxyProtocol::Http,
            ),
            ("HTTPEnable", "HTTPProxy", "HTTPPort", ProxyProtocol::Http),
        ];

        for (enable_key, host_key, port_key, protocol) in CANDIDATES {
            if !dict_bool_flag(dict, enable_key) {
                continue;
            }
            let Some(host) = dict_string(dict, host_key) else {
                continue;
            };
            let Some(port) = dict_port(dict, port_key) else {
                continue;
            };
            let cfg = ProxyConfig {
                mode: ProxyMode::Manual,
                protocol: Some(protocol),
                host,
                port,
                username: None,
                password: None,
            };
            if cfg.validate().is_ok() {
                return Some(cfg);
            }
        }
        None
    }

    pub(crate) fn resolve_system_proxy() -> Option<ProxyConfig> {
        // SAFETY: `CFNetworkCopySystemProxySettings` 无参数且线程安全，遵循 CoreFoundation Copy Rule：
        // 非空返回值为 +1 引用计数，下方立即交由 `CFRetained::from_raw` 托管并在作用域退出时释放。
        let raw_dict = unsafe { CFNetworkCopySystemProxySettings() };
        let dict_ptr = NonNull::new(raw_dict.cast_mut())?;
        // SAFETY: `dict_ptr` 非空且为刚获取的 +1 `CFDictionary` 所有权引用。
        let dict: CFRetained<CFDictionary> = unsafe { CFRetained::from_raw(dict_ptr) };
        parse_proxy_settings_dict(&dict)
    }
}

pub(crate) fn resolve_system_proxy() -> Option<ProxyConfig> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        apple::resolve_system_proxy()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        None
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "ios")))]
#[path = "proxy_tests.rs"]
mod tests;
