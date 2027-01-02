# 可复用踩坑记录

## 2027-01-02：跨层超时级联、锁覆盖网络 I/O、能力缓存污染与前端乐观切换

- 范围：`crates/teeforge-hide/`、`crates/teeforge/src/{lock,keybox,rkp/mod,rkp/server}.rs`、`.github/workflows/{release,dev}.yml`、`webroot/src/{lib/ksu.ts,lib/api.ts,pages/TargetPage.vue}`。
- 现象与根因：
  1. **单属性失败污染整轮 `-n` 能力缓存**：`resetprop::set` 对任意非 `persist.*` 属性 `-n` 失败、无 `-n` 成功即缓存不支持 `-n`，但失败可能是单属性 SELinux 拒绝或超时，缓存后导致后续全部无 `-n` 写入且整轮 `persist.*` 被跳过。
  2. **同步开机阶段缺少全局时限**：`teeforge-hide --stage early` 只有单步超时，属性服务挂起时 `dump`×2 + 40+ 条属性串行写入 + `verify` 最坏可同步阻塞开机 2 分钟级。
  3. **跨进程锁覆盖联网/签发且传输重试级联未收口**：`flock` 30 秒等待短于弱网 Keybox/RKP 持锁时长；同时 Keybox 与 RKP 在传输错误时逐工具串行重复超时，RKP 还整轮重试 2 次，断网黑洞下可阻塞数分钟。
  4. **`updateJson` `sha256` 存在错误安全结论**：Root 管理器不校验 `updateJson` 中的 `sha256`，且 `updateJson` 本身来自 CDN/`page` 分支，不能宣称其可防止 CDN 篡改。
  5. **WebUI 回退超时过短与 `TargetPage` 吞错隐患**：`callStream` 回退 `exec` 时沿用 60 秒硬超时，弱网长命令易被前端误杀；`TargetPage` 切 `manual` 先改 `mode` 再 `load()` 且 `load()` 吞异常，失败时以 `auto` 全量列表保持解锁，误点应用会覆写历史选集。
- 正确处理：
  1. `resetprop -n` 仅在输出明确 usage/unknown-option 错误且当前状态为 `UNKNOWN` 时缓存不支持 `-n`，超时不回退也不改缓存；为 `teeforge-hide` 增加阶段全局时限（early 15s / late 30s）与连续 2 次超时熔断，触发熔断或超限时跳过回读。
  2. 远程 Keybox 下载与 RKP 联网/TA 签发全部移出 `flock`，仅本地读取 RKP 产物和落盘写操作持锁；锁文件使用 `O_NOFOLLOW | O_NONBLOCK` 并校验普通文件。
  3. Keybox 与 RKP 传输层区分 `ToolUnavailable`（缺二进制/缺库/不支持选项）与真实 `Transport`（超时/DNS/断网/非 404 HTTP），后者立即快速失败且不再跨工具级联，并为单次请求加上总时限（Keybox 25s / RKP 35s）。
  4. 降级工作流注释与 `ARCHITECTURE.md` 中的 `updateJson` `sha256` 说明为“仅用于人工核验”。
  5. `ksu.exec` 支持可选超时，`callStream` 回退 `exec` 为 Keybox（120s）/ RKP（180s）与目标写入（90s）使用更长超时；`TargetPage` 引入 `selectionSynced` 门控并让 `load()` 返回状态，切 `manual` 后 `load()` 失败立即回滚 `mode` 并禁用编辑与应用，提供重试入口。
- 验证方式：主机 `cargo test --workspace --locked`（含缓存防污染、连续超时熔断、全局 deadline、锁外下载/签发、`O_NOFOLLOW` 拒软链、传输快速失败与预算截止单测）、主机 + 四 Android ABI `clippy -D warnings`、`cargo fmt --check`、WebUI `typecheck + build` 与全部 Shell `sh -n` 均通过。
- 防止复发：外部能力探测必须按明确诊断特征分类后再缓存；所有串行循环与重试链路必须有总预算与熔断；跨进程锁只包裹本地状态提交，不包裹网络或长阻塞 IPC；安全边界注释必须与实际校验方对齐；前端状态切换须在异步数据拉取成功后提交。
- 状态：已修复（本轮自动化验证通过）。

