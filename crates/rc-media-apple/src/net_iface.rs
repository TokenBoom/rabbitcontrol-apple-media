//! Apple（macOS / iOS）网络接口发现与跨语言快照推送桥接。
//!
//! 分层设计：
//! - 面向 Rust 宿主与 Apple 原生兜底：基于 App Store 合规的 POSIX `getifaddrs` + `if_nametoindex`
//!   + `SIOCGIFMEDIA`/`SIOCGIFAFLAG_IN6` 零子进程枚举活跃非回环网卡，精确过滤无载波物理口与过期 IPv6；
//! - 面向 iOS / macOS xcframework（Swift/C）宿主：暴露线程安全的 JSON 快照推送 C ABI
//!   [`rc_net_iface_set_snapshot_json`] 与 [`rc_net_iface_clear_snapshot`]，统一复用核心
//!   `rc_client_core::net_iface::parse_raw_interfaces_json` 解析，并对仅含 `NWPathMonitor` 元数据
//!   而未填写 IP 的条目自动用实时 `getifaddrs` 补全地址。

#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::CStr;
use std::os::raw::c_char;
use std::sync::{Arc, OnceLock, RwLock};

use rc_client_core::net_iface::{parse_raw_interfaces_json, RawNetworkInterface};

static PUSHED_SNAPSHOT: OnceLock<RwLock<Option<Vec<RawNetworkInterface>>>> = OnceLock::new();

fn pushed_snapshot() -> &'static RwLock<Option<Vec<RawNetworkInterface>>> {
    PUSHED_SNAPSHOT.get_or_init(|| RwLock::new(None))
}

