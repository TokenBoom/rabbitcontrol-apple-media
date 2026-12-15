//! 移动端运行时 FFI:认证会话管理 + 信令连接 + 一键设备连接。
//!
//! 分层:`auth.rs` 是无状态 HTTP 包装;本模块是有状态运行时——
//! 包装 core `AuthSessionManager`(令牌持久化/自动刷新/设备证书签发)
//! 与 `SignalClientHandle`(信令),把「输入 9 位设备码建立远控会话」
//! 的整条链(证书确保 → 信令请求 → 路由三阶 → mTLS/免密票据)
//! 压缩为一次 `rc_runtime_connect` 调用。
//!
//! 全部函数阻塞式,移动端必须在后台线程调用；全局 `RUNTIME` 锁仅在纳秒级
//! 克隆 `Arc<Runtime>` 时短暂持有，绝不跨网络请求、线程 join 或 JSON 序列化持锁。

use std::collections::BTreeMap;
use std::os::raw::c_char;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rc_client_core::auth_client::{
    parse_rfc3339_unix_sec, AuthClientError, AuthHttpClient, AuthSessionManager, BindDeviceRequest,
};
use rc_client_core::cert_manager::{CertManager, DeviceCertMetadata};
use rc_client_core::proxy::{active_proxy_config, set_global_proxy_config, ProxyConfig};
use rc_client_core::relay_transport::SessionMtlsBundle;
use rc_client_core::server_config::{ServerConfig, ServerStatusSnapshot};
use rc_client_core::session_bridge::{SessionHandle, UiSessionConfig};
use rc_client_core::signal_client::{SignalClientHandle, SignalClientOptions, WolAckResult};
use rc_client_core::ui_error::{codes, IntoUiError, UiError};
use serde::Deserialize;

use crate::ffi_guard::catch_unwind_json;
use crate::ui_error::{
    classify_signal_error_for_ios, normalize_ui_error_for_ios, FfiError, MOBILE_ERROR_PLATFORM,
};
use crate::{read_c_str, to_c_string};

const SIGNAL_STOP_MAX_WAIT: Duration = Duration::from_millis(300);

struct Runtime {
    auth: Arc<AuthSessionManager>,
    external_auth: bool,
    cert_manager: Arc<CertManager>,
    signal: Mutex<Option<Arc<SignalClientHandle>>>,
    /// 单调递增信令生命周期代际号：防止并发 `rc_signal_start` 在网络返回后把过期句柄回写覆盖
    /// 更新的启动或已执行的 `rc_signal_stop` / `rc_runtime_init`。
    signal_gen: AtomicU64,
    /// 该 `Runtime` 实例是否已被后续 `rc_runtime_init` 替换淘汰。
    disposed: AtomicBool,
}

impl Runtime {
    fn is_signal_generation_current(&self, expected_gen: u64) -> bool {
        !self.disposed.load(Ordering::Acquire)
            && self.signal_gen.load(Ordering::Acquire) == expected_gen
    }
}

fn runtime() -> &'static Mutex<Option<Arc<Runtime>>> {
    static RT: OnceLock<Mutex<Option<Arc<Runtime>>>> = OnceLock::new();
    RT.get_or_init(|| Mutex::new(None))
}

fn lock_rt() -> std::sync::MutexGuard<'static, Option<Arc<Runtime>>> {
    runtime().lock().unwrap_or_else(|e| e.into_inner())
}

fn clone_runtime() -> Result<Arc<Runtime>, FfiError> {
    lock_rt().as_ref().map(Arc::clone).ok_or_else(|| {
        FfiError::runtime_not_initialized("运行时尚未初始化,请先调用 rc_runtime_init")
    })
}

fn clone_active_signal(rt: &Runtime) -> Option<Arc<SignalClientHandle>> {
    rt.signal
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(Arc::clone)
}

fn stop_signal_bounded(old: Arc<SignalClientHandle>) {
    old.set_drop_max_wait(Some(Duration::ZERO));
    old.request_stop();
    if let Ok(owned) = Arc::try_unwrap(old) {
        owned.detach_and_stop(SIGNAL_STOP_MAX_WAIT);
    }
}

fn parse<'a, T: Deserialize<'a>>(ptr: *const c_char) -> Result<T, FfiError> {
    let Some(s) = read_c_str(ptr) else {
        return Err(FfiError::invalid_json("缺少 JSON 参数"));
    };
    serde_json::from_str(s).map_err(|e| FfiError::invalid_json(format!("JSON 参数解析失败: {e}")))
}

