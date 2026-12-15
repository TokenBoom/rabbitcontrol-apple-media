//! 远控会话 FFI:打开/轮询/输入/指令/关闭。
//!
//! 会话句柄注册表:移动端每次会话一个 u64 id。
//! 全部函数非阻塞(spawn 后立即返回,连接进度经 `rc_session_poll` 推送),
//! 但 `rc_session_open` 内部有少量同步初始化,仍建议后台线程调用。
//! `SESSIONS` 锁内仅执行极短的句柄查表或原始事件队列排空，绝不在锁内做 JSON 序列化或阻塞等待。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rc_client_core::app_prefs::{DEFAULT_BITRATE_BPS, DEFAULT_FPS};
use rc_client_core::session_bridge::{
    SessionCommand, SessionHandle, SessionUpdate, UiSessionConfig,
};
use rc_client_core::ui_error::{classify_session_reason, codes, tool_forbidden_ui_error};
use rc_input::InputEvent;
use rc_session::ToolPermissions;
use serde::{Deserialize, Serialize};

use crate::ffi_guard::catch_unwind_json;
use crate::ui_error::{normalize_ui_error_for_ios, FfiError, MOBILE_ERROR_PLATFORM};
use crate::{read_c_str, to_c_string};

const SESSION_CLOSE_MAX_WAIT: Duration = Duration::from_millis(300);

#[path = "session_controls.rs"]
mod controls;
use controls::{ControlState, MobileCommand};

struct RegisteredSession {
    handle: SessionHandle,
    control: ControlState,
}

fn sessions() -> &'static Mutex<HashMap<u64, RegisteredSession>> {
    static SESSIONS: OnceLock<Mutex<HashMap<u64, RegisteredSession>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn lock_sessions() -> std::sync::MutexGuard<'static, HashMap<u64, RegisteredSession>> {
    sessions().lock().unwrap_or_else(|e| e.into_inner())
}

/// 在会话上执行短闭包(供 tools/runtime 复用);会话不存在返回 None。
pub(crate) fn with_session<R>(id: u64, f: impl FnOnce(&SessionHandle) -> R) -> Option<R> {
    lock_sessions().get(&id).map(|session| f(&session.handle))
}

/// 在具有远端控制权限的已连接会话上执行短闭包（供工具调用统一执行观看模式与连接态守卫）。
pub(crate) fn with_control_session<R>(
    id: u64,
    f: impl FnOnce(&SessionHandle) -> R,
) -> Result<R, FfiError> {
    let sessions = lock_sessions();
    let session = sessions.get(&id).ok_or_else(FfiError::session_not_found)?;
    if !session.handle.is_running() {
        return Err(FfiError::resolved(
            codes::SESSION_DISCONNECTED,
            "会话已结束",
        ));
    }
    session.control.require_control()?;
    Ok(f(&session.handle))
}

/// 注册会话句柄并返回 id(供 runtime 一键连接复用)。
pub(crate) fn register_session(handle: SessionHandle, watch_only: bool, owner: bool) -> u64 {
    let id = next_id();
    lock_sessions().insert(
        id,
        RegisteredSession {
            handle,
            control: ControlState::new(watch_only, owner),
        },
    );
    id
}

/// `rc_session_open` 输入。
#[derive(Debug, Deserialize)]
struct OpenRequest {
    /// 对端直连地址 `ip:port`(无信令直连模式)。
    connect_addr: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    watch_only: bool,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
    #[serde(default)]
    fps: Option<u32>,
    #[serde(default)]
    bitrate_bps: Option<u32>,
    #[serde(default = "default_true")]
    prefer_hardware_decode: bool,
    #[serde(default)]
    clipboard_enabled: bool,
    #[serde(default = "default_audio_enabled")]
    audio_enabled: bool,
    #[serde(default)]
    tools_only: bool,
    #[serde(default)]
    still_refinement_enabled: Option<bool>,
}