## 2027-01-02：`--rootdetect` 写盘副作用、`RkpPage` 错误码短路与 `dump_resetprop` 回退格式错配

- 范围：`module/customize.sh` + `crates/teeforge/src/cli.rs`、`webroot/src/pages/RkpPage.vue`、`crates/teeforge-hide/src/resetprop.rs`。
- 现象与根因：
  1. **全新安装必报“无配置文件，清除目录”**：`customize.sh` 在检查 `-d /data/adb/teeforge` 之前先执行 `teeforge --rootdetect`，后者默认向 `/data/adb/teeforge/sys.conf` 落盘并 `create_dir_all`，导致每次全新安装都触发已有目录分支并删目录重建。
  2. **RKP 全部 13 条 TA 错误码解释失效**：`explain.rs` 对所有 TA 错误码统一附加 `.with_hint("rkp.ta.status")`，而 `RkpPage.vue` 先判断 `hint` 再查 `rkp.code.<code>`，导致全部 `rkp.code.*` 永远被短路；同时 3 个 Rust `with_hint` 在三语字典中断链。
  3. **`teeforge-hide::dump_resetprop()` 回退必失败**：标准 Magisk/KernelSU/APatch `resetprop` 无参输出为 `[k]: [v]`，但 `dump_resetprop()` 只按 `k=v` 解析，`getprop` 失败后回退必定解析为空；且 `xtask` 覆盖 `NPM_CONFIG_CACHE` 导致 CI npm 缓存完全失效。
- 正确处理：
  1. 新增 `--rootdetect --no-save` 供安装脚本只读探测；无参数执行 `teeforge` 也保持零写副作用。
  2. `RkpPage.vue` 改为优先查 `rkp.code.<code>` 再回退 `hint`；补齐 3 个缺失 `hint` 键，并在 Rust 单测中增加 `with_hint()` ↔ 三语字典键/占位符一致性与零死键门禁。
  3. `dump_resetprop()` 同时兼容 `[k]: [v]`（含跨行值）与 `k=v`，并为所有属性命令加超时保护与 `-n` 能力缓存（`persist.*` 绝不回退为不带 `-n`）；`xtask` 仅在非 CI 且未设置 `NPM_CONFIG_CACHE` 时指定本地缓存目录。
- 防止复发：审查安装流程时走通全新/升级完整执行流并检查每步副作用；跨层错误码/i18n 键用自动化单测锁死；所有回退链路必须用真实格式样例单测覆盖。
- 状态：已修复（本轮自动化验证通过，待真机实测）。

## 2026-11-21：上游删除可选状态文件，Keybox Sync 确定性 404

- 范围：`.github/workflows/keybox-sync.yml` 的 Keybox Sync 定时任务。
- 现象：Keybox Sync 连续 10 次失败；`Fetch upstream keybox` 步骤在下载 `key-status` 时 `curl` 退出码 22（HTTP 404），job 直接中断，三槽位 keybox 一条都没有发布。
- 根因：上游 MeowDump/Integrity-Box 在提交 `34f0805b` 中删除了 `keybox/key-status`，工作流 `STATUS_URL` 仍指向该路径，且下载后用 `test -s` 做严格校验，404 直接让整个步骤失败。
- 正确处理：`key-status` 只是可选状态元数据，`keybox_sync.py` 不消费它。下载失败改为 `echo "::warning::"` 并 `rm -f /tmp/key-status` 后继续；下游两处复制改成 `[ -s 文件 ] && cp ... || true`。三槽位下载与 `test -s` 严格校验保持不变，仓库已有的 `keybox/key-status` 不删除。
- 验证方式：`python -c "import yaml; yaml.safe_load(...)"` 解析通过；提取改动的两个 `run` 块用 Git bash `bash -n` 检查语法；`git diff` 复核只动这两处。
- 防止复发：外部仓库里的可选元数据不能和必需产物用同一套严格失败策略；引用上游路径前先确认"缺了这个文件，发布是否仍然成立"。
- 状态：已修复（提交 `e8a3c48`）。

## 2026-11-05：布局迁移只改了脚本，WebUI 仍调用旧二进制路径

