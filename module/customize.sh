#!/system/bin/sh
# 必须保持 LF 换行，供 Android sh 直接执行 Must remain LF-only
# TeeForge-CD Installation Script
# 安装脚本 [Installation script]

TOTAL_STEPS=5
log_banner() {
    ui_print "========================================"
    ui_print "  $1"
    ui_print "========================================"
}
log_step() { ui_print ""; ui_print "[$1/$TOTAL_STEPS] $2"; }
log_ok()   { ui_print "  [OK]   $1"; }
log_info() { ui_print "  [INFO] $1"; }
log_skip() { ui_print "  [SKIP] $1"; }
log_warn() { ui_print "  [WARN] $1"; }
log_fail() { ui_print "  [FAIL] $1"; }

MOD_VER=$(grep '^version=' "$MODPATH/module.prop" 2>/dev/null | head -n 1 | cut -d'=' -f2)
MOD_VER="${MOD_VER#v}"
MOD_VER="${MOD_VER#V}"
if [ -n "$MOD_VER" ]; then
    log_banner "TeeForge-CD v$MOD_VER 安装 [Installer]"
else
    log_banner "TeeForge-CD 安装 [Installer]"
fi

# 文件完整性校验 File integrity verification
log_step 1 "校验安装包完整性 [Verifying package integrity]"
. "$MODPATH/verify.sh"
VERIFY_RET=$?
if [ "$VERIFY_RET" -ne 0 ]; then
    abort "安装包完整性校验失败，请重新下载模块 [Integrity verification failed; re-download required]"
fi

log_step 2 "检测设备环境与安装运行时 [Checking environment & installing runtime]"
# --- BEGIN: abi-select ---
# 选择当前设备对应的二进制 Select binaries for current ABI
ARCH=$(getprop ro.product.cpu.abi)
case "$ARCH" in
    arm64-v8a) EXPECTED_MACHINE=183 ;;
    armeabi-v7a) EXPECTED_MACHINE=40 ;;
    x86) EXPECTED_MACHINE=3 ;;
    x86_64) EXPECTED_MACHINE=62 ;;
    *) abort "不支持的设备架构 [Unsupported device ABI]: $ARCH" ;;
esac

# 先校验 ELF 架构再复制，避免把错误架构的产物装进模块。
# Verify the ELF machine before copying so a wrong-ABI build never gets installed.
check_elf() {
    ELF_PATH="$1"
    ELF_NAME="${ELF_PATH##*/}"
    if [ ! -f "$ELF_PATH" ]; then
        abort "缺少 $ELF_NAME ($ARCH) [Missing $ELF_NAME]"
    fi
    ELF_MACHINE=$(od -An -t u2 -j 18 -N 2 "$ELF_PATH" 2>/dev/null | tr -d ' \t\r\n')
    if [ "$ELF_MACHINE" != "$EXPECTED_MACHINE" ]; then
        abort "ELF 架构校验失败 [ELF architecture mismatch]: $ELF_NAME $ARCH/$ELF_MACHINE"
    fi
}

RUNTIME_SRC="$MODPATH/runtime/$ARCH"
check_elf "$RUNTIME_SRC/teeforge"
check_elf "$RUNTIME_SRC/teeforge-hide"

# 扁平化到 runtime/ 根：开机脚本只认这两个固定路径。
# Flatten into runtime/: boot scripts only know these two fixed paths.
cp "$RUNTIME_SRC/teeforge" "$MODPATH/runtime/teeforge" || abort "无法安装 teeforge [Cannot install teeforge]"
cp "$RUNTIME_SRC/teeforge-hide" "$MODPATH/runtime/teeforge-hide" || abort "无法安装 teeforge-hide [Cannot install teeforge-hide]"
chmod 755 "$MODPATH/runtime/teeforge" "$MODPATH/runtime/teeforge-hide"