/// 将宿主侧推送的 JSON 网卡数组解析为 [`RawNetworkInterface`] 列表（复用核心单一契约）。
pub fn parse_network_interfaces_json(json: &str) -> Result<Vec<RawNetworkInterface>, String> {
    parse_raw_interfaces_json(json)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple_os {
    use std::collections::HashMap;
    use std::ffi::CStr;
    use std::mem;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::ptr;

    use rc_client_core::nat::is_global_unicast_ipv6;
    use rc_client_core::net_iface::RawNetworkInterface;

    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    const IFM_AVALID: libc::c_int = 0x0000_0001;
    const IFM_ACTIVE: libc::c_int = 0x0000_0002;

    const SIOCGIFAFLAG_IN6: libc::c_ulong = 0xc120_6949;
    const IN6_IFF_TENTATIVE: libc::c_int = 0x0002;
    const IN6_IFF_DUPLICATED: libc::c_int = 0x0004;
    const IN6_IFF_DETACHED: libc::c_int = 0x0008;
    const IN6_IFF_DEPRECATED: libc::c_int = 0x0010;
    const IN6_IFF_SKIP_MASK: libc::c_int =
        IN6_IFF_TENTATIVE | IN6_IFF_DUPLICATED | IN6_IFF_DETACHED | IN6_IFF_DEPRECATED;

    #[repr(C, packed(4))]
    struct IfMediaReq {
        ifm_name: [libc::c_char; libc::IFNAMSIZ],
        ifm_current: libc::c_int,
        ifm_mask: libc::c_int,
        ifm_status: libc::c_int,
        ifm_active: libc::c_int,
        ifm_count: libc::c_int,
        ifm_ulist: *mut libc::c_int,
    }

    #[repr(C)]
    union In6IfReqU {
        ifru_addr: libc::sockaddr_in6,
        ifru_flags6: libc::c_int,
        _pad: [u8; 272],
    }

    #[repr(C)]
    struct In6IfReq {
        ifr_name: [libc::c_char; libc::IFNAMSIZ],
        ifr_ifru: In6IfReqU,
    }

    const _: () = {
        assert!(mem::size_of::<IfMediaReq>() == 44);
        assert!(mem::size_of::<In6IfReq>() == 288);
    };

    struct IfAddrsGuard(*mut libc::ifaddrs);

    impl Drop for IfAddrsGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` 由成功的 `libc::getifaddrs` 返回且仅在此处释放一次。
                unsafe { libc::freeifaddrs(self.0) };
            }
        }
    }

    struct SocketFdGuard(libc::c_int);

    impl SocketFdGuard {
        fn open_dgram(domain: libc::c_int) -> Option<Self> {
            // SAFETY: 打开无连接只读 ioctl 探测套接字，成功时由 `Drop` 负责关闭。
            let fd = unsafe { libc::socket(domain, libc::SOCK_DGRAM, 0) };
            if fd >= 0 {
                Some(Self(fd))
            } else {
                None
            }
        }
    }

    impl Drop for SocketFdGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` 是本结构独占的有效文件描述符。
            unsafe { libc::close(self.0) };
        }
    }

    fn copy_ifname(name: &str) -> Option<[libc::c_char; libc::IFNAMSIZ]> {
        let bytes = name.as_bytes();
        if bytes.is_empty() || bytes.len() >= libc::IFNAMSIZ {
            return None;
        }
        let mut buf = [0 as libc::c_char; libc::IFNAMSIZ];
        for (dst, &src) in buf.iter_mut().zip(bytes.iter()) {
            *dst = src as libc::c_char;
        }
        Some(buf)
    }

    fn is_media_inactive(fd: libc::c_int, name: &str) -> bool {
        let Some(ifm_name) = copy_ifname(name) else {
            return false;
        };
        let mut req = IfMediaReq {
            ifm_name,
            ifm_current: 0,
            ifm_mask: 0,
            ifm_status: 0,
            ifm_active: 0,
            ifm_count: 0,
            ifm_ulist: ptr::null_mut(),
        };
        // SAFETY: `fd` 为有效套接字，`req` 精确匹配 Darwin `struct ifmediareq` 布局且 `ifm_count == 0`。
        let rc = unsafe { libc::ioctl(fd, SIOCGIFMEDIA, &mut req) };
        if rc != 0 {
            return false;
        }
        let status = req.ifm_status;
        (status & IFM_AVALID) != 0 && (status & IFM_ACTIVE) == 0
    }

    fn is_ipv6_addr_unusable(fd6: libc::c_int, name: &str, sin6: libc::sockaddr_in6) -> bool {
        let Some(ifr_name) = copy_ifname(name) else {
            return false;
        };
        let mut req = In6IfReq {
            ifr_name,
            ifr_ifru: In6IfReqU { ifru_addr: sin6 },
        };
        // SAFETY: `fd6` 为有效 `AF_INET6` 套接字，`req` 精确匹配 Darwin `struct in6_ifreq` 布局。
        let rc = unsafe { libc::ioctl(fd6, SIOCGIFAFLAG_IN6, &mut req) };
        if rc != 0 {
            return false;
        }
        // SAFETY: `SIOCGIFAFLAG_IN6` 成功返回时内核向 `ifr_ifru.ifru_flags6` 写入标志位。
        let flags6 = unsafe { req.ifr_ifru.ifru_flags6 };
        (flags6 & IN6_IFF_SKIP_MASK) != 0
    }

    pub(super) fn discover_apple_os_interfaces() -> Vec<RawNetworkInterface> {
        let mut head: *mut libc::ifaddrs = ptr::null_mut();
        // SAFETY: 传入有效可写栈指针 `head`，返回值 0 时由 `IfAddrsGuard` 保证释放。
        let rc = unsafe { libc::getifaddrs(&mut head) };
        if rc != 0 || head.is_null() {
            return Vec::new();
        }
        let _guard = IfAddrsGuard(head);

        let fd6_guard = SocketFdGuard::open_dgram(libc::AF_INET6);
        let fd4_guard = if fd6_guard.is_none() {
            SocketFdGuard::open_dgram(libc::AF_INET)
        } else {
            None
        };
        let media_fd = fd6_guard.as_ref().or(fd4_guard.as_ref()).map(|g| g.0);
        let fd6 = fd6_guard.as_ref().map(|g| g.0);

        let mut out: Vec<RawNetworkInterface> = Vec::new();
        let mut idx_by_name: HashMap<String, usize> = HashMap::new();
        let mut inactive_cache: HashMap<String, bool> = HashMap::new();
        let mut cur = head;

        while !cur.is_null() {
            // SAFETY: `cur` 指向 `getifaddrs` 链表中的有效节点，生命周期覆盖本次循环。
            let ifa = unsafe { &*cur };
            cur = ifa.ifa_next;

            let flags = ifa.ifa_flags as i32;
            if (flags & libc::IFF_UP) == 0
                || (flags & libc::IFF_RUNNING) == 0
                || (flags & libc::IFF_LOOPBACK) != 0
            {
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

            if let Some(mfd) = media_fd {
                let inactive = *inactive_cache
                    .entry(name.to_string())
                    .or_insert_with(|| is_media_inactive(mfd, name));
                if inactive {
                    continue;
                }
            }

            // SAFETY: `ifa_addr` 非空，按未对齐安全值拷贝读取 `sa_family` 与 `sa_len`。
            let sa = unsafe { ptr::read_unaligned(ifa.ifa_addr) };
            let family = i32::from(sa.sa_family);
            let sa_len = usize::from(sa.sa_len);
            let mut v4_opt: Option<Ipv4Addr> = None;
            let mut v6_opt: Option<Ipv6Addr> = None;

            if family == libc::AF_INET {
                if sa_len < mem::size_of::<libc::sockaddr_in>() {
                    continue;
                }
                // SAFETY: `sa_family == AF_INET` 且 `sa_len >= size_of::<sockaddr_in>()`，按未对齐安全值拷贝。
                let sin = unsafe { ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                v4_opt = Some(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)));
            } else if family == libc::AF_INET6 {
                if sa_len < mem::size_of::<libc::sockaddr_in6>() {
                    continue;
                }
                // SAFETY: `sa_family == AF_INET6` 且 `sa_len >= size_of::<sockaddr_in6>()`，按未对齐安全值拷贝。
                let sin6 =
                    unsafe { ptr::read_unaligned(ifa.ifa_addr.cast::<libc::sockaddr_in6>()) };
                let v6 = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                if !is_global_unicast_ipv6(v6) {
                    continue;
                }
                if let Some(s6) = fd6 {
                    if is_ipv6_addr_unusable(s6, name, sin6) {
                        continue;
                    }
                }
                v6_opt = Some(v6);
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

fn enrich_pushed_with_os_ips(
    mut pushed: Vec<RawNetworkInterface>,
    os_ifaces: &[RawNetworkInterface],
) -> Vec<RawNetworkInterface> {
    for item in &mut pushed {
        if !item.ipv4s.is_empty() || !item.global_ipv6s.is_empty() {
            continue;
        }
        if let Some(os) = os_ifaces
            .iter()
            .find(|o| o.name == item.name || (item.index.is_some() && o.index == item.index))
        {
            if item.index.is_none() {
                item.index = os.index;
            }
            item.ipv4s = os.ipv4s.clone();
            item.global_ipv6s = os.global_ipv6s.clone();
        }
    }
    pushed
}

/// 设置由宿主端（如 iOS `NWPathMonitor` 或 macOS 宿主）推送的网卡快照，优先于 `getifaddrs` 兜底生效。
pub fn set_network_interfaces_snapshot(interfaces: Vec<RawNetworkInterface>) {
    {
        let mut guard = pushed_snapshot().write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(interfaces);
    }
    let _ = register_apple_interface_discoverer();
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
            Some(list) => {
                let needs_enrich = list
                    .iter()
                    .any(|item| item.ipv4s.is_empty() && item.global_ipv6s.is_empty());
                if needs_enrich {
                    let os_ifaces = discover_apple_os_interfaces();
                    enrich_pushed_with_os_ips(list, &os_ifaces)
                } else {
                    list
                }
            }
            None => discover_apple_os_interfaces(),
        }
    }))
}

