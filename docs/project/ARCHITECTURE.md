# TeeForge-CD 当前架构

## 整体数据流

```text
Android boot
  → module/service.sh
  → selected ABI teeforge
  → /data/adb/teeforge/ 配置和日志
  → 一次用户应用扫描
      ├─ Tricky Store / TEESimulator-RS：target.txt
      ├─ TEESimulator：config.json profiles.teeforge.apps
      └─ OMK（安装时启用）：injector.toml scoop
```

WebUI 通过 `ksu.spawn()` 流式读取进度、`ksu.exec()` 读取一次性结果；所有命令都带 `--config /data/adb/teeforge/config.conf` 与 `--json`。

## WebUI 层

```text
index.html            主题在首帧前确定；挂载点
main.ts               i18n → createApp → router → 首屏数据
App.vue               应用栏 + router-view（无页面级过渡，避免低端 WebView 空白帧）
router.ts             hash 路由：/ /target /keybox /rkp
lib/
  ksu.ts              宿主探测、exec/spawn、应用名与图标
  api.ts              唯一的命令出口：拼参数、解析 {ok,data} / {ok,error}
  i18n.ts             字典加载与 t()；缺键回落键名
state/session.ts      首屏数据单例（--bootstrap 只调一次）
components/ui/        按钮、浮层、分段控件、徽章、图标、空态
components/layout/    应用栏、设备信息栏、分组卡、入口行、偏好浮层
pages/                四个页面（Home / Target / Keybox / RKP）
styles/tokens.css     色彩、圆角、间距、动效、安全区令牌（明/暗两套）
styles/tailwind.css   Tailwind 入口与全局基样式
```

技术栈为 Vite + Vue 3 + vue-router（hash）+ Tailwind 3.4，构建目标 `chrome87`，产物使用相对路径。放弃 Astro 的原因是它只承担静态壳，路由与跨页状态仍需自建。

数据与契约：

- 首屏只发一条 `--bootstrap --json`，一次拿到设备、Root、模块版本、配置、后端概况（`backends`）与能力位；`getprop` 全量输出在 Rust 侧解析并复用给 RKP 前置探测。
- 页面动作分别调用 `--target-list`（含 `backends` 与 `backend_details`）、`--target-apply`（支持 `-` 从 stdin 读入）、`--target-mode`、`--keybox --source`（目标项含 `role: "cache"|"backend"` 与 `backend`）、`--rkp-status`、`--rkp-issue`（可选 `--rkp-variant`）、`--rkp-artifacts`、`--rkp-delete`。模块升级交由 KernelSU / Magisk / APatch 管理器通过 `module.prop` 的 `updateJson` 完成，WebUI 与后端不再内置自更新流程。
- `--json` 成功返回 `{"ok":true,"data":...}`，失败返回 `{"ok":false,"error":{stage,code,message,hint,raw}}`；日志固定走 stderr，不污染 JSON。构建与 CI 通过 `npm run typecheck`（`vue-tsc --noEmit`）校验前后端类型契约。
- 错误按阶段透传：`prerequisite` / `transport` / `frame` / `ta` / `server` / `keybox` / `target` / `cli`。TA 状态码保留原始值，页面**优先**按 `rkp.code.<code>` 查精准解释，未命中再回退 `hint`（如 `rkp.ta.status` / `rkp.frame.*`）；主机单元测试自动校验所有 Rust `with_hint()` 键与三语字典一致且无死键。
- 主题与语言持久化键仍为 `tf-theme` / `tf-lang`。
- 版本展示统一走 `formatVersion()`：`module.prop` 不带 `v`、CDN 清单带 `v`，调用点不再各自拼前缀。
- 视口约定：`body` 只用 `min-height: 100%`（不锁 `vh`/`dvh`），横向用 `overflow-x: clip`（`@supports` 兜底 `hidden`，避免破坏 sticky），允许用户缩放以满足无障碍要求。导航栏不使用相对容器的负外边距——那会让块级自动宽度增加 32px 并撑出横向滚动。