fn with_runtime(f: impl FnOnce(&Runtime) -> Result<serde_json::Value, FfiError>) -> *mut c_char {
    let rt = match clone_runtime() {
        Ok(rt) => rt,
        Err(e) => return e.into_c_string(),
    };
    match f(&rt) {
        Ok(v) => to_c_string(v.to_string()),
        Err(e) => e.into_c_string(),
    }
}

pub(crate) fn normalize_server_status_for_ios(
    mut snap: ServerStatusSnapshot,
) -> ServerStatusSnapshot {
    let non_empty_err = snap
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    snap.ui_error = match snap.ui_error {
        Some(ui) => Some(normalize_ui_error_for_ios(ui)),
        None => non_empty_err.map(classify_signal_error_for_ios),
    };
    snap
}

// ── 初始化 ──

#[derive(Deserialize)]
struct InitRequest {
    /// The app's Keychain owns token persistence and refresh.
    #[serde(default)]
    external_auth: bool,
    /// 服务端主机(IP 或域名)。
    server_host: String,
    #[serde(default = "default_use_https")]
    use_https: bool,
    #[serde(default = "default_signal_port")]
    signal_port: u16,
    #[serde(default = "default_relay_port")]
    relay_port: u16,
    #[serde(default = "default_api_port")]
    api_port: u16,
    /// 数据目录(存放设备密钥/证书/会话持久化);iOS 传 App 容器内路径。
    data_dir: String,
    /// 可选调试日志目录(优先级最高;未传时仅在进程尚未通过 `rc_debug_log_set_dir`
    /// 或 `RC_CONFIG_DIR` 指定目录时，默认回落 `data_dir/logs`)。
    #[serde(default)]
    logs_dir: Option<String>,
    /// 服务端 CA PEM(HTTPS/mTLS 校验);可由 `rc_server_probe` 预取。
    #[serde(default)]
    ca_cert_pem: Option<String>,
    #[serde(default)]
    ca_fingerprint_sha256: Option<String>,
    #[serde(default)]
    server_auth_pubkey_hex: Option<String>,
}

fn default_signal_port() -> u16 {
    21116
}
fn default_relay_port() -> u16 {
    21117
}
fn default_api_port() -> u16 {
    21118
}
fn default_use_https() -> bool {
    true
}

fn now_sec() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn access_token_for_signal(auth: &AuthSessionManager, external: bool) -> Result<String, String> {
    if external {
        auth.current_session()
            .filter(|s| s.access_expires_at_unix_sec > now_sec())
            .map(|s| s.access_token)
            .ok_or_else(|| codes::AUTH_RELOGIN_REQUIRED.to_string())
    } else {
        auth.ensure_valid_access_token()
            .map_err(|e| e.to_ui_error(MOBILE_ERROR_PLATFORM).code)
    }
}

fn access_token_ffi(auth: &AuthSessionManager, external: bool) -> Result<String, FfiError> {
    if external {
        auth.current_session()
            .filter(|s| s.access_expires_at_unix_sec > now_sec())
            .map(|s| s.access_token)
            .ok_or_else(|| {
                FfiError::resolved_with_kind(
                    codes::AUTH_RELOGIN_REQUIRED,
                    "unauthorized",
                    "请刷新钥匙串登录态",
                )
            })
    } else {
        auth.ensure_valid_access_token()
            .map_err(|e| FfiError::from_auth(&e))
    }
}