- 范围：`module/customize.sh` 的 `runtime/` 布局与 `webroot/src/lib/ksu.ts`。
- 现象：升级 v0.8.0 后打开模块 WebUI，首页提示「未检测到 KernelSU 环境」，四个入口全部置灰。
- 关键证据：模块安装正常，`runtime/teeforge` 存在且权限正确，开机脚本两阶段日志也正常；而 WebUI 内执行的命令退出码是 127（`/data/adb/modules/teeforge_cd/teeforge: not found`）。
- 根因有两层：
  1. v0.8.0 把二进制从模块根目录移到 `runtime/` 并由安装脚本扁平化，`action.sh`、`service.sh`、`post-fs-data.sh` 都跟着改了，`webroot/src/lib/ksu.ts` 的 `TEEFORGE` 常量漏改，WebUI 仍调用模块根下的旧路径。
  2. 首页把任意 `session.error` 都渲染成 `home.bridgeMissing`，命令 exit 127 被误报成「找不到 KernelSU」，把真实原因遮住了。
- 正确处理：`TEEFORGE` 改为 `MODDIR + '/runtime/teeforge'`；首页只在 `!hasHost()` 时显示 bridgeMissing，有宿主时显示后端返回的真实错误。
- 验证方式：新增 `xtask` 测试 `webui_binary_path_matches_installed_layout`，解析 `ksu.ts` 的常量并与 `customize.sh` 的安装目标比对；把常量改回旧路径后该测试失败（`customize.sh does not install $MODPATH/teeforge`），恢复后通过。`npm run build` 产物中确认调用路径为 `runtime/teeforge`。
- 防止复发：安装布局变更必须同时排查全部消费方（开机脚本、Action、WebUI、自更新），并用测试把两侧路径绑死；错误提示不要把任何失败都归因于环境缺失。
- 状态：已修复。

## 2026-11-01：分区大小不是 bootloader 报的 vbmeta 大小

- 范围：`crates/teeforge-hide` 的 `ro.boot.vbmeta.size`。
- 现象：真机 dry-run 显示计划把 `ro.boot.vbmeta.size` 从 `18496` 改成 `131072`。
- 根因：参考实现用 `blockdev --getsize64 /dev/block/by-name/vbmeta` 读分区大小；而该属性是 bootloader 测量的 vbmeta 镜像大小，两者语义不同。改写只会和 TEE、分区实际内容产生矛盾。
- 正确处理：不再改写该属性，移除动态探测逻辑。
- 防止复发：属性值要匹配"谁产生、什么语义"，不能只看名字像就自行算一个数填进去。

## 2026-11-01：resetprop 无参数不给列表，弱隐静默变成空操作

- 范围：`crates/teeforge-hide`。
- 现象：设备日志 `stage=early applied=0 skipped=0 missing=34 failed=0 removed=0 absent=3`，34 正好等于属性表总条数；同时 `resetprop ro.boot.flash.locked` 能读到 `0`。第三方检测报告显示所有 `ro.boot.*` 仍是原始值。
- 关键证据：出报告时模块是正常安装的，`runtime/` 下两个二进制权限正确、开机脚本两阶段都跑到了、日志也写出来了。安装链路、权限、路径全都没问题，**属性仍然是原始值**——这排除了"没装上""脚本没跑""SELinux 拦住"，把根因锁定在写入这一步。
- 根因：基线原先用 `resetprop` 无参数全量 dump。ReSukiSU（KernelSU 分支）的 resetprop 在这种调用下不输出属性列表，dump 返回空；计划阶段把 34 条全判成"不存在"，一条都没写，退出码仍为 0。
- 正确处理：基线改用系统自带 `getprop`，格式固定 `[name]: [value]`、不依赖各 root 管理器的 resetprop 实现、post-fs-data 阶段也可用；`resetprop` 只在 `getprop` 失败且输出非空时回退。dump 为空视为错误，不再当成"全部缺失"。
- 补充：写入后重新读一次做回读校验；摘要与 `/data/adb/teeforge/hide-state` 记录 `source/entries/verify_failed`；`--status` 直接查看上次结果。
- 防止复发：任何"全量快照"都要校验非空；`missing` 等于全部条数本身就是异常信号，应当报错而不是静默完成。
- 状态：已修复，真机复验通过（`source=getprop entries=3492`，首次 `applied=3 verify_failed=0`，二次 `applied=0` 幂等）。

