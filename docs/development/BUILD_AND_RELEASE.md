# 构建、测试与发布

## 环境

- Rust toolchain：读取 `rust-toolchain.toml`。
- Android NDK：API 24 linker，建议 NDK r27+。
- Node.js：用于 `webroot/` 的 Vite + Vue 3 构建。
- Android ABI 构建需要设置 `NDK` 或 `ANDROID_NDK_HOME`。

## 常用入口

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --locked -p teeforge --bin teeforge
python -m unittest discover -s .github/scripts -p test_keybox_sync.py -v
cargo run --locked -p xtask -- build
cargo run --locked -p xtask -- package
cargo run --locked -p xtask -- verify
```

`build.sh` 和 `package.sh` 是兼容入口，直接委托给 xtask；旧 C 对照流程已移除，不再提供 `TEEFORGE_LEGACY_C` 分支。多后端目标配置、TEESimulator `config.json` 合并、OMK `injector.toml` 作用域和 Keybox 多目标事务只属于 Rust 核心。

本机 npm 无法执行时（例如 `node_modules` 损坏且无法重装），可设置 `TEEFORGE_SKIP_WEBUI=1` 跳过 WebUI 构建，复用 `module/webroot/` 现有产物；该变量只用于本地受限环境，CI 与正式打包不设置。

OMK TOML 编辑使用锁定的 `toml_edit` parse 功能，不启用其格式化输出；工作区测试包含安装检测沙箱。Linux 主机测试用于验证 UID/GID 和 mode 保留，Android SELinux 标签与热加载仍需真机验收。

## WebUI 模拟宿主回归

安装 Python Playwright 及其 Chromium 并构建 WebUI 后，执行 `python tests/webui_keybox.py`；脚本在随机本地端口启动临时服务并在结束时关闭。测试使用独立无头浏览器和合成宿主，检查槽位、普通/强制请求、失败、保存重载、忙碌锁定及 RKP 切换，不连接设备。浏览器截图写入被忽略的 `out/`。

## xtask 阶段

1. 按四 ABI 配置 Cargo target 和 NDK clang linker，使用 `--locked` 锁定依赖构建。
2. 以 release 配置分别构建 `teeforge` 与 `teeforge-hide`，复制到 `out/bin/<abi>/`。
3. 用 ELF machine 和 `llvm-readelf` 分别检查两个产物的架构及动态依赖。
4. 在锁定依赖环境中构建 WebUI。
5. 在暂存目录注入 `version`、`versionCode` 和 dev 渠道信息，并把 `out/bin/` 整体复制为模块的 `runtime/<abi>/`。
6. 检查源码、暂存目录和最终 ZIP 内 Shell 文件（含 `update-binary`）均为纯 LF，并在源码阶段执行 `sh -n` / `bash -n` 语法校验。
7. 生成 `.sha256`，创建 ZIP，复核清单存在并执行体积门禁。

限制：单个 `teeforge` 不超过 1.5 MiB，`teeforge-hide` 不超过 512 KiB，完整 ZIP 不超过 6 MiB；两者依赖只允许 Android `libc.so` 和 `libdl.so`。

## 版本与渠道

- 稳定版本手写来源是 `crates/teeforge/Cargo.toml`。
- CI 可通过 `VERSION` 和 `VERSION_CODE` 注入 dev/release 渠道版本。
- 稳定和 dev 的 `updateJson`、ZIP 路径和 page 分支目录分开维护。
- `module/module.prop` 的构建注入发生在暂存目录，不修改源码树。

## GitHub Actions

- `ci.yml`：格式、Clippy、主机测试、四 ABI 打包、ELF/清单/体积验证。
- `dev.yml`：master push 后执行格式/Clippy/主机测试门禁，构建并校验 dev 包、上传 Artifact，更新 page 分支 dev 文件（供管理器 `updateJson` 更新）。
- `release.yml`：标签或手动版本（经 `env:` 隔离并校验格式）触发正式 Release，发布前执行格式/Clippy/主机测试与产物校验门禁。
- 三个工作流均对 Android NDK 下载执行 SHA-256 校验并启用缓存，第三方 Actions 均锁定至 commit SHA。
- `keybox-sync.yml`：三槽位全部获取并通过共享主机格式校验后，才准备并发布到 page 分支；任一失败不发布。测试仅使用合成材料，真实上游兼容检查不留存材料或打印内容。
- 三槽位功能上线先更新并验证同步数据，再分发新版 WebUI；默认槽位保持旧客户端兼容。

CI 成功只证明自动化流程和产物门禁通过，不代替设备安装、升级保留配置或运行行为验收。push、tag、Release 和 page 分支写入都需要明确授权。
