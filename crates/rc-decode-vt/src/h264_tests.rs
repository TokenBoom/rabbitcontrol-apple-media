use super::*;

/// 合成 NAL（头字节 + 载荷）。
fn nal(header: u8, payload: &[u8]) -> Vec<u8> {
    let mut v = vec![header];
    v.extend_from_slice(payload);
    v
}

/// 拼一段 4 字节起始码的 Annex-B 流。
fn annexb(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut v = Vec::new();
    for n in nals {
        v.extend_from_slice(&ANNEXB_START_CODE);
        v.extend_from_slice(n);
    }
    v
}

/// Annex-B → AVCC：SPS/PPS 剥离、其余 NAL 换 4 字节长度前缀；
/// 往返结构（去掉前缀即原 NAL）保持不变。
#[test]
fn avcc_conversion_strips_parameter_sets_and_prefixes_lengths() {
    let sps = nal(0x67, &[1, 2, 3]);
    let pps = nal(0x68, &[4, 5]);
    let idr = nal(0x65, &[9; 16]);
    let sei = nal(0x06, &[7, 8]); // 非 VCL、非参数集：应保留在样体内
    let input = annexb(&[sps.clone(), pps.clone(), sei.clone(), idr.clone()]);

    let avcc = to_avcc_without_parameter_sets(&input).expect("合法 Annex-B 必须转换成功");
    // 期望：SEI + IDR，各带 4 字节大端长度前缀；SPS/PPS 不在样体里。
    let mut expected = Vec::new();
    for n in [&sei, &idr] {
        expected.extend_from_slice(&(n.len() as u32).to_be_bytes());
        expected.extend_from_slice(n);
    }
    assert_eq!(avcc, expected);

    // 参数集提取：SPS/PPS 各就各位（供 CMVideoFormatDescription 用）。
    let nals = split_nals(&input).expect("切分必须成功");
    let (s, p) = parameter_sets(&nals);
    assert_eq!(s, Some(sps.as_slice()));
    assert_eq!(p, Some(pps.as_slice()));
}

/// 畸形输入必须全部拒绝（返回 None），绝不能产出可疑 AVCC：
/// 空输入；不以起始码开头（含 AVCC 形态的字节流）；起始码后无字节；
/// 紧邻起始码（空 NAL）；forbidden_zero_bit=1；只有参数集或 SEI、没有 VCL slice 的「帧」。
#[test]
fn malformed_inputs_are_rejected_everywhere() {
    // 空输入。
    assert!(to_avcc_without_parameter_sets(&[]).is_none());
    // 不以起始码开头：AVCC 形态（长度前缀）与随机字节都算。
    let avcc_style = {
        let mut v = (16u32).to_be_bytes().to_vec();
        v.extend_from_slice(&nal(0x65, &[9; 15]));
        v
    };
    assert!(to_avcc_without_parameter_sets(&avcc_style).is_none());
    assert!(to_avcc_without_parameter_sets(&[0x00, 0x65, 1, 2]).is_none());
    // 起始码后没有任何字节。
    assert!(to_avcc_without_parameter_sets(&ANNEXB_START_CODE).is_none());
    // 紧邻起始码 = 空 NAL。
    assert!(
        to_avcc_without_parameter_sets(&[0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x65, 1])
            .is_none()
    );
    // forbidden_zero_bit = 1（0x80 | 0x65 = 0xe5）必须拒绝。
    assert!(split_nals(&annexb(&[nal(0xe5, &[1, 2, 3])])).is_none());
    // 只有参数集、没有 slice：解不出画面。
    let ps_only = annexb(&[nal(0x67, &[1]), nal(0x68, &[2])]);
    assert!(to_avcc_without_parameter_sets(&ps_only).is_none());
    // 只有 SEI/AUD、没有 VCL slice：解不出画面，必须拒绝。
    let sei_only = annexb(&[nal(0x06, &[1, 2, 3]), nal(0x09, &[0x10])]);
    assert!(to_avcc_without_parameter_sets(&sei_only).is_none());

    // 对照：合法 IDR 流（带参数集）在每一层都通过。
    let good = annexb(&[nal(0x67, &[1]), nal(0x68, &[2]), nal(0x65, &[3; 8])]);
    assert!(split_nals(&good).is_some());
    assert!(to_avcc_without_parameter_sets(&good).is_some());
}

