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

    #[cfg(test)]
    mod tests {
        use super::*;
        use objc2_core_foundation::{
            kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks,
        };

        enum TestVal {
            Num(i32),
            Bool(bool),
            Str(&'static str),
        }

        fn make_dict(entries: &[(&'static str, TestVal)]) -> CFRetained<CFDictionary> {
            let mut key_holders: Vec<CFRetained<CFString>> = Vec::with_capacity(entries.len());
            let mut num_holders: Vec<CFRetained<CFNumber>> = Vec::new();
            let mut str_holders: Vec<CFRetained<CFString>> = Vec::new();
            let mut raw_keys: Vec<*const c_void> = Vec::with_capacity(entries.len());
            let mut raw_vals: Vec<*const c_void> = Vec::with_capacity(entries.len());

            for (k, v) in entries {
                let cf_k = CFString::from_static_str(k);
                raw_keys.push(CFRetained::as_ptr(&cf_k).as_ptr().cast_const().cast());
                key_holders.push(cf_k);

                let val_ptr: *const c_void = match v {
                    TestVal::Num(n) => {
                        let cf_n = CFNumber::new_i32(*n);
                        let p = CFRetained::as_ptr(&cf_n).as_ptr().cast_const().cast();
                        num_holders.push(cf_n);
                        p
                    }
                    TestVal::Bool(b) => CFBoolean::new(*b) as *const CFBoolean as *const c_void,
                    TestVal::Str(s) => {
                        let cf_s = CFString::from_static_str(s);
                        let p = CFRetained::as_ptr(&cf_s).as_ptr().cast_const().cast();
                        str_holders.push(cf_s);
                        p
                    }
                };
                raw_vals.push(val_ptr);
            }

            // SAFETY: `raw_keys` 与 `raw_vals` 等长，均指向当前栈帧存活的 CF 对象；
            // 使用标准 CFType 回调由 CFDictionary 自动 retain/release。
            unsafe {
                CFDictionary::new(
                    None,
                    raw_keys.as_ptr() as *mut *const c_void,
                    raw_vals.as_ptr() as *mut *const c_void,
                    entries.len() as isize,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                )
            }
            .expect("CFDictionary::new should succeed")
        }

        #[test]
        fn empty_proxy_dict_returns_none() {
            let dict = make_dict(&[]);
            assert_eq!(parse_proxy_settings_dict(&dict), None);
        }

        #[test]
        fn socks5_takes_priority_over_http_and_https() {
            let dict = make_dict(&[
                ("HTTPEnable", TestVal::Num(1)),
                ("HTTPProxy", TestVal::Str("127.0.0.1")),
                ("HTTPPort", TestVal::Num(7890)),
                ("HTTPSEnable", TestVal::Num(1)),
                ("HTTPSProxy", TestVal::Str("127.0.0.1")),
                ("HTTPSPort", TestVal::Num(8443)),
                ("SOCKSEnable", TestVal::Num(1)),
                ("SOCKSProxy", TestVal::Str("127.0.0.1")),
                ("SOCKSPort", TestVal::Num(7891)),
            ]);
            assert_eq!(
                parse_proxy_settings_dict(&dict),
                Some(ProxyConfig {
                    mode: ProxyMode::Manual,
                    protocol: Some(ProxyProtocol::Socks5),
                    host: "127.0.0.1".to_string(),
                    port: 7891,
                    username: None,
                    password: None,
                })
            );
        }

        #[test]
        fn disabled_socks_falls_back_to_https_then_http() {
            let dict_https = make_dict(&[
                ("SOCKSEnable", TestVal::Num(0)),
                ("SOCKSProxy", TestVal::Str("127.0.0.1")),
                ("SOCKSPort", TestVal::Num(1080)),
                ("HTTPSEnable", TestVal::Num(1)),
                ("HTTPSProxy", TestVal::Str("proxy.corp.internal")),
                ("HTTPSPort", TestVal::Num(8443)),
                ("HTTPEnable", TestVal::Num(1)),
                ("HTTPProxy", TestVal::Str("proxy.corp.internal")),
                ("HTTPPort", TestVal::Num(8080)),
            ]);
            assert_eq!(
                parse_proxy_settings_dict(&dict_https),
                Some(ProxyConfig {
                    mode: ProxyMode::Manual,
                    protocol: Some(ProxyProtocol::Http),
                    host: "proxy.corp.internal".to_string(),
                    port: 8443,
                    username: None,
                    password: None,
                })
            );

            let dict_http_bool = make_dict(&[
                ("HTTPEnable", TestVal::Bool(true)),
                ("HTTPProxy", TestVal::Str("10.0.0.2")),
                ("HTTPPort", TestVal::Num(3128)),
            ]);
            assert_eq!(
                parse_proxy_settings_dict(&dict_http_bool),
                Some(ProxyConfig {
                    mode: ProxyMode::Manual,
                    protocol: Some(ProxyProtocol::Http),
                    host: "10.0.0.2".to_string(),
                    port: 3128,
                    username: None,
                    password: None,
                })
            );
        }

        #[test]
        fn invalid_port_or_host_skips_to_next_valid_candidate() {
            let dict = make_dict(&[
                ("SOCKSEnable", TestVal::Num(1)),
                ("SOCKSProxy", TestVal::Str("127.0.0.1")),
                ("SOCKSPort", TestVal::Num(0)),
                ("HTTPSEnable", TestVal::Num(1)),
                ("HTTPSProxy", TestVal::Str("invalid host with space")),
                ("HTTPSPort", TestVal::Num(8443)),
                ("HTTPEnable", TestVal::Num(1)),
                ("HTTPProxy", TestVal::Str("::1")),
                ("HTTPPort", TestVal::Num(8080)),
            ]);
            assert_eq!(
                parse_proxy_settings_dict(&dict),
                Some(ProxyConfig {
                    mode: ProxyMode::Manual,
                    protocol: Some(ProxyProtocol::Http),
                    host: "::1".to_string(),
                    port: 8080,
                    username: None,
                    password: None,
                })
            );

            let out_of_range = make_dict(&[
                ("HTTPEnable", TestVal::Num(1)),
                ("HTTPProxy", TestVal::Str("127.0.0.1")),
                ("HTTPPort", TestVal::Num(70_000)),
            ]);
            assert_eq!(parse_proxy_settings_dict(&out_of_range), None);
        }

        #[test]
        fn resolve_system_proxy_returns_valid_optional_config() {
            if let Some(cfg) = resolve_system_proxy() {
                assert!(cfg.validate().is_ok());
                assert_eq!(cfg.mode, ProxyMode::Manual);
                assert!(cfg.port > 0);
                assert!(!cfg.host.is_empty());
            }
        }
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