## 2026-11-01：删不存在的属性不是"删除失败"

- 范围：模块弱隐 BL（现 `crates/teeforge-hide`）。
- 现象：开机日志出现 `[ERROR] 1 个属性操作失败 [property operations failed]: ro.build.selinux: resetprop 失败，退出码 1 [resetprop failed, exit code 1]`，但其余属性均已生效。
- 根因：`resetprop --delete NAME` 是把节点从属性树里摘掉，节点不存在就返回非零。`ro.build.selinux` 是 Android 4.x/5.x 时代的属性，现代设备多数已不存在；旧实现无条件删除，并把非零退出码聚合为整条命令失败，于是每次开机都报一条 ERROR。
- 正确处理：删除前先用一次全量 `resetprop` 快照确认属性存在，不存在计入 `absent` 而不是失败。单条属性写入被拒也只记 WARN；只有 `resetprop` 完全不可用才返回非零。
- 顺带修掉：旧实现对 `ro.bootmode` 固定写 `unknown`，会把正常开机的 `normal` 也改掉；现在只在当前值确实为 `recovery` 时改写。
- 防止复发：撤销类操作必须区分"本来就不存在"和"操作被拒"；外部工具的退出码只有在语义明确时才能当作失败依据。
- 状态：已修复。

## 2026-11-01：按月轮换的远程资源不能假设月初就有货

- 范围：模块远程 Keybox 获取（`crates/teeforge/src/keybox.rs`）。
- 现象：11 月 1 日 08:40 设备端执行 Action「更新 Keybox → 远程公共密钥池」直接失败，日志显示三个下载器全部失败：`wget` 不存在（os error 2）、`curl` 退出码 22、KernelSU busybox `wget` 退出码 1。
- 错误假设：设备算出的当月槽位在月初一定可以下载。
- 根因有两层：
  1. 槽位按月份轮换命名，模块用设备本地月份（UTC+8）计算，发布侧用 UTC 并叠加 CI 调度延迟（本次实际运行时间比计划晚数小时），月初设备请求的是尚未生成的对象。
  2. 下载层只把所有工具试一遍，没有候选月份回退，一次 404 就判定整次获取失败；日志里只剩退出码，看不出是"文件不存在"还是"网络不通"。
- 正确处理：远程获取按当前月、上月、上上月依次尝试，命中即用并以 `WARN` 记录实际使用的月份；三个候选月全部失败才报错，错误串保留各月各自的失败摘要。回退只跨月份，不跨槽位。
- 验证方式：主机侧新增候选月份跨年回退、回退命中、逐月失败三组单测；再用宿主二进制对真实 CDN 复现本次故障（当前月 404 → 回退上月成功解密并写入两个后端），槽位 1、槽位 3 和 `--force` 路径一并验证。
- 防止复发：任何按时间轮换的远程资源，客户端都要留"上一版仍可用"的回退窗口，不把发布时序当成不变量；发布侧延迟属于常态，不能靠压缩 cron 间隔解决。
- 状态：已修复。

## 2026-10-19：格式标记不能代替完整数据及落盘校验

- 现象：用户报告手机安装后的文件格式损坏，主机端当前上游和 CDN 内容一致且可解析，设备故障尚未复现。
- 根因边界：旧入口仅检查文本标记，会放过结构或 PEM 编码损坏；这是已确认的校验缺口，不是已确认的设备故障根因。
- 正确处理：发布和模块共用格式校验，使用合成材料验证跨语言处理、安装及回读；写入失败恢复本轮文件、备份和选择。
- 验证方式：覆盖畸形结构、数量不符、字段缺失、无效编码、伪造标记、回读损坏及配置保存失败。
- 防止复发：构建成功、格式有效、后端可用和设备验收分别报告；真实私密材料不入测试资源、日志或提交。

## 2026-10-19：锁文件缺少其他平台可选依赖也会阻断 npm ci

