use super::*;
use std::ffi::CStr;
use std::sync::atomic::AtomicUsize;

#[test]
fn init_is_idempotent() {
    assert_eq!(rc_apple_media_init(), 1);
    assert_eq!(rc_apple_media_init(), 1);
}

#[test]
fn init_once_failure_never_returns_fake_success_on_retry() {
    let cell: OnceLock<bool> = OnceLock::new();
    let calls = AtomicUsize::new(0);
    assert_eq!(
        init_once_with(&cell, || {
            calls.fetch_add(1, Ordering::SeqCst);
            false
        }),
        0
    );
    assert_eq!(
        init_once_with(&cell, || {
            calls.fetch_add(1, Ordering::SeqCst);
            true
        }),
        0,
        "failed init must keep returning 0 instead of fake success"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn init_once_serializes_concurrent_callers_until_registration_completes() {
    let cell = Arc::new(OnceLock::<bool>::new());
    let completed = Arc::new(AtomicBool::new(false));

    let c1 = Arc::clone(&cell);
    let done1 = Arc::clone(&completed);
    let t1 = std::thread::spawn(move || {
        init_once_with(&c1, || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            done1.store(true, Ordering::Release);
            true
        })
    });

    std::thread::sleep(std::time::Duration::from_millis(5));
    let res2 = init_once_with(&cell, || true);
    assert_eq!(res2, 1);
    assert!(
        completed.load(Ordering::Acquire),
        "concurrent caller must not observe success before registration completes"
    );
    assert_eq!(t1.join().unwrap(), 1);
}

#[test]
fn frame_take_empty_returns_empty_object() {
    let ptr = rc_apple_media_frame_take();
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    let _: serde_json::Value = serde_json::from_str(&s).unwrap();
    unsafe { rc_apple_media_string_free(ptr) };
}

#[test]
fn format_frame_json_produces_valid_single_alloc_json() {
    let frame = RcAppleFrame {
        ptr: 0x1234_5678,
        width: 1920,
        height: 1080,
        seq: 42,
    };
    let ptr = format_frame_json_c_string(frame);
    assert!(!ptr.is_null());
    let raw = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { rc_apple_media_string_free(ptr) };
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(val["ptr"], 0x1234_5678u64);
    assert_eq!(val["width"], 1920);
    assert_eq!(val["height"], 1080);
    assert_eq!(val["seq"], 42);
}

#[test]
fn frame_take_raw_handles_null_and_empty() {
    unsafe {
        assert!(!rc_apple_media_frame_take_raw(std::ptr::null_mut()));
        let mut out = RcAppleFrame::default();
        while rc_apple_media_frame_take_raw(&mut out) {
            rc_apple_media_frame_release(out.ptr);
        }
        assert!(!rc_apple_media_frame_take_raw(&mut out));
    }
}

#[test]
fn stats_returns_valid_json_with_expected_keys() {
    let ptr = rc_apple_media_stats();
    assert!(!ptr.is_null());
    let raw = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_string();
    unsafe { rc_apple_media_string_free(ptr) };
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(val["presented_cvpb"].is_u64());
    assert!(val["presented_cpu"].is_u64());
    assert!(val["taken"].is_u64());
}

#[test]
fn asymmetric_capabilities_and_av1_decoder_factory() {
    let provider = AppleMediaProvider;

    let enc_caps = provider.encode_capabilities();
    assert!(
        enc_caps.is_empty(),
        "iOS/Apple 纯主控媒体提供者不应虚报硬件编码能力，实际 {enc_caps:?}"
    );

    let dec_caps = provider.decode_capabilities();
    assert!(
        dec_caps
            .iter()
            .any(|c| c.codec == Codec::H264 && c.hardware),
        "解码能力必须包含 H.264 硬解"
    );
    if provider.supports_hevc() {
        assert!(
            dec_caps
                .iter()
                .any(|c| c.codec == Codec::Hevc && c.hardware),
            "支持 HEVC 时解码能力必须包含 HEVC 硬解"
        );
    }
    let av1_cap = dec_caps.iter().find(|c| c.codec == Codec::Av1);
    if provider.supports_av1_decode() {
        let cap = av1_cap.expect("支持 AV1 硬解时必须上报 AV1 解码能力");
        assert!(cap.hardware);
        assert!(cap.screen_content_tools);
    } else {
        assert!(
            av1_cap.is_none(),
            "不支持 AV1 硬解的设备（如 M1/M2）不得上报 AV1 解码能力"
        );
    }

    let h264_res = provider.create_decoder(&PipelineConfig {
        codec: Codec::H264,
        ..PipelineConfig::default()
    });
    assert!(h264_res.is_ok());

    let av1_res = provider.create_decoder(&PipelineConfig {
        codec: Codec::Av1,
        ..PipelineConfig::default()
    });
    if provider.supports_av1_decode() {
        assert!(av1_res.is_ok());
    } else {
        assert!(matches!(av1_res, Err(Error::Decoder(_))));
    }
}

#[test]
fn apple_media_hooks_resolve_system_proxy_returns_valid_or_none() {
    use rc_client_core::platform::ClientPlatformHooks;
    let hooks = AppleMediaHooks;
    if let Some(cfg) = hooks.resolve_system_proxy() {
        assert!(cfg.validate().is_ok());
    }
}

#[test]
fn codec_evidence_snapshot_and_attempt_factory_are_honest() {
    let provider = AppleMediaProvider;
    let snap = provider.codec_evidence_snapshot();
    assert_eq!(snap.encode.len(), 3);
    assert_eq!(snap.decode.len(), 3);

    for codec in CodecEvidenceSnapshot::ALL_CODECS {
        let enc = snap.encode_for(codec).expect("encode evidence present");
        assert_eq!(enc.support, rc_pipeline::CodecSupportState::Unsupported);
        assert!(!enc.has_candidate);
        assert_eq!(enc.reason, CodecRestrictionReason::NoImplementation);

        let enc_err = provider.create_encoder_for_attempt(
            &PipelineConfig {
                codec,
                ..PipelineConfig::default()
            },
            &CodecAttemptPolicy::manual(true, 1),
        );
        assert!(matches!(enc_err, Err(Error::Encoder(_))));
    }

    let h264_ev = snap.decode_for(Codec::H264).expect("h264 decode evidence");
    assert_eq!(h264_ev.support, rc_pipeline::CodecSupportState::Supported);
    assert!(h264_ev.has_candidate);
    let expected_h264_accel = if provider.supports_h264_hardware_decode() {
        CodecAccelerationEvidence::DeclaredHardware
    } else {
        CodecAccelerationEvidence::Software
    };
    assert_eq!(h264_ev.acceleration, expected_h264_accel);
    assert!(!provider.supports_hevc_encode());
    assert_eq!(provider.supports_hevc_decode(), provider.supports_hevc());

    let created = provider
        .create_decoder_for_attempt(
            &PipelineConfig {
                codec: Codec::H264,
                ..PipelineConfig::default()
            },
            &CodecAttemptPolicy::manual(false, 2),
        )
        .expect("h264 decoder attempt should succeed");
    assert_eq!(created.label, "videotoolbox");
    assert_eq!(created.acceleration, expected_h264_accel);

    let av1_ev = snap.decode_for(Codec::Av1).expect("av1 decode evidence");
    if provider.supports_av1_decode() {
        assert_eq!(av1_ev.support, rc_pipeline::CodecSupportState::Supported);
        assert_eq!(
            av1_ev.acceleration,
            CodecAccelerationEvidence::VerifiedHardware
        );
    } else {
        assert_eq!(av1_ev.support, rc_pipeline::CodecSupportState::Unsupported);
        assert!(!av1_ev.has_candidate);
    }
}

#[test]
fn apple_media_provider_reports_client_clock_wrap_only() {
    let provider = AppleMediaProvider;
    assert!(provider.supports_client_clock_wrap());
    assert!(!provider.supports_host_clock_wrap());
}