// The core certificate helper can rotate refresh tokens on a 401. On iOS
// Keychain owns rotation, so request the certificate with the supplied access token only.
fn ensure_external_cert(
    rt: &Runtime,
    client: &AuthHttpClient,
    token: &str,
    id: &str,
) -> Result<bool, FfiError> {
    let user = rt
        .auth
        .current_session()
        .ok_or_else(|| {
            FfiError::resolved_with_kind(codes::AUTH_UNAUTHORIZED, "unauthorized", "未登录")
        })?
        .user_id;
    if rt.cert_manager.needs_renewal_for(now_sec(), &user, id) {
        let csr = rt
            .cert_manager
            .generate_csr_pem(Some(&format!("rc-device-{id}")))
            .map_err(|e| FfiError::resolved(codes::PKI_INVALID_CSR, e))?;
        let cert = client
            .issue_device_cert(token, id, &csr)
            .map_err(|e| FfiError::from_auth(&e))?;
        let expiry = cert
            .expires_at_unix_sec
            .or_else(|| parse_rfc3339_unix_sec(&cert.expires_at))
            .filter(|&t| t > now_sec());
        let Some(expires_at_unix_sec) = expiry else {
            return Err(FfiError::resolved(
                codes::PKI_ERROR,
                "设备证书身份或有效期不符",
            ));
        };
        if cert.device_id != id || cert.user_id != user {
            return Err(FfiError::resolved(
                codes::PKI_ERROR,
                "设备证书身份或有效期不符",
            ));
        }
        rt.cert_manager
            .save_device_cert(
                &cert.cert_pem,
                &DeviceCertMetadata {
                    serial_hex: cert.serial_hex,
                    device_id: cert.device_id,
                    user_id: cert.user_id,
                    expires_at_unix_sec,
                    issued_at_unix_sec: parse_rfc3339_unix_sec(&cert.issued_at).unwrap_or_default(),
                    fingerprint_sha256: cert.fingerprint_sha256,
                },
            )
            .map_err(|e| FfiError::resolved(codes::PKI_ERROR, e))?;
    }
    Ok(true)
}

/// 初始化运行时(幂等:重复调用重建)。返回 `{"device_pubkey_hex": ...}`。
#[no_mangle]
pub extern "C" fn rc_runtime_init(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let result: Result<serde_json::Value, FfiError> = (|| {
            let req: InitRequest = parse(json)?;
            if !req.use_https {
                return Err(FfiError::invalid_config(
                    "已强制要求 HTTPS，禁止明文 HTTP 连接",
                ));
            }
            let data_dir = PathBuf::from(&req.data_dir);
            let certs_dir = data_dir.join("certs");
            let auth_path = data_dir.join("auth_session.json");
            let cert_manager = Arc::new(CertManager::load_or_init(certs_dir).map_err(|e| {
                FfiError::resolved(codes::PKI_ERROR, format!("证书管理器初始化: {e}"))
            })?);
            let mut cfg = ServerConfig {
                enabled: true,
                server_host: req.server_host,
                signal_port: req.signal_port,
                relay_port: req.relay_port,
                api_port: req.api_port,
                use_https: true,
                ca_fingerprint_sha256: req.ca_fingerprint_sha256,
                ca_cert_pem: req.ca_cert_pem,
                server_auth_pubkey_hex: req.server_auth_pubkey_hex,
                ..ServerConfig::default()
            };
            if req.external_auth {
                cfg.device_key = cert_manager.device_pubkey_hex();
                rc_client_core::auth_client::delete_auth_session(&auth_path)
                    .map_err(FfiError::invalid_config)?;
            }
            let auth = AuthSessionManager::new(cfg, auth_path, Arc::clone(&cert_manager));
            if !req.external_auth {
                let _ = auth.restore_on_startup();
            }
            let pubkey = cert_manager.device_pubkey_hex();
            let new_rt = Arc::new(Runtime {
                auth: Arc::new(auth),
                external_auth: req.external_auth,
                cert_manager,
                signal: Mutex::new(None),
                signal_gen: AtomicU64::new(0),
                disposed: AtomicBool::new(false),
            });
            crate::apply_runtime_debug_log_dir(req.logs_dir.as_deref(), &data_dir);
            let prev_rt = {
                let mut guard = lock_rt();
                guard.replace(new_rt)
            };
            if let Some(old_rt) = prev_rt {
                old_rt.disposed.store(true, Ordering::Release);
                old_rt.signal_gen.fetch_add(1, Ordering::AcqRel);
                let old_signal = old_rt
                    .signal
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(old) = old_signal {
                    stop_signal_bounded(old);
                }
            }
            Ok(serde_json::json!({ "device_pubkey_hex": pubkey }))
        })();
        match result {
            Ok(v) => to_c_string(v.to_string()),
            Err(e) => e.into_c_string(),
        }
    })
}

// ── 登录 / 状态 / 登出 ──

#[derive(Deserialize)]
struct LoginReq {
    email: String,
    password: String,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    os: Option<String>,
}