# 删除其余 ABI 目录，只保留当前架构产物。
# Drop every other ABI directory and keep the current architecture only.
for ABI_DIR in "$MODPATH"/runtime/*/; do
    if [ -d "$ABI_DIR" ]; then
        rm -rf "$ABI_DIR"
    fi
done
log_ok "设备架构 [ABI]: $ARCH"
# --- END: abi-select ---

# 检测 root 方式（只读 --no-save，避免在检查已有安装前提前创建 /data/adb/teeforge）
# Detect root method with --no-save so fresh installs do not create /data/adb/teeforge prematurely.
ROOT_RESULT=$("$MODPATH/runtime/teeforge" --rootdetect --no-save 2>/dev/null)
ROOT_METHOD=$(printf '%s\n' "$ROOT_RESULT" | sed -n '1p')
ROOT_VERSION=$(printf '%s\n' "$ROOT_RESULT" | sed -n '2p')
[ -z "$ROOT_METHOD" ] && ROOT_METHOD="Unknown"
[ -z "$ROOT_VERSION" ] && ROOT_VERSION="unknown"
if [ "$ROOT_METHOD" = "Unknown" ]; then
    log_warn "Root 环境 [Root]: 未能识别 [Unknown]"
elif [ "$ROOT_VERSION" = "unknown" ]; then
    log_warn "Root 环境 [Root]: $ROOT_METHOD（版本未知 [version unknown]）"
else
    log_ok "Root 环境 [Root]: $ROOT_METHOD (v$ROOT_VERSION)"
fi

log_step 3 "准备配置与数据目录 [Preparing config & data]"
TEEFORGE_DIR="/data/adb/teeforge"
CONFIG_FILE="$TEEFORGE_DIR/config.conf"
FRESH_INSTALL=1

# --- BEGIN: existing-install ---
# 检查已有安装 Check existing installation
if [ -d "$TEEFORGE_DIR" ]; then
    FRESH_INSTALL=0
    if [ -f "$CONFIG_FILE" ]; then
        log_info "检测到已有配置（10 秒无操作自动保留）[Existing config detected; auto-keep in 10s]"
        log_info "音量+ = 保留配置，音量- = 全部清除 [Vol+ = Keep config, Vol- = Clean all]"

        RESULT=$("$MODPATH/runtime/teeforge" --volume 10 --no-rootdetect 2>/dev/null || true)
        case "$RESULT" in
            0)
                log_info "已清除所有历史数据 [All previous data cleaned]"
                rm -rf "$TEEFORGE_DIR"
                ;;
            1)
                log_ok "已保留配置与 RKP 产物 [Config and RKP artifacts preserved]"
                # 只清理日志、缓存与运行时状态，保留 config.conf、target-selection.json 与 RKP/ 产物。
                # Clean logs, caches, and runtime state only; keep config.conf, target-selection.json, and RKP/.
                rm -rf "$TEEFORGE_DIR/logs" \
                    "$TEEFORGE_DIR/keybox" \
                    "$TEEFORGE_DIR/update" \
                    "$TEEFORGE_DIR/sys.conf" \
                    "$TEEFORGE_DIR/hide-state"
                ;;
            -1)
                log_info "超时未操作，默认保留配置与 RKP 产物 [Timed out; keeping config and RKP artifacts]"
                rm -rf "$TEEFORGE_DIR/logs" \
                    "$TEEFORGE_DIR/keybox" \
                    "$TEEFORGE_DIR/update" \
                    "$TEEFORGE_DIR/sys.conf" \
                    "$TEEFORGE_DIR/hide-state"
                ;;
            *)
                log_warn "音量键不可用，默认保留配置与 RKP 产物 [Volume keys unavailable; keeping config]"
                rm -rf "$TEEFORGE_DIR/logs" \
                    "$TEEFORGE_DIR/keybox" \
                    "$TEEFORGE_DIR/update" \
                    "$TEEFORGE_DIR/sys.conf" \
                    "$TEEFORGE_DIR/hide-state"
                ;;
        esac
    else
        log_warn "检测到残留数据目录且缺少配置，已重建 [Incomplete data dir without config; rebuilding]"
        rm -rf "$TEEFORGE_DIR"
    fi
fi
# --- END: existing-install ---

# 创建目录 Create directories
mkdir -p "$TEEFORGE_DIR/keybox" "$TEEFORGE_DIR/logs"

# 生成用户配置 Generate user config
if [ ! -f "$CONFIG_FILE" ]; then
    # 从模块包读取 debug 值（dev 构建为 1，release 为 0）
    # Read debug value from module zip (dev=1, release=0)
    MODULE_DEBUG=0
    if [ -f "$MODPATH/config.conf" ]; then
        MODULE_DEBUG=$(grep '^debug=' "$MODPATH/config.conf" | head -n 1 | cut -d'=' -f2)
        [ -z "$MODULE_DEBUG" ] && MODULE_DEBUG=0
    fi
    cat > "$CONFIG_FILE" << EOF
# TeeForge-CD User Configuration
# 用户配置 [User configuration]

# 0: 关闭 Off (默认 default)
# 1: 开启 On（日志写入文件 Logs written to file）
debug=$MODULE_DEBUG

# RKP TA 调用变体（默认 auto；可填 --rkp-probe 探测到的变体名）
# RKP TA call variant (auto by default, or a variant name from --rkp-probe)
rkp_ta_variant=auto

# 弱隐 BL 开关 Weak BL Hiding Switches
# 由 runtime/teeforge-hide 读取；主程序不再处理这些键。
# Read by runtime/teeforge-hide; the main binary no longer consumes these keys.
# 0: 关闭 Off  1: 开启 On (默认 default)
blhide=1
blhide_boot=1
blhide_security=1
blhide_vendor=1
blhide_oem=1
blhide_secureboot=1
blhide_realme=1
blhide_recovery=1
blhide_developer=1
blhide_selinux=1
blhide_virtual=1
blhide_delete=1
# 在 userdebug/test-keys 指纹设备上是否强制改写 ro.*.build.type/tags（默认 0 以避免跨属性矛盾）
# Force rewriting ro.*.build.type/tags on userdebug/test-keys fingerprints (default 0)
blhide_force_build=0
EOF
    if [ "$MODULE_DEBUG" = "1" ]; then
        DEBUG_ZH="开启"
        DEBUG_EN="on"
    else
        DEBUG_ZH="关闭"
        DEBUG_EN="off"
    fi
    if [ "$FRESH_INSTALL" = "1" ]; then
        log_ok "首次安装，已创建默认配置（调试日志：$DEBUG_ZH） [Fresh install; default config created, debug log: $DEBUG_EN]"
    else
        log_ok "已创建用户配置（调试日志：$DEBUG_ZH） [User config created; debug log: $DEBUG_EN]"
    fi
else
    log_ok "沿用现有用户配置 [Existing user config kept]"
fi

log_step 4 "探测兼容后端 [Detecting compatible backends]"
# --- BEGIN: backend-detect ---
if [ -d /data/adb/tricky_store ]; then
    log_ok "Tricky Store / TEESimulator-RS：已检测到数据目录 [Data directory detected]"
else
    log_skip "Tricky Store / TEESimulator-RS：未检测到数据目录，跳过 [Data directory not found; skipped]"
fi

if [ -f /data/adb/teesim/config.json ]; then
    log_ok "TEESimulator：已检测到配置文件 [Config file detected]"
else
    log_skip "TEESimulator：未检测到配置文件，跳过 [Config not found; skipped]"
fi

# 安装时固化 OMK 检测结果；运行时不重新发现模块。
# Freeze OMK detection at installation; do not rediscover at runtime.
OMK_ENABLED=0
OMK_MODULE=""
for candidate in /data/adb/modules_update/oh_my_keymint /data/adb/modules/oh_my_keymint; do
    if [ -d "$candidate" ]; then
        OMK_MODULE="$candidate"
        break
    fi
done
if [ -z "$OMK_MODULE" ]; then
    log_skip "Oh My Keymint (OMK)：未安装，跳过作用域适配 [Not installed; skipped]"
elif [ -e "$OMK_MODULE/remove" ]; then
    log_skip "Oh My Keymint (OMK)：模块待卸载，跳过作用域适配 [Marked for removal; skipped]"
elif [ -e "$OMK_MODULE/disable" ]; then
    log_skip "Oh My Keymint (OMK)：模块已禁用，跳过作用域适配 [Module disabled; skipped]"
elif [ -f "$OMK_MODULE/module.prop" ] && grep -q '^id=oh_my_keymint$' "$OMK_MODULE/module.prop"; then
    OMK_ENABLED=1
    log_ok "Oh My Keymint (OMK)：已启用作用域适配，不接管 Keybox [Scope enabled; keybox untouched]"
else
    log_skip "Oh My Keymint (OMK)：模块标识不匹配，跳过作用域适配 [Module ID mismatch; skipped]"
fi

# 生成 sys.conf（系统配置，自动生成；不写入已废弃死键）
# Generate sys.conf (system config, auto-generated; deprecated keys omitted)
cat > "$TEEFORGE_DIR/sys.conf" << EOF
# TeeForge-CD System Configuration (auto-generated, don't edit)
# 系统配置（自动生成，勿手动修改）

target_txt=/data/adb/tricky_store/target.txt
teesim_config=/data/adb/teesim/config.json
keybox_dir=/data/adb/teeforge/keybox/
log_dir=/data/adb/teeforge/logs/
omk_enabled=$OMK_ENABLED
omk_injector_config=/data/misc/keystore/omk/injector.toml
root_method=$ROOT_METHOD
root_version=$ROOT_VERSION
EOF
# --- END: backend-detect ---

log_step 5 "完成权限设置 [Finalizing permissions]"
set_perm_recursive "$MODPATH" 0 0 0755 0644
set_perm_recursive "$MODPATH/runtime" 0 0 0755 0755
log_ok "模块权限已应用 [Module permissions applied]"

ui_print ""
log_banner "[OK]   安装完成，重启生效 [Installed; reboot to activate]"
