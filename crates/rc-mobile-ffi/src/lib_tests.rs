use super::*;
use std::ffi::CString;

#[test]
fn version_roundtrip() {
    let ptr = rc_core_version();
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { rc_string_free(ptr) };
    assert!(!s.is_empty(), "core version must not be empty");
    assert_eq!(s, rc_client_core::version::core_version());
}

#[test]
fn core_build_info_json_roundtrip() {
    let ptr = rc_core_build_info_json();
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { rc_string_free(ptr) };

    let expected = rc_client_core::version::core_build_info();
    let value: serde_json::Value =
        serde_json::from_str(&s).expect("rc_core_build_info_json 必须返回合法 JSON");
    let obj = value
        .as_object()
        .expect("rc_core_build_info_json 必须是 JSON 对象");
    let core_ver = obj.get("coreVersion").and_then(|v| v.as_str());
    assert!(
        core_ver.is_some_and(|v| !v.is_empty()),
        "coreVersion must be a non-empty string"
    );
    assert_eq!(core_ver, Some(expected.core_version));
    assert_eq!(core_ver, Some(rc_client_core::version::core_version()));
    assert_eq!(
        obj.get("gitCommit").and_then(|v| v.as_str()),
        Some(expected.git_commit)
    );
    assert_eq!(
        obj.get("buildTimestamp").and_then(|v| v.as_str()),
        Some(expected.build_timestamp)
    );
    assert_eq!(
        obj.get("sessionProtocolVersion").and_then(|v| v.as_u64()),
        Some(u64::from(expected.session_protocol_version))
    );
    assert_eq!(
        obj.get("punchVersion").and_then(|v| v.as_u64()),
        Some(u64::from(expected.punch_version))
    );
    assert_eq!(
        obj.get("beaconVersion").and_then(|v| v.as_u64()),
        Some(u64::from(expected.beacon_version))
    );
    assert_eq!(
        obj.get("abiVersion").and_then(|v| v.as_u64()),
        Some(u64::from(expected.abi_version))
    );

    let leaked: &'static str = Box::leak(s.into_boxed_str());
    let parsed: rc_client_core::version::CoreBuildInfo =
        serde_json::from_str(leaked).expect("反序列化 CoreBuildInfo");
    assert_eq!(parsed, expected);
}

#[test]
fn peers_empty_before_start() {
    let _guard = LAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    rc_lan_discovery_stop();
    let ptr = rc_lan_peers_json();
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { rc_string_free(ptr) };
    let v: serde_json::Value = serde_json::from_str(&s).unwrap();
    assert!(v.is_array());
}

#[test]
fn start_is_idempotent() {
    let _guard = LAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    rc_lan_discovery_stop();
    let name = CString::new("ffi-test").unwrap();
    assert_eq!(rc_lan_discovery_start(42, name.as_ptr()), 1);
    assert_eq!(rc_lan_discovery_start(42, name.as_ptr()), 1);
    rc_lan_discovery_stop();
}

#[test]
fn start_rejects_null_name() {
    assert_eq!(rc_lan_discovery_start(42, std::ptr::null()), 0);
}

#[test]
fn passive_external_bonjour_peer_upsert_lookup_remove_and_refresh() {
    let _guard = LAN_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    rc_lan_discovery_stop();
    let opts = CString::new(
        r#"{"instance_id": 100, "device_name": "iPhone", "enable_multicast": false, "enable_mdns": false}"#,
    )
    .unwrap();
    assert_eq!(rc_lan_discovery_start_with_options(opts.as_ptr()), 1);

    let peer_json = CString::new(
        r#"{"instance_id": 888, "name": "Studio Mac", "addrs": ["192.168.1.50:9901", "10.0.0.50:9905", "8.8.8.8:9901"], "requires_password": true, "device_id": "604928235"}"#,
    )
    .unwrap();
    assert_eq!(rc_lan_upsert_external_peer(peer_json.as_ptr()), 1);

    let did = CString::new("604 928 235").unwrap();
    let addrs_ptr = rc_lan_lookup_addrs_json(did.as_ptr());
    let addrs_str = unsafe { CStr::from_ptr(addrs_ptr) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { rc_string_free(addrs_ptr) };
    let addrs: Vec<String> = serde_json::from_str(&addrs_str).unwrap();
    assert_eq!(addrs, vec!["10.0.0.50:9905", "192.168.1.50:9901"]);

    rc_lan_remove_external_peer(888);
    let after_rm_ptr = rc_lan_lookup_addrs_json(did.as_ptr());
    let after_rm_str = unsafe { CStr::from_ptr(after_rm_ptr) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { rc_string_free(after_rm_ptr) };
    assert_eq!(after_rm_str, "[]");

    assert_eq!(rc_lan_upsert_external_peer(peer_json.as_ptr()), 1);
    rc_lan_clear_and_refresh();
    let after_clear_ptr = rc_lan_peers_json();
    let after_clear_str = unsafe { CStr::from_ptr(after_clear_ptr) }
        .to_str()
        .unwrap()
        .to_string();
    unsafe { rc_string_free(after_clear_ptr) };
    assert_eq!(after_clear_str, "[]");

    // 容忍显式 `"addrs": null` 搭配单地址 `addr` 字段。
    let null_addrs_peer = CString::new(
        r#"{"instance_id": 889, "name": "NullAddrs", "addr": "192.168.1.51:9901", "addrs": null, "device_id": "604928235"}"#,
    )
    .unwrap();
    assert_eq!(rc_lan_upsert_external_peer(null_addrs_peer.as_ptr()), 1);
    rc_lan_remove_external_peer(889);

    rc_lan_discovery_stop();
}
