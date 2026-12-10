# RabbitControl Apple Media（`TokenBoom/rabbitcontrol-apple-media`）

RabbitControl 的 Apple 平台（iOS / macOS）媒体与移动端 FFI 桥接库：**VideoToolbox 硬件 H.264 / HEVC / AV1 解码 + 帧泵渲染 + 移动端 C ABI FFI**，以预编译 `RabbitControlCore.xcframework` 交付给 iOS 客户端。独立于 [`rabbitcontrol-core`](https://github.com/TokenBoom/rabbitcontrol-core)，经 core 的平台注册接口（`PlatformMediaProvider` / `AudioBackendProvider` / `ClipboardProvider` / `ClientPlatformHooks`）单向接入，core 不依赖本库。

## 仓库结构

| Crate | 职责 |
|---|---|
| `rc-decode-vt` | VideoToolbox 硬件解码后端（macOS + iOS，支持 H.264 / HEVC / AV1） |
| `rc-media-apple` | 帧槽与 C ABI、iOS 音频播放、剪贴板、系统代理/网卡探测，以及随 iOS xcframework 链接的 `RCMetalRenderer` |
| `rc-mobile-ffi` | 移动端 C ABI FFI 边界，向 iOS 客户端暴露 `rc-client-core` 运行时、鉴权、会话与工具引擎能力 |

## 帧所有权契约

`FramePumpRenderer` 把每帧 `CVPixelBuffer` retain 进全局槽；客户端经 `rc_apple_media_frame_take_raw` / `rc_apple_media_frame_take` 取走（所有权转移），用毕必须调用 `rc_apple_media_frame_release`。`RCMetalRenderer` 从 NV12 视频范围或全范围缓冲区绘制到 `MTKView`，GPU 命令完成前保留帧和纹理。v1 全局单帧槽，假定单会话。

## 本地校验与测试

提交前须在**无本地 `[patch]` 覆盖**状态下跑通以下检查（与云端 `.github/workflows/ci.yml` 对齐）：

```sh
cargo fmt --all -- --check
bash -n scripts/build-xcframework.sh
RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --locked --no-fail-fast
cargo test --doc --workspace --locked
```

如需验证 iOS 交叉编译目标（需已安装对应 Rust target 与 Xcode iOS SDK）：

```sh
rustup target add aarch64-apple-ios aarch64-apple-ios-sim
RUSTFLAGS="-D warnings" cargo check -p rc-mobile-ffi -p rc-media-apple --locked --target aarch64-apple-ios
RUSTFLAGS="-D warnings" cargo check -p rc-mobile-ffi -p rc-media-apple --locked --target aarch64-apple-ios-sim
```

## 本地构建 xcframework

默认直接从 GitHub `TokenBoom/rabbitcontrol-core` 按 `Cargo.toml` 钉住的 git tag 拉取（iOS cfg 已原生合入 core，无需仓外补丁）：

```sh
cargo build -p rc-media-apple --target aarch64-apple-ios-sim
```

构建含真机（`aarch64-apple-ios`）与通用模拟器（`aarch64-apple-ios-sim` + `x86_64-apple-ios` 经 `lipo` 合并）的 `RabbitControlCore.xcframework`，并自动产出 `RabbitControlCore.xcframework.tar.gz` 与 `SHA256SUMS.txt`：

```sh
./scripts/build-xcframework.sh build
# 如仅需 arm64 模拟器切片可显式关闭 x86_64：
RC_INCLUDE_X86_64_SIM=0 ./scripts/build-xcframework.sh build
```

> 注：`crates/rc-media-apple/examples/e2e_session.rs` 为历史联调示例，默认通过 `autoexamples = false` 跳过编译。

## 云端 CI 与发版流程

- **日常 CI（`.github/workflows/ci.yml`）**：对 `main` 的 `push`、`pull_request`（忽略 `**/*.md` 与 `docs/**`）以及手动 `workflow_dispatch` 触发，启用并发取消（`cancel-in-progress: true`）：
  - `static-checks`（`ubuntu-latest`）：`cargo fmt --all -- --check`、`bash -n scripts/*.sh`、禁止提交 `.cargo/config.toml` 或 `[patch.*]`、校验 `rabbitcontrol-core` 依赖严格钉死 git tag。
  - `apple-checks`（`macos-latest`）：启用 `Swatinem/rust-cache@v2`，执行 `RUSTFLAGS="-D warnings" cargo clippy --workspace --all-targets --locked -- -D warnings`、`cargo nextest run --workspace --locked --retries 1 --no-fail-fast`、`cargo test --doc --workspace --locked`，并校验 `aarch64-apple-ios` / `aarch64-apple-ios-sim` `cargo check` 与 `RCMetalRenderer.m` 语法。
- **正式打包发版（`.github/workflows/release-xcframework.yml`）**：支持三种触发来源，启用串行并发保护（`cancel-in-progress: false`）与 `rust-cache`：
  1. `push: tags: ["v*"]`：按本仓 `Cargo.toml` 钉住的 `core` tag 构建并发布到本仓 GitHub Release。
  2. `workflow_dispatch`（传入 `release_tag`）：手动触发本仓 Release 构建。
  3. `repository_dispatch`（`rabbitcontrol-core-release`）：响应 `TokenBoom/rabbitcontrol-core` 发版联动，自动将依赖钉至分发的 `core` tag/commit，构建 `RabbitControlCore.xcframework.tar.gz`、`SHA256SUMS.txt` 与 `platform-ios.json` 并回传至 `core` Release 触发聚合发布。
