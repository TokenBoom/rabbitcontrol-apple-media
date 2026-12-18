use super::*;

/// 坑 #7：bitstream_format 与编码端声明不符时，构造期报错且信息指明
/// 两种封装（AVCC 输入不能喂给本解码器）。
#[test]
fn config_rejects_mismatched_bitstream_format() {
    let err = VtDecoderConfig {
        bitstream_format: BitstreamFormat::Avcc,
        ..VtDecoderConfig::default()
    }
    .validate()
    .expect_err("AVCC 声明必须被拒");
    assert!(
        matches!(&err, rc_types::Error::InvalidConfig(msg)
            if msg.contains("annexb") && msg.contains("avcc")),
        "错误信息必须同时点出期望（annexb）与实际（avcc），实际 {err:?}"
    );
    // 合法配置（默认）通过；零上限被拒。
    assert!(VtDecoderConfig::default().validate().is_ok());
    let zero = VtDecoderConfig {
        max_resolution: Resolution::new(0, 1080),
        ..VtDecoderConfig::default()
    }
    .validate()
    .expect_err("零分辨率必须被拒");
    assert!(matches!(zero, rc_types::Error::InvalidConfig(_)));
}

/// D4 语义（纯状态机）：初始断链；IDR 重建；断链后粘住直到下一个 IDR。
#[test]
fn ref_chain_gate_need_keyframe_semantics() {
    let mut gate = RefChainGate::new();
    assert!(!gate.is_ok(), "首个 IDR 之前链必然断裂");
    gate.break_chain();
    assert!(!gate.is_ok(), "断链是幂等的");
    gate.mark_idr_decoded();
    assert!(gate.is_ok(), "解出 IDR 后链重建");
    gate.break_chain();
    assert!(!gate.is_ok(), "解码失败/跳帧重新断链");
    gate.mark_idr_decoded();
    assert!(gate.is_ok(), "恢复路径：下一个 IDR");
}