impl OpenRequest {
    fn into_ui_config(self, addr: SocketAddr) -> UiSessionConfig {
        let (width, height, fps, bitrate_bps) =
            normalize_initial_stream_params(self.width, self.height, self.fps, self.bitrate_bps);
        UiSessionConfig {
            connect_addr: addr,
            password: self.password,
            watch_only: self.watch_only,
            width,
            height,
            fps,
            bitrate_bps,
            prefer_hardware: true,
            prefer_hardware_decode: self.prefer_hardware_decode,
            clipboard_enabled: self.clipboard_enabled,
            audio_enabled: self.audio_enabled,
            tools_only: self.tools_only,
            still_refinement_enabled: self.still_refinement_enabled.unwrap_or_else(|| {
                rc_client_core::app_prefs::default_still_refinement_for_bitrate(bitrate_bps)
            }),
            ..UiSessionConfig::default()
        }
    }
}

pub(crate) fn default_true() -> bool {
    true
}
pub(crate) fn default_audio_enabled() -> bool {
    cfg!(target_os = "ios")
}

/// 归一化初始建连流参数：
/// - 仅当 `width > 0 && height > 0` 时保留显式分辨率；其余（省略/`null`/全 `0`/单边 `0`）统一归为 `(0, 0)`；
/// - `fps` / `bitrate_bps` 省略、`null` 或为 `0` 时对齐 `rc_client_core::app_prefs::{DEFAULT_FPS, DEFAULT_BITRATE_BPS}`。
pub(crate) fn normalize_initial_stream_params(
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    bitrate_bps: Option<u32>,
) -> (u32, u32, u32, u32) {
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => (0, 0),
    };
    let fps = fps.filter(|&v| v > 0).unwrap_or(DEFAULT_FPS);
    let bitrate_bps = bitrate_bps
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_BITRATE_BPS);
    (w, h, fps, bitrate_bps)
}

#[derive(Serialize)]
struct ToolPermissionsWire {
    allow_file_transfer: bool,
    allow_terminal: bool,
    allow_port_map: bool,
}

impl From<ToolPermissions> for ToolPermissionsWire {
    fn from(perms: ToolPermissions) -> Self {
        Self {
            allow_file_transfer: perms.allow_file_transfer,
            allow_terminal: perms.allow_terminal,
            allow_port_map: perms.allow_port_map,
        }
    }
}

#[derive(Serialize)]
struct SessionPollResp {
    updates: Vec<SessionUpdate>,
    running: bool,
    tool_permissions: ToolPermissionsWire,
}

/// 将 `SessionUpdate` 中附带的结构化错误统一按 iOS 平台归一化，并保证 `Ended` 始终携带 `ui_error`。
pub(crate) fn normalize_session_update_for_ios(update: SessionUpdate) -> SessionUpdate {
    match update {
        SessionUpdate::Ended {
            reason,
            recoverable,
            ui_error,
        } => {
            let normalized = match ui_error {
                Some(ui) => normalize_ui_error_for_ios(ui),
                None => classify_session_reason(&reason, MOBILE_ERROR_PLATFORM),
            };
            SessionUpdate::Ended {
                reason,
                recoverable,
                ui_error: Some(normalized),
            }
        }
        SessionUpdate::ToolPermissionDenied { channel, ui_error } => {
            SessionUpdate::ToolPermissionDenied {
                channel,
                ui_error: tool_forbidden_ui_error(channel, MOBILE_ERROR_PLATFORM, ui_error.detail),
            }
        }
        other => other,
    }
}

