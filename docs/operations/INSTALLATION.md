# 安装与设备验收

## 安装顺序

`customize.sh` 采用 5 步纯 ASCII 分级日志（`[1/5]`…`[5/5]`，`[OK]`/`[INFO]`/`[SKIP]`/`[WARN]`/`[FAIL]`，无 ANSI 转义码），主要顺序：

1. **[1/5] 完整性校验**：读取并执行 `verify.sh` 校验 `.sha256`（拒绝绝对路径与 `..` 穿越）；清单缺失或任一文件异常由 `customize.sh` 统一中止一次。
2. **[2/5] 环境与运行时**：读取 `ro.product.cpu.abi`，校验 `runtime/<abi>/{teeforge,teeforge-hide}` 的 ELF machine，扁平化为 `runtime/teeforge`、`runtime/teeforge-hide` 并删除其他 ABI 目录；以只读模式调用 `teeforge --rootdetect --no-save` 检测 Root 方式和版本（不提前建目录）。
3. **[3/5] 配置与数据目录**：检查是否已存在 `/data/adb/teeforge/`；升级时区分音量+保留、音量-清空、超时默认保留与音量键不可用兜底；首次安装直接创建目录与默认 `config.conf`（展示人性化调试日志开关说明）。
4. **[4/5] 探测兼容后端**：清晰报告 Tricky Store / TEESimulator-RS、TEESimulator 与 Oh My Keymint (OMK) 的检测状态（OMK 区分未安装 / 已禁用 / 待卸载 / 已启用，待更新目录优先），写入不含废弃死键的 `sys.conf`。
5. **[5/5] 权限设置**：递归设置模块权限并授予 `runtime/` 执行权限。

不支持的 ABI、缺少对应 ELF 或 machine 不匹配时不得使用其他架构兜底。模块 ZIP 随包附带根目录 GPL-3.0-or-later `LICENSE`。

## 配置和升级

- `config.conf` 是用户配置，升级选择“保留配置”时连同 `target-selection.json` 与 `RKP/` 产物一起保留，仅清理日志、缓存与运行时状态。
- `sys.conf` 是系统生成配置，不应手动编辑；包含 `omk_enabled` 和 `omk_injector_config`，用户配置仍可覆盖。
- 后来安装或启用 OMK，需要重装 TeeForge 刷新安装检测。活动配置缺失只跳过 OMK，不创建其配置。
- 旧 `prop_tool`、`blhide_compact` 键保留但不再生效。
- 音量键清理选择只影响 `/data/adb/teeforge/` 数据，不改变模块包本身。
- Keybox 和 target 更新均应使用原子替换，失败时保留旧文件。

## 验收分层

自动化或模拟器可以验证：

- CLI 参数、配置优先级和非零失败码。
- 四架构 ELF、包完整性和安装分支。
- 下载后备、严格解码和错误聚合。

真机还必须单独验证：

- 至少一台 arm64-v8a 主力设备的安装和升级。
- 弱隐两个阶段：`post-fs-data` 结束后属性已改写、`logs/blhide.log` 无 ERROR；`ro.build.selinux` 不存在时不应产生失败记录。
- 配置保留、音量键选择、开机服务和 target/keybox 实际结果。
- OMK 的普通文件 UID/GID、0600 权限、SELinux 标签、热加载和应用实际路由；验证先装 OMK 未重启、升级、禁用再启用，以及三种目标共存。
- OMK 仅支持作用域更新，不应验证或宣称其 Keybox 已被 TeeForge 同步。
- 有条件时补充 ARMv7、x86、x86_64 环境。

连接、推送、安装或修改用户主力设备之前，必须取得明确授权；最终报告要区分自动化结果和真机结果。