样式为本项目自行实现；视觉模型（色调分层、分组列表、底部浮层）参考 [Duck-ToolBox](https://github.com/eltavine/Duck-ToolBox)（MIT）与 Tricky-Addon 的列表交互，未复制其代码、资源或样式表。

## Rust 核心模块

| 模块 | 职责 |
|---|---|
| `cli` | 兼容参数解析（含 `--no-save` / `--rkp-variant`）、动作顺序和统一退出码 |
| `config` | 默认值、系统/用户配置优先级、严格键值更新（不回退 CWD）与锁路径派生 |
| `backend` | 静态后端注册表（`backend/{mod,tricky,teesim,omk}.rs`）、`BackendStatus` 状态机与正交 `WritePolicy`/`BackupPolicy` |
| `target` | 调用 `cmd package list packages -f -U --user 0`，筛选用户应用/UID，通过 `backend::all()` 策略化事务提交并输出逐后端明细 |
| `keybox` | 按 `keybox_source` 取远程池（区分 HTTP 404 回退、工具不可用回退与传输快速失败，总时限收口；锁外下载、锁内落盘）或本机 RKP 产物，经 `backend::all()` 按 `cache`/`backend` 角色多目标回滚写入 |
| `rkp` | 设备端 RKP：前置检查、CSR_V2 帧、TA 隔离子进程（支持变体选择与 `zero-buffer` 自动回退）、带总时限与传输快速失败的服务交互（锁外签发、锁内落盘）、证书链与有效期解析落盘、产物管理；非 arm64 Android 裁剪 `p256`/`ciborium` 与签发实现 |
| `info` | `--bootstrap` 单次采集（getprop 全量、零 fork 内核/SELinux、模块版本、后端概况、能力位） |
| `rootdetect` | 统一的 Root 管理器元数据表（环境变量、目录与内置 busybox 路径）与单次原子保存 |
| `lock` | 基于 `/data/adb/teeforge/.lock`（`O_NOFOLLOW`）的跨进程 POSIX `flock` 互斥锁，仅串行化本地落盘写操作 |
| `volume` | 动态扫描 input event，封装设备输入 unsafe 适配（`OwnedFd` + `O_CLOEXEC` + `EINTR`/断连处理） |
| `atomic_file` | 同目录临时文件、显式权限（`0644`/`0600`）、策略分发写入、原子替换及父目录 `fsync`；保留元数据路径采用 `O_NOFOLLOW` 单 fd 读取 UID/GID、mode 和 Android SELinux 标签 |
| `logging` | 分级日志（stderr 输出 `[HH:MM:SS]`、文件日志 `teeforge_YYYY-MM-DD.log` 含完整日期并带 `O_NOFOLLOW`）和最近 15 份清理 |

所有设备端操作返回 `Result`；外部命令必须检查真实退出状态。target、配置、Keybox 和模块描述更新均不直接覆盖旧内容。

## 配置与路径

系统规范路径：

```text
/data/adb/teeforge/sys.conf
/data/adb/teeforge/config.conf
/data/adb/teeforge/target-selection.json
/data/adb/teeforge/hide-state
/data/adb/teeforge/logs/
/data/adb/teeforge/keybox/
/data/adb/teeforge/keybox/tmp/
/data/adb/teeforge/RKP/
/data/adb/tricky_store/target.txt
/data/adb/tricky_store/keybox.xml
/data/adb/teesim/config.json
/data/adb/teesim/keybox.xml
```

加载顺序为：默认值 → `sys.conf` → 用户配置；用户配置覆盖同名系统键，不回退读取当前工作目录配置文件。升级选择“保留配置”时保留 `config.conf`、`target-selection.json` 与 `RKP/`，仅清理日志、缓存与运行时状态文件。

## Keybox 数据流

```text
keybox_source=remote
  自建 CDN → wget / curl / 管理器 busybox 后备 → 有界下载
  → 严格解码和完整 XML/PEM/DER 格式校验 → 本地 keybox.xml

keybox_source=rkp
  /data/adb/teeforge/RKP/keybox.xml（--rkp-issue 产出）→ XML 结构检查

两条来源汇合：
  → 已存在的 Tricky Store/TEESimulator-RS 目录和/或 TEESimulator 目录中的 keybox.xml
```

远程池由 `keybox_remote_slot=1|2|3` 选择，缺省为 1；旧客户端仍可获取默认槽位。WebUI 在远程模式展示二级选择与强制替换按钮。CLI 的 `--remote-slot` 仅覆盖本次远程选择，`--force` 重新请求并重写相同内容，`--save-selection` 在安装成功后原子保存来源及槽位。Bootstrap 输出槽位，安装报告包含所用槽位和每个目标的实际写入状态。RKP 切换保留槽位偏好。

同步发布与模块入口共用格式校验器：完整 XML、根与必要结构、声明数量、私钥及证书 PEM/DER 编码均须通过；`--keybox-validate FILE --json` 提供只读检查。写入后逐目标回读比对，配置最后保存；任一步失败回滚本轮已写文件、备份及选择。格式校验不替代吊销、信任链、后端或设备验收。

两条来源互不回退：远程下载失败不会改用本机产物，本机产物缺失也不会联网。每个已存在的目标采用原子写入；任一目标失败时恢复本轮已写目标和本地旧文件。具体私密维护细节只存在于被 Git 忽略的 `docs/private/KEYBOX_CRYPTO.md`，不得复制到公开文档。

`target.txt` 只属于 Tricky Store/TEESimulator-RS 兼容接口；当前 TEESimulator 使用独立的 JSON profile。目标适配器只处理真实存在的配置，不创建目标目录。

## 设备端 RKP 签发

```text
--rkp-status（只读）
  → 前置检查：arm64 / 高通 SoC / libkeymasterdeviceutils.so / /dev/smcinvoke / fingerprint
  → 输出 blockers[] 与 evidence[]，不联网

--rkp-issue（独立功能，不碰后端）
  → /dev/urandom 生成 P-256 密钥
  → POST :fetchEekChain（curl / wget）→ challenge（≤64 字节）
  → CBOR {4: challenge, 57: bstr([COSE_Key])} + 小端命令头 0x3122
  → 子进程 dlopen 厂商库 → send_cmd（回执只回原始缓冲区，不解析帧）
  → decode_frame：按 5 种候选布局切片，用 CSR 结构校验判定命中
  → 本地校验 CSR 结构、challenge 与 keysToSign 绑定
  → POST :signCertificates?challenge=<base64url> → shared + unique DER
  → 校验唯一 leaf→root 路径、叶子公钥 == 本机私钥公钥
  → 写入 /data/adb/teeforge/RKP/{keybox.xml, cert-chain.pem, meta.json}（0600）

--keybox --source rkp
  → 读取 RKP/keybox.xml → 安装事务（与远程池共用）
```

设计边界：

- 仅实现 V2（`CSR_V2`）。V1 AIDL 需要 JDK/D8 构建链，原生 V1 只服务 PureSoft 零 HBK 固件，均未纳入。
- HTTP 使用设备已有 `curl` / `wget` / 管理器 busybox，不引入 reqwest 与异步运行时。
- 本地只做结构与绑定校验。DICE 链和 COSE 签名的密码学校验由 Google RKP 服务端完成，非法 CSR 不会签发证书。
- TA 调用在隔离子进程中执行，父进程超时后 kill 并回收；厂商库崩溃不会影响主进程。
- **帧只解析一次**：`ta` 层只调用、只返回原始缓冲区；`protocol::decode_frame` 是唯一的帧解析入口，按 `status+len` → `status+total` → `len` → `status` → `bare` 顺序尝试，并要求业务解析（`unwrap_csr`）成功才采纳。曾经在 `ta` 层与编排层各剥一次帧，导致合法的 CBOR payload 被当成帧头，报出误导性的“长度无效”。
- **帧布局由业务结构判定，不由长度字段判定**：长度字段可以自洽但语义不同，能解出合法 `AuthenticatedRequest` 才是真的；命中布局写入 `meta.json.frame_layout`，便于回溯固件差异。
- 错误按阶段结构化，且**跨 worker 进程保留** `stage` / `code` / `hint` / `raw`。帧类失败额外带 `head_hex`（前 64 字节）、`written`（最后一个非零字节位置）与 `status_le`，用于区分“TA 拒绝”“空成功”“封装不同”“ABI 不匹配”。
- TA 状态码走 `explain` 映射（AOSP `ErrorCode.aidl`）；未收录的码保留原始数值。
- `--rkp-probe` 是诊断入口：取一次 challenge 后，把缓冲区初始化（哨兵 / 全 0 / 容量）、`security_level`（1 / 0）、请求封装（裸 / 长度前缀）、厂商对象大小（0x40 / 0x80 / 0x100）拆成 8 个变体，**每个变体一个子进程**（单变体 10 秒超时），因此某个变体触发崩溃只丢失该组。探测到的可用变体可通过 `--rkp-variant <name>` 或 `config.conf` 中的 `rkp_ta_variant` 用于 `--rkp-issue`；默认 `auto` 模式在 `baseline` 出现 `frame/abi`（空响应）时自动尝试 `zero-buffer` 回退。
- 证书链解析提取叶子 `not_before` 与全链最早 `not_after` 写入 `meta.json`（并对旧产物兼容回读 `cert-chain.pem`），`--rkp-status`、`--rkp-artifacts` 与 WebUI 展示证书有效期与过期状态；RKP 产物仅含 ECDSA 证明密钥。
- RKP HTTP 传输支持单请求总时限（35 秒），仅对瞬态服务端错误（429/5xx）与可重试瞬态传输中断退避重试，超时/断网/DNS 失败立即快速失败并不跨工具级联；保留服务端非 2xx 响应体摘要至 `raw.body`，并解析 `wget`/`busybox wget` stderr 中的 HTTP 444 等状态码。联网与 TA 签发均在锁外执行，仅产物落盘时持有跨进程锁。
- 非 arm64 Android 目标通过 `Cargo.toml` 条件依赖裁剪 `p256`、`ciborium` 及签发实现，仅保留只读诊断与产物管理，其余 ABI 的 `--rkp-status` 直接给出 `arch` 阻断项。

上游来源：Duck-ToolBox `fb6b1e427f2773ac6139d2eba27068fbdfd089de`，MIT，见 `module/licenses/duck-toolbox.txt`。

## 目标配置事务

`target` 模块先完成一次稳定的主用户 0 应用快照，再分别渲染所有已发现后端。`target.txt` 使用受管区块，区块外的注释、模式后缀和 Keybox 分段保持原顺序；TEESimulator 只更新带 `_teeforgeManaged: true` 标记的 `teeforge.apps`，首次创建时深复制 `default` 的非 `apps` 设置。所有渲染和源文件一致性检查通过后才写入，任一写入失败回滚本轮已写文件。

## OMK 作用域适配

OMK 启用状态只在安装时检测并写入 sys.conf 的 `omk_enabled`；默认关闭，用户配置可覆盖。安装器按模块 ID `oh_my_keymint` 检查待更新目录与已安装目录，待更新目录优先；disable/remove 标记使该目录不参与启用。运行时只根据固化状态和 `omk_injector_config` 工作，不重新发现模块。活动文件缺失时 warning 跳过，不创建目录；读取或解析失败时中止本轮目标事务。

适配基线为上游 `a1f3241f614948a0c17d9d127474878600d596f1`，兼容 Issue #1 附件对应 `67dc5e7`。接受缺失版本号、version=0、version=1，但不迁移版本；其他版本拒绝写入。只处理顶层字符串数组 scoop，保留其他字段。历史 [scoop.<package>] 扩展表头只在解析副本中等长映射，不写回原文件。

现有条目首次视为手动项；仅注释标记 BEGIN/END TeeForge-CD managed scoop 之间的自动项随主用户应用扫描更新。自动项排序去重、排除手动项，重复执行字节不变。非法语法、类型和标记拒绝写入，日志不包含 TOML 原文。

PendingUpdate 保存渲染使用的原始字节。OMK 替换前检查原始内容与元数据，并在限制权限的临时文件中准备原 UID/GID、mode 和 Android SELinux 标签；失败不提交。专用备份为 injector.toml.teeforge.bak，不占用 OMK 的备份名；回滚也保留元数据。回滚发现目标已被其他进程修改时拒绝覆盖并报告失败。跨文件事务无法保证多个热加载服务同时切换；写入完成不代表 OMK 已加载或应用路由已生效。

不接管 OMK config.toml、Keybox、filter、intercept 或服务重启。

## BL 隐藏

弱隐由独立二进制 `crates/teeforge-hide` 执行；主程序不再包含该逻辑，也不再提供 `--hide-bl`。

- 两阶段：`post-fs-data.sh` 在 zygote 启动前执行 `--stage early`；`service.sh` 在 `sys.boot_completed=1` 后**第一时间**执行 `--stage late` 二次加固（先于 `--update-desc` 与 `--generate`，无额外 `sleep` 窗口），防止厂商脚本在启动后期写回。早期阶段串行阻塞开机，所有外部命令（`getprop`/`resetprop`）均带单步超时、阶段全局时限（early 15 秒 / late 30 秒）与连续超时熔断（连续 2 次超时即提前中止并跳过回读），日志时间戳与主程序统一使用本地时区。
- 优先一次 `getprop` 全量 dump 建立基线（支持跨行属性值），仅在 `getprop` 失败或为空时回退 `resetprop`（同时兼容 `[k]: [v]` 与 `k=v` 格式）；空 dump 视为错误。之后逐条比较，值相同直接跳过，并仅在 `resetprop -n` 明确返回 usage/unknown-option 错误时缓存不支持 `-n`（单属性 SELinux 拒绝或超时不污染缓存）；对 `persist.*` 绝不回退为不带 `-n` 调用以免持久化写盘触发 `init` 规则。
- 只改已存在的属性，不凭空创建（涵盖通用 Boot/AVB/Vendor 及小米/一加/Oplus/Realme/三星等常见属性）。不强改 `ro.oem_unlock_supported`（零售锁机出厂即为 `1`）与 `ro.crypto.state`（避免破坏 DFE ROM）。
- 删除前先在全量快照里确认存在，不存在记为 `absent`；仅删除瞬态启动错误属性（`ro.boot.verifiedbooterror`/`ro.boot.verifyerrorpart`），不删除 `build.prop` 中的 `ro.build.selinux` 以免留下属性 trie 删除痕迹。
- recovery 相关属性只在当前值为 `recovery` 时改为 `unknown`，正常开机不得留下 `unknown`。
- `ro.build.type` / `ro.build.tags` 连同 `ro.<分区>.build.type` / `ro.<分区>.build.tags` 一起遍历，只匹配单段分区名；当 `ro.build.fingerprint` 含 `userdebug`/`eng`/`test-keys`/`dev-keys` 时默认跳过改写并告警（避免制造跨属性矛盾，亦不修改 RKP 依赖的 `ro.build.fingerprint`），需要时可通过 `blhide_force_build=1` 显式开启。
- 不改写 `ro.boot.vbmeta.size`（分区大小与 bootloader 报出的 vbmeta 镜像大小语义不同）与 `ro.boot.vbmeta.digest`（`dd` + `sha256` 不等于 AVB digest）。
- 写入完成后执行回读校验（同时检查值不一致、写入后属性消失以及应删除属性仍存在），并将完整 `k=v` 摘要原子写入配置同目录的 `hide-state`（默认 `/data/adb/teeforge/hide-state`，可用 `--status` 查看），`INFO` 日志输出简洁人话计数摘要。
- 退出码：单条属性失败记 WARN 并返回 0；`resetprop` 不可用（缺失或无法启动）直接返回 1；`--strict` 下任何属性失败或回读不一致返回 1。
- 配置键 `blhide` 与 `blhide_*` 仍由 `customize.sh` 写入 `config.conf`，只由 `teeforge-hide` 读取。

## 构建产物和 ABI

| Android ABI | Rust target | NDK linker target | ELF machine |
|---|---|---|---:|
| arm64-v8a | `aarch64-linux-android` | `aarch64-linux-android24` | 183 |
| armeabi-v7a | `armv7-linux-androideabi` | `armv7a-linux-androideabi24` | 40 |
| x86 | `i686-linux-android` | `i686-linux-android24` | 3 |
| x86_64 | `x86_64-linux-android` | `x86_64-linux-android24` | 62 |

ZIP 的 `runtime/` 内置四个 ABI，每个目录包含 `teeforge` 与 `teeforge-hide` 两个二进制。`customize.sh` 按 `ro.product.cpu.abi` 选定目录、校验两者的 ELF machine，复制并扁平化为 `runtime/teeforge` 与 `runtime/teeforge-hide`，再删除其余 ABI 目录；开机脚本只使用这两个固定路径。

## 安全边界

- `.sha256` 用于发现损坏或不完整，不等同于签名，也不能阻止重新制作 ZIP；`verify.sh` 拒绝绝对路径和 `..` 穿越条目。`updateJson`（`release.json` / `dev.json`）托管于自建 CDN（`page` 分支）以兼顾访问可达性；Magisk / KernelSU / APatch 管理器**不会**自动校验 `updateJson` 中的 `sha256` 字段，且若 CDN 或 `page` 分支被篡改，`updateJson` 中的 `zipUrl` 本身亦可被改写，因此其中的 `sha256` 与 `SHA256SUMS` 仅用于**人工核验**（不构成防 CDN 篡改保证），强核验场景应直接从 GitHub Release 下载并核验 `SHA256SUMS`。
- 模块分发包随包附带根目录 GPL-3.0-or-later `LICENSE` 文件。
- 下载内容必须检查真实工具退出码、大小和格式，不能只检查非空。
- Keybox 内嵌私钥，本地副本与目标文件统一按 `0600` 写入（含备份与回滚路径）。
- 设备端 RKP 的临时请求/回执目录为 `0700`，文件为 `0600`，退出时清理；日志不输出私钥、challenge 原文或服务端响应体。
- 日志不得输出派生密钥、解码内容或私密维护信息。
- Android 设备不依赖 `openssl`；Rust 使用锁定的 `sha2`，安装校验使用 toybox `sha256sum`。
