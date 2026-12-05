use super::*;

#[test]
fn h264_handles_full_unilateral_and_p_frame_parameter_sets() {
    let sps1 = b"sps1".as_slice();
    let sps2 = b"sps2".as_slice();
    let pps1 = b"pps1".as_slice();
    let pps2 = b"pps2".as_slice();
    let cur = Some((sps1, pps1));

    // 冷启动无会话：完整参数集触发 Rebuild；无参等待；单边直接拒绝而非忽略。
    assert_eq!(
        resolve_h264_params_action(None, Some(sps1), Some(pps1), true),
        ParamAction::Rebuild((sps1, pps1))
    );
    assert_eq!(
        resolve_h264_params_action(None, None, None, true),
        ParamAction::NeedInitialParams
    );
    assert!(matches!(
        resolve_h264_params_action(None, Some(sps1), None, true),
        ParamAction::Reject(_)
    ));
    assert!(matches!(
        resolve_h264_params_action(None, None, Some(pps1), true),
        ParamAction::Reject(_)
    ));

    // 已有会话 + 相同参数集或冗余单边重传 -> Reuse。
    assert_eq!(
        resolve_h264_params_action(cur, Some(sps1), Some(pps1), true),
        ParamAction::Reuse
    );
    assert_eq!(
        resolve_h264_params_action(cur, Some(sps1), None, true),
        ParamAction::Reuse
    );
    assert_eq!(
        resolve_h264_params_action(cur, None, Some(pps1), true),
        ParamAction::Reuse
    );

    // 单边 PPS 变更 -> 合并 cur_sps + new_pps 重建，不再静默忽略！
    assert_eq!(
        resolve_h264_params_action(cur, None, Some(pps2), true),
        ParamAction::Rebuild((sps1, pps2))
    );
    // 单边 SPS 变更（缺配套 PPS）-> 严禁静默忽略，也不冒险混用旧 PPS，明确 Reject 索取完整 IDR！
    assert!(matches!(
        resolve_h264_params_action(cur, Some(sps2), None, true),
        ParamAction::Reject(_)
    ));

    // P 帧：不带参数集或带相同参数集 Reuse；带变更参数集 Reject。
    assert_eq!(
        resolve_h264_params_action(cur, None, None, false),
        ParamAction::Reuse
    );
    assert_eq!(
        resolve_h264_params_action(cur, None, Some(pps1), false),
        ParamAction::Reuse
    );
    assert!(matches!(
        resolve_h264_params_action(cur, None, Some(pps2), false),
        ParamAction::Reject(_)
    ));
    assert!(matches!(
        resolve_h264_params_action(cur, Some(sps2), None, false),
        ParamAction::Reject(_)
    ));
}

#[test]
fn hevc_handles_full_partial_and_p_frame_parameter_sets() {
    let v1 = b"vps1".as_slice();
    let v2 = b"vps2".as_slice();
    let s1 = b"sps1".as_slice();
    let s2 = b"sps2".as_slice();
    let p1 = b"pps1".as_slice();
    let p2 = b"pps2".as_slice();
    let cur = Some((v1, s1, p1));

    // 全量相同 Reuse，全量变化 Rebuild。
    assert_eq!(
        resolve_hevc_params_action(cur, Some(v1), Some(s1), Some(p1), true),
        ParamAction::Reuse
    );
    assert_eq!(
        resolve_hevc_params_action(cur, Some(v1), Some(s2), Some(p2), true),
        ParamAction::Rebuild((v1, s2, p2))
    );
    // 仅单边 PPS 变更 -> 合并既有 VPS/SPS 重建。
    assert_eq!(
        resolve_hevc_params_action(cur, None, None, Some(p2), true),
        ParamAction::Rebuild((v1, s1, p2))
    );
    // 省略不变的 VPS、携带新 SPS+PPS -> 合并既有 VPS 重建。
    assert_eq!(
        resolve_hevc_params_action(cur, None, Some(s2), Some(p2), true),
        ParamAction::Rebuild((v1, s2, p2))
    );
    // 冗余子集重传 -> Reuse。
    assert_eq!(
        resolve_hevc_params_action(cur, Some(v1), None, Some(p1), true),
        ParamAction::Reuse
    );
    // 仅更新 SPS/VPS 缺 PPS -> Reject（绝不静默忽略）。
    assert!(matches!(
        resolve_hevc_params_action(cur, None, Some(s2), None, true),
        ParamAction::Reject(_)
    ));
    assert!(matches!(
        resolve_hevc_params_action(cur, Some(v2), None, None, true),
        ParamAction::Reject(_)
    ));
    // P 帧携带变更参数集 -> Reject。
    assert!(matches!(
        resolve_hevc_params_action(cur, None, None, Some(p2), false),
        ParamAction::Reject(_)
    ));
}
