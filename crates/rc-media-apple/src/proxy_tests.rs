use std::ffi::c_void;

use objc2_core_foundation::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFBoolean, CFDictionary,
    CFNumber, CFRetained, CFString,
};
use rc_client_core::proxy::{ProxyConfig, ProxyMode, ProxyProtocol};

use super::apple::{parse_proxy_settings_dict, resolve_system_proxy};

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
