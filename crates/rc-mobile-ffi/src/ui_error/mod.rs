//! 移动端 FFI 统一结构化错误信封与错误码解析边界。
//!
//! 约定:
//! - 所有失败 JSON 保留旧版 `error` + `kind` 字段确保旧版 iOS 前向兼容；
//! - 同时增量附加标准 `ui_error` 对象（`rc_client_core::ui_error::UiError`，camelCase 10 字段，
//!   与 `rabbitcontrol-spec` `RCUiError` 100% 字节级对齐）；
//! - 全链路固定使用 [`ErrorPlatform::Ios`] 解析中文文案与平台覆写。

use std::os::raw::c_char;

use rc_client_core::auth_client::AuthClientError;
use rc_client_core::ui_error::{
    classify_signal_error, codes, lookup_error_entry, resolve_ui_error, ErrorPlatform, IntoUiError,
    UiError,
};

use crate::{read_c_str, to_c_string};

/// 移动端 FFI 固定使用的错误文案平台（确保单测跑在 macOS 宿主上也输出 iOS 覆写文案）。
pub const MOBILE_ERROR_PLATFORM: ErrorPlatform = ErrorPlatform::Ios;

/// 移动端 FFI 统一结构化错误（`UiError` 装箱以保持 `Result<_, FfiError>` 轻量，避免栈膨胀）。
#[derive(Debug, Clone)]
pub(crate) struct FfiError {
    pub(crate) message: String,
    pub(crate) kind: &'static str,
    pub(crate) ui_error: Box<UiError>,
}

impl FfiError {
    /// 由 `AuthClientError` 构造带前向兼容 `kind` 与 iOS 规范 `UiError` 的错误信封。
    pub(crate) fn from_auth(err: &AuthClientError) -> Self {
        Self::from_auth_with_message(err.to_string(), err)
    }

    /// 由 `AuthClientError` 构造错误信封，并保留调用侧定制的旧版 `error` 文案前缀。
    pub(crate) fn from_auth_with_message(
        message: impl Into<String>,
        err: &AuthClientError,
    ) -> Self {
        let ui_error = err.to_ui_error(MOBILE_ERROR_PLATFORM);
        let kind = auth_error_kind(err, &ui_error);
        Self {
            message: message.into(),
            kind,
            ui_error: Box::new(ui_error),
        }
    }

    /// 通过规范错误码构造 `kind = "other"` 的错误信封。
    pub(crate) fn resolved(code: &str, detail: impl Into<String>) -> Self {
        Self::resolved_with_kind(code, "other", detail)
    }

    /// 通过规范错误码与显式 `kind` 构造错误信封。
    pub(crate) fn resolved_with_kind(
        code: &str,
        kind: &'static str,
        detail: impl Into<String>,
    ) -> Self {
        let detail_str = detail.into();
        let ui_error = resolve_ui_error(
            code,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            Some(detail_str.clone()),
        );
        Self {
            message: detail_str,
            kind,
            ui_error: Box::new(ui_error),
        }
    }

    /// 直接使用已构造的 `UiError` 包装错误信封。
    pub(crate) fn from_ui_error(
        message: impl Into<String>,
        kind: &'static str,
        ui_error: UiError,
    ) -> Self {
        Self {
            message: message.into(),
            kind,
            ui_error: Box::new(ui_error),
        }
    }

    /// JSON 参数缺失或反序列化失败。
    pub(crate) fn invalid_json(detail: impl Into<String>) -> Self {
        Self::resolved(codes::VALIDATION_INVALID_JSON, detail)
    }

    /// 业务输入字段缺失或非法。
    pub(crate) fn invalid_input(detail: impl Into<String>) -> Self {
        Self::resolved(codes::VALIDATION_INVALID_INPUT, detail)
    }

    /// 运行时配置不合法或与当前模式不匹配。
    pub(crate) fn invalid_config(detail: impl Into<String>) -> Self {
        Self::resolved(codes::VALIDATION_INVALID_CONFIG, detail)
    }

    /// 指定远控会话不存在。
    pub(crate) fn session_not_found() -> Self {
        Self::resolved(codes::SESSION_NOT_FOUND, "会话不存在")
    }

    /// 移动端运行时尚未初始化。
    pub(crate) fn runtime_not_initialized(detail: impl Into<String>) -> Self {
        Self::resolved(codes::SERVICE_RUNTIME_NOT_INITIALIZED, detail)
    }

    /// 信令客户端未启动。
    pub(crate) fn signal_not_started(detail: impl Into<String>) -> Self {
        Self::resolved(codes::SIGNAL_NOT_STARTED, detail)
    }

    /// 将信令建连/查询错误归因为结构化 iOS `UiError`。
    pub(crate) fn from_signal_error(message: impl Into<String>, raw_signal_err: &str) -> Self {
        let ui_error = classify_signal_error_for_ios(raw_signal_err);
        let kind = if ui_error.code == codes::AUTH_TOKEN_REUSE_DETECTED {
            "token_reuse"
        } else if matches!(
            ui_error.code.as_str(),
            codes::AUTH_UNAUTHORIZED
                | codes::AUTH_TOKEN_EXPIRED
                | codes::AUTH_TOKEN_REVOKED
                | codes::AUTH_RELOGIN_REQUIRED
        ) {
            "unauthorized"
        } else {
            "other"
        };
        Self {
            message: message.into(),
            kind,
            ui_error: Box::new(ui_error),
        }
    }

