//! 工具通道 FFI:文件传输/终端/端口映射,全部挂在会话的 ToolClientHandle 上。
//!
//! 设计:`rc_tools_call` 统一分发(写操作),`rc_tools_poll` 统一收割(事件流)。
//! 全部阻塞式,移动端后台线程调用；错误归类全部消费 core 结构化 `ToolClientError`，
//! 绝不匹配中文文案子串；`rc_tools_poll` 仅在 `SESSIONS` 锁内排空原始事件，锁外序列化。

use std::os::raw::c_char;

use rc_client_core::session_bridge::ToolClientError;
use rc_client_core::ui_error::IntoUiError;
use serde::{Deserialize, Serialize};

use crate::ffi_guard::catch_unwind_json;
use crate::ui_error::{FfiError, MOBILE_ERROR_PLATFORM};
use crate::{read_c_str, to_c_string};

fn ok_json(v: serde_json::Value) -> *mut c_char {
    to_c_string(v.to_string())
}

pub(crate) fn tool_error_to_ffi(err: ToolClientError) -> FfiError {
    let ui_error = err.to_ui_error(MOBILE_ERROR_PLATFORM);
    FfiError::from_ui_error(err.to_string(), "other", ui_error)
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ToolOp {
    // ── 文件 ──
    FileListRemote {
        path: Option<String>,
    },
    FileMkdir {
        parent: String,
        name: String,
    },
    FileUpload {
        local_path: String,
        remote_dir: String,
    },
    FileDownload {
        remote_path: String,
        local_dir: String,
    },
    FileCancel {
        id: u64,
    },
    FileClearFinished,
    FileRemoveTransfer {
        id: u64,
    },
    FileRenameRemote {
        path: String,
        new_name: String,
    },
    FileDeleteRemote {
        path: String,
    },
    // ── 终端 ──
    TerminalOpen {
        cols: u16,
        rows: u16,
    },
    TerminalList,
    TerminalRename {
        term_id: u32,
        name: String,
    },
    TerminalUnlock {
        password: String,
    },
    TerminalAttach {
        term_id: u32,
        cols: u16,
        rows: u16,
    },
    TerminalDetach {
        term_id: u32,
    },
    TerminalInput {
        term_id: u32,
        /// UTF-8 文本(移动端键盘输入的天然形态)。
        text: String,
    },
    TerminalResize {
        term_id: u32,
        cols: u16,
        rows: u16,
    },
    TerminalClose {
        term_id: u32,
    },
    // ── 端口映射 ──
    PortmapList,
    PortmapAdd {
        name: String,
        local_port: u16,
        remote_host: String,
        remote_port: u16,
        #[serde(default = "default_true")]
        enabled: bool,
    },
    PortmapRemove {
        rule_id: u64,
    },
    PortmapToggle {
        rule_id: u64,
        enabled: bool,
    },
}

fn default_true() -> bool {
    true
}

#[derive(Serialize)]
struct ToolsPollResp<F, T, P> {
    file_events: Vec<F>,
    terminal_events: Vec<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    portmap_rules: Option<P>,
}

/// 工具写操作统一入口。输入 `{"op": "...", ...}`,返回 `{"ok": true, ...}` 或带 `ui_error` 的错误信封。
#[no_mangle]
pub extern "C" fn rc_tools_call(session_id: u64, json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let result: Result<serde_json::Value, FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let op: ToolOp = serde_json::from_str(s)
                .map_err(|e| FfiError::invalid_json(format!("参数解析: {e}")))?;
            // 仅短持 SESSIONS 锁校验观看模式/连接态并克隆轻量化 ToolClientHandle，锁外执行命令。
            if let ToolOp::TerminalUnlock { password } = &op {
                let unlock_res = crate::session::with_control_session(session_id, |h| {
                    h.submit_terminal_unlock_typed(password.clone(), None)
                })?;
                unlock_res.map_err(tool_error_to_ffi)?;
                return Ok(serde_json::json!({ "ok": true }));
            }
            let tools = crate::session::with_control_session(session_id, |h| h.tools())?;
            let exec: Result<serde_json::Value, ToolClientError> = (|| match &op {
                ToolOp::FileListRemote { path } => {
                    tools.file_list_remote_typed(path.clone())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileRemoveTransfer { id } => {
                    tools.file_remove_transfer_typed(*id)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileRenameRemote { path, new_name } => {
                    tools.file_rename_remote_typed(path.clone(), new_name.clone())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileDeleteRemote { path } => {
                    tools.file_delete_remote_typed(path.clone())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileMkdir { parent, name } => {
                    tools.file_mkdir_remote_typed(parent.clone(), name.clone())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileUpload {
                    local_path,
                    remote_dir,
                } => {
                    let id = tools.file_upload_typed(local_path, remote_dir)?;
                    Ok(serde_json::json!({ "ok": true, "transfer_id": id }))
                }
                ToolOp::FileDownload {
                    remote_path,
                    local_dir,
                } => {
                    let id = tools.file_download_typed(remote_path, local_dir)?;
                    Ok(serde_json::json!({ "ok": true, "transfer_id": id }))
                }
                ToolOp::FileCancel { id } => {
                    tools.file_cancel_typed(*id)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::FileClearFinished => {
                    tools.file_clear_finished_typed()?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalOpen { cols, rows } => {
                    let id = tools.terminal_open_typed(*cols, *rows)?;
                    Ok(serde_json::json!({ "ok": true, "term_id": id }))
                }
                ToolOp::TerminalRename { term_id, name } => {
                    tools.terminal_rename_typed(*term_id, name)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalUnlock { .. } => {
                    unreachable!("TerminalUnlock handled above")
                }
                ToolOp::TerminalList => {
                    tools.terminal_list_typed()?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalAttach {
                    term_id,
                    cols,
                    rows,
                } => {
                    tools.terminal_attach_typed(*term_id, *cols, *rows)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalDetach { term_id } => {
                    tools.terminal_detach_typed(*term_id)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalInput { term_id, text } => {
                    tools.terminal_input_typed(*term_id, text.as_bytes())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalResize {
                    term_id,
                    cols,
                    rows,
                } => {
                    tools.terminal_resize_typed(*term_id, *cols, *rows)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::TerminalClose { term_id } => {
                    tools.terminal_close_typed(*term_id)?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::PortmapList => {
                    let rules = tools.portmap_list();
                    Ok(serde_json::json!({ "ok": true, "rules": rules }))
                }
                ToolOp::PortmapAdd {
                    name,
                    local_port,
                    remote_host,
                    remote_port,
                    enabled,
                } => {
                    let (rule, _all) = tools.portmap_add_with_enabled_typed(
                        name.clone(),
                        *local_port,
                        remote_host.clone(),
                        *remote_port,
                        *enabled,
                    )?;
                    Ok(serde_json::json!({ "ok": true, "rule_id": rule.id }))
                }
                ToolOp::PortmapRemove { rule_id } => {
                    tools.portmap_delete_typed(*rule_id).map(|_| ())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
                ToolOp::PortmapToggle { rule_id, enabled } => {
                    tools.portmap_toggle_typed(*rule_id, *enabled).map(|_| ())?;
                    Ok(serde_json::json!({ "ok": true }))
                }
            })();
            exec.map_err(tool_error_to_ffi)
        })();
        match result {
            Ok(v) => ok_json(v),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 收割工具事件:文件事件 + 终端事件 + 端口映射快照,一次拉空。
///
/// 仅在 `SESSIONS` 锁内排空原始事件队列，释放锁后再执行一次性 JSON 序列化，避免阻塞并发键鼠输入。
#[no_mangle]
pub extern "C" fn rc_tools_poll(session_id: u64) -> *mut c_char {
    catch_unwind_json(|| {
        let Some((file_events, terminal_events, portmap_rules)) =
            crate::session::with_session(session_id, |h| {
                let mut fe = Vec::new();
                while let Some(ev) = h.try_recv_file_event() {
                    fe.push(ev);
                }
                let mut te = Vec::new();
                while let Some(ev) = h.try_recv_terminal_event() {
                    te.push(ev);
                }
                let pm = h.take_portmap_update();
                (fe, te, pm)
            })
        else {
            return FfiError::session_not_found().into_c_string();
        };

        let resp = ToolsPollResp {
            file_events,
            terminal_events,
            portmap_rules,
        };
        match serde_json::to_string(&resp) {
            Ok(json) => to_c_string(json),
            Err(_) => {
                // 单条兜底过滤：防止罕见序列化错误丢弃整批工具事件。
                let fe: Vec<serde_json::Value> = resp
                    .file_events
                    .iter()
                    .filter_map(|e| serde_json::to_value(e).ok())
                    .collect();
                let te: Vec<serde_json::Value> = resp
                    .terminal_events
                    .iter()
                    .filter_map(|e| serde_json::to_value(e).ok())
                    .collect();
                let mut out = serde_json::json!({
                    "file_events": fe,
                    "terminal_events": te,
                });
                if let Some(pm) = resp
                    .portmap_rules
                    .and_then(|rules| serde_json::to_value(&rules).ok())
                {
                    out["portmap_rules"] = pm;
                }
                ok_json(out)
            }
        }
    })
}

#[cfg(test)]
#[path = "tools_tests.rs"]
mod tests;