- 现象：Windows 四 ABI 打包在 npm ci 阶段报告缺少 Rollup 的 Darwin x64 可选包。
- 根因：锁文件缺少已锁定 Rollup 版本声明的平台包条目，普通增量构建未暴露问题。
- 正确处理：仅补齐缺失条目，保留其他依赖及版本；不提交安装工具附带的无关锁文件清理。
- 验证方式：重新执行使用 npm ci 的完整打包及产物验证。
- 防止复发：以干净依赖安装作为打包门禁，不能仅以已有 node_modules 下的构建成功判断依赖完整。

## 2026-10-18：同一个帧不要解析两次，也不要假设只有一种帧

- 范围：设备端 RKP 签发（`crates/teeforge/src/rkp/`）。
- 现象：小米 17 Pro 上 `--rkp-issue` 报 `TA 响应长度无效 [invalid payload length]`，`--json` 信封里只有 `message`，没有 `stage` 与 `raw`。
- 根因有两层：
  1. `ta::request` 内部已经调用 `response_payload` 返回 payload，`worker` 把它 base64 回传，编排层又对 payload 调用了一次同一个函数，把 CBOR 的前 8 字节当成 `[status][len]`。
  2. 厂商 `send_cmd` 的响应布局并非只有 `[status][len][payload]` 一种；长度字段不符合假设时，第一次解析就会失败。
  另外 `worker` 用 `error.to_string()` 传错误，跨进程后 `stage/code/hint/raw` 全部丢失，界面上只剩一句中文，无法判断是哪一层出的问题。
- 正确处理：`ta` 层只调用、只返回原始缓冲区；`protocol::decode_frame` 是唯一帧解析入口，按五种候选布局依次切片，并要求业务解析（`unwrap_csr`）成功才采纳；worker 回执改为结构化错误对象，并带回 `head_hex`、`written`、`status_le`。
- 验证方式：五种布局各一个夹具，加上哨兵未写入、负 status、不可解析三类错误分支，全部在主机侧断言；`--json` 信封里必须能看到 `stage` 与 `raw`。
- 防止复发：一个数据格式只允许有一个解析入口；跨进程传递错误必须传结构，不传 `Display` 字符串；对"长度字段"这类自洽但语义可变的数据，用业务结构判定而不是数值范围。
- 状态：已修复；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-10-18：WebUI 溢出先查负外边距，再查视口高度

- 范围：`webroot/` 的全局布局。
- 现象：小米 17 Pro 上页面左右上下都能拖动，边缘内容被裁。
- 根因：导航栏写了 `-mx-4 px-4`，但它是 `.shell` 的直接子元素、而 `.shell` 没有 `px-4`，负外边距让块级自动宽度增加 32px，直接撑出横向滚动；纵向则是 `body` 同时设了 `min-height: 100vh` 与 `100dvh`，在 KernelSU 的 WebUI 容器里 `100vh` 取的是最大视口高度，比 iframe 实际高度大一截。
- 正确处理：负外边距只在"父容器确实有对应内边距"时使用；`body` 改为 `min-height: 100%` 并由内容决定高度；横向兜底用 `overflow-x: clip`（不创建滚动容器，不破坏 sticky），旧 WebView 用 `@supports` 退回 `hidden`；viewport 加 `user-scalable=no`。
- 验证方式：用同源 iframe 逐页测量 `scrollWidth - clientWidth`、遍历元素找越界项、滚动后确认 `header` 的 `top` 仍为 0。不要用 `--window-size` 直接截图判断，窗口尺寸与视口尺寸不等价，截图会带缩放伪影。
- 防止复发：新增固定宽度或负边距前先确认父容器的 padding；不用 `vh` 表达"铺满一屏"；截图结论必须与几何测量互相印证。
- 状态：已修复；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-10-17：设备端 RKP 不能把“文件存在”当成 ABI 兼容

