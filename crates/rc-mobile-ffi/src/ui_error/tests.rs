use std::collections::BTreeSet;
use std::ffi::{CStr, CString};

use rc_client_core::auth_client::AuthClientError;
use rc_client_core::server_config::{ServerConnectionState, ServerStatusSnapshot};
use rc_client_core::session_bridge::SessionUpdate;
use rc_client_core::ui_error::{
    codes, resolve_ui_error, tool_forbidden_ui_error, ErrorPlatform, UiError,
};
use rc_session::{ToolPermissions, TOOL_CHANNEL_FILE};

use super::*;
use crate::auth::{rc_auth_login, rc_auth_logout, rc_auth_refresh, rc_server_probe};
use crate::rc_string_free;
use crate::runtime::{
    effective_wol_timeout_ms, install_test_signal_for_unit_test, normalize_server_status_for_ios,
    normalize_wol_ack_for_ios, rc_proxy_set_config_json, rc_runtime_connect, rc_runtime_init,
    rc_signal_request_wol, rc_signal_status, rc_signal_stop, rc_signal_wol_capable_snapshot_json,
};
use crate::session::{
    normalize_session_update_for_ios, rc_session_close, rc_session_command, rc_session_input,
    rc_session_open, rc_session_poll, rc_session_tool_permissions_json,
};
use crate::tools::{rc_tools_call, rc_tools_poll};

fn take_json(ptr: *mut c_char) -> serde_json::Value {
    assert!(!ptr.is_null(), "FFI returned null pointer");
    let raw = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .expect("FFI returned invalid UTF-8")
        .to_string();
    unsafe { rc_string_free(ptr) };
    serde_json::from_str(&raw).expect("FFI returned invalid JSON")
}

fn assert_rc_ui_error_schema(val: &serde_json::Value) -> UiError {
    let obj = val.as_object().expect("ui_error must be a JSON object");
    let allowed: BTreeSet<&str> = [
        "code",
        "title",
        "message",
        "suggestion",
        "severity",
        "presentation",
        "action",
        "retryable",
        "status",
        "detail",
    ]
    .into_iter()
    .collect();
    for key in obj.keys() {
        assert!(
            allowed.contains(key.as_str()),
            "unexpected key in ui_error (not in RCUiError): {key}"
        );
    }
    for required in [
        "code",
        "title",
        "message",
        "suggestion",
        "severity",
        "presentation",
        "action",
        "retryable",
    ] {
        assert!(
            obj.contains_key(required),
            "missing required RCUiError key: {required}"
        );
    }
    let parsed: UiError =
        serde_json::from_value(val.clone()).expect("ui_error must deserialize as UiError");
    assert!(!parsed.code.is_empty());
    assert!(!parsed.title.contains('{') && !parsed.title.contains('}'));
    assert!(!parsed.message.contains('{') && !parsed.message.contains('}'));
    assert!(!parsed.suggestion.contains('{') && !parsed.suggestion.contains('}'));
    parsed
}

fn assert_error_envelope(val: &serde_json::Value) -> (String, String, UiError) {
    let error = val
        .get("error")
        .and_then(|v| v.as_str())
        .expect("error envelope missing legacy 'error' string")
        .to_string();
    let kind = val
        .get("kind")
        .and_then(|v| v.as_str())
        .expect("error envelope missing legacy 'kind' string")
        .to_string();
    let ui_val = val
        .get("ui_error")
        .expect("error envelope missing 'ui_error' object");
    let ui_error = assert_rc_ui_error_schema(ui_val);
    (error, kind, ui_error)
}

