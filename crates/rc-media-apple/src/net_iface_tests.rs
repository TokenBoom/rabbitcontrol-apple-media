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
