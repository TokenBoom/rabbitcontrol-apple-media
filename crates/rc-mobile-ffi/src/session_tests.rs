use std::ffi::{CStr, CString};
use std::time::Instant;

use super::*;

fn take_json(ptr: *mut c_char) -> serde_json::Value {
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { crate::rc_string_free(ptr) };
    serde_json::from_str(&s).unwrap()
}

#[test]
fn open_request_defaults_align_with_core_native_display_and_stream_prefs() {
    let req: OpenRequest =
        serde_json::from_str(r#"{"connect_addr":"127.0.0.1:9901"}"#).expect("valid JSON");
    let addr: SocketAddr = req.connect_addr.parse().unwrap();
    let cfg = req.into_ui_config(addr);
    let core_defaults = UiSessionConfig::default();

    assert_eq!(cfg.connect_addr, addr);
    assert!(cfg.prefer_hardware);
    assert!(cfg.prefer_hardware_decode);
    assert!(!cfg.clipboard_enabled);
    assert_eq!(cfg.audio_enabled, cfg!(target_os = "ios"));
    assert_eq!(cfg.width, 0);
    assert_eq!(cfg.height, 0);
    assert_eq!(cfg.fps, DEFAULT_FPS);
    assert_eq!(cfg.bitrate_bps, DEFAULT_BITRATE_BPS);
    assert_eq!(cfg.width, core_defaults.width);
    assert_eq!(cfg.height, core_defaults.height);
    assert_eq!(cfg.fps, core_defaults.fps);
    assert_eq!(cfg.bitrate_bps, core_defaults.bitrate_bps);
}

#[test]
fn open_request_normalizes_zero_partial_and_null_stream_params() {
    let addr: SocketAddr = "127.0.0.1:9901".parse().unwrap();
    for payload in [
        r#"{"connect_addr":"127.0.0.1:9901","width":0,"height":0,"fps":0,"bitrate_bps":0}"#,
        r#"{"connect_addr":"127.0.0.1:9901","width":null,"height":null,"fps":null,"bitrate_bps":null}"#,
        r#"{"connect_addr":"127.0.0.1:9901","width":1920}"#,
        r#"{"connect_addr":"127.0.0.1:9901","height":1080}"#,
        r#"{"connect_addr":"127.0.0.1:9901","width":1920,"height":0}"#,
        r#"{"connect_addr":"127.0.0.1:9901","width":0,"height":1080}"#,
    ] {
        let req: OpenRequest = serde_json::from_str(payload).expect(payload);
        let cfg = req.into_ui_config(addr);
        assert_eq!(cfg.width, 0, "payload={payload}");
        assert_eq!(cfg.height, 0, "payload={payload}");
        assert_eq!(cfg.fps, DEFAULT_FPS, "payload={payload}");
        assert_eq!(cfg.bitrate_bps, DEFAULT_BITRATE_BPS, "payload={payload}");
    }

    assert!(
        serde_json::from_str::<OpenRequest>(r#"{"connect_addr":"127.0.0.1:9901","width":-1}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<OpenRequest>(r#"{"connect_addr":"127.0.0.1:9901","fps":"60"}"#)
            .is_err()
    );
}

#[test]
fn open_request_respects_optional_decode_clipboard_audio_flags() {
    let req: OpenRequest = serde_json::from_str(
        r#"{
            "connect_addr": "192.168.1.10:9901",
            "watch_only": true,
            "width": 1280,
            "height": 720,
            "fps": 60,
            "bitrate_bps": 4000000,
            "prefer_hardware_decode": false,
            "clipboard_enabled": true,
            "audio_enabled": true
        }"#,
    )
    .expect("valid JSON");
    let addr: SocketAddr = req.connect_addr.parse().unwrap();
    let cfg = req.into_ui_config(addr);

    assert!(cfg.prefer_hardware);
    assert!(!cfg.prefer_hardware_decode);
    assert!(cfg.clipboard_enabled);
    assert!(cfg.audio_enabled);
    assert!(cfg.watch_only);
    assert_eq!(cfg.width, 1280);
    assert_eq!(cfg.height, 720);
    assert_eq!(cfg.fps, 60);
    assert_eq!(cfg.bitrate_bps, 4_000_000);

    let req_audio_off: OpenRequest =
        serde_json::from_str(r#"{"connect_addr":"192.168.1.10:9901","audio_enabled":false}"#)
            .expect("valid JSON");
    let cfg_audio_off = req_audio_off.into_ui_config(addr);
    assert!(!cfg_audio_off.audio_enabled);
}

#[test]
fn open_request_still_refinement_follows_30m_threshold_and_explicit_override() {
    let addr: SocketAddr = "192.168.1.10:9901".parse().unwrap();
    for (bps, expected) in [
        (29_999_999u32, true),
        (30_000_000u32, false),
        (36_000_000u32, false),
    ] {
        let req: OpenRequest = serde_json::from_str(&format!(
            r#"{{"connect_addr":"192.168.1.10:9901","bitrate_bps":{bps}}}"#
        ))
        .unwrap();
        let cfg = req.into_ui_config(addr);
        assert_eq!(
            cfg.still_refinement_enabled, expected,
            "bitrate_bps={bps} default mismatch"
        );
    }
    let force_on: OpenRequest = serde_json::from_str(
        r#"{"connect_addr":"192.168.1.10:9901","bitrate_bps":30000000,"still_refinement_enabled":true}"#,
    )
    .unwrap();
    assert!(force_on.into_ui_config(addr).still_refinement_enabled);

    let force_off: OpenRequest = serde_json::from_str(
        r#"{"connect_addr":"192.168.1.10:9901","bitrate_bps":14000000,"still_refinement_enabled":false}"#,
    )
    .unwrap();
    assert!(!force_off.into_ui_config(addr).still_refinement_enabled);
}

#[test]
fn rc_session_close_is_bounded_and_idempotent() {
    // Open a session targeting a blackhole/unreachable address and immediately close it
    let open_req = CString::new(r#"{"connect_addr":"192.0.2.1:9901"}"#).unwrap();
    let open_val = take_json(rc_session_open(open_req.as_ptr()));
    let sid = open_val["session_id"].as_u64().expect("session_id");

    let close_req = CString::new(format!(r#"{{"session_id":{sid}}}"#)).unwrap();
    let t0 = Instant::now();
    let close_val = take_json(rc_session_close(close_req.as_ptr()));
    let elapsed = t0.elapsed();
    assert_eq!(close_val["ok"], serde_json::json!(true));
    assert!(
        elapsed < Duration::from_secs(1),
        "rc_session_close must finish within bounded detach_and_abort window, elapsed={elapsed:?}"
    );

    // Second close is idempotent and immediate
    let close_again = take_json(rc_session_close(close_req.as_ptr()));
    assert_eq!(close_again["ok"], serde_json::json!(true));
}

#[test]
fn codec_choice_snapshot_and_commands_roundtrip_over_ffi() {
    let missing = take_json(rc_session_codec_choice_snapshot_json(u64::MAX));
    assert_eq!(missing["ui_error"]["code"], "session.not_found");

    let cfg = UiSessionConfig {
        connect_addr: "192.0.2.1:9901".parse().unwrap(),
        mtls_config: Some(crate::test_mtls::ephemeral_mtls_bundle("100200300")),
        ..UiSessionConfig::default()
    };
    let handle = SessionHandle::try_spawn(cfg).expect("spawn test session");
    let sid = register_session(handle, false, false);

    let snap_val = take_json(rc_session_codec_choice_snapshot_json(sid));
    assert!(
        snap_val.get("snapshot").is_some(),
        "must return top-level snapshot envelope, got {snap_val}"
    );

    let set_cmd = CString::new(format!(
        r#"{{"session_id":{sid},"command":{{"type":"set_codec_choice","mode":"manual","codec":"hevc"}}}}"#
    ))
    .unwrap();
    let set_resp = take_json(rc_session_command(set_cmd.as_ptr()));
    assert_eq!(set_resp["ok"], serde_json::json!(true));

    let reprobe_cmd = CString::new(format!(
        r#"{{"session_id":{sid},"command":{{"type":"trigger_codec_reprobe"}}}}"#
    ))
    .unwrap();
    let reprobe_resp = take_json(rc_session_command(reprobe_cmd.as_ptr()));
    assert_eq!(reprobe_resp["ok"], serde_json::json!(true));

    let close_req = CString::new(format!(r#"{{"session_id":{sid}}}"#)).unwrap();
    let _ = take_json(rc_session_close(close_req.as_ptr()));
}