#[test]
fn rc_ui_error_resolve_handles_null_known_alias_and_unknown_codes() {
    // 1) (NULL, NULL) -> common.unknown without detail
    let v_null = take_json(rc_ui_error_resolve(std::ptr::null(), std::ptr::null()));
    let ui_null = assert_rc_ui_error_schema(&v_null);
    assert_eq!(ui_null.code, codes::COMMON_UNKNOWN);
    assert_eq!(ui_null.detail, None);
    assert!(v_null.get("detail").is_none());

    // 2) (NULL, detail) -> common.unknown preserving detail
    let detail = CString::new("NSURLErrorTimedOut").unwrap();
    let v_null_code = take_json(rc_ui_error_resolve(std::ptr::null(), detail.as_ptr()));
    let ui_null_code = assert_rc_ui_error_schema(&v_null_code);
    assert_eq!(ui_null_code.code, codes::COMMON_UNKNOWN);
    assert_eq!(ui_null_code.detail.as_deref(), Some("NSURLErrorTimedOut"));

    // 3) whitespace-only code & detail -> common.unknown without detail
    let blank = CString::new("   \t ").unwrap();
    let v_blank = take_json(rc_ui_error_resolve(blank.as_ptr(), blank.as_ptr()));
    let ui_blank = assert_rc_ui_error_schema(&v_blank);
    assert_eq!(ui_blank.code, codes::COMMON_UNKNOWN);
    assert_eq!(ui_blank.detail, None);

    // 4) known canonical iOS code -> applies ErrorPlatform::Ios override
    let keychain_code = CString::new(codes::PLATFORM_IOS_KEYCHAIN_ERROR).unwrap();
    let keychain_detail = CString::new("OSStatus -25308 errSecInteractionNotAllowed").unwrap();
    let v_keychain = take_json(rc_ui_error_resolve(
        keychain_code.as_ptr(),
        keychain_detail.as_ptr(),
    ));
    let ui_keychain = assert_rc_ui_error_schema(&v_keychain);
    assert_eq!(ui_keychain.code, codes::PLATFORM_IOS_KEYCHAIN_ERROR);
    assert!(
        ui_keychain.suggestion.contains("iPhone/iPad"),
        "expected iOS override suggestion, got: {}",
        ui_keychain.suggestion
    );
    assert_eq!(
        ui_keychain.detail.as_deref(),
        Some("OSStatus -25308 errSecInteractionNotAllowed")
    );

    // 5) wire alias (case-insensitive & padded) -> resolves with ErrorPlatform::Ios override
    let alias = CString::new("  TOKEN_REUSE_DETECTED  ").unwrap();
    let v_alias = take_json(rc_ui_error_resolve(alias.as_ptr(), std::ptr::null()));
    let ui_alias = assert_rc_ui_error_schema(&v_alias);
    assert_eq!(ui_alias.code, codes::AUTH_TOKEN_REUSE_DETECTED);
    assert!(
        ui_alias.suggestion.contains("钥匙串"),
        "expected iOS keychain override for token_reuse_detected, got: {}",
        ui_alias.suggestion
    );

    let ios_alias = CString::new("ios_keychain_error").unwrap();
    let v_ios_alias = take_json(rc_ui_error_resolve(ios_alias.as_ptr(), std::ptr::null()));
    let ui_ios_alias = assert_rc_ui_error_schema(&v_ios_alias);
    assert_eq!(ui_ios_alias.code, codes::PLATFORM_IOS_KEYCHAIN_ERROR);

    // 6) unknown code -> fallback to common.unknown preserving detail
    let unknown = CString::new("custom.unknown.code").unwrap();
    let unknown_detail = CString::new("raw diagnostic").unwrap();
    let v_unknown = take_json(rc_ui_error_resolve(
        unknown.as_ptr(),
        unknown_detail.as_ptr(),
    ));
    let ui_unknown = assert_rc_ui_error_schema(&v_unknown);
    assert_eq!(ui_unknown.code, codes::COMMON_UNKNOWN);
    assert_eq!(ui_unknown.detail.as_deref(), Some("raw diagnostic"));

    // 7) invalid non-UTF-8 byte strings -> safe fallback without panic or NULL
    let invalid_utf8: &[u8] = b"\xff\xfe\0";
    let invalid_ptr = invalid_utf8.as_ptr().cast::<c_char>();
    let v_bad_both = take_json(rc_ui_error_resolve(invalid_ptr, invalid_ptr));
    let ui_bad_both = assert_rc_ui_error_schema(&v_bad_both);
    assert_eq!(ui_bad_both.code, codes::COMMON_UNKNOWN);
    assert_eq!(ui_bad_both.detail, None);

    let v_bad_detail = take_json(rc_ui_error_resolve(keychain_code.as_ptr(), invalid_ptr));
    let ui_bad_detail = assert_rc_ui_error_schema(&v_bad_detail);
    assert_eq!(ui_bad_detail.code, codes::PLATFORM_IOS_KEYCHAIN_ERROR);
    assert_eq!(ui_bad_detail.detail, None);
}

