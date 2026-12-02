//! Apple（macOS / iOS）网络接口发现与跨语言快照推送桥接。
//!
//! 分层设计：
//! - 面向 Rust 宿主与 Apple 原生兜底：基于 App Store 合规的 POSIX `getifaddrs` + `if_nametoindex`
//!   零子进程枚举活跃非回环网卡，精确获取 UTF-8 接口名、非零 `ifIndex` 与单播 IPv4/IPv6；
//! - 面向 iOS / macOS xcframework（Swift/C）宿主：暴露线程安全的 JSON 快照推送 C ABI
//!   [`rc_net_iface_set_snapshot_json`] 与 [`rc_net_iface_clear_snapshot`]，允许上层结合
//!   `NWPathMonitor` 独立适配并推送权威链路分类提示（零跨线程 C 回调悬垂指针风险）。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CStr;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::raw::c_char;
use std::sync::{Arc, OnceLock, RwLock};

use rc_client_core::net_iface::{InterfaceKind, RawNetworkInterface};
use serde::Deserialize;

static PUSHED_SNAPSHOT: OnceLock<RwLock<Option<Vec<RawNetworkInterface>>>> = OnceLock::new();

fn pushed_snapshot() -> &'static RwLock<Option<Vec<RawNetworkInterface>>> {
    PUSHED_SNAPSHOT.get_or_init(|| RwLock::new(None))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NetworkInterfaceDto {
    name: String,
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    ipv4s: Vec<String>,
    #[serde(default)]
    global_ipv6s: Vec<String>,
    #[serde(default)]
    kind_hint: Option<String>,
}

fn parse_kind_hint(raw: &str) -> Option<InterfaceKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "physical" => Some(InterfaceKind::Physical),
        "overlay_vpn" | "overlayvpn" | "vpn" => Some(InterfaceKind::OverlayVpn),
        "proxy_fake_tun" | "proxyfaketun" => Some(InterfaceKind::ProxyFakeTun),
        "container_bridge" | "containerbridge" | "bridge" => Some(InterfaceKind::ContainerBridge),
        _ => None,
    }
}

fn parse_v4_str(raw: &str) -> Option<Ipv4Addr> {
    let tok = raw.trim().split('/').next()?.trim();
    tok.parse::<Ipv4Addr>().ok()
}

fn parse_v6_str(raw: &str) -> Option<Ipv6Addr> {
    let no_cidr = raw.trim().split('/').next()?.trim();
    let no_zone = no_cidr.split('%').next()?.trim();
    let unbracketed = no_zone.trim_start_matches('[').trim_end_matches(']');
    unbracketed.parse::<Ipv6Addr>().ok()
}