#[test]
fn nals_to_avcc_into_reuses_scratch_without_stale_bytes() {
    let sps = nal(0x67, &[1, 2, 3]);
    let pps = nal(0x68, &[4, 5]);
    let idr = nal(0x65, &[9; 16]);
    let p = nal(0x41, &[7; 5]);

    let idr_stream = annexb(&[sps, pps, idr.clone()]);
    let p_stream = annexb(std::slice::from_ref(&p));

    let mut scratch = Vec::new();
    let nals1 = split_nals(&idr_stream).unwrap();
    assert!(nals_to_avcc_into(&nals1, &mut scratch).is_some());
    assert_eq!(
        scratch,
        to_avcc_without_parameter_sets(&idr_stream).unwrap()
    );

    let nals2 = split_nals(&p_stream).unwrap();
    assert!(nals_to_avcc_into(&nals2, &mut scratch).is_some());
    assert_eq!(scratch, to_avcc_without_parameter_sets(&p_stream).unwrap());

    // 零分配范围版与切片版逐字节等价，且覆盖长载荷跨 8 字节 SWAR 边界。
    let long_idr = annexb(&[
        nal(0x67, &[1; 19]),
        nal(0x68, &[2; 7]),
        nal(0x65, &[0xAB; 65]),
    ]);
    let mut ranges = Vec::new();
    assert!(split_nals_into(&long_idr, &mut ranges).is_some());
    let (s, p) = parameter_sets_from_ranges(&long_idr, &ranges);
    assert_eq!(s.unwrap().len(), 20);
    assert_eq!(p.unwrap().len(), 8);
    assert!(nals_ranges_to_avcc_into(&long_idr, &ranges, &mut scratch).is_some());
    assert_eq!(scratch, to_avcc_without_parameter_sets(&long_idr).unwrap());
}

// —— SPS 尺寸解析的测试用具：手工按位构造 SPS ——

/// MSB 优先的测试位写入器。
struct BitWriter {
    out: Vec<u8>,
    /// 当前字节剩余可写位数（0 = 需要新字节）。
    bit: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            bit: 0,
        }
    }
    fn put(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            let b = (v >> i) & 1;
            if self.bit == 0 {
                self.out.push(0);
                self.bit = 8;
            }
            self.bit -= 1;
            *self.out.last_mut().unwrap() |= (b << self.bit) as u8;
        }
    }
    fn ue(&mut self, v: u32) {
        let mut k = 0u32;
        while ((v + 1) >> k) > 1 {
            k += 1;
        }
        self.put(0, k);
        self.put(1, 1);
        if k > 0 {
            self.put(v + 1, k);
        }
    }
    fn se(&mut self, v: i32) {
        let code = if v > 0 {
            (v as u32) * 2 - 1
        } else {
            ((-v) as u32) * 2
        };
        self.ue(code);
    }
    /// 组装成 SPS NAL（头字节 0x67 = SPS，nal_unit_type=7）。
    fn into_sps(self) -> Vec<u8> {
        let mut v = vec![0x67];
        v.extend_from_slice(&self.out);
        v
    }
}