fn session_json(rt: &Runtime) -> serde_json::Value {
    match rt.auth.current_session() {
        Some(s) => serde_json::json!({
            "logged_in": true,
            "user_id": s.user_id,
            "email": s.email,
            "display_name": s.display_name,
            "must_change_password": s.must_change_password,
        }),
        None => serde_json::json!({ "logged_in": false }),
    }
}

/// 登录(自动绑定本机设备)。输入 `{email, password, hostname?, os?}`。
#[no_mangle]
pub extern "C" fn rc_runtime_login(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let req: LoginReq = match parse(json) {
            Ok(r) => r,
            Err(e) => return e.into_c_string(),
        };
        with_runtime(|rt| {
            if rt.external_auth {
                return Err(FfiError::invalid_config("此客户端由系统钥匙串提供登录态"));
            }
            rt.auth
                .login(
                    &req.email,
                    &req.password,
                    req.hostname.as_deref(),
                    req.os.as_deref(),
                )
                .map_err(|e: AuthClientError| FfiError::from_auth(&e))?;
            Ok(session_json(rt))
        })
    })
}

/// Adopt a short-lived token in memory only. Refresh credentials never enter this runtime.
#[no_mangle]
pub extern "C" fn rc_runtime_set_session(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let session: rc_client_core::auth_client::StoredAuthSession = match parse(json) {
            Ok(session) => session,
            Err(error) => return error.into_c_string(),
        };
        with_runtime(move |rt| {
            let cfg = rt.auth.server_config();
            if !rt.external_auth
                || !session.refresh_token.is_empty()
                || session.user_id.is_empty()
                || session.access_token.is_empty()
                || session.server_host != cfg.server_host
                || session.api_port != cfg.api_port
            {
                return Err(FfiError::invalid_config("登录态与当前运行时不匹配"));
            }
            rt.auth.apply_external_session(session);
            Ok(serde_json::json!({"ok": true}))
        })
    })
}

/// 当前会话状态:`{logged_in, user_id?, email?, ...}`。
#[no_mangle]
pub extern "C" fn rc_runtime_status() -> *mut c_char {
    catch_unwind_json(|| with_runtime(|rt| Ok(session_json(rt))))
}

/// 登出并清除本地凭据。
#[no_mangle]
pub extern "C" fn rc_runtime_logout() -> *mut c_char {
    catch_unwind_json(|| {
        with_runtime(|rt| {
            if rt.external_auth {
                rt.auth.wipe_local_credentials();
            } else {
                rt.auth.logout(None).map_err(|e| FfiError::from_auth(&e))?;
            }
            Ok(serde_json::json!({ "ok": true }))
        })
    })
}

// ── 信令 ──

