use std::time::{SystemTime, UNIX_EPOCH};

use rc_media_apple::hw_fingerprint::apple_hardware_cache_fingerprint;

struct EnvGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, val: &str) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: 仅在启动任何后台线程（如 `rc_apple_media_init`）之前的单线程阶段调用。
        unsafe { std::env::set_var(key, val) };
        Self { key, prev }
    }

    fn unset(key: &'static str) -> Self {
        let prev = std::env::var_os(key);
        // SAFETY: 仅在启动任何后台线程（如 `rc_apple_media_init`）之前的单线程阶段调用。
        unsafe { std::env::remove_var(key) };
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => {
                // SAFETY: 仅在独立单线程词法作用域内于启动后台线程前 Drop 还原。
                unsafe { std::env::set_var(self.key, v) };
            }
            None => {
                // SAFETY: 仅在独立单线程词法作用域内于启动后台线程前 Drop 清理。
                unsafe { std::env::remove_var(self.key) };
            }
        }
    }
}

#[test]
fn apple_hardware_cache_fingerprint_is_non_empty_deterministic_and_tracks_env_overrides() {
    // 阶段 1（严格单线程，尚未调用 `rc_apple_media_init`，无后台探针线程）：
    // 完成 sysctl 指纹与环境变量实时覆盖验证，并确保全部 EnvGuard 在本作用域退出前 Drop 完毕。
    {
        let _g1 = EnvGuard::unset("RC_FORCE_HEVC");
        let _g2 = EnvGuard::unset("RC_DISABLE_HEVC");
        let _g3 = EnvGuard::unset("RC_DISABLE_AV1");

        let (gpu1, drv1) = apple_hardware_cache_fingerprint();
        let (gpu2, drv2) = apple_hardware_cache_fingerprint();
        assert!(!gpu1.is_empty(), "gpu_id must not be empty");
        assert!(!drv1.is_empty(), "driver_version must not be empty");
        assert_eq!(gpu1, gpu2);
        assert_eq!(drv1, drv2);
        assert!(
            gpu1.contains(std::env::consts::ARCH),
            "gpu_id should include arch: {gpu1}"
        );
        #[cfg(target_os = "macos")]
        {
            assert!(
                !gpu1.starts_with("apple-unknown-"),
                "sysctlbyname hw.model must resolve on macOS: {gpu1}"
            );
            assert_ne!(
                drv1,
                std::env::consts::OS,
                "sysctlbyname kern.osversion/osrelease must resolve on macOS: {drv1}"
            );
        }

        // 验证环境变量覆盖在 OnceLock 初始化后依然实时反映到 driver_version，且不影响 gpu_id
        {
            let _force = EnvGuard::set("RC_FORCE_HEVC", "1");
            let (gpu_f, drv_f) = apple_hardware_cache_fingerprint();
            assert_eq!(gpu_f, gpu1);
            assert_eq!(drv_f, format!("{drv1}:force-hevc"));
        }
        {
            let _no_hevc = EnvGuard::set("RC_DISABLE_HEVC", "1");
            let _no_av1 = EnvGuard::set("RC_DISABLE_AV1", "1");
            let (gpu_d, drv_d) = apple_hardware_cache_fingerprint();
            assert_eq!(gpu_d, gpu1);
            assert_eq!(drv_d, format!("{drv1}:no-hevc:no-av1"));
        }
        assert_eq!(apple_hardware_cache_fingerprint(), (gpu1, drv1));
    }

    // 阶段 2（仍为单线程）：隔离 `RC_CONFIG_DIR` 至测试专属临时目录，防止 `rc_apple_media_init()`
    // 后台硬件能力探测写入宿主机真实配置目录；随后不再修改任何环境变量，杜绝与后台线程产生 POSIX environ 竞争。
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_cfg = std::env::temp_dir().join(format!(
        "rc-media-apple-fp-test-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&tmp_cfg).expect("create isolated config dir");
    // SAFETY: 仍在调用 `rc_apple_media_init` 之前的单线程阶段，且此后本测试进程不再修改任何环境变量。
    unsafe { std::env::set_var("RC_CONFIG_DIR", &tmp_cfg) };

    let expected = apple_hardware_cache_fingerprint();
    assert_eq!(rc_media_apple::rc_apple_media_init(), 1);
    assert_eq!(
        rc_pipeline::platform_hardware_cache_fingerprint(),
        Some(expected)
    );
}