/// 构造 baseline（profile 66）SPS：poc_type 0、frame_mbs_only=1。
/// `crop_bottom` 以 4:2:0 裁剪单位计（1 单位 = 2 像素行）。
fn make_sps(width_in_mbs: u32, height_in_map_units: u32, crop_bottom_units: u32) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.put(66, 8); // profile_idc = baseline
    w.put(0, 8); // constraint flags/reserved
    w.put(40, 8); // level_idc
    w.ue(0); // sps_id
    w.ue(0); // log2_max_frame_num_minus4
    w.ue(0); // pic_order_cnt_type = 0
    w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
    w.ue(1); // max_num_ref_frames
    w.put(0, 1); // gaps_in_frame_num_value_allowed_flag
    w.ue(width_in_mbs - 1);
    w.ue(height_in_map_units - 1);
    w.put(1, 1); // frame_mbs_only_flag
    w.put(1, 1); // direct_8x8_inference_flag
    if crop_bottom_units > 0 {
        w.put(1, 1); // frame_cropping_flag
        w.ue(0); // crop_left
        w.ue(0); // crop_right
        w.ue(0); // crop_top
        w.ue(crop_bottom_units);
    } else {
        w.put(0, 1);
    }
    w.into_sps()
}

/// 1080p = 120×68 宏块 − 底部 8 行（4 个 4:2:0 裁剪单位，1 单位 = 2 行）；
/// 720p = 80×45 宏块，无裁剪；畸形输入返回 None。
#[test]
fn sps_dimensions_are_parsed_with_and_without_cropping() {
    let uncropped = sps_dimensions(&make_sps(120, 68, 0)).expect("无裁剪必须可解析");
    assert_eq!(uncropped, (1920, 1088), "宏块对齐的编码尺寸");

    let cropped = sps_dimensions(&make_sps(120, 68, 4)).expect("裁剪必须可解析");
    assert_eq!(cropped, (1920, 1080), "底部 8 行裁掉后是 1080p");

    let exact = sps_dimensions(&make_sps(80, 45, 0)).expect("720p 必须可解析");
    assert_eq!(exact, (1280, 720));

    // 畸形：太短（连 profile/level 都不完整）、空载荷。
    assert!(sps_dimensions(&[0x67, 0x42]).is_none());
    assert!(sps_dimensions(&[]).is_none());
}

/// 带 `seq_scaling_matrix_present_flag = 1` 的 High Profile SPS（含 4:2:0 8 列表与
/// 4:4:4 + `separate_colour_plane_flag=1` 12 列表）均须准确解析宽高，绝不静默跳过。
#[test]
fn sps_dimensions_parses_high_profile_with_scaling_matrix() {
    // 1) High Profile (100), 4:2:0 (8 lists), 第 0 条 4x4 列表存在且首项 delta_scale=-8（即 next_scale=0 提前结束）
    let mut w = BitWriter::new();
    w.put(100, 8); // profile_idc = High
    w.put(0, 8);
    w.put(51, 8);
    w.ue(0); // sps_id
    w.ue(1); // chroma_format_idc = 1 (4:2:0)
    w.ue(0); // bit_depth_luma_minus8
    w.ue(0); // bit_depth_chroma_minus8
    w.put(0, 1); // qpprime_y_zero_transform_bypass_flag
    w.put(1, 1); // seq_scaling_matrix_present_flag = 1
    for i in 0..8 {
        if i == 0 {
            w.put(1, 1); // list 0 present (size 16)
            w.se(-8); // next_scale = (8 - 8 + 256) % 256 = 0 -> 后续 15 项跳过读取
        } else if i == 6 {
            w.put(1, 1); // list 6 present (size 64)
            for _ in 0..64 {
                w.se(0); // next_scale 保持 8
            }
        } else {
            w.put(0, 1);
        }
    }
    w.ue(0); // log2_max_frame_num_minus4
    w.ue(2); // pic_order_cnt_type = 2
    w.ue(1); // max_num_ref_frames
    w.put(0, 1);
    w.ue(239); // 240 MBs = 3840
    w.ue(134); // 135 MBs = 2160
    w.put(1, 1); // frame_mbs_only_flag
    w.put(1, 1); // direct_8x8
    w.put(0, 1); // no crop
    let sps_4k = w.into_sps();
    assert_eq!(sps_dimensions(&sps_4k), Some((3840, 2160)));

    // 2) High 4:4:4 (244) + chroma_format_idc = 3 + separate_colour_plane_flag = 1：
    //    按 H.264 §7.3.2.1.1 必须按 raw_chroma_format_idc==3 读取 12 条 list，同时裁剪按 ChromaArrayType=0 (1px)。
    let mut w2 = BitWriter::new();
    w2.put(244, 8);
    w2.put(0, 8);
    w2.put(51, 8);
    w2.ue(0);
    w2.ue(3); // raw_chroma_format_idc = 3
    w2.put(1, 1); // separate_colour_plane_flag = 1
    w2.ue(0);
    w2.ue(0);
    w2.put(0, 1);
    w2.put(1, 1); // seq_scaling_matrix_present_flag = 1
    for _ in 0..12 {
        w2.put(0, 1); // 12 条 list 均 absent，若错按 8 条读则后方 4 位偏移
    }
    w2.ue(0);
    w2.ue(2);
    w2.ue(1);
    w2.put(0, 1);
    w2.ue(119); // 120 MBs = 1920
    w2.ue(67); // 68 MBs = 1088
    w2.put(1, 1);
    w2.put(1, 1);
    w2.put(1, 1); // crop_flag = 1
    w2.ue(0);
    w2.ue(0);
    w2.ue(0);
    w2.ue(8); // ChromaArrayType=0 -> crop_unit_y=1 -> 1088 - 8 = 1080
    let sps_444 = w2.into_sps();
    assert_eq!(sps_dimensions(&sps_444), Some((1920, 1080)));
}