/// 启动信令连接:绑定/确认本机设备 → 确保设备证书 → 拉起信令客户端。
/// 输入 `{}`;返回 `{"device_id": "...", "cert_ready": bool}`。
#[no_mangle]
pub extern "C" fn rc_signal_start(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        #[derive(Deserialize)]
        struct Req {
            #[serde(default)]
            hostname: Option<String>,
            #[serde(default)]
            os: Option<String>,
            #[serde(default)]
            lan_addrs: Option<Vec<String>>,
        }
        let req: Req = parse(json).unwrap_or(Req {
            hostname: None,
            os: None,
            lan_addrs: None,
        });
        with_runtime(|rt| {
            // 抢占单调代际号：后续所有 HTTP 均在无锁态执行，安装前校验代际防止乱序回写。
            let my_gen = rt.signal_gen.fetch_add(1, Ordering::AcqRel) + 1;
            let token = access_token_ffi(&rt.auth, rt.external_auth)?;
            let cfg = rt.auth.server_config();
            let client = rc_client_core::auth_client::AuthHttpClient::from_server_config(&cfg)
                .map_err(|e| FfiError::from_auth(&e))?;
            // 绑定(幂等):同 device_key 重绑返回同一设备
            let bound = client
                .bind_device(
                    &token,
                    &BindDeviceRequest {
                        device_key: cfg.device_key.clone(),
                        hostname: req.hostname.clone(),
                        os: req.os.clone(),
                        alias: None,
                        device_pubkey: Some(rt.cert_manager.device_pubkey_hex()),
                        allow_remote_assist: None,
                        app_version: Some(rc_client_core::platform::current_app_version()),
                        arch: Some(rc_client_core::platform::current_app_arch().to_string()),
                    },
                )
                .map_err(|e| FfiError::from_auth_with_message(format!("设备绑定: {e}"), &e))?;
            let cert_ready = if rt.external_auth {
                ensure_external_cert(rt, &client, &token, &bound.device_id)?
            } else {
                rt.auth
                    .ensure_device_cert(&bound.device_id)
                    .map_err(|e| FfiError::from_auth_with_message(format!("设备证书: {e}"), &e))?
            };

            if !rt.is_signal_generation_current(my_gen) {
                return Err(FfiError::resolved(
                    codes::SESSION_CANCELLED,
                    "信令启动已被新的启动/停止或运行时重置操作取消",
                ));
            }

            // 先摘除旧信令句柄并在锁外有界停止，避免在途 Arc 克隆挂起或撞 duplicate_login。
            let old_signal = {
                let mut slot = rt.signal.lock().unwrap_or_else(|e| e.into_inner());
                if !rt.is_signal_generation_current(my_gen) {
                    return Err(FfiError::resolved(
                        codes::SESSION_CANCELLED,
                        "信令启动已被新的启动/停止或运行时重置操作取消",
                    ));
                }
                slot.take()
            };
            if let Some(old) = old_signal {
                stop_signal_bounded(old);
            }

            if !rt.is_signal_generation_current(my_gen) {
                return Err(FfiError::resolved(
                    codes::SESSION_CANCELLED,
                    "信令启动已被新的启动/停止或运行时重置操作取消",
                ));
            }

            let hostname = req
                .hostname
                .clone()
                .unwrap_or_else(|| "ios-device".to_string());
            let auth_for_token = Arc::clone(&rt.auth);
            let external = rt.external_auth;
            let token_provider: rc_client_core::signal_client::TokenProvider =
                Arc::new(move || access_token_for_signal(&auth_for_token, external));
            let auth_for_refresh = Arc::clone(&rt.auth);
            let token_refresher: rc_client_core::signal_client::TokenRefresher =
                Arc::new(move |stale| {
                    if external {
                        access_token_for_signal(&auth_for_refresh, true)
                    } else {
                        auth_for_refresh
                            .refresh_after_unauthorized(stale)
                            .map_err(|e| e.to_ui_error(MOBILE_ERROR_PLATFORM).code)
                    }
                });
            let handle = Arc::new(SignalClientHandle::spawn_with_options(
                cfg.clone(),
                hostname,
                req.lan_addrs.clone().unwrap_or_default(),
                SignalClientOptions {
                    token_provider: Some(token_provider),
                    token_refresher: Some(token_refresher),
                    device_pubkey: Some(rt.cert_manager.device_pubkey_hex()),
                    allow_remote_assist: false,
                    allow_remote_control: Some(false),
                    dynamic_lan_discovery: true,
                    upnp_enabled: false,
                },
                |_| {},
            ));
            handle.set_drop_max_wait(Some(SIGNAL_STOP_MAX_WAIT));

            let superseded = {
                let mut slot = rt.signal.lock().unwrap_or_else(|e| e.into_inner());
                if rt.is_signal_generation_current(my_gen) {
                    slot.replace(handle)
                } else {
                    Some(handle)
                }
            };
            if let Some(stale) = superseded {
                stop_signal_bounded(stale);
                if !rt.is_signal_generation_current(my_gen) {
                    return Err(FfiError::resolved(
                        codes::SESSION_CANCELLED,
                        "信令启动已被新的启动/停止或运行时重置操作取消",
                    ));
                }
            }

            Ok(serde_json::json!({
                "device_id": bound.device_id,
                "formatted_id": bound.formatted_id,
                "cert_ready": cert_ready,
            }))
        })
    })
}

/// 停止信令连接（递增代际、释放全部锁后有界停止，避免在途阻塞请求持有的 `Arc` 挂起或滞留旧连接）。
#[no_mangle]
pub extern "C" fn rc_signal_stop() -> *mut c_char {
    catch_unwind_json(|| {
        let rt = match clone_runtime() {
            Ok(rt) => rt,
            Err(e) => return e.into_c_string(),
        };
        rt.signal_gen.fetch_add(1, Ordering::AcqRel);
        let old_signal = rt.signal.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(old) = old_signal {
            stop_signal_bounded(old);
        }
        to_c_string(serde_json::json!({ "ok": true }).to_string())
    })
}

// ── 一键连接设备 ──