/// 打开会话。返回 `{"session_id": N}` 或错误信封。
#[no_mangle]
pub extern "C" fn rc_session_open(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let result: Result<u64, FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let req: OpenRequest = serde_json::from_str(s)
                .map_err(|e| FfiError::invalid_json(format!("JSON 参数解析失败: {e}")))?;
            let addr: SocketAddr = req.connect_addr.parse().map_err(|_| {
                FfiError::invalid_input(format!("connect_addr 非法: {}", req.connect_addr))
            })?;
            let cfg = req.into_ui_config(addr);
            let watch_only = cfg.watch_only;
            let handle = SessionHandle::try_spawn(cfg).map_err(|e| {
                FfiError::resolved(codes::COMMON_UNKNOWN, format!("启动远控会话线程失败: {e}"))
            })?;
            Ok(register_session(handle, watch_only, false))
        })();
        match result {
            Ok(id) => to_c_string(serde_json::json!({ "session_id": id }).to_string()),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 排空会话状态更新队列。输入 `{"session_id": N}`;
/// 返回 `{"updates": [...], "running": bool, "tool_permissions": {...}}`。
#[no_mangle]
pub extern "C" fn rc_session_poll(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        #[derive(Deserialize)]
        struct Req {
            session_id: u64,
        }
        let result: Result<String, FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let req: Req =
                serde_json::from_str(s).map_err(|e| FfiError::invalid_json(e.to_string()))?;
            // 仅在 SESSIONS 锁内排空原始事件、推进控制状态并快照原子/权限状态，释放锁后再做归一化与 JSON 序列化。
            let (raw_updates, running, perms) = {
                let mut sessions = lock_sessions();
                let Some(session) = sessions.get_mut(&req.session_id) else {
                    return Err(FfiError::session_not_found());
                };
                let mut raw = Vec::new();
                while let Some(update) = session.handle.try_recv_update() {
                    session.control.observe(&update);
                    raw.push(update);
                }
                (
                    raw,
                    session.handle.is_running(),
                    session.handle.tool_permissions(),
                )
            };
            let updates: Vec<SessionUpdate> = raw_updates
                .into_iter()
                .map(normalize_session_update_for_ios)
                .collect();
            let resp = SessionPollResp {
                updates,
                running,
                tool_permissions: perms.into(),
            };
            match serde_json::to_string(&resp) {
                Ok(serialized) => Ok(serialized),
                Err(_) => {
                    // 单条兜底过滤：防止极罕见异常字段拖垮整批状态更新。
                    let filtered: Vec<serde_json::Value> = resp
                        .updates
                        .iter()
                        .filter_map(|u| serde_json::to_value(u).ok())
                        .collect();
                    Ok(serde_json::json!({
                        "updates": filtered,
                        "running": resp.running,
                        "tool_permissions": resp.tool_permissions,
                    })
                    .to_string())
                }
            }
        })();
        match result {
            Ok(json) => to_c_string(json),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 查询指定远控会话当前被控端通告的工具通道权限 JSON:
/// `{"allow_file_transfer": bool, "allow_terminal": bool, "allow_port_map": bool}`。
#[no_mangle]
pub extern "C" fn rc_session_tool_permissions_json(session_id: u64) -> *mut c_char {
    catch_unwind_json(|| {
        let Some(perms) = with_session(session_id, SessionHandle::tool_permissions) else {
            return FfiError::session_not_found().into_c_string();
        };
        let wire = ToolPermissionsWire::from(perms);
        to_c_string(serde_json::to_string(&wire).unwrap_or_else(|_| "{}".to_string()))
    })
}

/// 查询指定远控会话最新的 `codec_choice_v1` 编解码能力与切换状态快照 JSON:
/// `{"snapshot": CodecChoiceSnapshot | null}`。
///
/// 仅在 `SESSIONS` 锁内克隆当前快照，释放锁后再执行 JSON 序列化；会话不存在返回统一错误信封。
#[no_mangle]
pub extern "C" fn rc_session_codec_choice_snapshot_json(session_id: u64) -> *mut c_char {
    catch_unwind_json(|| {
        let Some(snapshot) = with_session(session_id, SessionHandle::codec_choice_snapshot) else {
            return FfiError::session_not_found().into_c_string();
        };
        let payload = serde_json::json!({ "snapshot": snapshot });
        to_c_string(payload.to_string())
    })
}

/// 发送低频控制指令。输入 `{"session_id": N, "command": {...}}`。
#[no_mangle]
pub extern "C" fn rc_session_command(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        #[derive(Deserialize)]
        struct Req {
            session_id: u64,
            command: MobileCommand,
        }
        let result: Result<(), FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let req: Req =
                serde_json::from_str(s).map_err(|e| FfiError::invalid_json(e.to_string()))?;
            controls::dispatch_command(req.session_id, req.command)
        })();
        match result {
            Ok(()) => to_c_string(r#"{"ok":true}"#.to_string()),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 发送输入事件。输入:`{"session_id": N, "kind": "mouse_move"|"mouse_button"|"mouse_wheel"|"key", ...}`。
#[no_mangle]
pub extern "C" fn rc_session_input(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        #[derive(Deserialize)]
        struct Req {
            session_id: u64,
            kind: String,
            #[serde(default)]
            x: u16,
            #[serde(default)]
            y: u16,
            #[serde(default)]
            button: Option<String>,
            #[serde(default)]
            pressed: bool,
            #[serde(default)]
            delta: i16,
            #[serde(default)]
            horizontal: bool,
            #[serde(default)]
            scancode: u16,
            #[serde(default)]
            modifiers: u8,
        }
        let result: Result<(), FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let req: Req =
                serde_json::from_str(s).map_err(|e| FfiError::invalid_json(e.to_string()))?;
            let ev = match req.kind.as_str() {
                "mouse_move" => InputEvent::MouseMove { x: req.x, y: req.y },
                "mouse_button" => {
                    let button = match req.button.as_deref() {
                        Some("left") => rc_input::MouseButton::Left,
                        Some("right") => rc_input::MouseButton::Right,
                        Some("middle") => rc_input::MouseButton::Middle,
                        other => {
                            return Err(FfiError::invalid_input(format!("button 非法: {other:?}")));
                        }
                    };
                    InputEvent::MouseButton {
                        button,
                        pressed: req.pressed,
                    }
                }
                "mouse_wheel" => InputEvent::MouseWheel {
                    delta: req.delta,
                    horizontal: req.horizontal,
                },
                "key" => InputEvent::Key {
                    scancode: req.scancode,
                    pressed: req.pressed,
                    modifiers: req.modifiers,
                },
                other => return Err(FfiError::invalid_input(format!("kind 非法: {other}"))),
            };
            let sessions = lock_sessions();
            let Some(session) = sessions.get(&req.session_id) else {
                return Err(FfiError::session_not_found());
            };
            session.handle.send_input(ev);
            Ok(())
        })();
        match result {
            Ok(()) => to_c_string(r#"{"ok":true}"#.to_string()),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 关闭并有界销毁会话。输入 `{"session_id": N}`。
///
/// 先从全局表摘除并释放 `SESSIONS` 锁，再以 `SESSION_CLOSE_MAX_WAIT`（300ms）上限执行
/// `SessionHandle::detach_and_abort`（保留 80ms 优雅 `Bye`/`LockScreen` 窗口，超时交由后台 reaper 回收）。
#[no_mangle]
pub extern "C" fn rc_session_close(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        #[derive(Deserialize)]
        struct Req {
            session_id: u64,
        }
        let result: Result<(), FfiError> = (|| {
            let Some(s) = read_c_str(json) else {
                return Err(FfiError::invalid_json("缺少 JSON 参数"));
            };
            let req: Req =
                serde_json::from_str(s).map_err(|e| FfiError::invalid_json(e.to_string()))?;
            let Some(session) = lock_sessions().remove(&req.session_id) else {
                return Ok(()); // 已关闭,幂等
            };
            session.handle.detach_and_abort(SESSION_CLOSE_MAX_WAIT);
            Ok(())
        })();
        match result {
            Ok(()) => to_c_string(r#"{"ok":true}"#.to_string()),
            Err(e) => e.into_c_string(),
        }
    })
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