#[test]
fn sps_dimensions_rejects_invalid_chroma_and_poc_cycle_overflow() {
    // 非法 chroma_format_idc = 4 (> 3)
    let mut w = BitWriter::new();
    w.put(100, 8);
    w.put(0, 8);
    w.put(40, 8);
    w.ue(0);
    w.ue(4); // invalid
    assert!(sps_dimensions(&w.into_sps()).is_none());

    // 非法 pic_order_cnt_type = 3 (> 2)
    let mut w2 = BitWriter::new();
    w2.put(66, 8);
    w2.put(0, 8);
    w2.put(40, 8);
    w2.ue(0);
    w2.ue(0);
    w2.ue(3); // invalid poc_type
    assert!(sps_dimensions(&w2.into_sps()).is_none());

    // 非法 num_ref_frames_in_pic_order_cnt_cycle = 256 (> 255)
    let mut w3 = BitWriter::new();
    w3.put(66, 8);
    w3.put(0, 8);
    w3.put(40, 8);
    w3.ue(0);
    w3.ue(0);
    w3.ue(1); // poc_type = 1
    w3.put(0, 1);
    w3.se(0);
    w3.se(0);
    w3.ue(256); // > 255 DoS guard
    assert!(sps_dimensions(&w3.into_sps()).is_none());
}

#[test]
fn params_key_detects_sps_and_pps_changes_without_boundary_collision() {
    let sps = nal(0x67, &[0x42, 0x00, 0x1e]);
    let pps1 = nal(0x68, &[0xce, 0x38, 0x80]);
    let pps2 = nal(0x68, &[0xce, 0x3c, 0x80]);

    let key = build_params_key(&sps, &pps1).expect("valid key");
    assert!(params_key_matches(&key, &sps, &pps1));
    assert!(
        !params_key_matches(&key, &sps, &pps2),
        "PPS-only update must invalidate cached key"
    );

    let sps2 = nal(0x67, &[0x42, 0x00, 0x1f]);
    assert!(!params_key_matches(&key, &sps2, &pps1));

    // 长度前缀防边界碰撞：[1, 2] + [3] 与 [1] + [2, 3] 不得混淆。
    let split_key = build_params_key(&[1, 2], &[3]).unwrap();
    assert!(params_key_matches(&split_key, &[1, 2], &[3]));
    assert!(!params_key_matches(&split_key, &[1], &[2, 3]));
}