/// 将宿主侧推送的 JSON 网卡数组解析为 [`RawNetworkInterface`] 列表。
///
/// 字段（camelCase）：`name`、`index?`、`ipv4s?`、`globalIpv6s?`、`kindHint?`
/// （`"physical"` / `"overlay_vpn"` / `"proxy_fake_tun"` / `"container_bridge"`）。
pub fn parse_network_interfaces_json(json: &str) -> Result<Vec<RawNetworkInterface>, String> {
    let items: Vec<NetworkInterfaceDto> =
        serde_json::from_str(json).map_err(|e| format!("invalid network interfaces json: {e}"))?;
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let name = item.name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let ipv4s: Vec<Ipv4Addr> = item.ipv4s.iter().filter_map(|s| parse_v4_str(s)).collect();
        let global_ipv6s: Vec<Ipv6Addr> = item
            .global_ipv6s
            .iter()
            .filter_map(|s| parse_v6_str(s))
            .collect();
        let kind_hint = item.kind_hint.as_deref().and_then(parse_kind_hint);
        out.push(RawNetworkInterface {
            name,
            index: item.index.filter(|&n| n != 0),
            ipv4s,
            global_ipv6s,
            kind_hint,
        });
    }
    Ok(out)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_os {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::ptr;

    use rc_client_core::net_iface::RawNetworkInterface;

    struct IfAddrsGuard(*mut libc::ifaddrs);

    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由成功的 `libc::getifaddrs` 返回且仅在此处释放一次。
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    pub(super) fn discover_apple_os_interfaces() -> Vec<RawNetworkInterface> {
        let mut head: *mut libc::ifaddrs = ptr::null_mut();
        // SAFETY: 传入有效可写栈指针 `head`，返回值 0 时由 `IfAddrsGuard` 保证释放。
        let rc = unsafe { libc::getifaddrs(&mut head) };
        if rc != 0 || head.is_null() {
            return Vec::new();
        }
        let _guard = IfAddrsGuard(head);

        let mut out: Vec<RawNetworkInterface> = Vec::new();
        let mut idx_by_name: HashMap<String, usize> = HashMap::new();
        let mut cur = head;

        while !cur.is_null() {
            // SAFETY: `cur` 指向 `getifaddrs` 链表中的有效节点，生命周期覆盖本次循环。
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;

            let flags = ifa.ifa_flags as i32;
            if (flags & libc::IFF_UP) == 0 || (flags & libc::IFF_LOOPBACK) != 0 {
                continue;
            }
            if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
                continue;
            }
            // SAFETY: `ifa_name` 为内核返回的以 NUL 结尾的接口名 C 字符串。
            let Ok(name_str) = unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() else {
                continue;
            };
            let name = name_str.trim();
            if name.is_empty() {
                continue;
            }

            // SAFETY: `ifa_addr` 非空，先按 `sockaddr` 读取地址族，再按具体族强转。
            let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
            let mut v4_opt: Option<Ipv4Addr> = None;
            let mut v6_opt: Option<Ipv6Addr> = None;

            if family == libc::AF_INET {
                // SAFETY: `sa_family == AF_INET`，`ifa_addr` 对齐且指向 `libc::sockaddr_in`。
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                v4_opt = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            } else if family == libc::AF_INET6 {
                // SAFETY: `sa_family == AF_INET6`，`ifa_addr` 对齐且指向 `libc::sockaddr_in6`。
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                v6_opt = Some(Ipv6Addr::from(sin6.sin6_addr.s6_addr));
            } else {
                continue;
            }

            // SAFETY: `ifa_name` 为有效 NUL 结尾 C 字符串，`if_nametoindex` 失败返回 0。
            let if_index = match unsafe { libc::if_nametoindex(ifa.ifa_name) } {
                0 => None,
                n => Some(n),
            };

            let pos = if let Some(&existing) = idx_by_name.get(name) {
                existing
            } else {
                let p = out.len();
                out.push(RawNetworkInterface {
                    name: name.to_string(),
                    index: if_index,
                    ipv4s: Vec::new(),
                    global_ipv6s: Vec::new(),
                    kind_hint: None,
                });
                idx_by_name.insert(name.to_string(), p);
                p
            };

            let entry = &mut out[pos];
            if entry.index.is_none() {
                entry.index = if_index;
            }
            if let Some(v4) = v4_opt {
                if !entry.ipv4s.contains(&v4) {
                    entry.ipv4s.push(v4);
                }
            }
            if let Some(v6) = v6_opt {
                if !entry.global_ipv6s.contains(&v6) {
                    entry.global_ipv6s.push(v6);
                }
            }
        }

        out
    }
}

/// 通过 Apple 原生 POSIX `getifaddrs` + `if_nametoindex` 实时枚举本机活跃非回环网卡（零子进程）。
pub fn discover_apple_os_interfaces() -> Vec<RawNetworkInterface> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        apple_os::discover_apple_os_interfaces()
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        Vec::new()
    }
}

/// 设置由宿主端（如 iOS `NWPathMonitor` 或 macOS 宿主）推送的网卡快照，优先于 `getifaddrs` 兜底生效。
pub fn set_network_interfaces_snapshot(interfaces: Vec<RawNetworkInterface>) {
    let _ = register_apple_interface_discoverer();
    let mut guard = pushed_snapshot().write().unwrap_or_else(|e| e.into_inner());
    *guard = Some(interfaces);
}

