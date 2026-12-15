use std::ffi::{CStr, CString};
use std::io::Read;
use std::net::TcpListener;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rc_client_core::app_prefs::{DEFAULT_BITRATE_BPS, DEFAULT_FPS};
use rc_client_core::signal_client::TokenProvider;

use super::*;

pub(crate) fn install_test_signal_for_unit_test(
    handle: SignalClientHandle,
) -> Arc<SignalClientHandle> {
    handle.set_drop_max_wait(Some(SIGNAL_STOP_MAX_WAIT));
    let arc = Arc::new(handle);
    let rt = clone_runtime().expect("rc_runtime_init required");
    let old = rt
        .signal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(Arc::clone(&arc));
    if let Some(old) = old {
        stop_signal_bounded(old);
    }
    arc
}

fn take_json(ptr: *mut c_char) -> serde_json::Value {
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { crate::rc_string_free(ptr) };
    serde_json::from_str(&s).unwrap()
}

#[test]
fn connect_req_defaults_align_with_core_native_display_and_stream_prefs() {
    let _guard = crate::LAN_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::rc_lan_discovery_stop();
    let req: ConnectReq =
        serde_json::from_str(r#"{"target_id":"123 456 789","lan_direct_addrs":null}"#)
            .expect("valid JSON");
    assert_eq!(req.target_id, "123 456 789");
    assert_eq!(req.timeout_sec, 15);
    let cfg = req.into_ui_config(None, false, None, None);
    let core_defaults = UiSessionConfig::default();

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
    assert!(cfg.lan_direct_addr.is_none());
}

#[test]
fn connect_req_normalizes_zero_partial_and_null_stream_params() {
    let _guard = crate::LAN_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::rc_lan_discovery_stop();
    for payload in [
        r#"{"target_id":"123456789","width":0,"height":0,"fps":0,"bitrate_bps":0}"#,
        r#"{"target_id":"123456789","width":null,"height":null,"fps":null,"bitrate_bps":null}"#,
        r#"{"target_id":"123456789","width":1920}"#,
        r#"{"target_id":"123456789","height":1080}"#,
        r#"{"target_id":"123456789","width":1920,"height":0}"#,
        r#"{"target_id":"123456789","width":0,"height":1080}"#,
    ] {
        let req: ConnectReq = serde_json::from_str(payload).expect(payload);
        let cfg = req.into_ui_config(None, false, None, None);
        assert_eq!(cfg.width, 0, "payload={payload}");
        assert_eq!(cfg.height, 0, "payload={payload}");
        assert_eq!(cfg.fps, DEFAULT_FPS, "payload={payload}");
        assert_eq!(cfg.bitrate_bps, DEFAULT_BITRATE_BPS, "payload={payload}");
    }

    assert!(serde_json::from_str::<ConnectReq>(r#"{"target_id":"123456789","width":-1}"#).is_err());
    assert!(serde_json::from_str::<ConnectReq>(r#"{"target_id":"123456789","fps":"60"}"#).is_err());
}

#[test]
fn connect_req_respects_optional_decode_clipboard_audio_flags() {
    let _guard = crate::LAN_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::rc_lan_discovery_stop();
    let req: ConnectReq = serde_json::from_str(
        r#"{
            "target_id": "123456789",
            "watch_only": true,
            "width": 2560,
            "height": 1440,
            "fps": 60,
            "bitrate_bps": 12000000,
            "prefer_hardware_decode": false,
            "clipboard_enabled": true,
            "audio_enabled": true,
            "lan_direct_addr": "192.168.1.50:9901",
            "lan_direct_addrs": ["[::ffff:192.168.1.50]:9901", "10.0.0.50:9901"]
        }"#,
    )
    .expect("valid JSON");
    let cfg = req.into_ui_config(None, true, None, None);

    assert!(cfg.prefer_hardware);
    assert!(!cfg.prefer_hardware_decode);
    assert!(cfg.clipboard_enabled);
    assert!(cfg.audio_enabled);
    assert!(cfg.watch_only);
    assert!(cfg.encrypt_connection);
    assert_eq!(cfg.width, 2560);
    assert_eq!(cfg.height, 1440);
    assert_eq!(cfg.fps, 60);
    assert_eq!(cfg.bitrate_bps, 12_000_000);
    assert_eq!(
        cfg.lan_direct_addr,
        Some("192.168.1.50:9901".parse().unwrap())
    );
    assert_eq!(
        cfg.lan_direct_addrs,
        vec![
            "192.168.1.50:9901".parse().unwrap(),
            "10.0.0.50:9901".parse().unwrap(),
        ]
    );

    let req_audio_off: ConnectReq =
        serde_json::from_str(r#"{"target_id":"123456789","audio_enabled":false}"#)
            .expect("valid JSON");
    let cfg_audio_off = req_audio_off.into_ui_config(None, false, None, None);
    assert!(!cfg_audio_off.audio_enabled);
}

#[test]
fn connect_req_supports_connection_mode_tools_only_force_relay_and_debug_log_toggle() {
    use rc_client_core::app_prefs::ConnectionMode;
    let _guard = crate::LAN_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::rc_lan_discovery_stop();

    let req: ConnectReq = serde_json::from_str(
        r#"{
            "target_id": "123456789",
            "tools_only": true,
            "connection_mode": "tcp_relay",
            "encrypt_connection": false
        }"#,
    )
    .expect("valid JSON");
    assert_eq!(req.encrypt_connection, Some(false));
    let cfg = req.into_ui_config(None, false, None, None);
    assert!(
        cfg.encrypt_connection,
        "encrypt_connection must remain forced true even when legacy JSON passes false"
    );
    assert!(cfg.tools_only);
    assert_eq!(cfg.connection_mode, ConnectionMode::TcpRelay);
    assert!(cfg.force_relay);

    let req_p2p: ConnectReq = serde_json::from_str(
        r#"{"target_id":"123456789","connection_mode":"p2p_only","force_relay":false}"#,
    )
    .expect("valid JSON");
    let cfg_p2p = req_p2p.into_ui_config(None, true, None, None);
    assert_eq!(cfg_p2p.connection_mode, ConnectionMode::P2pOnly);
    assert!(!cfg_p2p.force_relay);

    crate::rc_debug_log_set_enabled(false);
}

#[test]
fn connect_req_still_refinement_follows_30m_threshold_and_explicit_override() {
    for (bps, expected) in [
        (29_999_999u32, true),
        (30_000_000u32, false),
        (36_000_000u32, false),
    ] {
        let req: ConnectReq = serde_json::from_str(&format!(
            r#"{{"target_id":"123456789","bitrate_bps":{bps}}}"#
        ))
        .unwrap();
        let cfg = req.into_ui_config(None, true, None, None);
        assert_eq!(
            cfg.still_refinement_enabled, expected,
            "bitrate_bps={bps} default mismatch"
        );
    }
    let force_on: ConnectReq = serde_json::from_str(
        r#"{"target_id":"123456789","bitrate_bps":30000000,"still_refinement_enabled":true}"#,
    )
    .unwrap();
    assert!(
        force_on
            .into_ui_config(None, true, None, None)
            .still_refinement_enabled
    );

    let force_off: ConnectReq = serde_json::from_str(
        r#"{"target_id":"123456789","bitrate_bps":14000000,"still_refinement_enabled":false}"#,
    )
    .unwrap();
    assert!(
        !force_off
            .into_ui_config(None, true, None, None)
            .still_refinement_enabled
    );
}

#[test]
fn rc_session_open_without_mtls_fails_closed_with_pki_cert_missing() {
    use crate::session::{rc_session_close, rc_session_open, rc_session_poll};
    use rc_client_core::ui_error::codes;

    let open_req = CString::new(r#"{"connect_addr":"192.0.2.1:9901"}"#).unwrap();
    let open_val = take_json(rc_session_open(open_req.as_ptr()));
    let sid = open_val["session_id"]
        .as_u64()
        .expect("rc_session_open should return session_id");

    let poll_req = CString::new(format!(r#"{{"session_id":{sid}}}"#)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let mut ended_code: Option<String> = None;
    while std::time::Instant::now() < deadline {
        let poll_val = take_json(rc_session_poll(poll_req.as_ptr()));
        if let Some(updates) = poll_val["updates"].as_array() {
            for u in updates {
                if u["kind"].as_str() == Some("ended") {
                    ended_code = u["data"]["ui_error"]["code"].as_str().map(str::to_string);
                    break;
                }
            }
        }
        if ended_code.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let _ = take_json(rc_session_close(poll_req.as_ptr()));
    assert_eq!(
        ended_code.as_deref(),
        Some(codes::PKI_CERT_MISSING),
        "rc_session_open without mTLS bundle must fail closed with PKI_CERT_MISSING"
    );
}

#[test]
fn runtime_init_and_probe_reject_plaintext_http_fail_closed() {
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp_dir =
        std::env::temp_dir().join(format!("rc-mobile-ffi-reject-http-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_json = CString::new(
        serde_json::json!({
            "server_host": "127.0.0.1",
            "use_https": false,
            "data_dir": tmp_dir.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let init_res = take_json(rc_runtime_init(init_json.as_ptr()));
    assert!(
        init_res.get("error").is_some(),
        "rc_runtime_init with use_https=false must fail closed, got {init_res}"
    );
    assert_eq!(
        init_res["ui_error"]["code"],
        serde_json::json!(codes::VALIDATION_INVALID_CONFIG)
    );
    assert!(
        !tmp_dir.exists(),
        "rc_runtime_init must fail closed before mutating filesystem state"
    );

    // Bind live local TCP listener and verify rc_server_probe with use_https=false makes zero TCP dials.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let accepted = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));
    let acc_bg = Arc::clone(&accepted);
    let stop_bg = Arc::clone(&stop);
    let srv = std::thread::spawn(move || {
        while !stop_bg.load(AtomicOrdering::Acquire) {
            if listener.accept().is_ok() {
                acc_bg.store(true, AtomicOrdering::Release);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let probe_json = CString::new(
        serde_json::json!({
            "server_host": "127.0.0.1",
            "api_port": api_port,
            "use_https": false,
        })
        .to_string(),
    )
    .unwrap();
    let probe_res = take_json(crate::auth::rc_server_probe(probe_json.as_ptr()));
    stop.store(true, AtomicOrdering::Release);
    let _ = srv.join();
    assert!(
        probe_res.get("error").is_some(),
        "rc_server_probe with use_https=false must fail closed, got {probe_res}"
    );
    assert_eq!(
        probe_res["ui_error"]["code"],
        serde_json::json!(codes::PKI_TLS_HANDSHAKE_FAILED)
    );
    assert!(
        !accepted.load(AtomicOrdering::Acquire),
        "rc_server_probe with use_https=false must never dial TCP"
    );
}

#[test]
fn runtime_login_does_not_hold_global_runtime_lock_across_blocking_http() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 1) Local TCP server accepts TLS ClientHello and stalls until released by test
    let ca_pem = crate::test_mtls::ephemeral_mtls_bundle("test").ca_cert_pem;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api_port = listener.local_addr().unwrap().port();
    let accepted = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));

    let acc_bg = Arc::clone(&accepted);
    let rel_bg = Arc::clone(&release);
    let srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 256];
            let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
            let _ = stream.read(&mut buf);
            {
                let (lock, cv) = &*acc_bg;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            let (lock, cv) = &*rel_bg;
            let mut done = lock.lock().unwrap();
            while !*done {
                done = cv.wait(done).unwrap();
            }
            // Drop socket without response so login returns cleanly
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!(
        "rc-mobile-ffi-nonblocking-login-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_json = CString::new(
        serde_json::json!({
            "external_auth": false,
            "server_host": "127.0.0.1",
            "api_port": api_port,
            "use_https": true,
            "ca_cert_pem": ca_pem,
            "data_dir": tmp_dir.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let init_res = take_json(rc_runtime_init(init_json.as_ptr()));
    assert!(init_res.get("device_pubkey_hex").is_some());

    // 2) Start blocking rc_runtime_login on background thread
    let login_thread = std::thread::spawn(|| {
        let req = CString::new(r#"{"email":"a@b.com","password":"secret"}"#).unwrap();
        take_json(rc_runtime_login(req.as_ptr()))
    });

    // Wait until HTTP request actually reached the local server
    {
        let (lock, cv) = &*accepted;
        let mut arrived = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !*arrived && Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let (g, _) = cv.wait_timeout(arrived, rem).unwrap();
            arrived = g;
        }
        assert!(*arrived, "login HTTP request should reach mock server");
    }

    // 3) Concurrent rc_runtime_status & rc_signal_status MUST return immediately without blocking!
    let t0 = Instant::now();
    let status = take_json(rc_runtime_status());
    let sig_status = take_json(rc_signal_status(std::ptr::null()));
    assert!(
        t0.elapsed() < Duration::from_millis(300),
        "rc_runtime_status / rc_signal_status must not block behind in-flight HTTP login"
    );
    assert_eq!(status["logged_in"], serde_json::json!(false));
    assert_eq!(
        sig_status["ui_error"]["code"],
        serde_json::json!(codes::SIGNAL_NOT_STARTED)
    );

    // 4) Release mock HTTP server and join
    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let _ = login_thread.join().unwrap();
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn signal_stop_returns_bounded_even_when_worker_is_stalled() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!(
        "rc-mobile-ffi-bounded-sig-stop-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_json = CString::new(
        serde_json::json!({
            "external_auth": true,
            "server_host": "127.0.0.1",
            "data_dir": tmp_dir.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let _ = take_json(rc_runtime_init(init_json.as_ptr()));

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_bg = Arc::clone(&gate);
    let provider: TokenProvider = Arc::new(move || {
        let (lock, cv) = &*gate_bg;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = cv.wait(released).unwrap();
        }
        Err(codes::AUTH_RELOGIN_REQUIRED.to_string())
    });
    let sig = SignalClientHandle::spawn_with_options(
        ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: 21116,
            use_https: true,
            ca_cert_pem: Some(crate::test_mtls::ephemeral_mtls_bundle("test").ca_cert_pem),
            ..ServerConfig::default()
        },
        "stalled-stop".into(),
        Vec::new(),
        SignalClientOptions {
            token_provider: Some(provider),
            dynamic_lan_discovery: false,
            upnp_enabled: false,
            ..SignalClientOptions::default()
        },
        |_| {},
    );
    let held = install_test_signal_for_unit_test(sig);
    drop(held); // ensure runtime holds the unique Arc
    std::thread::sleep(Duration::from_millis(20));

    let t0 = Instant::now();
    let stop_res = take_json(rc_signal_stop());
    let elapsed = t0.elapsed();
    assert_eq!(stop_res["ok"], serde_json::json!(true));
    assert!(
        elapsed < Duration::from_secs(1),
        "rc_signal_stop must be bounded via detach_and_stop, elapsed={elapsed:?}"
    );

    let (lock, cv) = &*gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn dropping_concurrent_signal_clone_after_stop_does_not_block_on_stalled_worker() {
    let _rt_guard = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let tmp_dir = std::env::temp_dir().join(format!(
        "rc-mobile-ffi-concurrent-sig-drop-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let init_json = CString::new(
        serde_json::json!({
            "external_auth": true,
            "server_host": "127.0.0.1",
            "data_dir": tmp_dir.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let _ = take_json(rc_runtime_init(init_json.as_ptr()));

    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let gate_bg = Arc::clone(&gate);
    let provider: TokenProvider = Arc::new(move || {
        let (lock, cv) = &*gate_bg;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = cv.wait(released).unwrap();
        }
        Err(codes::AUTH_RELOGIN_REQUIRED.to_string())
    });
    let sig = SignalClientHandle::spawn_with_options(
        ServerConfig {
            enabled: true,
            server_host: "127.0.0.1".to_string(),
            signal_port: 21116,
            use_https: true,
            ca_cert_pem: Some(crate::test_mtls::ephemeral_mtls_bundle("test").ca_cert_pem),
            ..ServerConfig::default()
        },
        "stalled-concurrent-drop".into(),
        Vec::new(),
        SignalClientOptions {
            token_provider: Some(provider),
            dynamic_lan_discovery: false,
            upnp_enabled: false,
            ..SignalClientOptions::default()
        },
        |_| {},
    );
    // Simulate a concurrent FFI caller (e.g. rc_signal_status / rc_runtime_connect) holding an Arc clone
    let held_clone = install_test_signal_for_unit_test(sig);
    std::thread::sleep(Duration::from_millis(20));

    // 1) rc_signal_stop must return promptly even though another caller holds an Arc clone
    let t_stop = Instant::now();
    let stop_res = take_json(rc_signal_stop());
    assert_eq!(stop_res["ok"], serde_json::json!(true));
    assert!(
        t_stop.elapsed() < Duration::from_millis(300),
        "rc_signal_stop should return promptly when another caller holds a clone"
    );

    // 2) Dropping the last Arc clone MUST ALSO return immediately via SignalClientHandle::drop
    //    (bounded via set_drop_max_wait(Some(Duration::ZERO))) instead of unbounded join()!
    let t_drop = Instant::now();
    drop(held_clone);
    assert!(
        t_drop.elapsed() < Duration::from_millis(300),
        "dropping last SignalClientHandle clone after stop must not block on stalled worker, elapsed={:?}",
        t_drop.elapsed()
    );

    let (lock, cv) = &*gate;
    *lock.lock().unwrap() = true;
    cv.notify_all();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

struct DebugLogDirResetGuard;

impl Drop for DebugLogDirResetGuard {
    fn drop(&mut self) {
        // SAFETY: 空指针恒安全清除进程级调试日志目录覆盖。
        let _ = unsafe { crate::rc_debug_log_set_dir(std::ptr::null()) };
    }
}

#[test]
fn resolve_runtime_debug_log_dir_respects_precedence_and_legacy_env_compat() {
    let data_dir = PathBuf::from("/sandbox/runtime");
    assert_eq!(
        crate::resolve_runtime_debug_log_dir(
            Some("  /sandbox/rc-core/logs  "),
            &data_dir,
            true,
            true
        ),
        Some((PathBuf::from("/sandbox/rc-core/logs"), true)),
        "explicit logs_dir must always win and mark explicit=true"
    );
    assert_eq!(
        crate::resolve_runtime_debug_log_dir(None, &data_dir, true, false),
        None,
        "must not overwrite an earlier explicit rc_debug_log_set_dir/logs_dir"
    );
    assert_eq!(
        crate::resolve_runtime_debug_log_dir(None, &data_dir, false, true),
        None,
        "must preserve legacy RC_CONFIG_DIR behavior when caller omits logs_dir"
    );
    assert_eq!(
        crate::resolve_runtime_debug_log_dir(Some("   "), &data_dir, false, false),
        Some((data_dir.join("logs"), false)),
        "blank logs_dir falls back to data_dir/logs when neither explicit nor RC_CONFIG_DIR is set"
    );
    assert_eq!(
        crate::resolve_runtime_debug_log_dir(None, &PathBuf::new(), false, false),
        None,
        "empty data_dir must not set a bogus relative logs override"
    );
}

#[test]
fn runtime_init_and_rc_debug_log_set_dir_manage_debug_log_dir_override() {
    let _lock = crate::RUNTIME_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _reset = DebugLogDirResetGuard;
    // SAFETY: 空指针清除前置覆盖。
    assert_eq!(unsafe { crate::rc_debug_log_set_dir(std::ptr::null()) }, 1);

    let base = std::env::temp_dir().join(format!(
        "rc-mobile-ffi-debug-log-dir-{}",
        std::process::id()
    ));
    let dir1 = base.join("rt1");
    let dir2 = base.join("rt2");
    let explicit_logs = base.join("explicit-logs");
    let c_api_logs = base.join("c-api-logs");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::create_dir_all(&dir2).unwrap();

    let init_dir1 = CString::new(
        serde_json::json!({
            "server_host": "127.0.0.1",
            "data_dir": dir1.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let r1 = take_json(rc_runtime_init(init_dir1.as_ptr()));
    assert!(r1["device_pubkey_hex"].is_string());

    let has_env_config_dir = std::env::var_os(rc_client_core::config_paths::ENV_CONFIG_DIR)
        .is_some_and(|v| !v.to_string_lossy().trim().is_empty());
    if !has_env_config_dir {
        assert_eq!(
            rc_client_core::debug_log::debug_log_dir(),
            dir1.join("logs")
        );

        let init_dir2 = CString::new(
            serde_json::json!({
                "server_host": "127.0.0.1",
                "data_dir": dir2.to_string_lossy(),
            })
            .to_string(),
        )
        .unwrap();
        let r2 = take_json(rc_runtime_init(init_dir2.as_ptr()));
        assert!(r2["device_pubkey_hex"].is_string());
        assert_eq!(
            rc_client_core::debug_log::debug_log_dir(),
            dir2.join("logs")
        );
    }

    // 校验失败（use_https=false）不得污染当前日志目录
    let before_failed = rc_client_core::debug_log::debug_log_dir();
    let bad_init = CString::new(
        serde_json::json!({
            "server_host": "127.0.0.1",
            "use_https": false,
            "data_dir": dir1.to_string_lossy(),
            "logs_dir": base.join("should-not-apply").to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let bad_res = take_json(rc_runtime_init(bad_init.as_ptr()));
    assert!(bad_res["error"].is_string());
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), before_failed);

    // 显式 logs_dir 优先生效，且后续不带 logs_dir 的重建不得将其冲掉
    let init_explicit = CString::new(
        serde_json::json!({
            "server_host": "127.0.0.1",
            "data_dir": dir1.to_string_lossy(),
            "logs_dir": explicit_logs.to_string_lossy(),
        })
        .to_string(),
    )
    .unwrap();
    let r_exp = take_json(rc_runtime_init(init_explicit.as_ptr()));
    assert!(r_exp["device_pubkey_hex"].is_string());
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), explicit_logs);

    let r_rebuild = take_json(rc_runtime_init(init_dir1.as_ptr()));
    assert!(r_rebuild["device_pubkey_hex"].is_string());
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), explicit_logs);

    // 独立 C ABI：设置、非法 UTF-8 拒收、再 init 不覆盖、空白串/NULL 清除
    let c_logs = CString::new(c_api_logs.to_string_lossy().as_ref()).unwrap();
    // SAFETY: `c_logs` 为有效 NUL 结尾 UTF-8 C 字符串。
    assert_eq!(unsafe { crate::rc_debug_log_set_dir(c_logs.as_ptr()) }, 1);
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), c_api_logs);

    let invalid_utf8: [u8; 3] = [0xff, 0xfe, 0x00];
    // SAFETY: `invalid_utf8` 以 NUL 结尾，用于验证非 UTF-8 拒收且不修改现有目录。
    assert_eq!(
        unsafe { crate::rc_debug_log_set_dir(invalid_utf8.as_ptr().cast()) },
        0
    );
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), c_api_logs);

    let r_after_c = take_json(rc_runtime_init(init_dir1.as_ptr()));
    assert!(r_after_c["device_pubkey_hex"].is_string());
    assert_eq!(rc_client_core::debug_log::debug_log_dir(), c_api_logs);

    let blank = CString::new("   ").unwrap();
    // SAFETY: `blank` 为有效 NUL 结尾空白字符串，应清除覆盖。
    assert_eq!(unsafe { crate::rc_debug_log_set_dir(blank.as_ptr()) }, 1);
    assert_eq!(
        rc_client_core::debug_log::debug_log_dir(),
        rc_client_core::config_paths::logs_dir()
    );

    let _ = std::fs::remove_dir_all(&base);
}
