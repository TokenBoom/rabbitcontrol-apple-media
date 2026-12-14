use super::*;

fn host() -> RemoteHostVersion {
    RemoteHostVersion {
        version: "1.0.0".into(),
        arch: "arm64".into(),
        os: "macos".into(),
        update_capable: true,
        is_owner_session: true,
        service_installed: false,
    }
}

#[test]
fn update_requires_owner_grant_and_host_confirmation() {
    let mut state = ControlState::new(false, false);
    state.observe(&SessionUpdate::HostVersion(host()));
    assert!(state.update_target().is_err());
    state.owner_grant = true;
    assert!(state.update_target().is_ok());
    state.host.as_mut().unwrap().is_owner_session = false;
    assert!(state.update_target().is_err());
}

#[test]
fn manifest_requires_newer_matching_official_package_and_checksum() {
    let asset = "RabbitControl-1.1.0-arm64.dmg";
    let url = format!(
        "https://github.com/{}/releases/download/v1.1.0/{asset}",
        updater::DEFAULT_GITHUB_REPO
    );
    let manifest = serde_json::json!({
        "tag_name": "v1.1.0",
        "assets": [{"name": asset, "browser_download_url": url}]
    })
    .to_string();
    let digest = "ab".repeat(32);
    let sums = format!("{digest}  {asset}");
    let request = remote_update(&host(), &manifest, &sums).expect("valid release");
    assert_eq!(request.expected_sha256, digest);
    assert_eq!(request.download_url, url);
    assert!(remote_update(&host(), &manifest, "").is_err());
    assert!(remote_update(
        &host(),
        &manifest.replace("github.com", "example.org"),
        &sums
    )
    .is_err());
    assert!(remote_update(
        &RemoteHostVersion {
            arch: "x86_64".into(),
            ..host()
        },
        &manifest,
        &sums
    )
    .is_err());
    assert!(remote_update(
        &RemoteHostVersion {
            version: "1.1.0".into(),
            ..host()
        },
        &manifest,
        &sums
    )
    .is_err());
}

#[test]
fn read_only_sessions_cannot_dispatch_display_commands() {
    let mut state = ControlState::new(true, false);
    state.connected = true;
    assert!(state.require_control().is_err());
    state.peer_watch_only = false;
    state.local_watch_only = true;
    assert!(state.require_control().is_err());
    state.local_watch_only = false;
    assert!(state.require_control().is_ok());
}

#[test]
fn mobile_command_deserializes_core_and_control_variants() {
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"set_watch_only","enabled":true}"#)
            .unwrap(),
        MobileCommand::Control(ControlCommand::SetWatchOnly { enabled: true })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"switch_display","display_id":2}"#)
            .unwrap(),
        MobileCommand::Control(ControlCommand::SwitchDisplay { display_id: 2 })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(
            r#"{"type":"create_virtual_display","width":1920,"height":1080,"hidpi":true}"#
        )
        .unwrap(),
        MobileCommand::Control(ControlCommand::CreateVirtualDisplay {
            width: 1920,
            height: 1080,
            hidpi: true
        })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"set_privacy_mode","mode":"black"}"#)
            .unwrap(),
        MobileCommand::Control(ControlCommand::SetPrivacyMode { mode, .. }) if mode == "black"
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"set_host_mute","muted":true}"#).unwrap(),
        MobileCommand::Control(ControlCommand::SetHostMute { muted: true })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"set_codec","codec":"av1"}"#).unwrap(),
        MobileCommand::Core(SessionCommand::SetCodec { .. })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(
            r#"{"type":"set_codec_choice","mode":"manual","codec":"hevc"}"#
        )
        .unwrap(),
        MobileCommand::Core(SessionCommand::SetCodecChoice { .. })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"set_codec_choice","mode":"auto"}"#)
            .unwrap(),
        MobileCommand::Core(SessionCommand::SetCodecChoice { codec: None, .. })
    ));
    assert!(matches!(
        serde_json::from_str::<MobileCommand>(r#"{"type":"trigger_codec_reprobe"}"#).unwrap(),
        MobileCommand::Core(SessionCommand::TriggerCodecReprobe)
    ));
}

#[test]
fn stale_negotiated_after_local_watch_only_toggle_does_not_permanently_latch_peer_watch_only() {
    let mut state = ControlState::new(false, false);
    state.observe(&SessionUpdate::Negotiated {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 8_000_000,
        backend: "videotoolbox".into(),
        watch_only: false,
        transport: "TCP Relay".into(),
        mtls_active: true,
        peer_cert_fingerprint: None,
        local_ip: None,
        remote_ip: None,
    });
    assert!(state.require_control().is_ok());

    // 1) User enables local watch-only, then disables it before a queued path-switch Negotiated(watch_only=true) is drained.
    state.local_watch_toggled = true;
    state.local_watch_only = true;
    assert!(state.require_control().is_err());

    state.local_watch_only = false;
    // 2) Stale Negotiated(watch_only=true) arrives on next poll: MUST NOT permanently latch peer_watch_only!
    state.observe(&SessionUpdate::Negotiated {
        width: 1920,
        height: 1080,
        fps: 60,
        bitrate_bps: 8_000_000,
        backend: "videotoolbox".into(),
        watch_only: true,
        transport: "UDP P2P".into(),
        mtls_active: true,
        peer_cert_fingerprint: None,
        local_ip: None,
        remote_ip: None,
    });
    assert!(
        !state.peer_watch_only,
        "stale Negotiated snapshot after local watch_only toggle must not permanently latch peer_watch_only"
    );
    assert!(state.require_control().is_ok());
}

#[test]
fn lock_remote_screen_requires_connected_writable_control_session() {
    use rc_client_core::session_bridge::{SessionHandle, UiSessionConfig};
    use std::net::SocketAddr;
    use std::time::Duration;

    // Open an unconnected watch-only session (with test mTLS bundle against blackhole address
    // so the worker stays running instead of failing closed immediately) -> LockRemoteScreen
    // must be rejected with SESSION_DISCONNECTED / TOOL_FORBIDDEN.
    let handle = SessionHandle::try_spawn(UiSessionConfig {
        connect_addr: SocketAddr::from(([192, 0, 2, 1], 9901)),
        watch_only: true,
        mtls_config: Some(crate::test_mtls::ephemeral_mtls_bundle("123456789")),
        ..UiSessionConfig::default()
    })
    .expect("spawn test session");
    let sid = super::super::register_session(handle, true, false);

    let err_unconnected =
        dispatch_command(sid, MobileCommand::Core(SessionCommand::LockRemoteScreen)).unwrap_err();
    assert_eq!(err_unconnected.ui_error.code, codes::SESSION_DISCONNECTED);

    // Simulate connected watch-only session -> LockRemoteScreen must be rejected with TOOL_FORBIDDEN.
    {
        let mut sessions = lock_sessions();
        let s = sessions.get_mut(&sid).unwrap();
        s.control.connected = true;
    }
    let err_watch_only =
        dispatch_command(sid, MobileCommand::Core(SessionCommand::LockRemoteScreen)).unwrap_err();
    assert_eq!(err_watch_only.ui_error.code, codes::TOOL_FORBIDDEN);

    // Clean up bounded (release SESSIONS lock before detach_and_abort).
    let removed = lock_sessions().remove(&sid);
    if let Some(s) = removed {
        s.handle.detach_and_abort(Duration::from_millis(200));
    }
}