- 范围：设备端 RKP 签发（`crates/teeforge/src/rkp/`）。
- 现象：上游 Duck-ToolBox 在 OnePlus PJX110 / Android 16 上收到 TA 状态 `-18`，未签发成功；社区在小米 17 Pro 等机型有成功案例。
- 错误假设：`/vendor/lib64/libkeymasterdeviceutils.so` 与 `/dev/smcinvoke` 存在，就能安全调用 `send_cmd`。
- 根因：厂商 `KeymasterUtils` 的对象布局、符号与固件实现随版本变化；前置检查只能证明文件存在，不能证明 ABI 兼容或服务端接受。
- 正确处理：TA 调用放在隔离子进程（30 秒超时后 kill 并回收），失败按 `rkp_mode` 回退远程；每步失败原因写入日志；只有设备签发且安装成功后才写复用标记。
- 验证方式：主机侧协议、证书链、缓存与回退路径单元测试通过，四 ABI 编译通过。
- 防止复发：涉及厂商库时不在主进程直接 dlopen；不以存在性检查代替真实调用结论；自动化结果与真机结果分开记录。
- 状态：自动化已覆盖；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-09-14：OMK 配置替换需要保留元数据与真实渲染快照

- 范围：OMK injector.toml 作用域与多目标配置事务。
- 现象：上游活动配置使用 keystore 用户身份和 0600 权限；只原子替换内容会改变文件归属，桌面内容测试无法证明服务仍可读取。
- 根因：普通临时文件不会自动继承旧文件的 UID/GID、mode 或 Android SELinux 标签。另外，渲染完成后重新读取原文件作为事务基线，会掩盖读取与渲染之间发生的外部修改。
- 正确处理：OMK 使用限制权限的同目录临时文件，准备原元数据成功后才替换；使用 injector.toml.teeforge.bak 专用备份，回滚保留元数据。PendingUpdate 持有渲染使用的原始字节，提交前核对；回滚时发现外部修改则拒绝覆盖并报告。
- 验证方式：Windows/Linux 测试覆盖原始快照冲突、后续目标失败回滚、备份不重复刷新；Linux 验证 UID/GID、0600 权限与失败临时文件清理。发布验收记录见当前路线图。
- 防止复发：新增配置后端时核对上游文件创建者、权限、配置语法及热加载契约；文件事务成功不等于多个服务同时切换。
- 状态：自动化已覆盖；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-09-07：Android Shell 换行必须在源码和产物双重门禁

- 范围：Windows 工作树、xtask 打包和 Android 模块脚本。
- 现象：Git 索引是 LF，但工作树和待打包脚本可能是 CRLF 或混合换行，导致 Android `sh` 在子命令返回后无法可靠执行状态汇总。
- 错误假设：仓库对象中的换行正确就代表复制到模块包的工作树文件也正确。
- 根因：Windows `core.autocrlf` 会改变工作树字节，而打包流程按字节复制脚本且未复核 ZIP 内容。
- 正确处理：使用 `.gitattributes` 固定 `*.sh` 为 LF，并在源码、暂存目录和最终 ZIP 三处拒绝 `\r`。
- 验证方式：xtask 单元测试覆盖非法换行，`verify` 检查源码，`package` 检查暂存目录和 ZIP。
- 防止复发：新增 Shell 文件必须进入统一扩展名规则，不以本地编辑器显示效果代替字节检查。
- 状态：已修复，CI 通过；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-09-07：长操作必须输出可区分的终态

- 范围：目标应用配置更新和用户可见日志。
- 现象：第一轮修复后，设备日志仍可能停留在“正在获取已安装包列表”；正常无变化也曾容易被误认为进程异常结束。
- 错误假设：只补齐更新函数的成功终态，就能覆盖外部命令永不返回或输出失控的情况。
- 根因：内部结果已区分跳过、无变化和更新，但包管理命令仍使用无超时、无 stdout 上限的完整缓冲调用。
- 正确处理：保留穷举终态，并为包管理命令增加并发管道读取、30 秒超时、4 MiB stdout 上限和有界 stderr；命令成功返回后再记录解析边界。
- 验证方式：本地测试覆盖新增、卸载、用户区域归属、无变化、无后端、双后端、命令失败、超时、输出超限和失败不改文件。
- 防止复发：任何先输出“开始”的外部命令都必须有资源边界和失败终态；连续执行还要覆盖幂等结果。
- 状态：已修复；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-09-02：Linux ZIP 不能用 tar 检查

