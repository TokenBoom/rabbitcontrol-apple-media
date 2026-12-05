use super::*;

/// 测试专用大端位写入器（纯 Rust，用于精确构造各种 AV1 Sequence Header 用例）。
struct BitWriter {
    buf: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bits_in_cur += 1;
        if self.bits_in_cur == 8 {
            self.buf.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    fn write_bits(&mut self, val: u32, n: u8) {
        for shift in (0..n).rev() {
            self.write_bit(((val >> shift) & 1) as u8);
        }
    }

    fn write_uvlc(&mut self, val: u32) {
        let plus1 = u64::from(val) + 1;
        let lz = 63 - plus1.leading_zeros();
        for _ in 0..lz {
            self.write_bit(0);
        }
        self.write_bit(1);
        let rem = plus1 - (1u64 << lz);
        self.write_bits(rem as u32, lz as u8);
    }

    fn finish_with_trailing_bits(mut self) -> Vec<u8> {
        // AV1 trailing_bits(): 1 bit '1' + 0-padding to byte boundary.
        self.write_bit(1);
        if self.bits_in_cur > 0 {
            self.cur <<= 8 - self.bits_in_cur;
            self.buf.push(self.cur);
        }
        self.buf
    }
}

fn wrap_obu(obu_type: u8, has_size: bool, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let hdr = ((obu_type & 0x0f) << 3) | if has_size { 0x02 } else { 0x00 };
    out.push(hdr);
    if has_size {
        write_leb128(payload.len() as u32, &mut out);
    }
    out.extend_from_slice(payload);
    out
}

/// 构造标准 8-bit 4:2:0 Main Profile (`seq_profile = 0`) Sequence Header 载荷。
pub(crate) fn make_main_420_seq_payload(
    width: u32,
    height: u32,
    level_idx_0: u8,
    tier_0: u8,
    high_bitdepth: bool,
) -> Vec<u8> {
    let mut bw = BitWriter::new();
    bw.write_bits(0, 3); // seq_profile = 0 (Main)
    bw.write_bit(0); // still_picture = 0
    bw.write_bit(0); // reduced_still_picture_header = 0
    bw.write_bit(0); // timing_info_present_flag = 0
    bw.write_bit(0); // initial_display_delay_present_flag = 0
    bw.write_bits(0, 5); // operating_points_cnt_minus_1 = 0
    bw.write_bits(0, 12); // operating_point_idc[0] = 0
    bw.write_bits(u32::from(level_idx_0), 5);
    if level_idx_0 > 7 {
        bw.write_bit(tier_0);
    }
    bw.write_bits(15, 4); // frame_width_bits_minus_1 = 15 (16 bits)
    bw.write_bits(15, 4); // frame_height_bits_minus_1 = 15 (16 bits)
    bw.write_bits(width - 1, 16);
    bw.write_bits(height - 1, 16);
    bw.write_bit(0); // frame_id_numbers_present_flag = 0
    bw.write_bit(0); // use_128x128_superblock = 0
    bw.write_bit(1); // enable_filter_intra = 1
    bw.write_bit(1); // enable_intra_edge_filter = 1
    bw.write_bit(0); // enable_interintra_compound = 0
    bw.write_bit(0); // enable_masked_compound = 0
    bw.write_bit(0); // enable_warped_motion = 0
    bw.write_bit(0); // enable_dual_filter = 0
    bw.write_bit(1); // enable_order_hint = 1
    bw.write_bit(0); // enable_jnt_comp = 0
    bw.write_bit(0); // enable_ref_frame_mvs = 0
    bw.write_bit(1); // seq_choose_screen_content_tools = 1
    bw.write_bit(1); // seq_choose_integer_mv = 1
    bw.write_bits(6, 3); // order_hint_bits_minus_1 = 6
    bw.write_bit(0); // enable_superres = 0
    bw.write_bit(1); // enable_cdef = 1
    bw.write_bit(0); // enable_restoration = 0
                     // color_config()
    bw.write_bit(u8::from(high_bitdepth)); // high_bitdepth
    bw.write_bit(0); // mono_chrome = 0
    bw.write_bit(1); // color_description_present_flag = 1
    bw.write_bits(1, 8); // BT.709 primaries
    bw.write_bits(1, 8); // BT.709 transfer
    bw.write_bits(1, 8); // BT.709 matrix
    bw.write_bit(0); // color_range = 0 (studio)
    bw.write_bits(2, 2); // chroma_sample_position = 2 (colocated)
    bw.write_bit(0); // separate_uv_delta_q = 0
                     // film_grain_params_present
    bw.write_bit(0);
    bw.finish_with_trailing_bits()
}

#[test]
fn parses_main_420_sequence_header_and_builds_compliant_av1c() {
    let payload = make_main_420_seq_payload(1920, 1080, 8, 1, false);
    let seq_obu_bytes = wrap_obu(OBU_SEQUENCE_HEADER, true, &payload);

    let mut obus = Vec::new();
    parse_obus_into(&seq_obu_bytes, &mut obus).expect("valid sequence header OBU");
    assert_eq!(obus.len(), 1);
    assert_eq!(obus[0].obu_type, OBU_SEQUENCE_HEADER);
    assert!(obus[0].has_size_field);

    let seq = parse_sequence_header(&seq_obu_bytes[obus[0].payload_range.clone()])
        .expect("valid sequence header payload");
    assert_eq!(seq.seq_profile, 0);
    assert_eq!(seq.seq_level_idx_0, 8);
    assert_eq!(seq.seq_tier_0, 1);
    assert_eq!(seq.max_frame_width, 1920);
    assert_eq!(seq.max_frame_height, 1080);
    assert_eq!(seq.bit_depth, 8);
    assert!(!seq.high_bitdepth);
    assert!(!seq.twelve_bit);
    assert!(!seq.monochrome);
    assert_eq!(seq.chroma_subsampling_x, 1);
    assert_eq!(seq.chroma_subsampling_y, 1);
    assert_eq!(seq.chroma_sample_position, 2);
    assert!(!seq.initial_presentation_delay_present);

    let av1c = build_av1c(&seq, &seq_obu_bytes, &obus[0]).expect("av1C build");
    assert_eq!(av1c.len(), 4 + seq_obu_bytes.len());
    assert_eq!(av1c[0], 0x81, "marker=1, version=1");
    assert_eq!(av1c[1], 0x08, "profile=0, level_idx_0=8");
    // byte2: tier=1 (0x80) | hbd=0 | 12b=0 | mono=0 | sub_x=1 (0x08) | sub_y=1 (0x04) | csp=2 (0x02) = 0x8e
    assert_eq!(av1c[2], 0x8e);
    assert_eq!(av1c[3], 0x00, "no initial_presentation_delay");
    assert_eq!(&av1c[4..], seq_obu_bytes.as_slice());
}

#[test]
fn parses_10bit_timing_multi_op_and_initial_delay_av1c() {
    let mut bw = BitWriter::new();
    bw.write_bits(0, 3); // seq_profile = 0
    bw.write_bit(0); // still_picture
    bw.write_bit(0); // reduced_still_picture_header
    bw.write_bit(1); // timing_info_present_flag = 1
    bw.write_bits(1, 32); // num_units_in_display_tick
    bw.write_bits(60, 32); // time_scale
    bw.write_bit(1); // equal_picture_interval = 1
    bw.write_uvlc(0); // num_ticks_per_picture_minus_1 = 0
    bw.write_bit(1); // decoder_model_info_present_flag = 1
    bw.write_bits(9, 5); // buffer_delay_length_minus_1 = 9 (10 bits)
    bw.write_bits(1, 32); // num_units_in_decoding_tick
    bw.write_bits(9, 5); // buffer_removal_time_length_minus_1
    bw.write_bits(9, 5); // frame_presentation_time_length_minus_1
    bw.write_bit(1); // initial_display_delay_present_flag = 1
    bw.write_bits(1, 5); // operating_points_cnt_minus_1 = 1 (2 operating points)
                         // op 0:
    bw.write_bits(0x0101, 12); // operating_point_idc[0]
    bw.write_bits(13, 5); // seq_level_idx[0] = 13 (Level 5.1)
    bw.write_bit(0); // seq_tier[0] = 0
    bw.write_bit(1); // decoder_model_present_for_this_op[0] = 1
    bw.write_bits(123, 10); // decoder_buffer_delay[0]
    bw.write_bits(456, 10); // encoder_buffer_delay[0]
    bw.write_bit(1); // low_delay_mode_flag[0]
    bw.write_bit(1); // initial_display_delay_present_for_this_op[0] = 1
    bw.write_bits(3, 4); // initial_display_delay_minus_1[0] = 3
                         // op 1:
    bw.write_bits(0x0001, 12);
    bw.write_bits(5, 5); // level_idx <= 7 -> no tier bit
    bw.write_bit(0); // decoder_model_present_for_this_op[1] = 0
    bw.write_bit(0); // initial_display_delay_present_for_this_op[1] = 0
                     // dimensions 3840x2160:
    bw.write_bits(11, 4); // 12 bits width
    bw.write_bits(11, 4); // 12 bits height
    bw.write_bits(3839, 12);
    bw.write_bits(2159, 12);
    bw.write_bit(1); // frame_id_numbers_present_flag = 1
    bw.write_bits(12, 4); // delta_frame_id_length_minus_2
    bw.write_bits(5, 3); // additional_frame_id_length_minus_1
    bw.write_bit(1); // use_128x128_superblock
    bw.write_bit(0); // enable_filter_intra
    bw.write_bit(0); // enable_intra_edge_filter
    bw.write_bit(0); // enable_interintra_compound
    bw.write_bit(0); // enable_masked_compound
    bw.write_bit(0); // enable_warped_motion
    bw.write_bit(0); // enable_dual_filter
    bw.write_bit(0); // enable_order_hint = 0
    bw.write_bit(0); // seq_choose_screen_content_tools = 0
    bw.write_bit(0); // seq_force_screen_content_tools = 0 (skip integer_mv!)
    bw.write_bit(0); // enable_superres
    bw.write_bit(1); // enable_cdef
    bw.write_bit(0); // enable_restoration
                     // color_config: 10-bit 4:2:0
    bw.write_bit(1); // high_bitdepth = 1
    bw.write_bit(0); // mono_chrome = 0
    bw.write_bit(0); // color_description_present_flag = 0
    bw.write_bit(0); // color_range = 0
    bw.write_bits(1, 2); // chroma_sample_position = 1 (vertical)
    bw.write_bit(0); // separate_uv_delta_q
    bw.write_bit(1); // film_grain_params_present
    let payload = bw.finish_with_trailing_bits();

    // Low Overhead Bitstream Format 要求所有 OBU 携带 obu_has_size_field = 1。
    let sized_obu = wrap_obu(OBU_SEQUENCE_HEADER, true, &payload);
    let mut obus = Vec::new();
    parse_obus_into(&sized_obu, &mut obus).expect("sized sequence header OBU");
    assert!(obus[0].has_size_field);

    let seq = parse_sequence_header(&sized_obu[obus[0].payload_range.clone()])
        .expect("valid 10-bit seq hdr");
    assert_eq!(seq.max_frame_width, 3840);
    assert_eq!(seq.max_frame_height, 2160);
    assert_eq!(seq.bit_depth, 10);
    assert!(seq.high_bitdepth);
    assert_eq!(seq.seq_level_idx_0, 13);
    assert!(seq.initial_presentation_delay_present);
    assert_eq!(seq.initial_presentation_delay_minus_1, 3);

    let av1c = build_av1c(&seq, &sized_obu, &obus[0]).expect("av1C");
    assert_eq!(av1c[0], 0x81);
    assert_eq!(av1c[1], 13); // profile 0, level 13
                             // tier=0, hbd=1 (0x40), 12b=0, mono=0, sub_x=1 (0x08), sub_y=1 (0x04), csp=1 (0x01) = 0x4d
    assert_eq!(av1c[2], 0x4d);
    // initial_presentation_delay_present=1 (0x10) | minus_1=3 = 0x13
    assert_eq!(av1c[3], 0x13);
    // configOBUs 必须带 obu_has_size_field = 1 且能被 parse_obus_into 还原。
    let mut reparsed = Vec::new();
    parse_obus_into(&av1c[4..], &mut reparsed).expect("configOBUs must be valid sized OBU");
    assert_eq!(reparsed.len(), 1);
    assert!(reparsed[0].has_size_field);
    assert_eq!(&av1c[4..][reparsed[0].payload_range.clone()], payload);
}

#[test]
fn parses_profile2_12bit_422_and_reduced_still_picture_header() {
    let mut bw = BitWriter::new();
    bw.write_bits(2, 3); // seq_profile = 2 (Professional)
    bw.write_bit(1); // still_picture = 1
    bw.write_bit(1); // reduced_still_picture_header = 1
    bw.write_bits(4, 5); // seq_level_idx_0 = 4
    bw.write_bits(9, 4); // 10 bits width
    bw.write_bits(9, 4); // 10 bits height
    bw.write_bits(639, 10);
    bw.write_bits(479, 10);
    bw.write_bit(0); // use_128x128_superblock
    bw.write_bit(0); // enable_filter_intra
    bw.write_bit(0); // enable_intra_edge_filter
    bw.write_bit(0); // enable_superres
    bw.write_bit(0); // enable_cdef
    bw.write_bit(0); // enable_restoration
                     // color_config: 12-bit 4:2:2
    bw.write_bit(1); // high_bitdepth = 1
    bw.write_bit(1); // twelve_bit = 1
    bw.write_bit(0); // mono_chrome = 0
    bw.write_bit(0); // color_description_present_flag = 0
    bw.write_bit(1); // color_range = 1
    bw.write_bit(1); // subsampling_x = 1
    bw.write_bit(0); // subsampling_y = 0 (4:2:2)
    bw.write_bit(0); // separate_uv_delta_q
    bw.write_bit(0); // film_grain_params_present
    let payload = bw.finish_with_trailing_bits();

    let seq = parse_sequence_header(&payload).expect("valid profile 2 reduced still header");
    assert_eq!(seq.seq_profile, 2);
    assert!(seq.reduced_still_picture_header);
    assert_eq!(seq.seq_level_idx_0, 4);
    assert_eq!(seq.max_frame_width, 640);
    assert_eq!(seq.max_frame_height, 480);
    assert_eq!(seq.bit_depth, 12);
    assert!(seq.high_bitdepth);
    assert!(seq.twelve_bit);
    assert_eq!(seq.chroma_subsampling_x, 1);
    assert_eq!(seq.chroma_subsampling_y, 0);
    assert_eq!(seq.chroma_sample_position, 0);
}

#[test]
fn classifies_keyframe_vs_inter_and_strips_delimiters_and_padding() {
    let seq_payload = make_main_420_seq_payload(1280, 720, 4, 0, false);
    let mut idr_tu = Vec::new();
    // OBU_TEMPORAL_DELIMITER (empty payload, sized)
    idr_tu.extend_from_slice(&wrap_obu(OBU_TEMPORAL_DELIMITER, true, &[]));
    // OBU_SEQUENCE_HEADER
    idr_tu.extend_from_slice(&wrap_obu(OBU_SEQUENCE_HEADER, true, &seq_payload));
    // OBU_FRAME: show_existing_frame=0 (bit7=0), frame_type=KEY_FRAME (bits6..5=00) -> 0x10
    idr_tu.extend_from_slice(&wrap_obu(OBU_FRAME, true, &[0x10, 0xaa, 0xbb, 0xcc]));
    // OBU_PADDING
    idr_tu.extend_from_slice(&wrap_obu(OBU_PADDING, true, &[0x00, 0x00]));

    let mut obus = Vec::new();
    parse_obus_into(&idr_tu, &mut obus).expect("valid temporal unit");
    assert_eq!(obus.len(), 4);
    assert!(classify_frame_is_keyframe(&idr_tu, &obus, false).expect("classify keyframe"));

    let mut sample = Vec::new();
    build_vt_sample_into(&idr_tu, &obus, &mut sample).expect("sample build");
    let mut sample_obus = Vec::new();
    parse_obus_into(&sample, &mut sample_obus).expect("valid VT sample");
    assert_eq!(sample_obus.len(), 2, "TD 与 PADDING 必须被剥离");
    assert_eq!(sample_obus[0].obu_type, OBU_SEQUENCE_HEADER);
    assert_eq!(sample_obus[1].obu_type, OBU_FRAME);

    // INTER_FRAME: show_existing_frame=0, frame_type=1 (01) -> byte0 = 0x20
    let inter = wrap_obu(OBU_FRAME, true, &[0x20, 0x11, 0x22]);
    parse_obus_into(&inter, &mut obus).expect("valid inter OBU");
    assert!(!classify_frame_is_keyframe(&inter, &obus, false).expect("classify inter"));

    // show_existing_frame=1 -> byte0 = 0x80 -> 非关键帧
    let show_existing = wrap_obu(OBU_FRAME_HEADER, true, &[0x80, 0x00]);
    parse_obus_into(&show_existing, &mut obus).expect("valid show_existing OBU");
    assert!(!classify_frame_is_keyframe(&show_existing, &obus, false).expect("classify show"));

    // reduced_still_picture_header = true -> 隐含 KEY_FRAME
    assert!(classify_frame_is_keyframe(&inter, &obus, true).expect("reduced still is key"));
}

#[test]
fn rejects_corrupted_truncated_and_leb128_overflow_inputs() {
    let mut obus = Vec::new();
    // 空输入
    assert_eq!(
        parse_obus_into(&[], &mut obus),
        Err(Av1ObuError::EmptyInput)
    );
    // obu_forbidden_bit = 1
    assert_eq!(
        parse_obus_into(&[0x8a, 0x00], &mut obus),
        Err(Av1ObuError::ForbiddenBitSet { offset: 0 })
    );
    // 声明扩展头但截断
    assert_eq!(
        parse_obus_into(&[0x0e], &mut obus),
        Err(Av1ObuError::TruncatedExtensionHeader { offset: 0 })
    );
    // 缺少 obu_has_size_field（单条与多条 OBU 均必须拒绝，绝不吞噬剩余字节）
    assert_eq!(
        parse_obus_into(
            &wrap_obu(OBU_SEQUENCE_HEADER, false, &[0x00, 0x01]),
            &mut obus
        ),
        Err(Av1ObuError::MissingSizeField { offset: 0 })
    );
    let mut mixed = wrap_obu(OBU_TEMPORAL_DELIMITER, true, &[]);
    let second_offset = mixed.len();
    mixed.extend_from_slice(&wrap_obu(OBU_FRAME, false, &[0x10, 0xaa, 0xbb]));
    assert_eq!(
        parse_obus_into(&mixed, &mut obus),
        Err(Av1ObuError::MissingSizeField {
            offset: second_offset
        })
    );
    // LEB128 截断
    assert_eq!(
        parse_obus_into(&[0x0a, 0x80], &mut obus),
        Err(Av1ObuError::Leb128Truncated { offset: 1 })
    );
    // LEB128 超过 8 字节（第 8 字节仍带 continuation bit 0x80）
    assert_eq!(
        parse_obus_into(
            &[0x0a, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01],
            &mut obus
        ),
        Err(Av1ObuError::Leb128Overflow { offset: 1 })
    );
    // LEB128 <= 8 字节但值 > u32::MAX（第 5 字节携带 0x10 -> 1 << 32）
    assert_eq!(
        parse_obus_into(&[0x0a, 0x80, 0x80, 0x80, 0x80, 0x10], &mut obus),
        Err(Av1ObuError::Leb128Overflow { offset: 1 })
    );
    // 载荷截断：声明 10 字节但只剩 2 字节
    assert_eq!(
        parse_obus_into(&[0x32, 0x0a, 0x01, 0x02], &mut obus),
        Err(Av1ObuError::PayloadTruncated {
            offset: 0,
            declared: 10,
            available: 2,
        })
    );
    // 非法 seq_profile (3..=7)
    assert!(matches!(
        parse_sequence_header(&[0x60, 0x00, 0x00]),
        Err(Av1ObuError::InvalidSequenceHeader(_))
    ));
    // 截断的 Sequence Header
    let full_seq = make_main_420_seq_payload(1920, 1080, 8, 0, false);
    assert!(matches!(
        parse_sequence_header(&full_seq[..full_seq.len() / 2]),
        Err(Av1ObuError::InvalidSequenceHeader(_))
    ));
    // 仅含 TD / Sequence Header、不含帧 OBU
    let td_only = wrap_obu(OBU_TEMPORAL_DELIMITER, true, &[]);
    parse_obus_into(&td_only, &mut obus).expect("TD itself parses");
    assert_eq!(
        classify_frame_is_keyframe(&td_only, &obus, false),
        Err(Av1ObuError::NoDecodableFrame)
    );
    let mut out = Vec::new();
    assert_eq!(
        build_vt_sample_into(&td_only, &obus, &mut out),
        Err(Av1ObuError::NoDecodableFrame)
    );
}
