//! Mobile command envelope. Desktop clients use SessionHandle directly.
use super::{FfiError, RegisteredSession, SessionCommand, SessionUpdate};
use rc_client_core::display_ctrl::DisplayControlMsg;
use rc_client_core::ui_error::codes;
use rc_client_core::updater::{self, RemoteHostVersion, RemoteUpdateRequest};
use serde::Deserialize;

pub(super) struct ControlState {
    peer_watch_only: bool,
    local_watch_only: bool,
    connected: bool,
    owner_grant: bool,
    host: Option<RemoteHostVersion>,
}

impl ControlState {
    pub(super) fn new(watch_only: bool, owner_grant: bool) -> Self {
        Self {
            peer_watch_only: watch_only,
            local_watch_only: false,
            connected: false,
            owner_grant,
            host: None,
        }
    }

    pub(super) fn observe(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::Negotiated { watch_only, .. } => {
                self.connected = true;
                self.peer_watch_only |= *watch_only && !self.local_watch_only;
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

impl MobileCommand {
    pub(super) fn dispatch(self, session: &mut RegisteredSession) -> Result<(), FfiError> {
        let handle = &session.handle;
        if !handle.is_running() {
            return Err(FfiError::resolved(
                codes::SESSION_DISCONNECTED,
                "会话已结束",
            ));
        }
        let control = &mut session.control;
        match self {
            Self::Core(cmd) => handle.send(cmd),
            Self::Control(ControlCommand::SetWatchOnly { enabled }) => {
                if !enabled && control.peer_watch_only {
                    return Err(FfiError::resolved(
                        codes::TOOL_FORBIDDEN,
                        "此会话仅允许观看",
                    ));
                }
                control.local_watch_only = enabled;
                handle.set_watch_only(enabled || control.peer_watch_only);
            }
            Self::Control(cmd) => {
                control.require_control()?;
                match cmd {
                    ControlCommand::TriggerRemoteUpdate {
                        release_json,
                        sha256sums,
                    } => {
                        handle.trigger_remote_update(remote_update(
                            control.update_target()?,
                            &release_json,
                            &sha256sums,
                        )?);
                    }
                    ControlCommand::CancelRemoteUpdate => {
                        control.update_target()?;
                        handle.cancel_remote_update();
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
mod tests {
    use super::*;

    fn host() -> RemoteHostVersion {
        RemoteHostVersion {
            version: "1.0.0".into(),
            arch: "arm64".into(),
            os: "macos".into(),
            update_capable: true,
            is_owner_session: true,
            service_installed: false,
        }
    }

    #[test]
    fn update_requires_owner_grant_and_host_confirmation() {
        let mut state = ControlState::new(false, false);
        state.observe(&SessionUpdate::HostVersion(host()));
        assert!(state.update_target().is_err());
        state.owner_grant = true;
        assert!(state.update_target().is_ok());
        state.host.as_mut().unwrap().is_owner_session = false;
        assert!(state.update_target().is_err());
    }

    #[test]
    fn manifest_requires_newer_matching_official_package_and_checksum() {
        let asset = "RabbitControl-1.1.0-arm64.dmg";
        let url = format!(
            "https://github.com/{}/releases/download/v1.1.0/{asset}",
            updater::DEFAULT_GITHUB_REPO
        );
        let manifest = serde_json::json!({"tag_name":"v1.1.0","assets":[{"name":asset,"browser_download_url":url}]}).to_string();
        let digest = "ab".repeat(32);
        let sums = format!("{digest}  {asset}");
        let request = remote_update(&host(), &manifest, &sums).expect("valid release");
        assert_eq!(request.expected_sha256, digest);
        assert_eq!(request.download_url, url);
        assert!(remote_update(&host(), &manifest, "").is_err());
        assert!(remote_update(
            &host(),
            &manifest.replace("github.com", "example.org"),
            &sums
        )
        .is_err());
        assert!(remote_update(
            &RemoteHostVersion {
                arch: "x86_64".into(),
                ..host()
            },
            &manifest,
            &sums
        )
        .is_err());
        assert!(remote_update(
            &RemoteHostVersion {
                version: "1.1.0".into(),
                ..host()
            },
            &manifest,
            &sums
        )
        .is_err());
    }

    #[test]
    fn read_only_sessions_cannot_dispatch_display_commands() {
        let mut state = ControlState::new(true, false);
        state.connected = true;
        assert!(state.require_control().is_err());
        state.peer_watch_only = false;
        state.local_watch_only = true;
        assert!(state.require_control().is_err());
        state.local_watch_only = false;
        assert!(state.require_control().is_ok());
    }
}