#[derive(Deserialize)]
struct ConnectReq {
    /// 目标 9 位设备码(允许带空格格式化)。
    target_id: String,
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
    #[serde(default = "crate::session::default_true")]
    prefer_hardware_decode: bool,
    #[serde(default)]
    clipboard_enabled: bool,
    #[serde(default = "crate::session::default_audio_enabled")]
    audio_enabled: bool,
    #[serde(default)]
    tools_only: bool,
    #[serde(default)]
    still_refinement_enabled: Option<bool>,
    #[serde(default)]
    connection_mode: rc_client_core::app_prefs::ConnectionMode,
    #[serde(default)]
    force_relay: bool,
    /// 历史兼容字段（反序列化容忍旧版 JSON 传入 `false`，底层全路径强制 mTLS 1.3）。
    #[serde(default)]
    #[allow(dead_code)]
    encrypt_connection: Option<bool>,
    /// LAN 直连首选地址(调用方从局域网发现匹配得到,可选加速;兼容旧单地址字段)。
    #[serde(default)]
    lan_direct_addr: Option<std::net::SocketAddr>,
    /// LAN 直连多地址候选(可选,容忍 `null`,与 `lan_direct_addr` 及 `PeerTable` 缓存自动规范化合并去重)。
    #[serde(default, deserialize_with = "crate::deserialize_null_default")]
    lan_direct_addrs: Vec<std::net::SocketAddr>,
    #[serde(default = "default_timeout")]
    timeout_sec: u64,
}

impl ConnectReq {
    fn into_ui_config(
        self,
        grant: Option<rc_client_core::signal_client::ConnectGrant>,
        _encrypt_connection: bool,
        mtls_config: Option<SessionMtlsBundle>,
        owner_signer: Option<Arc<dyn rc_session::auth::OwnerTicketSigner>>,
    ) -> UiSessionConfig {
        let mut merged_lan_addrs = Vec::new();
        for raw_addr in self
            .lan_direct_addr
            .into_iter()
            .chain(self.lan_direct_addrs)
            .chain(crate::lookup_discovered_lan_addrs(&self.target_id))
        {
            if raw_addr.port() == 0 {
                continue;
            }
            let ip = raw_addr.ip().to_canonical();
            if ip.is_unspecified() || ip.is_multicast() {
                continue;
            }
            let addr = std::net::SocketAddr::new(ip, raw_addr.port());
            if !merged_lan_addrs.contains(&addr) {
                merged_lan_addrs.push(addr);
            }
        }
        let primary_lan_addr = merged_lan_addrs.first().copied();
        let (width, height, fps, bitrate_bps) = crate::session::normalize_initial_stream_params(
            self.width,
            self.height,
            self.fps,
            self.bitrate_bps,
        );
        let target_device_id = grant.as_ref().map(|g| g.target_id.clone());
        UiSessionConfig {
            connect_addr: std::net::SocketAddr::from(([127, 0, 0, 1], 9901)), // grant 存在时被忽略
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
            connection_mode: self.connection_mode,
            force_relay: self.force_relay
                || self.connection_mode == rc_client_core::app_prefs::ConnectionMode::TcpRelay,
            relay_grant: grant,
            // 全路径强制 mTLS 1.3，不接受降级为 false
            encrypt_connection: true,
            mtls_config,
            owner_signer,
            lan_direct_addr: primary_lan_addr,
            lan_direct_addrs: merged_lan_addrs,
            target_device_id,
            ..UiSessionConfig::default()
        }
    }
}

fn default_timeout() -> u64 {
    15
}

const DEFAULT_WOL_TIMEOUT_MS: u32 = 10_000;
const MAX_WOL_TIMEOUT_MS: u32 = 60_000;

/// 钳位 Wake-on-LAN 等待超时毫秒数：`0` 回退至 `10_000ms`，大于 `60_000ms` 钳位至 `60_000ms`。
pub(crate) fn effective_wol_timeout_ms(timeout_ms: u32) -> u32 {
    if timeout_ms == 0 {
        DEFAULT_WOL_TIMEOUT_MS
    } else {
        timeout_ms.min(MAX_WOL_TIMEOUT_MS)
    }
}

fn ui_error_kind(ui_error: &UiError) -> &'static str {
    if ui_error.code == codes::AUTH_TOKEN_REUSE_DETECTED {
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
    }
}

pub(crate) fn normalize_wol_ack_for_ios(mut ack: WolAckResult) -> WolAckResult {
    ack.ui_error = ack.ui_error.map(normalize_ui_error_for_ios);
    ack
}

