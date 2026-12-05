use super::*;

fn hevc_nal_hdr(nal_type: u8) -> [u8; 2] {
    [(nal_type & 0x3f) << 1, 0x01]
}

#[test]
fn split_extract_and_hvcc_roundtrip() {
    let mut stream = Vec::new();
    // VPS (32)
    stream.extend_from_slice(&[0, 0, 0, 1]);
    stream.extend_from_slice(&hevc_nal_hdr(NAL_VPS));
    stream.extend_from_slice(&[0xaa, 0xbb]);
    // SPS (33)
    stream.extend_from_slice(&[0, 0, 1]);
    stream.extend_from_slice(&hevc_nal_hdr(NAL_SPS));
    stream.extend_from_slice(&[0xcc, 0xdd, 0xee]);
    // PPS (34)
    stream.extend_from_slice(&[0, 0, 0, 1]);
    stream.extend_from_slice(&hevc_nal_hdr(NAL_PPS));
    stream.extend_from_slice(&[0xff]);
    // IDR_W_RADL (19)
    stream.extend_from_slice(&[0, 0, 0, 1]);
    stream.extend_from_slice(&hevc_nal_hdr(19));
    stream.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);

    let nals = split_nals(&stream).expect("valid HEVC Annex-B");
    assert_eq!(nals.len(), 4);
    assert_eq!(nals[0].0, NAL_VPS);
    assert_eq!(nals[1].0, NAL_SPS);
    assert_eq!(nals[2].0, NAL_PPS);
    assert!(is_irap_nal(nals[3].0));

    let params = parameter_sets(&nals);
    assert!(params.vps.is_some() && params.sps.is_some() && params.pps.is_some());

    let mut hvcc = Vec::new();
    nals_to_hvcc_into(&nals, &mut hvcc).expect("HVCC output");
    assert_eq!(hvcc.len(), 4 + 6);
    assert_eq!(&hvcc[..4], &6u32.to_be_bytes());
    assert_eq!(&hvcc[4..6], &hevc_nal_hdr(19));

    // 零分配范围版与 params_key_matches 验证。
    let mut ranges = Vec::new();
    assert!(split_nals_into(&stream, &mut ranges).is_some());
    let p2 = parameter_sets_from_ranges(&stream, &ranges);
    let mut hvcc2 = Vec::new();
    assert!(nals_ranges_to_hvcc_into(&stream, &ranges, &mut hvcc2).is_some());
    assert_eq!(hvcc2, hvcc);
    let (vps, sps, pps) = (p2.vps.unwrap(), p2.sps.unwrap(), p2.pps.unwrap());
    let mut key = Vec::new();
    key.extend_from_slice(&(vps.len() as u16).to_be_bytes());
    key.extend_from_slice(vps);
    key.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    key.extend_from_slice(sps);
    key.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    key.extend_from_slice(pps);
    assert!(params_key_matches(&key, vps, sps, pps));
    assert!(!params_key_matches(&key, vps, sps, &[0x00]));
}

#[test]
fn rejects_short_forbidden_params_only_and_sei_only() {
    // Empty & non-AnnexB rejected
    assert!(split_nals(&[]).is_none());
    assert!(split_nals(&[0, 0, 0, 2, 0x26, 0x01]).is_none());
    // Single-byte NAL rejected (HEVC header is 2 bytes)
    assert!(split_nals(&[0, 0, 0, 1, 0x02]).is_none());
    // forbidden_zero_bit = 1 rejected
    assert!(split_nals(&[0, 0, 0, 1, 0x82, 0x01]).is_none());

    // Parameter sets only without slice -> nals_to_hvcc_into returns None
    let mut params_only = vec![0, 0, 0, 1];
    params_only.extend_from_slice(&hevc_nal_hdr(NAL_VPS));
    params_only.push(0x00);
    let nals = split_nals(&params_only).expect("valid VPS NAL");
    let mut hvcc = Vec::new();
    assert!(nals_to_hvcc_into(&nals, &mut hvcc).is_none());

    // SEI/AUD only without VCL slice (0..=31) -> must also be rejected
    let mut sei_only = vec![0, 0, 0, 1];
    sei_only.extend_from_slice(&hevc_nal_hdr(39)); // PREFIX_SEI_NUT
    sei_only.extend_from_slice(&[0x01, 0x02]);
    let mut ranges = Vec::new();
    assert!(split_nals_into(&sei_only, &mut ranges).is_some());
    assert!(nals_ranges_to_hvcc_into(&sei_only, &ranges, &mut hvcc).is_none());
}
