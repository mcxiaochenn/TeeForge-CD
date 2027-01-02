# TeeForge-CD 项目概览

## 项目定位

TeeForge-CD 是面向 Magisk/KernelSU 的 Android 模块，主要负责：

- 一次扫描用户安装的应用，分别更新实际存在的目标配置：Tricky Store/TEESimulator-RS 的 `target.txt`，以及 TEESimulator 的 `config.json` 受管 profile。
- 根据安装时固化的状态更新 Oh My Keymint（OMK）`injector.toml` 的 `scoop`，仅维护应用作用域。
- 通过独立的 `runtime/teeforge-hide` 与 standard resetprop 弱化隐藏 bootloader、Verified Boot 和调试相关属性。
- 在高通 arm64 设备上通过本机 Keymint TA 向 Google RKP 申请本机专属 Keybox；签发与安装独立，不自动回退远程来源。
- 从自建 CDN 选择三个远程槽位之一，校验格式后事务同步 Keybox；支持强制重写相同内容。
- 通过 KernelSU WebUI 提供手动操作入口。

当前原生核心是 Rust，目标是 Android API 24+ 的四种 ABI；Vite + Vue 3 + TypeScript 负责 WebUI，Shell 负责模块生命周期。模块升级由 Root 管理器内置更新（`updateJson`）处理。

## 开机流程

```text
module/post-fs-data.sh
  └─ runtime/teeforge-hide --stage early   # zygote 启动前覆盖属性
module/service.sh
  ├─ runtime/teeforge-hide --stage late    # boot_completed=1 后第一时间二次加固
  ├─ runtime/teeforge --update-desc        # 写入 logs/boot.log
  └─ runtime/teeforge --generate           # 追加 logs/boot.log
```

二进制统一位于模块的 `runtime/`；安装时按 ABI 选择并扁平化为 `runtime/teeforge` 与 `runtime/teeforge-hide`。二进制运行时数据位于 `/data/adb/teeforge/`；Tricky Store/TEESimulator-RS 文件位于 `/data/adb/tricky_store/`，TEESimulator 文件位于 `/data/adb/teesim/`。

## CLI 公共接口

```text
teeforge                      # banner、版本、root 信息和帮助
teeforge --generate           # 更新已存在的目标配置
teeforge --target-list        # 列出已安装用户应用与当前选中状态
teeforge --target-apply FILE  # 应用手动选择集合（支持 - 从 stdin 读取）
teeforge --target-mode MODE   # 切换 auto/manual 目标模式并立即应用
teeforge --keybox             # 按已保存来源和槽位获取并同步 Keybox
teeforge --keybox --source remote --remote-slot 2 --force --save-selection
                             # 强制替换远程槽位 2，成功后保存选择
teeforge --keybox-validate FILE --json # 只读校验格式，不联网、不安装
teeforge --rkp-status         # 检查设备端 RKP 前置条件（不联网）
teeforge --rkp-issue [--rkp-variant NAME]
                             # 本机 RKP 签发并保存产物到 RKP/（支持指定探测变体，默认 auto）
teeforge --rkp-artifacts      # 查看本机 RKP 产物、元数据与证书有效期
teeforge --rkp-delete         # 删除本机 RKP 产物目录
teeforge --rkp-probe          # 探测 TA 响应约定（诊断用，消耗一次 challenge）
teeforge --bootstrap --json   # 输出首屏设备、模块、配置、后端概况与能力位信息
teeforge --json               # 以统一 JSON 信封输出（一次只搭配一个动作）
teeforge --update-desc        # 更新模块描述
teeforge --rootdetect [--no-save]
                             # 输出 root 方法和版本（--no-save 不写 sys.conf）
teeforge --no-rootdetect      # 跳过自动 root 检测
teeforge --volume SEC         # 监听音量键，输出 1/0/-1
teeforge --verbose            # 启用调试日志
teeforge --config FILE        # 覆盖用户配置来源
```

多动作执行保持兼容顺序；任一步失败都会使最终退出码为非零。

弱隐由独立二进制执行，配置键 `blhide*` 仍写在 `/data/adb/teeforge/config.conf`：

```text
teeforge-hide                 # 立即执行一次（等价 --stage early）
teeforge-hide --stage late    # 先等 sys.boot_completed，再执行
teeforge-hide --dry-run       # 只打印计划，不写属性
teeforge-hide --verbose       # 逐条输出
teeforge-hide --strict        # 有属性失败时返回 1
teeforge-hide --status        # 查看上次执行状态摘要（hide-state）
```

单条属性失败只记 WARN 并返回 0；`resetprop` 完全不可用时返回 1。

## 主要入口

| 路径 | 作用 |
|---|---|
| `crates/teeforge/` | Android 设备端 Rust CLI 与核心模块（含 `rkp/` 设备端签发） |
| `crates/teeforge-hide/` | 独立弱隐二进制：只做 resetprop 属性覆盖，开机早期可执行 |
| `xtask/` | 四 ABI 构建、ELF 校验、WebUI 构建和模块打包 |
| `module/` | Magisk/KernelSU 模块脚本与安装资源 |
| `webroot/` | Vite + Vue 3 + TypeScript KernelSU WebUI |
| `native/` | 历史 C 对照实现，已退出构建链，仅作参考 |
| `docs/` | 当前项目文档、决策、维护和历史记录 |

## 配置文件

- `/data/adb/teeforge/sys.conf`：安装时生成的系统配置，不应手动编辑。
- `/data/adb/teeforge/config.conf`：用户配置，跨更新默认保留（连同 `target-selection.json` 与 `RKP/`）。
- `target_txt=/data/adb/tricky_store/target.txt`：Tricky Store/TEESimulator-RS 目标文件。
- `omk_enabled=0`：默认关闭；安装器检测 OMK 后写入系统配置，用户配置可覆盖。
- `omk_injector_config=/data/misc/keystore/omk/injector.toml`：OMK 活动作用域配置，不用于 Keybox。
- `teesim_config=/data/adb/teesim/config.json`：TEESimulator 配置；其 Keybox 路径由父目录派生。
- `target_mode=auto`：目标作用域模式，`auto` 为全量用户应用，`manual` 读取 `target-selection.json`。
- `keybox_source=remote`：来源为 `remote` 或 `rkp`，互不回退；旧 `rkp_mode` 不生效。
- `keybox_remote_slot=1`：远程池槽位 1/2/3；WebUI 安装成功后与来源一起保存，切换 RKP 不清除此值。
- `rkp_server=https://remoteprovisioning.googleapis.com/v1`：RKP 服务地址，仅调试或自建代理时修改。
- `rkp_ta_variant=auto`：可选 RKP TA 调用变体（`auto` 或 `--rkp-probe` 变体名，默认 `auto`）。
- Rust 加载顺序为系统配置，再由用户配置覆盖；`--config FILE` 只覆盖用户配置来源，不回退读取当前工作目录配置。

详细键值和模块边界按需读取 [`ARCHITECTURE.md`](ARCHITECTURE.md)。