/// C ABI：推送宿主侧采集的网络接口快照 JSON 数组，供 `rc-client-core` 四层网卡分类与 P2P 物理旁路使用。
///
/// JSON 格式示例：
/// `[{"name":"en0","index":6,"ipv4s":["192.168.1.10"],"globalIpv6s":[],"kindHint":"physical"}]`
///
/// 若条目仅提供 `name`/`index`/`kindHint` 而未提供 IP（如 iOS `NWPathMonitor`），
/// 内部会自动通过实时 `getifaddrs` 按接口名/索引补全单播地址；显式推送 `"[]"` 表示离线覆盖直至调用 `rc_net_iface_clear_snapshot`。
/// 幂等自动注册 Apple 网卡发现钩子；返回 `1` 表示成功，`0` 表示参数为空或 JSON 非法。
///
/// # Safety
/// `json` 必须为空指针或指向有效 NUL 结尾 UTF-8 C 字符串。
#[no_mangle]
#[allow(unsafe_code)]
pub unsafe extern "C" fn rc_net_iface_set_snapshot_json(json: *const c_char) -> i32 {
    crate::ffi_guard::catch_unwind_i32(|| {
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
    })
}

/// C ABI：清除宿主侧推送的网络接口快照，恢复由 `apple-media` 内置 `getifaddrs` 实时枚举。
#[no_mangle]
pub extern "C" fn rc_net_iface_clear_snapshot() {
    crate::ffi_guard::catch_unwind_void(clear_network_interfaces_snapshot);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rc_client_core::net_iface::InterfaceKind;
    use std::ffi::CString;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn parse_and_push_network_interfaces_json_roundtrip() {
        let payload = r#"[
            {"name":"en0","index":6,"ipv4s":["192.168.50.36/24"],"globalIpv6s":null,"kindHint":"physical"},
            {"name":"utun4","index":18,"ipv4s":["198.18.0.1"],"kindHint":"physical"},
            {"name":"pdp_ip0","index":9,"ipv4s":["/10.12.34.56"],"globalIpv6s":["240e:1234::2%pdp_ip0"],"kindHint":"overlay_vpn"},
            {"name":"  ","index":1,"ipv4s":["10.0.0.1"]}
        ]"#;
        let parsed = parse_network_interfaces_json(payload).expect("valid json");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "en0");
        assert_eq!(parsed[0].index, Some(6));
        assert_eq!(parsed[0].ipv4s, vec![Ipv4Addr::new(192, 168, 50, 36)]);
        assert!(parsed[0].global_ipv6s.is_empty());
        assert_eq!(parsed[0].kind_hint, Some(InterfaceKind::Physical));
        assert_eq!(parsed[2].ipv4s, vec![Ipv4Addr::new(10, 12, 34, 56)]);
        assert_eq!(
            parsed[2].global_ipv6s,
            vec!["240e:1234::2".parse::<Ipv6Addr>().unwrap()]
        );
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

    #[test]
    fn enrich_pushed_entries_fills_missing_ips_from_os_interfaces() {
        let pushed = vec![
            RawNetworkInterface {
                name: "en0".to_string(),
                index: None,
                ipv4s: Vec::new(),
                global_ipv6s: Vec::new(),
                kind_hint: Some(InterfaceKind::Physical),
            },
            RawNetworkInterface {
                name: "utun3".to_string(),
                index: Some(21),
                ipv4s: vec![Ipv4Addr::new(100, 64, 0, 1)],
                global_ipv6s: Vec::new(),
                kind_hint: Some(InterfaceKind::OverlayVpn),
            },
        ];
        let os_ifaces = vec![
            RawNetworkInterface {
                name: "en0".to_string(),
                index: Some(14),
                ipv4s: vec![Ipv4Addr::new(192, 168, 1, 20)],
                global_ipv6s: vec!["240e:1234::20".parse::<Ipv6Addr>().unwrap()],
                kind_hint: None,
            },
            RawNetworkInterface {
                name: "utun3".to_string(),
                index: Some(21),
                ipv4s: vec![Ipv4Addr::new(198, 18, 0, 1)],
                global_ipv6s: Vec::new(),
                kind_hint: None,
            },
        ];
        let enriched = enrich_pushed_with_os_ips(pushed, &os_ifaces);
        assert_eq!(enriched[0].index, Some(14));
        assert_eq!(enriched[0].ipv4s, vec![Ipv4Addr::new(192, 168, 1, 20)]);
        assert_eq!(
            enriched[0].global_ipv6s,
            vec!["240e:1234::20".parse::<Ipv6Addr>().unwrap()]
        );
        assert_eq!(enriched[0].kind_hint, Some(InterfaceKind::Physical));
        // 已有 IP 的条目原样保留，不被覆盖
        assert_eq!(enriched[1].ipv4s, vec![Ipv4Addr::new(100, 64, 0, 1)]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apple_os_getifaddrs_discovers_interfaces_without_subprocess() {
        let ifaces = discover_apple_os_interfaces();
        for iface in &ifaces {
            assert!(!iface.name.is_empty());
            assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
            for &v6 in &iface.global_ipv6s {
                assert!(rc_client_core::nat::is_global_unicast_ipv6(v6));
            }
        }
    }
}
