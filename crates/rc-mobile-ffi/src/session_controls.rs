//! Mobile command envelope. Desktop clients use SessionHandle directly.
use super::{lock_sessions, FfiError, RegisteredSession, SessionCommand, SessionUpdate};
use rc_client_core::display_ctrl::DisplayControlMsg;
use rc_client_core::ui_error::codes;
use rc_client_core::updater::{self, RemoteHostVersion, RemoteUpdateRequest};
use serde::Deserialize;

pub(super) struct ControlState {
    peer_watch_only: bool,
    local_watch_only: bool,
    /// 记录是否已触发过本地 `SetWatchOnly` 切换，防止滞后的 `Negotiated { watch_only: true }`
    /// 快照在用户切回可控后将 `peer_watch_only` 永久锁死。
    local_watch_toggled: bool,
    connected: bool,
    owner_grant: bool,
    host: Option<RemoteHostVersion>,
}

impl ControlState {
    pub(super) fn new(watch_only: bool, owner_grant: bool) -> Self {
        Self {
            peer_watch_only: watch_only,
            local_watch_only: false,
            local_watch_toggled: false,
            connected: false,
            owner_grant,
            host: None,
        }
    }

    pub(super) fn observe(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::Negotiated { watch_only, .. } => {
                self.connected = true;
                if !self.local_watch_toggled {
                    self.peer_watch_only |= *watch_only;
                }
            }
            SessionUpdate::HostVersion(host) => self.host = Some(host.clone()),
            SessionUpdate::Reconnecting { .. }
            | SessionUpdate::Disconnected { .. }
            | SessionUpdate::Ended { .. } => {
                self.connected = false;
                self.host = None;
            }
            _ => {}
        }
    }

    pub(super) fn require_control(&self) -> Result<(), FfiError> {
        if !self.connected {
            return Err(FfiError::resolved(
                codes::SESSION_DISCONNECTED,
                "会话尚未连接",
            ));
        }
        if self.peer_watch_only || self.local_watch_only {
            return Err(FfiError::resolved(
                codes::TOOL_FORBIDDEN,
                "观看模式禁止远端控制",
            ));
        }
        Ok(())
    }

    fn update_target(&self) -> Result<&RemoteHostVersion, FfiError> {
        self.host
            .as_ref()
            .filter(|h| self.owner_grant && h.is_owner_session && h.update_capable)
            .ok_or_else(|| {
                FfiError::resolved(
                    codes::TOOL_FORBIDDEN,
                    "远端更新需要已验证的本人会话及支持升级的被控端",
                )
            })
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum MobileCommand {
    Core(SessionCommand),
    Control(ControlCommand),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ControlCommand {
    SetWatchOnly {
        enabled: bool,
    },
    SwitchDisplay {
        display_id: u32,
    },
    CreateVirtualDisplay {
        width: u32,
        height: u32,
        hidpi: bool,
    },
    RemoveVirtualDisplay {
        display_id: u32,
    },
    SetPrivacyMode {
        mode: String,
        #[serde(default)]
        preset: String,
    },
    SetHostMute {
        muted: bool,
    },
    TriggerRemoteUpdate {
        release_json: String,
        sha256sums: String,
    },
    CancelRemoteUpdate,
}

/// 分发移动端会话指令；耗时的远端升级清单 JSON / SHA-256 校验严格在全局 `SESSIONS` 锁外完成，
/// 并在复检会话状态与目标版本未漂移后再投递非阻塞控制帧。
pub(super) fn dispatch_command(session_id: u64, command: MobileCommand) -> Result<(), FfiError> {
    if let MobileCommand::Control(ControlCommand::TriggerRemoteUpdate {
        release_json,
        sha256sums,
    }) = command
    {
        let host = {
            let sessions = lock_sessions();
            let session = sessions
                .get(&session_id)
                .ok_or_else(FfiError::session_not_found)?;
            if !session.handle.is_running() {
                return Err(FfiError::resolved(
                    codes::SESSION_DISCONNECTED,
                    "会话已结束",
                ));
            }
            session.control.require_control()?;
            session.control.update_target()?.clone()
        };
        let update_req = remote_update(&host, &release_json, &sha256sums)?;
        let sessions = lock_sessions();
        let session = sessions
            .get(&session_id)
            .ok_or_else(FfiError::session_not_found)?;
        if !session.handle.is_running() {
            return Err(FfiError::resolved(
                codes::SESSION_DISCONNECTED,
                "会话已结束",
            ));
        }
        session.control.require_control()?;
        let current_host = session.control.update_target()?;
        if current_host.version != host.version
            || current_host.os != host.os
            || current_host.arch != host.arch
        {
            return Err(FfiError::resolved(
                codes::SESSION_DISCONNECTED,
                "被控端状态已变更，请重新触发远端更新",
            ));
        }
        session.handle.trigger_remote_update(update_req);
        return Ok(());
    }

    let mut sessions = lock_sessions();
    let session = sessions
        .get_mut(&session_id)
        .ok_or_else(FfiError::session_not_found)?;
    command.dispatch_locked(session)
}

impl MobileCommand {
    fn dispatch_locked(self, session: &mut RegisteredSession) -> Result<(), FfiError> {
        let handle = &session.handle;
        if !handle.is_running() {
            return Err(FfiError::resolved(
                codes::SESSION_DISCONNECTED,
                "会话已结束",
            ));
        }
        let control = &mut session.control;
        match self {
            Self::Core(SessionCommand::LockRemoteScreen) => {
                control.require_control()?;
                handle.send(SessionCommand::LockRemoteScreen);
            }
            Self::Core(cmd) => handle.send(cmd),
            Self::Control(ControlCommand::SetWatchOnly { enabled }) => {
                if !enabled && control.peer_watch_only {
                    return Err(FfiError::resolved(
                        codes::TOOL_FORBIDDEN,
                        "此会话仅允许观看",
                    ));
                }
                control.local_watch_toggled = true;
                control.local_watch_only = enabled;
                handle.set_watch_only(enabled || control.peer_watch_only);
            }
            Self::Control(cmd) => {
                control.require_control()?;
                match cmd {
                    ControlCommand::CancelRemoteUpdate => {
                        control.update_target()?;
                        handle.cancel_remote_update();
                    }
                    ControlCommand::TriggerRemoteUpdate { .. } => {
                        unreachable!("TriggerRemoteUpdate is handled lock-free in dispatch_command")
                    }
                    display => handle.send_display_ctrl(display.into_display_message()?),
                }
            }
        }
        Ok(())
    }
}

impl ControlCommand {
    fn into_display_message(self) -> Result<DisplayControlMsg, FfiError> {
        match self {
            Self::SwitchDisplay { display_id } => {
                Ok(DisplayControlMsg::SwitchDisplay { display_id })
            }
            Self::RemoveVirtualDisplay { display_id } => {
                Ok(DisplayControlMsg::RemoveVirtualDisplay { display_id })
            }
            Self::CreateVirtualDisplay {
                width,
                height,
                hidpi,
            } if width > 0 && height > 0 => Ok(DisplayControlMsg::CreateVirtualDisplay {
                width,
                height,
                hidpi,
            }),
            Self::SetPrivacyMode { mode, preset }
                if matches!(mode.as_str(), "off" | "privacy" | "black") =>
            {
                Ok(DisplayControlMsg::SetPrivacyMode {
                    mode,
                    preset,
                    custom_image_base64: None,
                })
            }
            Self::SetHostMute { muted } => Ok(DisplayControlMsg::SetHostMute {
                muted,
                restore_on_exit: true,
            }),
            _ => Err(FfiError::invalid_input("显示控制参数无效")),
        }
    }
}

fn remote_update(
    host: &RemoteHostVersion,
    json: &str,
    sums: &str,
) -> Result<RemoteUpdateRequest, FfiError> {
    let mut release = updater::parse_github_release_json(json).map_err(FfiError::invalid_input)?;
    if !updater::is_newer_version(&release.version, &host.version) {
        return Err(FfiError::invalid_input(format!(
            "被控端已是最新版本（v{}）",
            host.version
        )));
    }
    updater::attach_sha256sums(&mut release, sums);
    let asset = updater::select_asset_for_target(&release, &host.os, &host.arch)
        .ok_or_else(|| FfiError::invalid_input("找不到适用于被控端的安装包"))?;
    let canonical = format!(
        "https://github.com/{}/releases/download/{}/{}",
        updater::DEFAULT_GITHUB_REPO,
        release.tag,
        asset.name
    );
    if !updater::is_safe_asset_name(&release.tag)
        || !updater::is_safe_asset_name(&asset.name)
        || asset.download_url != canonical
    {
        return Err(FfiError::invalid_input("安装包来源与官方版本清单不符"));
    }
    let digest = asset
        .sha256
        .filter(|s| updater::is_valid_sha256_hex(s))
        .ok_or_else(|| FfiError::invalid_input("安装包缺少有效 SHA-256 校验值"))?;
    Ok(RemoteUpdateRequest {
        target_version: release.version,
        download_url: canonical,
        expected_sha256: digest,
        asset_name: asset.name,
        mirror_url: String::new(),
        relay_fallback_allowed: false,
    })
}

#[cfg(test)]
#[path = "session_controls_tests.rs"]
mod tests;