#[test]
fn auth_error_envelope_preserves_legacy_fields_and_attaches_ios_ui_error() {
    let reuse = AuthClientError::Api {
        status: 401,
        code: "token_reuse_detected".to_string(),
        message: "replayed refresh token".to_string(),
    };
    let reuse_val: serde_json::Value =
        serde_json::from_str(&crate::auth::error_json(&reuse)).unwrap();
    let (msg, kind, ui) = assert_error_envelope(&reuse_val);
    assert!(msg.contains("token_reuse_detected"));
    assert_eq!(kind, "token_reuse");
    assert_eq!(ui.code, codes::AUTH_TOKEN_REUSE_DETECTED);
    assert_eq!(ui.status, Some(401));
    assert!(ui.suggestion.contains("钥匙串"));

    let unauth = AuthClientError::Api {
        status: 401,
        code: "invalid_credentials".to_string(),
        message: "bad password".to_string(),
    };
    let unauth_val: serde_json::Value =
        serde_json::from_str(&crate::auth::error_json(&unauth)).unwrap();
    let (_, kind, ui) = assert_error_envelope(&unauth_val);
    assert_eq!(kind, "unauthorized");
    assert_eq!(ui.code, codes::AUTH_INVALID_CREDENTIALS);
    assert_eq!(ui.status, Some(401));

    let pw_change = AuthClientError::Api {
        status: 403,
        code: "password_change_required".to_string(),
        message: "must change".to_string(),
    };
    let pw_val: serde_json::Value =
        serde_json::from_str(&crate::auth::error_json(&pw_change)).unwrap();
    let (_, kind, ui) = assert_error_envelope(&pw_val);
    assert_eq!(kind, "password_change_required");
    assert_eq!(ui.code, codes::AUTH_PASSWORD_CHANGE_REQUIRED);

    let reg_disabled = AuthClientError::Api {
        status: 403,
        code: "registration_disabled".to_string(),
        message: "closed".to_string(),
    };
    let reg_val: serde_json::Value =
        serde_json::from_str(&crate::auth::error_json(&reg_disabled)).unwrap();
    let (_, kind, ui) = assert_error_envelope(&reg_val);
    assert_eq!(kind, "registration_disabled");
    assert_eq!(ui.code, codes::AUTH_REGISTRATION_DISABLED);

    // FFI invalid JSON & missing param paths in auth.rs
    let v_probe_null = take_json(rc_server_probe(std::ptr::null()));
    let (_, kind, ui) = assert_error_envelope(&v_probe_null);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    let bad_json = CString::new("{not-json").unwrap();
    let v_login_bad = take_json(rc_auth_login(bad_json.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_login_bad);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    let missing_refresh = CString::new(r#"{"server_host":"127.0.0.1"}"#).unwrap();
    let v_refresh = take_json(rc_auth_refresh(missing_refresh.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_refresh);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    let v_logout = take_json(rc_auth_logout(missing_refresh.as_ptr()));
    let (_, kind, ui) = assert_error_envelope(&v_logout);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);
}

#[test]
fn runtime_and_signal_error_envelopes_and_snapshot_normalization() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let v_init_null = take_json(rc_runtime_init(std::ptr::null()));
    let (_, kind, ui) = assert_error_envelope(&v_init_null);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    let v_connect_null = take_json(rc_runtime_connect(std::ptr::null()));
    let (_, _, ui) = assert_error_envelope(&v_connect_null);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    let v_status_uninit = take_json(rc_signal_status(std::ptr::null()));
    let (_, _, ui) = assert_error_envelope(&v_status_uninit);
    assert!(
        ui.code == codes::SERVICE_RUNTIME_NOT_INITIALIZED || ui.code == codes::SIGNAL_NOT_STARTED
    );

    let sig_ui = classify_signal_error_for_ios("peer_offline");
    assert_eq!(sig_ui.code, codes::SIGNAL_PEER_OFFLINE);

    let auth_ui = classify_signal_error_for_ios(codes::AUTH_RELOGIN_REQUIRED);
    assert_eq!(auth_ui.code, codes::AUTH_RELOGIN_REQUIRED);

    // ServerStatusSnapshot: macOS ui_error is normalized to iOS copy
    let mac_ui = resolve_ui_error(
        codes::AUTH_TOKEN_REUSE_DETECTED,
        ErrorPlatform::Macos,
        &[],
        None,
        Some("replayed".to_string()),
    );
    let snap = ServerStatusSnapshot {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        state: ServerConnectionState::Error,
        device_id: None,
        device_id_formatted: None,
        error_message: Some("token_reuse_detected".to_string()),
        ui_error: Some(mac_ui),
        signal_addr: None,
        relay_addr: None,
        revision: 1,
    };
    let normalized = normalize_server_status_for_ios(snap);
    let normalized_json = serde_json::to_value(&normalized).unwrap();
    let snap_ui = assert_rc_ui_error_schema(&normalized_json["uiError"]);
    assert_eq!(snap_ui.code, codes::AUTH_TOKEN_REUSE_DETECTED);
    assert!(snap_ui.suggestion.contains("钥匙串"));

    // ServerStatusSnapshot: ui_error=None with error_message gets classified for iOS
    let snap_legacy = ServerStatusSnapshot {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        state: ServerConnectionState::Error,
        device_id: None,
        device_id_formatted: None,
        error_message: Some("目标设备离线".to_string()),
        ui_error: None,
        signal_addr: None,
        relay_addr: None,
        revision: 2,
    };
    let normalized_legacy = normalize_server_status_for_ios(snap_legacy);
    let legacy_ui = normalized_legacy
        .ui_error
        .expect("error_message should produce ui_error");
    assert_eq!(legacy_ui.code, codes::SIGNAL_PEER_OFFLINE);

    // ServerStatusSnapshot: structured AUTH_RELOGIN_REQUIRED ui_error from core AuthTokenFailed
    // is preserved and normalized to iOS copy without matching Chinese substrings
    let relogin_ui = resolve_ui_error(
        codes::AUTH_RELOGIN_REQUIRED,
        ErrorPlatform::Macos,
        &[],
        None,
        Some("token expired".to_string()),
    );
    let snap_relogin = ServerStatusSnapshot {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        state: ServerConnectionState::Error,
        device_id: None,
        device_id_formatted: None,
        error_message: Some("token expired".to_string()),
        ui_error: Some(relogin_ui),
        signal_addr: None,
        relay_addr: None,
        revision: 3,
    };
    let normalized_relogin = normalize_server_status_for_ios(snap_relogin);
    let relogin_out = normalized_relogin
        .ui_error
        .expect("structured auth error must remain populated");
    assert_eq!(relogin_out.code, codes::AUTH_RELOGIN_REQUIRED);

    // Wire alias token_reuse_detected resolves directly with iOS Keychain override
    let token_reuse = classify_signal_error_for_ios("token_reuse_detected");
    assert_eq!(token_reuse.code, codes::AUTH_TOKEN_REUSE_DETECTED);
    assert!(token_reuse.suggestion.contains("钥匙串"));

    // Whitespace-only error_message with ui_error=None must remain None
    let snap_blank = ServerStatusSnapshot {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: 21116,
        relay_port: 21117,
        state: ServerConnectionState::Connected,
        device_id: None,
        device_id_formatted: None,
        error_message: Some("   \t ".to_string()),
        ui_error: None,
        signal_addr: None,
        relay_addr: None,
        revision: 4,
    };
    assert_eq!(normalize_server_status_for_ios(snap_blank).ui_error, None);
}

#[test]
fn session_and_tools_error_envelopes_and_tool_permissions_api() {
    // Nonexistent session error envelopes across session & tools FFI
    let missing_sid = 987_654_321u64;
    let v_perms_missing = take_json(rc_session_tool_permissions_json(missing_sid));
    let (_, kind, ui) = assert_error_envelope(&v_perms_missing);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::SESSION_NOT_FOUND);

    let poll_req = CString::new(format!(r#"{{"session_id":{missing_sid}}}"#)).unwrap();
    let v_poll_missing = take_json(rc_session_poll(poll_req.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_poll_missing);
    assert_eq!(ui.code, codes::SESSION_NOT_FOUND);

    let cmd_req = CString::new(format!(
        r#"{{"session_id":{missing_sid},"command":{{"type":"disconnect"}}}}"#
    ))
    .unwrap();
    let v_cmd_missing = take_json(rc_session_command(cmd_req.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_cmd_missing);
    assert_eq!(ui.code, codes::SESSION_NOT_FOUND);

    let bad_input_req = CString::new(format!(
        r#"{{"session_id":{missing_sid},"kind":"mouse_button","button":"invalid"}}"#
    ))
    .unwrap();
    let v_input_bad = take_json(rc_session_input(bad_input_req.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_input_bad);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    let bad_open_req = CString::new(r#"{"connect_addr":"not-a-socket-addr"}"#).unwrap();
    let v_open_bad = take_json(rc_session_open(bad_open_req.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_open_bad);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    let v_tools_poll_missing = take_json(rc_tools_poll(missing_sid));
    let (_, kind, ui) = assert_error_envelope(&v_tools_poll_missing);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::SESSION_NOT_FOUND);

    let tools_call_req = CString::new(r#"{"op":"file_list_remote","path":null}"#).unwrap();
    let v_tools_call_missing = take_json(rc_tools_call(missing_sid, tools_call_req.as_ptr()));
    let (_, _, ui) = assert_error_envelope(&v_tools_call_missing);
    assert_eq!(ui.code, codes::SESSION_NOT_FOUND);

    // Open a session, verify rc_session_tool_permissions_json & rc_session_poll shape, then close
    let open_req = CString::new(r#"{"connect_addr":"127.0.0.1:1"}"#).unwrap();
    let open_val = take_json(rc_session_open(open_req.as_ptr()));
    let sid = open_val["session_id"]
        .as_u64()
        .expect("rc_session_open must return session_id");

    let perms_val = take_json(rc_session_tool_permissions_json(sid));
    assert_eq!(perms_val["allow_file_transfer"], serde_json::json!(true));
    assert_eq!(perms_val["allow_terminal"], serde_json::json!(true));
    assert_eq!(perms_val["allow_port_map"], serde_json::json!(true));

    let sid_json = CString::new(format!(r#"{{"session_id":{sid}}}"#)).unwrap();
    let poll_val = take_json(rc_session_poll(sid_json.as_ptr()));
    assert!(poll_val["updates"].is_array());
    assert!(poll_val["running"].is_boolean());
    assert_eq!(
        poll_val["tool_permissions"]["allow_file_transfer"],
        serde_json::json!(true)
    );

    let close_val = take_json(rc_session_close(sid_json.as_ptr()));
    assert_eq!(close_val["ok"], serde_json::json!(true));
}

#[test]
fn session_command_and_display_config_support_av1() {
    use rc_client_core::display_ctrl::{HighRefreshAdvisory, StreamCodec};
    use rc_client_core::session_bridge::SessionCommand;

    // 1) SessionCommand::SetCodec JSON 反序列化支持 "av1" / "hevc" / "h264"
    for (wire, expected) in [
        ("av1", StreamCodec::Av1),
        ("hevc", StreamCodec::Hevc),
        ("h264", StreamCodec::H264),
    ] {
        let cmd: SessionCommand =
            serde_json::from_str(&format!(r#"{{"type":"set_codec","codec":"{wire}"}}"#))
                .expect("SetCodec JSON must deserialize");
        assert_eq!(cmd, SessionCommand::SetCodec { codec: expected });
    }

    // 2) rc_session_command 对活跃会话接受 {"type":"set_codec","codec":"av1"}
    //    使用黑洞地址 + 临时 mTLS 证书束，避免无证 10µs fail-closed 导致竞态触发 SESSION_DISCONNECTED
    let handle = rc_client_core::session_bridge::SessionHandle::try_spawn(
        rc_client_core::session_bridge::UiSessionConfig {
            connect_addr: std::net::SocketAddr::from(([192, 0, 2, 1], 9901)),
            mtls_config: Some(crate::test_mtls::ephemeral_mtls_bundle("123456789")),
            ..rc_client_core::session_bridge::UiSessionConfig::default()
        },
    )
    .expect("spawn blackhole mTLS test session");
    let sid = crate::session::register_session(handle, false, false);

    let av1_cmd = CString::new(format!(
        r#"{{"session_id":{sid},"command":{{"type":"set_codec","codec":"av1"}}}}"#
    ))
    .unwrap();
    let cmd_val = take_json(rc_session_command(av1_cmd.as_ptr()));
    assert_eq!(cmd_val["ok"], serde_json::json!(true));

    let close_req = CString::new(format!(r#"{{"session_id":{sid}}}"#)).unwrap();
    let _ = take_json(rc_session_close(close_req.as_ptr()));

    // 3) SessionUpdate::DisplayConfig 透传 "av1" 与支持列表
    let cfg_update = SessionUpdate::DisplayConfig {
        width: 1920,
        height: 1080,
        fps: 60,
        native_width: 1920,
        native_height: 1080,
        display_width: 1920,
        display_height: 1080,
        display_hidpi: false,
        max_fps: 120,
        presets: Vec::new(),
        codec: Some("av1".to_string()),
        supported_codecs: vec!["av1".to_string(), "hevc".to_string(), "h264".to_string()],
        client_supports_hevc: true,
        advisory: HighRefreshAdvisory::default(),
        adaptive_reason: None,
        requested_width: None,
        requested_height: None,
        requested_fps: None,
        capture_backend: None,
        encoder_hardware: None,
        refinement_caps: None,
    };
    let normalized = normalize_session_update_for_ios(cfg_update);
    let cfg_json = serde_json::to_value(&normalized).unwrap();
    assert_eq!(cfg_json["kind"], "display_config");
    assert_eq!(cfg_json["data"]["codec"], "av1");
    assert_eq!(
        cfg_json["data"]["supported_codecs"],
        serde_json::json!(["av1", "hevc", "h264"])
    );
}

#[test]
fn session_update_tool_permissions_and_ended_json_serialization() {
    // 1) ToolPermissionsUpdated
    let perms = ToolPermissions {
        allow_file_transfer: false,
        allow_terminal: true,
        allow_port_map: true,
    };
    let perms_update =
        normalize_session_update_for_ios(SessionUpdate::ToolPermissionsUpdated(perms));
    let perms_json = serde_json::to_value(&perms_update).unwrap();
    assert_eq!(perms_json["kind"], "tool_permissions_updated");
    assert_eq!(perms_json["data"]["allow_file_transfer"], false);
    assert_eq!(perms_json["data"]["allow_terminal"], true);
    assert_eq!(perms_json["data"]["allow_port_map"], true);

    // 2) ToolPermissionDenied
    let denied = SessionUpdate::ToolPermissionDenied {
        channel: TOOL_CHANNEL_FILE,
        ui_error: tool_forbidden_ui_error(
            TOOL_CHANNEL_FILE,
            ErrorPlatform::Macos,
            Some("host disabled assist file transfer".to_string()),
        ),
    };
    let denied_norm = normalize_session_update_for_ios(denied);
    let denied_json = serde_json::to_value(&denied_norm).unwrap();
    assert_eq!(denied_json["kind"], "tool_permission_denied");
    assert_eq!(denied_json["data"]["channel"], u64::from(TOOL_CHANNEL_FILE));
    let denied_ui = assert_rc_ui_error_schema(&denied_json["data"]["ui_error"]);
    assert_eq!(denied_ui.code, codes::TOOL_FORBIDDEN);
    assert!(
        denied_ui.message.contains("文件传输"),
        "tool.forbidden message should interpolate tool_name, got: {}",
        denied_ui.message
    );
    assert_eq!(
        denied_ui.detail.as_deref(),
        Some("host disabled assist file transfer")
    );

    // 3) Ended with legacy ui_error=None gets populated with iOS UiError
    let ended_none = SessionUpdate::Ended {
        reason: "鉴权失败：访问密码错误".to_string(),
        recoverable: false,
        ui_error: None,
    };
    let ended_none_json =
        serde_json::to_value(normalize_session_update_for_ios(ended_none)).unwrap();
    assert_eq!(ended_none_json["kind"], "ended");
    assert_eq!(ended_none_json["data"]["recoverable"], false);
    let ended_ui = assert_rc_ui_error_schema(&ended_none_json["data"]["ui_error"]);
    assert_eq!(ended_ui.code, codes::SESSION_AUTH_REJECTED);

    // 4) Ended with macOS ui_error gets re-normalized to iOS override copy
    let ended_mac = SessionUpdate::Ended {
        reason: "token_reuse_detected".to_string(),
        recoverable: false,
        ui_error: Some(resolve_ui_error(
            codes::AUTH_TOKEN_REUSE_DETECTED,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("replayed".to_string()),
        )),
    };
    let ended_ios_json = serde_json::to_value(normalize_session_update_for_ios(ended_mac)).unwrap();
    let ended_ios_ui = assert_rc_ui_error_schema(&ended_ios_json["data"]["ui_error"]);
    assert_eq!(ended_ios_ui.code, codes::AUTH_TOKEN_REUSE_DETECTED);
    assert!(ended_ios_ui.suggestion.contains("钥匙串"));
}

fn take_raw(ptr: *mut c_char) -> String {
    assert!(!ptr.is_null(), "FFI returned null pointer");
    let raw = unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .expect("FFI returned invalid UTF-8")
        .to_string();
    unsafe { rc_string_free(ptr) };
    raw
}

#[test]
fn rc_proxy_set_config_json_valid_invalid_null_and_password_redaction() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use rc_client_core::proxy::{active_proxy_config, ProxyMode, ProxyProtocol};

    // 1) Null & non-UTF-8 inputs -> validation.invalid_json
    let v_null = take_json(rc_proxy_set_config_json(std::ptr::null()));
    let (_, kind, ui) = assert_error_envelope(&v_null);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    let bad_utf8: &[u8] = b"\xff\xfe\0";
    let v_bad_utf8 = take_json(rc_proxy_set_config_json(bad_utf8.as_ptr().cast::<c_char>()));
    let (_, _, ui) = assert_error_envelope(&v_bad_utf8);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);

    // 2) Valid manual SOCKS5 proxy with credentials -> {"ok": true}, no password echoed
    let secret_ok = "Socks5Secret!#9182";
    let valid_socks = CString::new(format!(
        r#"{{"mode":"manual","protocol":"socks5","host":"proxy.corp.local","port":1080,"username":"alice","password":"{secret_ok}"}}"#
    ))
    .unwrap();
    let raw_ok = take_raw(rc_proxy_set_config_json(valid_socks.as_ptr()));
    assert!(
        !raw_ok.contains(secret_ok),
        "success response leaked password"
    );
    let v_ok: serde_json::Value = serde_json::from_str(&raw_ok).unwrap();
    assert_eq!(v_ok["ok"], serde_json::json!(true));

    let active = active_proxy_config();
    assert_eq!(active.mode, ProxyMode::Manual);
    assert_eq!(active.protocol, Some(ProxyProtocol::Socks5));
    assert_eq!(active.host, "proxy.corp.local");
    assert_eq!(active.port, 1080);
    assert_eq!(active.username.as_deref(), Some("alice"));
    assert_eq!(active.password.as_deref(), Some(secret_ok));

    // 3) Malformed JSON containing secrets -> validation.invalid_json, zero secret leakage
    let secret_malformed = "MalformedJsonSecret!#7744";
    for bad_payload in [
        format!(
            r#"{{"mode":"manual","protocol":"socks5","host":"proxy.corp","port":"{secret_malformed}","password":"{secret_malformed}"}}"#
        ),
        format!(r#"{{"mode":"manual","password":"{secret_malformed}""#),
    ] {
        let c = CString::new(bad_payload).unwrap();
        let raw = take_raw(rc_proxy_set_config_json(c.as_ptr()));
        assert!(
            !raw.contains(secret_malformed),
            "malformed JSON error leaked secret: {raw}"
        );
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let (_, kind, ui) = assert_error_envelope(&val);
        assert_eq!(kind, "other");
        assert_eq!(ui.code, codes::VALIDATION_INVALID_JSON);
    }

    // 4) Invalid manual proxy configs -> proxy.config_conflict, zero password leakage,
    //    and previously active global proxy config must remain untouched
    let secret_invalid = "InvalidConfigSecret!#5522";
    let long_secret = format!("{secret_invalid}{}", "x".repeat(260));
    let invalid_cases = [
        // missing protocol
        format!(
            r#"{{"mode":"manual","host":"proxy.corp","port":1080,"username":"u","password":"{secret_invalid}"}}"#
        ),
        // port == 0
        format!(
            r#"{{"mode":"manual","protocol":"http","host":"proxy.corp","port":0,"username":"u","password":"{secret_invalid}"}}"#
        ),
        // empty host
        format!(
            r#"{{"mode":"manual","protocol":"http","host":"  ","port":8080,"username":"u","password":"{secret_invalid}"}}"#
        ),
        // CRLF in password
        format!(
            r#"{{"mode":"manual","protocol":"http","host":"proxy.corp","port":8080,"username":"u","password":"{secret_invalid}\r\nX-Injected: 1"}}"#
        ),
        // HTTP Basic username with ':'
        format!(
            r#"{{"mode":"manual","protocol":"http","host":"proxy.corp","port":8080,"username":"bad:user","password":"{secret_invalid}"}}"#
        ),
        // SOCKS5 password > 255 bytes
        format!(
            r#"{{"mode":"manual","protocol":"socks5","host":"proxy.corp","port":1080,"username":"u","password":"{long_secret}"}}"#
        ),
    ];
    for case in invalid_cases {
        let c = CString::new(case).unwrap();
        let raw = take_raw(rc_proxy_set_config_json(c.as_ptr()));
        assert!(
            !raw.contains(secret_invalid),
            "proxy validation error leaked secret: {raw}"
        );
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let (_, kind, ui) = assert_error_envelope(&val);
        assert_eq!(kind, "other");
        assert_eq!(ui.code, codes::PROXY_CONFIG_CONFLICT);
    }
    // Global config unchanged after invalid attempts
    assert_eq!(active_proxy_config().host, "proxy.corp.local");

    // 5) Reset to mode="none" so global state stays clean for other tests
    let none_cfg = CString::new(r#"{"mode":"none"}"#).unwrap();
    let v_none = take_json(rc_proxy_set_config_json(none_cfg.as_ptr()));
    assert_eq!(v_none["ok"], serde_json::json!(true));
    assert_eq!(active_proxy_config().mode, ProxyMode::None);
}

#[test]
fn rc_signal_wol_ffi_and_capable_snapshot_behave_safely() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use rc_client_core::signal_client::WolAckResult;

    // 1) Null / non-UTF-8 / blank target_device_id -> validation.invalid_input
    let v_null = take_json(rc_signal_request_wol(std::ptr::null(), 5_000));
    let (_, kind, ui) = assert_error_envelope(&v_null);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    let bad_utf8: &[u8] = b"\xff\xfe\0";
    let v_bad_utf8 = take_json(rc_signal_request_wol(bad_utf8.as_ptr().cast::<c_char>(), 0));
    let (_, _, ui) = assert_error_envelope(&v_bad_utf8);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    let blank = CString::new("   \t ").unwrap();
    let v_blank = take_json(rc_signal_request_wol(blank.as_ptr(), 0));
    let (_, _, ui) = assert_error_envelope(&v_blank);
    assert_eq!(ui.code, codes::VALIDATION_INVALID_INPUT);

    // 2) Before signal start: snapshot returns {} and request_wol returns
    //    service.runtime_not_initialized or signal.not_started
    let snap_before = take_json(rc_signal_wol_capable_snapshot_json());
    assert_eq!(snap_before, serde_json::json!({}));

    let target = CString::new("200 000 002").unwrap();
    let v_unstarted = take_json(rc_signal_request_wol(target.as_ptr(), 0));
    let (_, kind, ui) = assert_error_envelope(&v_unstarted);
    assert_eq!(kind, "other");
    assert!(
        ui.code == codes::SERVICE_RUNTIME_NOT_INITIALIZED || ui.code == codes::SIGNAL_NOT_STARTED,
        "unexpected code before signal start: {}",
        ui.code
    );

    // 3) After rc_runtime_init without rc_signal_start -> strictly signal.not_started,
    //    and snapshot remains empty object {}
    let tmp_dir =
        std::env::temp_dir().join(format!("rc-mobile-ffi-wol-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_payload = serde_json::json!({
        "external_auth": true,
        "server_host": "127.0.0.1",
        "data_dir": tmp_dir.to_string_lossy(),
    });
    let init_c = CString::new(init_payload.to_string()).unwrap();
    let init_res = take_json(rc_runtime_init(init_c.as_ptr()));
    assert!(
        init_res
            .get("device_pubkey_hex")
            .and_then(|v| v.as_str())
            .is_some(),
        "rc_runtime_init failed: {init_res}"
    );

    let v_not_started = take_json(rc_signal_request_wol(target.as_ptr(), 3_000));
    let (_, kind, ui) = assert_error_envelope(&v_not_started);
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::SIGNAL_NOT_STARTED);

    let snap_after_init = take_json(rc_signal_wol_capable_snapshot_json());
    assert_eq!(snap_after_init, serde_json::json!({}));

    let _ = std::fs::remove_dir_all(&tmp_dir);

    // 4) WolAckResult iOS normalization & camelCase JSON schema
    let ok_ack = normalize_wol_ack_for_ios(WolAckResult {
        target_device_id: "200000002".to_string(),
        ok: true,
        method: "lan_peer".to_string(),
        code: None,
        message: "已发送局域网唤醒包".to_string(),
        ui_error: None,
    });
    let ok_json = serde_json::to_value(&ok_ack).unwrap();
    assert_eq!(ok_json["targetDeviceId"], "200000002");
    assert_eq!(ok_json["ok"], true);
    assert_eq!(ok_json["method"], "lan_peer");
    assert!(ok_json.get("uiError").is_none());

    let fail_ack = normalize_wol_ack_for_ios(WolAckResult {
        target_device_id: "200000002".to_string(),
        ok: false,
        method: "none".to_string(),
        code: Some("wol_no_relay_peer".to_string()),
        message: "无可用同局域网在线设备".to_string(),
        ui_error: Some(resolve_ui_error(
            codes::WOL_NO_RELAY_PEER,
            ErrorPlatform::Macos,
            &[],
            None,
            Some("no relay peer".to_string()),
        )),
    });
    let fail_json = serde_json::to_value(&fail_ack).unwrap();
    assert_eq!(fail_json["ok"], false);
    assert_eq!(fail_json["code"], "wol_no_relay_peer");
    let wol_ui = assert_rc_ui_error_schema(&fail_json["uiError"]);
    assert_eq!(wol_ui.code, codes::WOL_NO_RELAY_PEER);

    // 5) timeout_ms clamping boundaries (0 -> 10_000ms, >60_000ms -> 60_000ms)
    assert_eq!(effective_wol_timeout_ms(0), 10_000);
    assert_eq!(effective_wol_timeout_ms(1), 1);
    assert_eq!(effective_wol_timeout_ms(5_000), 5_000);
    assert_eq!(effective_wol_timeout_ms(60_000), 60_000);
    assert_eq!(effective_wol_timeout_ms(60_001), 60_000);
    assert_eq!(effective_wol_timeout_ms(u32::MAX), 60_000);
}

#[test]
fn proxy_change_triggers_signal_reconnect_and_signal_stop_stops_held_arc() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use rc_client_core::server_config::ServerConfig;
    use rc_client_core::signal_client::{SignalClientHandle, SignalClientOptions};

    // Ensure clean initial proxy state
    let none_cfg = CString::new(r#"{"mode":"none"}"#).unwrap();
    let _ = take_json(rc_proxy_set_config_json(none_cfg.as_ptr()));

    // Local loopback listener: accepts TCP and immediately closes so SignalClientHandle
    // enters backoff sleep after attempt #1 (100% offline, loopback always bypasses proxy).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let port = listener.local_addr().unwrap().port();
    let accept_count = Arc::new(AtomicUsize::new(0));
    let stop_listener = Arc::new(AtomicBool::new(false));
    let accept_count_bg = Arc::clone(&accept_count);
    let stop_bg = Arc::clone(&stop_listener);
    let listener_thread = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    accept_count_bg.fetch_add(1, Ordering::AcqRel);
                    drop(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!(
        "rc-mobile-ffi-proxy-reconnect-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_payload = serde_json::json!({
        "external_auth": true,
        "server_host": "127.0.0.1",
        "signal_port": port,
        "data_dir": tmp_dir.to_string_lossy(),
    });
    let init_c = CString::new(init_payload.to_string()).unwrap();
    let init_res = take_json(rc_runtime_init(init_c.as_ptr()));
    assert!(init_res.get("device_pubkey_hex").is_some());

    let sig_cfg = ServerConfig {
        enabled: true,
        server_host: "127.0.0.1".to_string(),
        signal_port: port,
        use_https: true,
        ca_cert_pem: Some(crate::test_mtls::ephemeral_mtls_bundle("test").ca_cert_pem),
        ..ServerConfig::default()
    };
    let handle = SignalClientHandle::spawn_with_options(
        sig_cfg,
        "ios-unit-test".to_string(),
        Vec::new(),
        SignalClientOptions {
            dynamic_lan_discovery: false,
            upnp_enabled: false,
            ..SignalClientOptions::default()
        },
        |_| {},
    );
    // Hold an external Arc clone (simulating an in-flight rc_signal_request_wol caller)
    let held_arc = install_test_signal_for_unit_test(handle);

    // Wait for initial connection attempt
    let wait_first = Instant::now() + Duration::from_secs(3);
    while accept_count.load(Ordering::Acquire) < 1 && Instant::now() < wait_first {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        accept_count.load(Ordering::Acquire) >= 1,
        "expected initial signal connect attempt"
    );

    // Calling rc_proxy_set_config_json with unchanged config succeeds cleanly
    let unchanged = take_json(rc_proxy_set_config_json(none_cfg.as_ptr()));
    assert_eq!(unchanged["ok"], serde_json::json!(true));

    // Changing proxy config triggers fast reconnect on active SignalClientHandle
    let count_before_change = accept_count.load(Ordering::Acquire);
    let manual_cfg =
        CString::new(r#"{"mode":"manual","protocol":"socks5","host":"192.0.2.1","port":1080}"#)
            .unwrap();
    let changed_res = take_json(rc_proxy_set_config_json(manual_cfg.as_ptr()));
    assert_eq!(changed_res["ok"], serde_json::json!(true));

    let wait_reconnect = Instant::now() + Duration::from_secs(3);
    while accept_count.load(Ordering::Acquire) <= count_before_change
        && Instant::now() < wait_reconnect
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        accept_count.load(Ordering::Acquire) > count_before_change,
        "proxy change must trigger signal fast reconnect"
    );

    // rc_signal_stop must explicitly call old.request_stop() even while held_arc keeps refcount > 1
    let stop_res = take_json(rc_signal_stop());
    assert_eq!(stop_res["ok"], serde_json::json!(true));

    let t0 = Instant::now();
    let wol_err = held_arc
        .request_wol("200000002", Duration::from_secs(5))
        .expect_err("stopped SignalClientHandle must immediately reject request_wol");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "request_wol after rc_signal_stop must not hang: {:?}",
        t0.elapsed()
    );
    assert_eq!(wol_err.code, codes::SESSION_CANCELLED);

    drop(held_arc);
    let _ = take_json(rc_proxy_set_config_json(none_cfg.as_ptr()));
    stop_listener.store(true, Ordering::Release);
    let _ = listener_thread.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn ffi_guard_converts_internal_panics_into_safe_error_values_without_unwinding() {
    use crate::ffi_guard::{catch_unwind_i32, catch_unwind_json, catch_unwind_void};

    let panicked_json = take_json(catch_unwind_json(|| {
        panic!("simulated ffi panic");
    }));
    let (err_msg, kind, ui) = assert_error_envelope(&panicked_json);
    assert!(err_msg.contains("simulated ffi panic"));
    assert_eq!(kind, "other");
    assert_eq!(ui.code, codes::COMMON_UNKNOWN);

    assert_eq!(
        catch_unwind_i32(|| -> i32 { panic!("simulated i32 panic") }),
        0
    );
    catch_unwind_void(|| panic!("simulated void panic"));
}