- 范围：xtask 跨平台模块打包。
- 现象：Linux 四 ABI 和 WebUI 都构建成功，但 ZIP 复核报告缺少 `.sha256`。
- 错误假设：默认 `tar -tf` 能读取所有平台创建的 ZIP。
- 根因：Windows 的 `tar` 可处理该归档，而 Linux GNU tar 不负责 ZIP 目录读取。
- 正确处理：Windows 使用 `tar -tf`，Linux/macOS 使用 `unzip -Z1`。
- 验证方式：远端 CI 的 Four-ABI package、Dev Build 和 Artifact 上传均成功。
- 防止复发：跨平台归档检查必须按主机工具能力分支，并在 CI 实跑验证。
- 关联提交：`4f9ba5c`。
- 状态：已修复。

## 2026-08-03：公开文档不得暴露 Keybox 维护细节

- 范围：文档和 AI 上下文管理。
- 现象：公开文档可能让不了解上下文的维护者直接复现私密解码流程。
- 错误假设：把完整维护链路写入架构文档便于所有人查阅。
- 根因：公开架构说明与私密维护手册没有分层。
- 正确处理：公开文档只写数据流、安全边界和验证要求，具体维护资料放入 Git 忽略的 `docs/private/`。
- 验证方式：私密文件被 Git 忽略，公开索引不包含算法、密钥或派生细节。
- 防止复发：新增文档前先判断内容是否属于公开架构、内部运维或私密维护。
- 关联提交：`a7fd758`、`fc25eea`。
- 状态：持续遵守。

## 2026-08-03：下载非空不代表响应有效

- 范围：Keybox 下载和 CDN 同步。
- 现象：非空 HTTP 404 响应可能被当作有效数据继续解码。
- 错误假设：只要下载结果非空就可以进入解码流程。
- 根因：未同时检查真实 HTTP/进程退出状态和内容格式。
- 正确处理：检查下载器退出码、大小上限和 `AndroidAttestation` 内容标记。
- 验证方式：无效响应 fixture 被拒绝，失败时保留旧文件。
- 防止复发：所有外部下载都必须做状态、大小和格式三重检查。
- 关联提交：`ddee09c`。
- 状态：已修复。

## 2026-09-06：兼容项目名称相近不代表配置契约相同

- 范围：Tricky Store、TEESimulator-RS、TEESimulator 的目标应用和 Keybox 同步。
- 现象：三个项目曾被当作共享 `target.txt` 处理，全量覆盖会丢失模式、Keybox 分段或 JSON profile 设置。
- 错误假设：项目名称和用途相近即可复用同一目标文件及写入策略。
- 根因：上游配置路径、归属语法和用户可编辑字段不同，且 TEESimulator 已迁移到 `config.json`。
- 正确处理：一次扫描后按真实存在的后端分别渲染；`target.txt` 使用受管区块，TEESimulator 使用带管理标记的独立 profile；所有目标和 Keybox 写入均先验证、再原子事务提交。
- 验证方式：Rust 单元测试覆盖迁移、保留用户区、profile 冲突、未知字段、双后端回滚和无后端成功路径；发布验收记录见当前路线图。
- 防止复发：新增兼容项目时先核对固定版本的配置 schema、路径、归属约束和热加载机制，不以模块名称推断文件契约。
- 状态：自动化已覆盖；对应 Dev 版本已由用户真机测试通过（2026-10-22）。

## 2026-07-14：Android 工具和权限不能凭桌面环境假设

- 范围：模块脚本、设备兼容性和权限。
- 现象：设备可能没有 `openssl`，递归权限设置可能覆盖二进制执行权限。
- 错误假设：桌面 Linux 工具和修改前的文件权限会在 Android 安装器中保持可用。
- 根因：Android 用户空间精简，Magisk 安装阶段会重新设置权限。
- 正确处理：使用 Rust `sha2`/toybox `sha256sum`，并在 `set_perm_recursive` 后重新设置可执行权限。
- 验证方式：四 ABI 构建和安装脚本静态检查；用户真机测试记录见当前路线图。
- 防止复发：涉及设备命令或权限时先查目标环境，再写兼容回退。
- 关联记录：`docs/history/2026-07-14-retrospective.md`。
- 状态：持续遵守。