    /// 序列化为前向兼容的错误 JSON 对象：`{"error": "...", "kind": "...", "ui_error": {...}}`。
    pub(crate) fn to_json_value(&self) -> serde_json::Value {
        serde_json::json!({
            "error": self.message,
            "kind": self.kind,
            "ui_error": self.ui_error,
        })
    }

    /// 序列化为 JSON 字符串。
    pub(crate) fn to_json_string(&self) -> String {
        self.to_json_value().to_string()
    }

    /// 转换为调用方经 `rc_string_free` 释放的 C 字符串。
    pub(crate) fn into_c_string(self) -> *mut c_char {
        to_c_string(self.to_json_string())
    }
}

pub(crate) fn auth_error_kind(err: &AuthClientError, ui_error: &UiError) -> &'static str {
    if err.is_token_reuse() || ui_error.code == codes::AUTH_TOKEN_REUSE_DETECTED {
        "token_reuse"
    } else if err.is_unauthorized() {
        "unauthorized"
    } else if err.is_password_change_required()
        || ui_error.code == codes::AUTH_PASSWORD_CHANGE_REQUIRED
    {
        "password_change_required"
    } else if err.is_registration_disabled() || ui_error.code == codes::AUTH_REGISTRATION_DISABLED {
        "registration_disabled"
    } else if matches!(err, AuthClientError::ReloginRequired(_)) {
        "unauthorized"
    } else {
        "other"
    }
}

/// 将信令通道错误字符串归因为 iOS 平台 [`UiError`]，补充本地校验/未启动/钥匙串令牌过期分支。
pub(crate) fn classify_signal_error_for_ios(raw: &str) -> UiError {
    let trimmed = raw.trim();
    if trimmed.contains("请刷新钥匙串登录态") {
        return resolve_ui_error(
            codes::AUTH_RELOGIN_REQUIRED,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            Some(trimmed.to_string()),
        );
    }
    if trimmed.contains("设备码格式无效") {
        return resolve_ui_error(
            codes::VALIDATION_INVALID_INPUT,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            Some(trimmed.to_string()),
        );
    }
    if trimmed.contains("未启用信令服务器")
        || trimmed.contains("信令客户端已停止")
        || trimmed.contains("信令未启动")
    {
        return resolve_ui_error(
            codes::SIGNAL_NOT_STARTED,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            Some(trimmed.to_string()),
        );
    }
    let classified = classify_signal_error(trimmed, MOBILE_ERROR_PLATFORM);
    if classified.code == codes::NETWORK_UNREACHABLE
        && (trimmed.contains("获取信令认证令牌失败")
            || trimmed.contains("刷新失效信令认证令牌失败"))
    {
        return resolve_ui_error(
            codes::AUTH_RELOGIN_REQUIRED,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            Some(trimmed.to_string()),
        );
    }
    classified
}

/// 将 `rc-client-core` 按宿主编译平台生成的 `UiError` 归一化为 [`ErrorPlatform::Ios`] 文案。
///
/// 对带模板参数的条目保留已插值文案（当前目录中带参数条目均无 iOS 覆写），
/// 对无参数条目重新按 `ErrorPlatform::Ios` 解析以应用 iOS 平台覆写建议。
pub(crate) fn normalize_ui_error_for_ios(ui: UiError) -> UiError {
    let has_params = lookup_error_entry(&ui.code).is_some_and(|e| !e.params.is_empty());
    if has_params {
        ui
    } else {
        resolve_ui_error(&ui.code, MOBILE_ERROR_PLATFORM, &[], ui.status, ui.detail)
    }
}

/// 按 iOS 平台解析错误码或 wire alias，返回标准 `UiError` JSON（camelCase 10 字段，
/// 与 `rabbitcontrol-spec` `RCUiError` 100% 字节级对齐）。
///
/// - `code`：规范错误码（如 `"platform.ios.keychain_error"`）或 wire alias（如 `"ios_keychain_error"`）；
///   传入空指针、非 UTF-8、空白或未知码时安全兜底为 `"common.unknown"`。
/// - `detail`：可选原始技术诊断细节；传入空指针、非 UTF-8 或纯空白时省略 `detail` 字段。
/// - 返回值由 Rust 侧分配，调用方必须经 [`crate::rc_string_free`] 释放。
#[no_mangle]
pub extern "C" fn rc_ui_error_resolve(code: *const c_char, detail: *const c_char) -> *mut c_char {
    let raw_code = read_c_str(code).map(str::trim).unwrap_or("");
    let effective_code = if raw_code.is_empty() {
        codes::COMMON_UNKNOWN
    } else {
        raw_code
    };
    let detail_opt = read_c_str(detail).map(str::to_string);
    let ui_error = resolve_ui_error(effective_code, MOBILE_ERROR_PLATFORM, &[], None, detail_opt);
    let json = serde_json::to_string(&ui_error).unwrap_or_else(|_| {
        let fallback = resolve_ui_error(
            codes::COMMON_UNKNOWN,
            MOBILE_ERROR_PLATFORM,
            &[],
            None,
            None,
        );
        serde_json::to_string(&fallback).unwrap_or_else(|_| "{}".to_string())
    });
    to_c_string(json)
}

#[cfg(test)]
mod tests;