/// 无 GPU 的 macOS 单元测试：构造不碰 FFI、链断早退不碰 FFI——整个测试
/// 不创建任何 VideoToolbox 会话（纯逻辑路径全覆盖）。
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod gates_no_gpu {
    use crate::*;
    use rc_decode::{DecodeOutput, Decoder};
    use rc_types::{Error, FrameKind, Timestamp};

    /// 拼一段合法 Annex-B 单 NAL 帧（头字节由调用方给）。
    fn frame_of(header: u8) -> Vec<u8> {
        let mut v = vec![0x00, 0x00, 0x00, 0x01];
        v.push(header);
        v.extend_from_slice(&[0x42; 8]);
        v
    }

    /// D4（入口段）+ 畸形拒绝 + deadline 语义：首个 IDR 之前 P 帧返回
    /// NeedKeyframe 并置位标志；不带参数集的 IDR 无法引导 → 同样
    /// NeedKeyframe；畸形输入与 kind 谎报在进任何 FFI 之前被拒；预计完成
    /// 超过截止 → Timeout 且不消耗帧号。
    #[test]
    fn decoder_gates_before_first_idr_and_malformed_input() {
        let mut dec = VtDecoder::new(VtDecoderConfig::default()).expect("默认配置合法");
        assert!(dec.needs_keyframe(), "从未解出 IDR：初始即缺关键帧");

        // P 帧（合法 Annex-B、非 IDR slice）：NeedKeyframe，不 panic（D4）。
        match dec
            .decode(&frame_of(0x41), FrameKind::P, Timestamp(10_000_000))
            .expect("缺参考不是错误")
        {
            DecodeOutput::NeedKeyframe => {}
            other => panic!("缺参考的 P 帧应返回 NeedKeyframe，实际 {other:?}"),
        }
        assert!(dec.needs_keyframe());

        // 畸形输入（非起始码开头 / 空输入）：丢帧断链、记录日志并返回可恢复 NeedKeyframe，绝不升级为 fatal！
        for garbage in [vec![0x00, 0x65, 1, 2], Vec::new()] {
            let before_drops = dec.invalid_frame_drops();
            let out = dec
                .decode(&garbage, FrameKind::P, Timestamp(10_000_000))
                .expect("单帧畸形输入不得升级为致命错误");
            assert!(matches!(out, DecodeOutput::NeedKeyframe), "实际 {out:?}");
            assert!(dec.needs_keyframe());
            assert_eq!(dec.invalid_frame_drops(), before_drops + 1);
            // 2-deep submit_decode 路径同样可恢复，不杀死解码线程。
            let sub = dec
                .submit_decode(10, &garbage, FrameKind::P, Timestamp(10_000_000))
                .expect("submit_decode 遇单帧畸形不得升级为致命错误");
            assert_eq!(sub, rc_decode::DecodeSubmitStatus::NeedKeyframe);
        }

        // kind 谎报：声明 IDR 但无 IDR slice / 声明 P 但含 IDR slice -> 丢帧断链返 NeedKeyframe，不终止会话。
        let before_drops = dec.invalid_frame_drops();
        assert!(matches!(
            dec.decode(&frame_of(0x41), FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(&frame_of(0x65), FrameKind::P, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert_eq!(dec.invalid_frame_drops(), before_drops + 2);
        assert!(dec.needs_keyframe());

        // 不带参数集的 IDR（无会话可沿用）：无法引导 → NeedKeyframe。
        match dec
            .decode(&frame_of(0x65), FrameKind::Idr, Timestamp(10_000_000))
            .expect("无法引导不是错误（请求关键帧即可恢复）")
        {
            DecodeOutput::NeedKeyframe => {}
            other => panic!("无从建会话的 IDR 应返回 NeedKeyframe，实际 {other:?}"),
        }
        assert!(dec.needs_keyframe());

        // deadline 预检：截止时刻小于预估完成时刻 → Timeout，且不消耗帧号。
        let before = dec.submitted_frames();
        let err = dec
            .decode(&frame_of(0x41), FrameKind::P, Timestamp(1_000))
            .expect_err("预计完成超过截止必须超时");
        assert!(matches!(err, Error::Timeout(_)), "实际 {err:?}");
        assert_eq!(dec.submitted_frames(), before, "超时路径不消耗帧号");

        // flush：无缓冲，恒 Ok。
        dec.flush().expect("进一出一的实现没有缓冲");
    }

    #[test]
    fn hevc_decoder_gates_and_config_validation() {
        assert!(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_ok());
        assert!(VtDecoderConfig {
            codec: Codec::Av1,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_err());

        let mut dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        })
        .expect("HEVC 配置合法");
        assert!(dec.needs_keyframe());

        // HEVC TRAIL_R (nal_type 1 -> byte0 = 0x02) + layer/tid byte1 = 0x01
        let hevc_p = vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x42, 0x43];
        // HEVC IDR_W_RADL (nal_type 19 -> byte0 = 0x26) + byte1 = 0x01
        let hevc_idr = vec![0x00, 0x00, 0x00, 0x01, 0x26, 0x01, 0x42, 0x43];

        assert!(matches!(
            dec.decode(&hevc_p, FrameKind::P, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(&hevc_idr, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        // kind 谎报与截断短 NAL：丢帧断链并请求关键帧，绝不升级为致命错误终止会话。
        let before_drops = dec.invalid_frame_drops();
        assert!(matches!(
            dec.decode(&hevc_p, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(&hevc_idr, FrameKind::P, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(
                &[0x00, 0x00, 0x00, 0x01, 0x26],
                FrameKind::Idr,
                Timestamp(10_000_000)
            ),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert_eq!(dec.invalid_frame_drops(), before_drops + 3);
        assert!(dec.needs_keyframe());

        // 2-deep 流水线解码门禁：支持流水线、未见 IDR 时 submit_decode 返回 NeedKeyframe。
        assert!(dec.supports_pipelined_decode());
        assert_eq!(dec.in_flight_count(), 0);
        assert!(matches!(
            dec.submit_decode(1, &hevc_p, FrameKind::P, Timestamp(10_000_000)),
            Ok(rc_decode::DecodeSubmitStatus::NeedKeyframe)
        ));
        assert!(matches!(
            dec.submit_decode(2, &hevc_idr, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(rc_decode::DecodeSubmitStatus::NeedKeyframe)
        ));
        assert_eq!(dec.in_flight_count(), 0);
        assert!(dec
            .recv_decoded(std::time::Duration::ZERO)
            .expect("无在途帧返回 Ok(None)")
            .is_none());
    }

    #[test]
    fn advance_clock_span_does_not_double_count_overlapping_pipelined_frames() {
        let mut dec = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_micros(1_500);
        let t2_start = t0 + std::time::Duration::from_micros(200);
        let t2_done = t0 + std::time::Duration::from_micros(2_000);

        let ts1 = dec.advance_clock_span(t0, t1);
        let ts2 = dec.advance_clock_span(t2_start, t2_done);
        assert_eq!(ts1.0, 1_500, "首帧应计入完整 1500us");
        assert_eq!(
            ts2.0, 2_000,
            "重叠帧仅计入非重叠增量 500us（总计 2000us），不得双算为 3300us"
        );
    }

    #[test]
    fn av1_config_validation_probe_and_decoder_gates() {
        // 1) 动态硬件 AV1 探测可安全调用（M1/M2 返回 false，M3/M4/A17 Pro+ 返回 true，绝不崩溃）。
        let hw_av1 = supports_hardware_av1_decode();

        // 2) 配置校验：AV1 必须匹配 BitstreamFormat::Obu；H264/HEVC 拒绝 Obu。
        assert!(VtDecoderConfig {
            codec: Codec::Av1,
            bitstream_format: BitstreamFormat::Obu,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_ok());
        assert!(VtDecoderConfig {
            codec: Codec::Av1,
            bitstream_format: BitstreamFormat::AnnexB,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_err());
        assert!(VtDecoderConfig {
            codec: Codec::Av1,
            bitstream_format: BitstreamFormat::Avcc,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_err());
        assert!(VtDecoderConfig {
            codec: Codec::H264,
            bitstream_format: BitstreamFormat::Obu,
            ..VtDecoderConfig::default()
        }
        .validate()
        .is_err());

        // 3) 门禁与无 GPU/不支持硬件行为验证。
        let mut dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Av1,
            bitstream_format: BitstreamFormat::Obu,
            ..VtDecoderConfig::default()
        })
        .expect("AV1 OBU 配置合法");
        assert!(dec.needs_keyframe());
        assert!(dec.supports_pipelined_decode());

        // 构造单 OBU 帧：OBU_FRAME (type=6, has_size=1 -> header=0x32)
        // INTER_FRAME: show_existing=0, frame_type=1 -> payload[0] = 0x20
        let av1_p = vec![0x32, 0x03, 0x20, 0x11, 0x22];
        // KEY_FRAME（无 Sequence Header）: show_existing=0, frame_type=0 -> payload[0] = 0x10
        let av1_idr_no_seq = vec![0x32, 0x03, 0x10, 0x33, 0x44];

        // 首个 IDR 之前 P 帧 -> NeedKeyframe
        assert!(matches!(
            dec.decode(&av1_p, FrameKind::P, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        // 无 Sequence Header 的关键帧（无会话可沿用）-> NeedKeyframe
        assert!(matches!(
            dec.decode(&av1_idr_no_seq, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        // kind 谎报、畸形 OBU（forbidden bit = 1）及缺 size field 的 OBU：均降级为可恢复 NeedKeyframe，不杀会话。
        let before_drops = dec.invalid_frame_drops();
        assert!(matches!(
            dec.decode(&av1_p, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(&av1_idr_no_seq, FrameKind::P, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(matches!(
            dec.decode(&[0xb2, 0x01, 0x00], FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        // 缺 obu_has_size_field (0x30 = OBU_FRAME, has_size=0) 同样丢帧请求关键帧而非终止会话。
        assert!(matches!(
            dec.decode(&[0x30, 0x10, 0xaa], FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert_eq!(dec.invalid_frame_drops(), before_drops + 4);
        // deadline 预检超时
        assert!(matches!(
            dec.decode(&av1_p, FrameKind::P, Timestamp(1_000)),
            Err(Error::Timeout(_))
        ));

        // 带合法 Sequence Header + KEY_FRAME：
        // - 超出 max_resolution 在进 FFI 前拦截并返可恢复 NeedKeyframe（不杀会话）；
        // - 在不支持 AV1 硬解的机器（如 M1/M2）上仍明确返回 Error::Decoder 供上层触发 codec 降级。
        let seq_payload = crate::av1_obu::tests_helper_seq_payload(1920, 1080, 8, 0, false);
        let mut idr_with_seq = Vec::new();
        idr_with_seq.push((crate::av1_obu::OBU_SEQUENCE_HEADER << 3) | 0x02);
        crate::av1_obu::write_leb128(seq_payload.len() as u32, &mut idr_with_seq);
        idr_with_seq.extend_from_slice(&seq_payload);
        idr_with_seq.extend_from_slice(&av1_idr_no_seq);

        let mut small_dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Av1,
            bitstream_format: BitstreamFormat::Obu,
            max_resolution: Resolution::new(1280, 720),
        })
        .expect("small AV1 config valid");
        assert!(matches!(
            small_dec.decode(&idr_with_seq, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert_eq!(small_dec.invalid_frame_drops(), 1);
        assert!(small_dec.needs_keyframe());

        if !hw_av1 {
            let err = dec
                .decode(&idr_with_seq, FrameKind::Idr, Timestamp(10_000_000))
                .expect_err("不支持 AV1 硬解的设备必须明确返回错误");
            assert!(
                matches!(err, Error::Decoder(ref msg) if msg.contains("AV1")),
                "期望 Error::Decoder(AV1 unsupported)，实际 {err:?}"
            );
        }
    }

    #[test]
    fn custom_block_buffer_zero_copy_recycles_box_and_vec_without_arc_cycle() {
        let pool = crate::ffi::block_buf::new_buffer_pool();
        let mut owned = crate::ffi::block_buf::new_scratch_block();
        owned.buf.reserve(4096);
        owned.buf.extend_from_slice(&[0xABu8; 512]);
        let box_addr = (&*owned as *const crate::ffi::block_buf::OwnedBlock) as usize;
        let vec_addr = owned.buf.as_ptr() as usize;

        let block = crate::ffi::block_buf::create_block_buffer_owned(owned, &pool)
            .expect("create_block_buffer_owned should succeed");
        assert!(pool.lock().unwrap().is_empty());
        assert_eq!(
            std::sync::Arc::strong_count(&pool),
            2,
            "在途 CMBlockBuffer 应持有 1 份 pool Arc"
        );
        drop(block);

        assert_eq!(
            std::sync::Arc::strong_count(&pool),
            1,
            "回收入池后 OwnedBlock 必须拆掉 pool 引用，杜绝 Arc 循环引用泄漏"
        );
        let reused = crate::ffi::block_buf::take_scratch_block(&pool);
        assert_eq!(
            (&*reused as *const crate::ffi::block_buf::OwnedBlock) as usize,
            box_addr,
            "释放后 Box<OwnedBlock> 外壳地址应原样复用（零每帧 Box 堆分配）"
        );
        assert_eq!(
            reused.buf.as_ptr() as usize,
            vec_addr,
            "释放后 Vec<u8> 底层缓冲地址应原样复用"
        );
        assert_eq!(reused.buf.len(), 0);
        assert!(reused.buf.capacity() >= 4096);

        // 空样本缓冲拒绝并归还池中（无泄漏）。
        assert!(
            crate::ffi::block_buf::create_block_buffer_owned(reused, &pool).is_err(),
            "空样本缓冲应明确拒绝"
        );
        assert_eq!(std::sync::Arc::strong_count(&pool), 1);
        assert_eq!(pool.lock().unwrap().len(), 1);
    }

    #[test]
    fn optional_decoder_property_symbols_resolve_safely() {
        let k2 = crate::ffi::block_buf::optional_output_pool_min_buffers_key();
        let k3 = crate::ffi::block_buf::optional_allow_dim_change_key();
        assert_eq!(
            k2,
            crate::ffi::block_buf::optional_output_pool_min_buffers_key()
        );
        assert_eq!(k3, crate::ffi::block_buf::optional_allow_dim_change_key());
    }

    #[test]
    fn parseable_frame_with_corrupt_h264_and_hevc_param_sets_recovers_without_fatal() {
        // Issue #4 验收核心：注入“可按 Annex-B 切分但参数集内容非法”的帧：
        // CMVideoFormatDescriptionCreateFrom{H264,HEVC}ParameterSets 失败不得升级为致命 Error，
        // 必须丢帧、记日志并返回 NeedKeyframe。
        let mut h264_dec = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        let sps_bad = [0x67, 0x42, 0x00, 0x1e, 0x9a];
        let pps_bad = [0x68, 0xce, 0x3c, 0x80];
        let idr_slice = [0x65, 0x88, 0x84, 0x21, 0x00];

        let mut bad_h264_idr = Vec::new();
        for nal in [&sps_bad[..], &pps_bad[..], &idr_slice[..]] {
            bad_h264_idr.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            bad_h264_idr.extend_from_slice(nal);
        }
        let out = h264_dec
            .decode(&bad_h264_idr, FrameKind::Idr, Timestamp(10_000_000))
            .expect("损坏 H.264 参数集不得终止整条会话");
        assert!(matches!(out, DecodeOutput::NeedKeyframe));
        assert!(h264_dec.needs_keyframe());
        assert_eq!(h264_dec.invalid_frame_drops(), 1);
        assert_eq!(h264_dec.submitted_frames(), 0, "未建会话不应消耗提交帧号");

        // 2-deep submit_decode 路径同样可恢复。
        let sub = h264_dec
            .submit_decode(1, &bad_h264_idr, FrameKind::Idr, Timestamp(10_000_000))
            .expect("submit_decode 遇损坏 H.264 参数集不得终止会话");
        assert_eq!(sub, rc_decode::DecodeSubmitStatus::NeedKeyframe);
        assert_eq!(h264_dec.invalid_frame_drops(), 2);

        // HEVC 损坏 VPS/SPS/PPS 同理：走可恢复 NeedKeyframe，不杀会话。
        let mut hevc_dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        })
        .expect("HEVC 配置合法");
        let mut bad_hevc_idr = Vec::new();
        for nal in [
            &[0x40, 0x01, 0xaa][..], // VPS
            &[0x42, 0x01, 0xbb][..], // SPS
            &[0x44, 0x01, 0xcc][..], // PPS
            &[0x26, 0x01, 0xdd][..], // IDR_W_RADL
        ] {
            bad_hevc_idr.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            bad_hevc_idr.extend_from_slice(nal);
        }
        assert!(matches!(
            hevc_dec.decode(&bad_hevc_idr, FrameKind::Idr, Timestamp(10_000_000)),
            Ok(DecodeOutput::NeedKeyframe)
        ));
        assert!(hevc_dec.needs_keyframe());
        assert_eq!(hevc_dec.invalid_frame_drops(), 1);
    }

    #[test]
    fn pipelined_chain_break_epoch_prevents_older_in_flight_idr_from_masking_bad_frame() {
        // 回归 R3：帧 1（submit_id=1，合法 IDR）在途时，帧 2（畸形 P 帧）在 submit_decode 被丢弃断链；
        // 随后帧 1 回调完成不得错误恢复参考链（仅晚于断链水位的 submit_id=2 新 IDR 才恢复）。
        let mut dec = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        dec.test_advance_frame_id(1);
        let sub = dec
            .submit_decode(2, &[0x00, 0x65, 0x01], FrameKind::P, Timestamp(10_000_000))
            .expect("坏帧不得致命");
        assert_eq!(sub, rc_decode::DecodeSubmitStatus::NeedKeyframe);
        assert!(
            !dec.test_apply_idr_completion_epoch(1),
            "早于坏帧断链水位的旧在途 IDR（submit_id=1）不得恢复参考链"
        );
        assert!(dec.needs_keyframe());
        assert!(
            dec.test_apply_idr_completion_epoch(2),
            "晚于断链水位的新 IDR（submit_id=2）必须恢复参考链"
        );
        assert!(!dec.needs_keyframe());
    }

    #[test]
    fn submit_failure_p_frame_recovers_and_idr_escalates_only_after_threshold() {
        let mut dec = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        let now = std::time::Instant::now();
        // P 帧提交失败（含 session_invalid）直接可恢复 NeedKeyframe，不终止会话。
        let p_res = dec.handle_decode_failure(
            crate::ffi::DecodeFailure::Failed {
                msg: "OSStatus -12903".into(),
                session_invalid: true,
            },
            false,
            false,
            now,
            now,
        );
        assert!(matches!(p_res, Ok(DecodeOutput::NeedKeyframe)));
        assert!(dec.needs_keyframe());

        // IDR 提交失败前 4 次走 NeedKeyframe 恢复，第 5 次才上升为致命 Error::Decoder。
        for attempt in 1..5u32 {
            let res = dec.handle_decode_failure(
                crate::ffi::DecodeFailure::Failed {
                    msg: format!("submit fail #{attempt}"),
                    session_invalid: false,
                },
                true,
                false,
                now,
                now,
            );
            assert!(matches!(res, Ok(DecodeOutput::NeedKeyframe)));
        }
        let err = dec
            .handle_decode_failure(
                crate::ffi::DecodeFailure::Failed {
                    msg: "submit fail #5".into(),
                    session_invalid: false,
                },
                true,
                false,
                now,
                now,
            )
            .expect_err("连续 5 次 IDR 提交失败必须上升为致命错误");
        assert!(err.is_fatal());

        // STAB-P0-12 回归：连续 5 次失败后 flush() 必须重置失败计数并允许下一次恢复重试
        // （不再永久卡死在 fatal 4Hz IDR 风暴）。
        dec.flush().expect("flush 应成功");
        let after_flush = dec.handle_decode_failure(
            crate::ffi::DecodeFailure::Callback("transient after wake".into()),
            true,
            false,
            now,
            now,
        );
        assert!(
            matches!(after_flush, Ok(DecodeOutput::NeedKeyframe)),
            "flush 后应恢复为可重试 NeedKeyframe，而非立刻致命失败"
        );
    }

    #[test]
    fn idr_frame_dropped_flag_returns_recoverable_need_keyframe_not_fatal() {
        // 审计 P0-2 反例：有效 HEVC IDR 触发 VideoToolbox kVTDecodeInfo_FrameDropped 回调。
        // 修复前：忽略 info_flags，把 IDR 丢帧判为致命 Error::Decoder 杀死解码线程。
        // 修复后：明确归类为 DecodeFailure::FrameDropped，返回 Ok(DecodeOutput::NeedKeyframe)
        // 并置位 needs_keyframe()，绝不返回 fatal Err。
        let failure = crate::ffi::classify_callback_status(
            1,
            0,
            crate::ffi::K_VT_DECODE_INFO_FRAME_DROPPED,
            false,
        )
        .expect_err("FrameDropped 必须归类为失败");
        assert!(matches!(
            failure,
            crate::ffi::DecodeFailure::FrameDropped(_)
        ));

        let mut dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        })
        .expect("HEVC 配置合法");
        let now = std::time::Instant::now();
        let res = dec.handle_decode_failure(
            failure,
            true, // IDR 帧
            false,
            now,
            now + std::time::Duration::from_millis(2),
        );
        assert!(
            matches!(res, Ok(DecodeOutput::NeedKeyframe)),
            "IDR 触发 FrameDropped 必须返回可恢复 NeedKeyframe 而非致命错，实际 {res:?}"
        );
        assert!(dec.needs_keyframe(), "丢弃 IDR 后必须继续请求新关键帧");
    }

    #[test]
    fn transient_idr_callback_error_recovers_before_persistent_fatal_threshold() {
        // 瞬态 IDR 回调错（如单帧损坏/会话失效）前 4 次应返回可恢复 NeedKeyframe 供重建，
        // 仅在连续 5 次失败后才上升为致命 Error::Decoder。
        let mut dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        })
        .expect("HEVC 配置合法");
        let now = std::time::Instant::now();
        for attempt in 1..5u32 {
            let f = crate::ffi::classify_callback_status(u64::from(attempt), -12909, 0, false)
                .unwrap_err();
            let res = dec.handle_decode_failure(
                f,
                true,
                false,
                now,
                now + std::time::Duration::from_millis(1),
            );
            assert!(
                matches!(res, Ok(DecodeOutput::NeedKeyframe)),
                "第 {attempt} 次瞬态 IDR 回调错应走可恢复 NeedKeyframe，实际 {res:?}"
            );
            assert!(dec.needs_keyframe());
        }
        let f5 = crate::ffi::classify_callback_status(5, -12909, 0, false).unwrap_err();
        let err = dec
            .handle_decode_failure(
                f5,
                true,
                false,
                now,
                now + std::time::Duration::from_millis(1),
            )
            .expect_err("连续 5 次 IDR 回调错必须上升为致命错误");
        assert!(err.is_fatal());
    }

    #[test]
    fn async_decode_budget_skips_late_present_without_breaking_dpb() {
        // 仅在“非 IDR 且后方已有更新在途帧”时跳过超时 P 帧呈现，绝不跳过恢复 IDR 或静止前末帧。
        assert!(VtDecoder::should_skip_late_async_present(
            std::time::Duration::from_millis(40),
            std::time::Duration::from_millis(10),
            false,
            true,
        ));
        assert!(
            !VtDecoder::should_skip_late_async_present(
                std::time::Duration::from_millis(40),
                std::time::Duration::from_millis(10),
                true,
                true,
            ),
            "恢复 IDR 即使超时也必须上屏，绝不跳过"
        );
        assert!(
            !VtDecoder::should_skip_late_async_present(
                std::time::Duration::from_millis(40),
                std::time::Duration::from_millis(10),
                false,
                false,
            ),
            "队列中无更新帧（末帧）时绝不跳过呈现，避免停留在旧画面"
        );
        assert!(!VtDecoder::should_skip_late_async_present(
            std::time::Duration::from_millis(2),
            std::time::Duration::from_millis(10),
            false,
            true,
        ));
        assert!(!VtDecoder::should_skip_late_async_present(
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
            false,
            true,
        ));
    }

    #[test]
    fn h264_oversized_sps_with_scaling_matrix_is_rejected_recoverably_before_vt() {
        // 回归 #2.2 + #1：带 seq_scaling_matrix_present_flag=1 的 High Profile 4K (3840x2160) SPS
        // 喂给 max_resolution=1280x720 的解码器：必须被尺寸上限拦截（绝不静默跳过建会话），
        // 且降级为可恢复 NeedKeyframe（绝不升级为 fatal 终止会话）。
        let mut sps_bits = Vec::new();
        let mut cur: u8 = 0;
        let mut bit_cnt: u8 = 0;
        let mut push_bits = |val: u32, n: u8| {
            for i in (0..n).rev() {
                cur = (cur << 1) | (((val >> i) & 1) as u8);
                bit_cnt += 1;
                if bit_cnt == 8 {
                    sps_bits.push(cur);
                    cur = 0;
                    bit_cnt = 0;
                }
            }
        };
        let push_ue = |v: u32, push: &mut dyn FnMut(u32, u8)| {
            let mut k = 0u8;
            while ((v + 1) >> k) > 1 {
                k += 1;
            }
            push(0, k);
            push(1, 1);
            if k > 0 {
                push(v + 1, k);
            }
        };
        push_bits(100, 8); // High profile
        push_bits(0, 8);
        push_bits(51, 8);
        push_ue(0, &mut push_bits); // sps_id
        push_ue(1, &mut push_bits); // chroma_format_idc = 1 (4:2:0)
        push_ue(0, &mut push_bits); // bit_depth_luma
        push_ue(0, &mut push_bits); // bit_depth_chroma
        push_bits(0, 1); // qpprime_y_zero_transform_bypass
        push_bits(1, 1); // seq_scaling_matrix_present_flag = 1
        for _ in 0..8 {
            push_bits(0, 1); // 8 lists absent
        }
        push_ue(0, &mut push_bits); // log2_max_frame_num
        push_ue(2, &mut push_bits); // poc_type = 2
        push_ue(1, &mut push_bits); // max_num_ref_frames
        push_bits(0, 1);
        push_ue(239, &mut push_bits); // 3840
        push_ue(134, &mut push_bits); // 2160
        push_bits(1, 1); // frame_mbs_only
        push_bits(1, 1); // direct_8x8
        push_bits(0, 1); // no crop
        if bit_cnt > 0 {
            sps_bits.push(cur << (8 - bit_cnt));
        }

        let mut sps_nal = vec![0x67];
        sps_nal.extend_from_slice(&sps_bits);
        assert_eq!(crate::h264::sps_dimensions(&sps_nal), Some((3840, 2160)));

        let pps_nal = [0x68, 0xce, 0x3c, 0x80];
        let idr_nal = [0x65, 0x88, 0x84, 0x21, 0x00];
        let mut frame = Vec::new();
        for nal in [sps_nal.as_slice(), &pps_nal, &idr_nal] {
            frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            frame.extend_from_slice(nal);
        }

        let mut small_dec = VtDecoder::new(VtDecoderConfig {
            max_resolution: Resolution::new(1280, 720),
            ..VtDecoderConfig::default()
        })
        .expect("配置合法");
        let out = small_dec
            .decode(&frame, FrameKind::Idr, Timestamp(10_000_000))
            .expect("超限分辨率 SPS 应可恢复丢帧而非杀会话");
        assert!(matches!(out, DecodeOutput::NeedKeyframe));
        assert!(small_dec.needs_keyframe());
        assert_eq!(small_dec.invalid_frame_drops(), 1);
        assert_eq!(small_dec.submitted_frames(), 0);
    }

    #[test]
    fn decode_watchdog_timeout_invalidates_session_for_bounded_rebuild() {
        let mut dec = VtDecoder::new(VtDecoderConfig {
            codec: Codec::Hevc,
            ..VtDecoderConfig::default()
        })
        .expect("HEVC 配置合法");
        let now = std::time::Instant::now();
        let err = dec
            .handle_decode_failure(
                crate::ffi::DecodeFailure::Timeout,
                false,
                false,
                now,
                now + std::time::Duration::from_millis(250),
            )
            .expect_err("看门狗超时应返回非致命 Error::Timeout");
        assert!(!err.is_fatal(), "超时应为可恢复非致命错误");
        assert!(dec.needs_keyframe(), "超时后必须置位断链以索取新 IDR");
    }

    /// 回归：71.58 分钟回绕时低占空比 `clock_us`（如 1000s < u32::MAX/2）绝不能导致
    /// 持续假超时黑屏，且 IDR→P 交错、窄窗连帧、长静屏与 `u32::MAX` 哨兵全部免疫。
    #[test]
    fn deadline_precheck_survives_u32_wrap_with_lagging_decode_clock() {
        let mut dec = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        // 1) 模拟运行 71.58 分钟：调用方 deadline 接近 u32::MAX，但解码钟仅累加了 1000s (< u32::MAX/2)
        dec.check_deadline_and_sync_clock(Timestamp(u32::MAX - 30_000))
            .expect("回绕前正常");
        let t0 = std::time::Instant::now();
        let _ = dec.advance_clock_span(t0, t0 + std::time::Duration::from_secs(1_000));

        // 2) 调用方 IDR(50ms) 先跨回绕到 29_999，紧跟回落至未回绕 P 帧 u32::MAX - 5_000，再回绕到 2_666 / 499 / 1_499
        for dl in [29_999u32, u32::MAX - 5_000, 2_666, 499, 1_499] {
            dec.check_deadline_and_sync_clock(Timestamp(dl))
                .expect("跨回绕交错与过渡窗内不得假超时");
            assert_eq!(
                dec.compute_decode_budget(Timestamp(dl), 25_000),
                std::time::Duration::from_micros(25_000),
                "回绕过渡窗与交错帧必须保留完整 VT 解码预算，不能压缩为 {dl}µs"
            );
        }
        // 离开 200ms 过渡窗后恢复正常计时
        dec.check_deadline_and_sync_clock(Timestamp(250_000))
            .expect("离开过渡窗后正常");

        // 3) 41m34.937s 静屏唤醒首帧为更大预算 IDR（prev_dl=1_800_006_000, deadline=20_000），
        //    以及 72 分钟整圈静屏（prev_dl=100_000）均不得误报超时。
        let t_static_start = t0 + std::time::Duration::from_secs(2_000);
        dec.check_deadline_and_sync_clock_at(Timestamp(1_800_006_000), t_static_start)
            .expect("静屏前正常");
        let _ = dec.advance_clock_span(
            t_static_start,
            t_static_start + std::time::Duration::from_secs(300),
        );
        dec.check_deadline_and_sync_clock_at(
            Timestamp(20_000),
            t_static_start + std::time::Duration::from_micros(2_494_937_296),
        )
        .expect("长静屏唤醒跨回绕 IDR（预算放大导致 projected 略小于 2^32）不得假超时");

        let t_full_rev = t_static_start + std::time::Duration::from_secs(3_000);
        dec.check_deadline_and_sync_clock_at(Timestamp(100_000), t_full_rev)
            .expect("72m 静屏前正常");
        dec.check_deadline_and_sync_clock_at(
            Timestamp(250_000),
            t_full_rev + std::time::Duration::from_secs(4_320),
        )
        .expect("72 分钟整圈静屏唤醒不得假超时");

        // 4) Timestamp(u32::MAX) 哨兵不污染 last_deadline，常规短时紧截止仍精确报 Timeout
        let mut dec2 = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        dec2.check_deadline_and_sync_clock(Timestamp(u32::MAX))
            .expect("无限哨兵放行");
        assert_eq!(
            dec2.compute_decode_budget(Timestamp(u32::MAX), 25_000),
            std::time::Duration::from_micros(25_000)
        );
        // 紧随哨兵的真实紧截止（1000µs < ESTIMATED_DECODE_COST_US=3000µs）仍必须准确报 Timeout
        assert!(matches!(
            dec2.check_deadline_and_sync_clock(Timestamp(1_000)),
            Err(Error::Timeout(_))
        ));
        // prev_dl=10_000_000 紧接 deadline=1_000 仍须报 Timeout
        dec2.check_deadline_and_sync_clock(Timestamp(10_000_000))
            .expect("正常帧");
        assert!(matches!(
            dec2.check_deadline_and_sync_clock(Timestamp(1_000)),
            Err(Error::Timeout(_))
        ));

        // 5) clock_us 临近 u32::MAX 时（u32::MAX - 1_000）：哨兵放行且跨回绕 deadline=10_000 预算精确为 11_001µs
        let mut dec3 = VtDecoder::new(VtDecoderConfig::default()).expect("配置合法");
        let t_near_max = std::time::Instant::now();
        let _ = dec3.advance_clock_span(
            t_near_max,
            t_near_max + std::time::Duration::from_micros(u64::from(u32::MAX - 1_000)),
        );
        dec3.check_deadline_and_sync_clock(Timestamp(u32::MAX))
            .expect("clock_us 临近 u32::MAX 时哨兵放行");
        dec3.check_deadline_and_sync_clock(Timestamp(10_000))
            .expect("clock_us 临近 u32::MAX 时跨回绕 deadline=10_000 应放行");
        assert_eq!(
            dec3.compute_decode_budget(Timestamp(10_000), 25_000),
            std::time::Duration::from_micros(11_001),
            "clock_us 临近 u32::MAX 跨回绕时预算必须为精确模差 11_001µs 而非 1µs"
        );

        // 6) advance_clock 跨 u32::MAX 模回绕而不饱和锁死
        let t2 = std::time::Instant::now();
        let ts_wrap = dec2.advance_clock_span(t2, t2 + std::time::Duration::from_secs(5_000));
        assert_ne!(ts_wrap, Timestamp(u32::MAX), "逻辑时钟不得饱和在 u32::MAX");
    }
}
