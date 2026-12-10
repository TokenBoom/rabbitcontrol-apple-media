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

#[cfg(any(target_os = "macos", target_os = "ios"))]
#[test]
fn darwin_ipv6_flag_classification_skips_unusable_and_prioritizes_stable() {
    use apple_os::{
        classify_darwin_ipv6_flags, sort_and_dedup_ranked_v6s, IN6_IFF_CLAT46, IN6_IFF_DEPRECATED,
        IN6_IFF_DETACHED, IN6_IFF_DUPLICATED, IN6_IFF_OPTIMISTIC, IN6_IFF_TEMPORARY,
        IN6_IFF_TENTATIVE,
    };

    for bad in [
        IN6_IFF_TENTATIVE,
        IN6_IFF_DUPLICATED,
        IN6_IFF_DETACHED,
        IN6_IFF_DEPRECATED,
        IN6_IFF_CLAT46,
        IN6_IFF_TEMPORARY | IN6_IFF_DEPRECATED,
        IN6_IFF_OPTIMISTIC | IN6_IFF_TENTATIVE,
        IN6_IFF_CLAT46 | IN6_IFF_TEMPORARY,
    ] {
        assert_eq!(classify_darwin_ipv6_flags(Some(bad)), None);
    }
    assert_eq!(classify_darwin_ipv6_flags(Some(0)), Some(0));
    assert_eq!(classify_darwin_ipv6_flags(Some(IN6_IFF_TEMPORARY)), Some(1));
    assert_eq!(
        classify_darwin_ipv6_flags(Some(IN6_IFF_OPTIMISTIC)),
        Some(2)
    );
    assert_eq!(
        classify_darwin_ipv6_flags(Some(IN6_IFF_TEMPORARY | IN6_IFF_OPTIMISTIC)),
        Some(2)
    );
    assert_eq!(classify_darwin_ipv6_flags(None), Some(2));

    let temp: Ipv6Addr = "240e:3b0:1234::aaaa".parse().unwrap();
    let stable_a: Ipv6Addr = "240e:3b0:1234::1".parse().unwrap();
    let stable_b: Ipv6Addr = "fd12:3456:789a::1".parse().unwrap();
    let opt: Ipv6Addr = "fd12:3456:789a::9".parse().unwrap();
    let ordered =
        sort_and_dedup_ranked_v6s(&[(2, temp), (2, opt), (0, stable_a), (1, temp), (0, stable_b)]);
    assert_eq!(ordered, vec![stable_a, stable_b, temp, opt]);
}

#[test]
fn ula_and_gua_enrich_and_core_normalization_preserve_priority() {
    let stable_gua: Ipv6Addr = "240e:3b0:1234::1".parse().unwrap();
    let temp_gua: Ipv6Addr = "240e:3b0:1234::aaaa".parse().unwrap();
    let stable_ula: Ipv6Addr = "fd12:3456:789a::1".parse().unwrap();
    let temp_ula: Ipv6Addr = "fd12:3456:789a::bbbb".parse().unwrap();
    let link_local: Ipv6Addr = "fe80::1".parse().unwrap();

    // 模拟 iOS NWPathMonitor 仅推送接口名/索引/类型提示，地址由 OS getifaddrs 补齐
    let pushed = vec![RawNetworkInterface {
        name: "en0".to_string(),
        index: Some(6),
        ipv4s: Vec::new(),
        global_ipv6s: Vec::new(),
        kind_hint: Some(InterfaceKind::Physical),
    }];
    let os_ifaces = vec![RawNetworkInterface {
        name: "en0".to_string(),
        index: Some(6),
        ipv4s: Vec::new(),
        global_ipv6s: vec![stable_gua, temp_gua, stable_ula, temp_ula, link_local],
        kind_hint: None,
    }];

    let enriched = enrich_pushed_with_os_ips(pushed, &os_ifaces);
    let normalized = rc_client_core::net_iface::normalize_raw_interfaces(enriched);
    assert_eq!(normalized.len(), 1);
    assert_eq!(normalized[0].global_ipv6s, vec![stable_gua, temp_gua]);
    assert_eq!(normalized[0].ula_ipv6s, vec![stable_ula, temp_ula]);

    let snapshot = rc_client_core::net_iface::build_interface_snapshot(normalized, None);
    let (_v4s, v6s) = rc_client_core::net_iface::rank_candidate_ips(&snapshot, &[], &[]);
    assert_eq!(v6s, vec![stable_gua, temp_gua]);
    let ulas = rc_client_core::net_iface::rank_candidate_ula_ipv6s(&snapshot, &[]);
    assert_eq!(ulas, vec![stable_ula, temp_ula]);
}

#[cfg(target_os = "macos")]
#[test]
fn apple_os_getifaddrs_discovers_interfaces_without_subprocess() {
    let ifaces = discover_apple_os_interfaces();
    for iface in &ifaces {
        assert!(!iface.name.is_empty());
        assert!(!iface.ipv4s.contains(&Ipv4Addr::LOCALHOST));
        for &v6 in &iface.global_ipv6s {
            assert!(
                rc_client_core::nat::is_global_unicast_ipv6(v6)
                    || rc_client_core::nat::is_ula_ipv6(v6),
                "apple interface {} returned non-global/non-ULA IPv6 {}",
                iface.name,
                v6
            );
        }
    }
    let normalized = rc_client_core::net_iface::normalize_raw_interfaces(ifaces);
    for iface in &normalized {
        assert!(
            !iface.ipv4s.is_empty()
                || !iface.global_ipv6s.is_empty()
                || !iface.ula_ipv6s.is_empty()
        );
        for &v6 in &iface.global_ipv6s {
            assert!(rc_client_core::nat::is_global_unicast_ipv6(v6));
        }
        for &v6 in &iface.ula_ipv6s {
            assert!(rc_client_core::nat::is_ula_ipv6(v6));
        }
    }
}