/// 清除宿主端推送的网卡快照，恢复使用 Apple 原生 `getifaddrs` 实时枚举。
pub fn clear_network_interfaces_snapshot() {
    let mut guard = pushed_snapshot().write().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

/// 幂等向 `rc-client-core` 注册 Apple 网卡发现器（优先读取宿主推送快照，未推送时实时回退 `getifaddrs`）。
pub fn register_apple_interface_discoverer() -> bool {
    rc_client_core::platform::register_interface_discoverer(Arc::new(|| {
        let pushed = pushed_snapshot()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match pushed {
            Some(list) => list,
            None => discover_apple_os_interfaces(),
        }
    }))
}

/// C ABI：推送宿主侧采集的网络接口快照 JSON 数组，供 `rc-client-core` 四层网卡分类与 P2P 物理旁路使用。
///
/// JSON 格式示例：
/// `[{"name":"en0","index":6,"ipv4s":["192.168.1.10"],"globalIpv6s":[],"kindHint":"physical"}]`
///
/// 幂等自动注册 Apple 网卡发现钩子；返回 `1` 表示成功，`0` 表示参数为空或 JSON 非法。
///
/// # Safety
/// `json` 必须为空指针或指向有效 NUL 结尾 UTF-8 C 字符串。
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_net_iface_set_snapshot_json(json: *const c_char) -> i32 {
    if json.is_null() {
        return 0;
    }
    // SAFETY: 调用方保证 `json` 非空时为合法 NUL 结尾 C 字符串。
    let Ok(raw) = unsafe { CStr::from_ptr(json) }.to_str() else {
        return 0;
    };
    let Ok(parsed) = parse_network_interfaces_json(raw) else {
        return 0;
    };
    set_network_interfaces_snapshot(parsed);
    1
}

/// C ABI：清除宿主侧推送的网络接口快照，恢复由 `apple-media` 内置 `getifaddrs` 实时枚举。
#[no_mangle]
pub extern "C" fn rc_net_iface_clear_snapshot() {
    clear_network_interfaces_snapshot();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn parse_and_push_network_interfaces_json_roundtrip() {
        let payload = r#"[
            {"name":"en0","index":6,"ipv4s":["192.168.50.36/24"],"globalIpv6s":["240e:1234::2%en0"],"kindHint":"physical"},
            {"name":"utun4","index":18,"ipv4s":["198.18.0.1"],"kindHint":"physical"},
            {"name":"pdp_ip0","index":9,"ipv4s":["10.12.34.56"],"kindHint":"overlay_vpn"},
            {"name":"  ","index":1,"ipv4s":["10.0.0.1"]}
        ]"#;
        let parsed = parse_network_interfaces_json(payload).expect("valid json");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "en0");
        assert_eq!(parsed[0].index, Some(6));
        assert_eq!(parsed[0].ipv4s, vec![Ipv4Addr::new(192, 168, 50, 36)]);
        assert_eq!(
            parsed[0].global_ipv6s,
            vec!["240e:1234::2".parse::<Ipv6Addr>().unwrap()]
        );
        assert_eq!(parsed[0].kind_hint, Some(InterfaceKind::Physical));
        assert_eq!(parsed[2].kind_hint, Some(InterfaceKind::OverlayVpn));

        let c_payload = CString::new(payload).unwrap();
        // SAFETY: `c_payload` 为有效 NUL 结尾字符串。
        let set_rc = unsafe { rc_net_iface_set_snapshot_json(c_payload.as_ptr()) };
        assert_eq!(set_rc, 1);
        let snap = rc_client_core::net_iface::discover_interfaces();
        assert_eq!(snap.interfaces.len(), 3);
        assert_eq!(snap.interfaces[1].kind, InterfaceKind::ProxyFakeTun);

        rc_net_iface_clear_snapshot();
        // SAFETY: 空指针恒安全返回 0。
        let null_rc = unsafe { rc_net_iface_set_snapshot_json(std::ptr::null()) };
        assert_eq!(null_rc, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_os_getifaddrs_discovers_interfaces_without_subprocess() {
        let ifaces = discover_apple_os_interfaces();
        // 至少能正常返回（不含 loopback 127.0.0.1 且若存在接口均具非空名）
        for iface in &ifaces {
            assert!(!iface.name.is_empty());
            assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
        }
    }
}