#[cfg(test)]
pub(crate) use tests::install_test_signal_for_unit_test;

// ── 出站网络代理（进程级全局配置，可在 rc_runtime_init 前调用）──

/// 更新进程级活跃出站代理配置（`ProxyConfig` JSON，camelCase 字段）。
#[no_mangle]
pub extern "C" fn rc_proxy_set_config_json(config_json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let Some(raw) = read_c_str(config_json) else {
            return FfiError::invalid_json("缺少代理配置 JSON 参数").into_c_string();
        };
        let cfg: ProxyConfig = match serde_json::from_str(raw) {
            Ok(cfg) => cfg,
            // 不回显 serde_json 原始 token，防止格式错误 JSON 中的代理密码明文进入错误信封。
            Err(_) => return FfiError::invalid_json("代理配置 JSON 格式无效").into_c_string(),
        };
        if let Err(err) = cfg.validate() {
            let ui_error = err.to_ui_error(MOBILE_ERROR_PLATFORM);
            return FfiError::from_ui_error(err.to_string(), "other", ui_error).into_c_string();
        }
        let changed = active_proxy_config() != cfg;
        set_global_proxy_config(cfg);
        if changed {
            let active_signal = clone_runtime().ok().and_then(|rt| clone_active_signal(&rt));
            if let Some(handle) = active_signal {
                handle.trigger_reconnect("出站代理配置变更");
            }
        }
        to_c_string(serde_json::json!({ "ok": true }).to_string())
    })
}

/// 查询当前信令状态快照（含 `uiError` 结构化模型）。
#[no_mangle]
pub extern "C" fn rc_signal_status(_json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let rt = match clone_runtime() {
            Ok(rt) => rt,
            Err(_) => return FfiError::runtime_not_initialized("运行时未初始化").into_c_string(),
        };
        let Some(handle) = clone_active_signal(&rt) else {
            return FfiError::signal_not_started("信令未启动").into_c_string();
        };
        let snap = normalize_server_status_for_ios(handle.status());
        to_c_string(serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into()))
    })
}

/// 向服务端发起 Wake-on-LAN 远程开机请求（阻塞式，禁止主线程调用）。
#[no_mangle]
pub extern "C" fn rc_signal_request_wol(
    target_device_id: *const c_char,
    timeout_ms: u32,
) -> *mut c_char {
    catch_unwind_json(|| {
        let Some(raw_target) = read_c_str(target_device_id) else {
            return FfiError::invalid_input("缺少目标设备码").into_c_string();
        };
        let trimmed = raw_target.trim();
        if trimmed.is_empty() {
            return FfiError::invalid_input("目标设备码不能为空").into_c_string();
        }
        let rt = match clone_runtime() {
            Ok(rt) => rt,
            Err(e) => return e.into_c_string(),
        };
        let Some(signal) = clone_active_signal(&rt) else {
            return FfiError::signal_not_started("信令未启动,请先 rc_signal_start").into_c_string();
        };
        let timeout = Duration::from_millis(u64::from(effective_wol_timeout_ms(timeout_ms)));
        match signal.request_wol(trimmed, timeout) {
            Ok(ack) => {
                let normalized = normalize_wol_ack_for_ios(ack);
                to_c_string(serde_json::to_string(&normalized).unwrap_or_else(|_| "{}".to_string()))
            }
            Err(ui_err) => {
                let ui_error = normalize_ui_error_for_ios(ui_err);
                let kind = ui_error_kind(&ui_error);
                let msg = ui_error
                    .detail
                    .clone()
                    .unwrap_or_else(|| ui_error.message.clone());
                FfiError::from_ui_error(msg, kind, ui_error).into_c_string()
            }
        }
    })
}

/// 返回当前已缓存的同账号设备 Wake-on-LAN 能力快照 JSON 对象（键为 9 位规范设备码，值为 bool）。
#[no_mangle]
pub extern "C" fn rc_signal_wol_capable_snapshot_json() -> *mut c_char {
    catch_unwind_json(|| {
        let signal = clone_runtime().ok().and_then(|rt| clone_active_signal(&rt));
        let snapshot: BTreeMap<String, bool> = signal
            .map(|h| h.device_wol_capable_snapshot())
            .unwrap_or_default()
            .into_iter()
            .collect();
        to_c_string(serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string()))
    })
}

