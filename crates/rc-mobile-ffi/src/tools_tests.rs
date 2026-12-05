use rc_client_core::session_bridge::ToolClientError;
use rc_client_core::ui_error::codes;
use rc_session::{TOOL_CHANNEL_FILE, TOOL_CHANNEL_PORTMAP, TOOL_CHANNEL_TERMINAL};

use super::*;

#[test]
fn tool_error_to_ffi_maps_structured_variants_without_chinese_matching() {
    let forbidden = tool_error_to_ffi(ToolClientError::Forbidden {
        channel: TOOL_CHANNEL_FILE,
        message: "disabled by policy".to_string(),
    });
    assert_eq!(forbidden.kind, "other");
    assert_eq!(forbidden.ui_error.code, codes::TOOL_FORBIDDEN);
    assert!(forbidden.ui_error.message.contains("文件传输"));

    let limit = tool_error_to_ffi(ToolClientError::TerminalLimitReached(
        "max pty reached".to_string(),
    ));
    assert_eq!(limit.ui_error.code, codes::TOOL_TERMINAL_LIMIT_REACHED);

    let disc = tool_error_to_ffi(ToolClientError::Disconnected("not connected".to_string()));
    assert_eq!(disc.ui_error.code, codes::SESSION_DISCONNECTED);

    let timeout = tool_error_to_ffi(ToolClientError::Timeout("worker timed out".to_string()));
    assert_eq!(timeout.ui_error.code, codes::NETWORK_TIMEOUT);

    let bad_input = tool_error_to_ffi(ToolClientError::InvalidInput("bad dims".to_string()));
    assert_eq!(bad_input.ui_error.code, codes::VALIDATION_INVALID_INPUT);

    let pm_fail = tool_error_to_ffi(ToolClientError::Failed {
        channel: TOOL_CHANNEL_PORTMAP,
        message: "bind failed".to_string(),
    });
    assert_eq!(pm_fail.ui_error.code, codes::TOOL_PORTMAP_BIND_FAILED);

    let term_fail = tool_error_to_ffi(ToolClientError::NotFound {
        channel: TOOL_CHANNEL_TERMINAL,
        message: "term missing".to_string(),
    });
    assert_eq!(term_fail.ui_error.code, codes::TOOL_TERMINAL_FAILED);
}