/// 一键连接设备:信令 request_connect → 组装路由/mTLS/免密票据 → 开会话。
/// 阻塞至拿到连接授权(默认 15s 超时)。返回 `{"session_id": N, "owner_connection": bool}`。
#[no_mangle]
pub extern "C" fn rc_runtime_connect(json: *const c_char) -> *mut c_char {
    catch_unwind_json(|| {
        let req: ConnectReq = match parse(json) {
            Ok(r) => r,
            Err(e) => return e.into_c_string(),
        };
        let result: Result<(u64, bool), FfiError> = (|| {
            let rt =
                clone_runtime().map_err(|_| FfiError::runtime_not_initialized("运行时未初始化"))?;
            let signal = clone_active_signal(&rt)
                .ok_or_else(|| FfiError::signal_not_started("信令未启动,请先 rc_signal_start"))?;

            let timeout = Duration::from_secs(req.timeout_sec);
            let grant = if req.force_relay
                || req.connection_mode == rc_client_core::app_prefs::ConnectionMode::TcpRelay
            {
                signal.request_relay_ui_error(&req.target_id, timeout, MOBILE_ERROR_PLATFORM)
            } else {
                signal.request_connect_with_options_ui_error(
                    &req.target_id,
                    timeout,
                    false,
                    Some(req.connection_mode.as_str()),
                    MOBILE_ERROR_PLATFORM,
                )
            }
            .map_err(|ui_err| {
                let ui_error = normalize_ui_error_for_ios(ui_err);
                let kind = ui_error_kind(&ui_error);
                let detail = ui_error
                    .detail
                    .clone()
                    .unwrap_or_else(|| ui_error.message.clone());
                FfiError::from_ui_error(format!("连接请求: {detail}"), kind, ui_error)
            })?;

            // mTLS 证书束（全路径强制 mTLS 1.3，任一前置缺失一律 fail-closed 拒绝连接）
            let mtls = build_mtls_bundle_parts(&rt.auth, &rt.cert_manager, &grant.target_id);
            if mtls.is_none() {
                return Err(FfiError::resolved(
                    codes::PKI_CERT_MISSING,
                    "缺少可信设备证书，已停止连接。请测试服务器连接后重新登录。",
                ));
            }
            let encrypt = true;

            // 同账号免密票据签名器
            let owner_signer = grant.owner_grant.as_ref().and_then(|g| {
                rt.cert_manager
                    .create_owner_ticket_signer(g.clone())
                    .ok()
                    .map(|s| Arc::new(s) as Arc<dyn rc_session::auth::OwnerTicketSigner>)
            });
            let is_owner = grant.is_owner_connection;

            let mut cfg = req.into_ui_config(Some(grant), encrypt, mtls, owner_signer);
            cfg.signal_client = Some(signal);
            let watch_only = cfg.watch_only;
            let handle = SessionHandle::try_spawn(cfg).map_err(|e| {
                FfiError::resolved(codes::COMMON_UNKNOWN, format!("启动远控会话线程失败: {e}"))
            })?;
            let id = crate::session::register_session(handle, watch_only, is_owner);
            Ok((id, is_owner))
        })();
        match result {
            Ok((id, owner)) => to_c_string(
                serde_json::json!({ "session_id": id, "owner_connection": owner }).to_string(),
            ),
            Err(e) => e.into_c_string(),
        }
    })
}

/// 按桌面端同构逻辑组装 mTLS 证书束；任一前置缺失返回 None（调用方须 fail-closed 返回 PKI_CERT_MISSING）。
fn build_mtls_bundle_parts(
    auth: &AuthSessionManager,
    cert_manager: &CertManager,
    peer_device_id: &str,
) -> Option<SessionMtlsBundle> {
    let cfg = auth.server_config();
    let ca_cert_pem = cfg.ca_cert_pem.clone()?;
    let sess = auth.current_session()?;
    let (cert_pem, meta) = cert_manager.load_device_cert()?;
    if !meta.user_id.eq_ignore_ascii_case(sess.user_id.trim()) {
        return None;
    }
    let key_pem = cert_manager.tls_key_pem().ok()?;
    Some(SessionMtlsBundle {
        ca_cert_pem,
        cert_pem,
        key_pem,
        local_user_id: meta.user_id,
        expected_peer_device_id: Some(peer_device_id.to_string()),
        expected_peer_user_id: None,
    })
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
