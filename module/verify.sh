#!/system/bin/sh
# 必须保持 LF 换行，供 Android sh 直接执行 Must remain LF-only
# TeeForge-CD Integrity Verification
# 文件完整性校验 [File integrity verification]
# Called by customize.sh before installation starts
#
# Exit codes:
#   0 — 校验通过 All files verified
#   1 — 校验失败 Integrity check failed
#   2 — 校验文件缺失 Checksum file missing

# 单独执行时补齐与 customize.sh 一致的纯 ASCII 分级输出原语。
# Provide the same ASCII log helpers when executed standalone.
command -v log_ok >/dev/null 2>&1 || log_ok()     { ui_print "  [OK]   $1"; }
command -v log_fail >/dev/null 2>&1 || log_fail() { ui_print "  [FAIL] $1"; }

# 被 customize.sh source 时 $MODPATH 可用（$0 指向 update-binary），单独执行时回退 $0 目录
# MODPATH is set when sourced by customize.sh ($0 points to update-binary); fallback to $0 dir otherwise
MODDIR="${MODPATH:-${0%/*}}"
CHECKSUMS="$MODDIR/.sha256"

# 检查校验文件是否存在 Check if checksum file exists
if [ ! -f "$CHECKSUMS" ]; then
    log_fail "校验文件缺失，模块包可能被重新打包 [.sha256 missing; package may be repackaged]"
    return 2 2>/dev/null || exit 2
fi

FAIL_COUNT=0
TOTAL=0

# 记录调用者的 set -e 状态，source 结束后恢复，避免泄漏到安装脚本
# Remember caller's set -e state; restore before returning so it doesn't leak into the installer
SET_E_ACTIVE=0
case $- in *e*) SET_E_ACTIVE=1 ;; esac

# 临时关闭 set -e，校验失败不应中断脚本
# Disable set -e, verification failure shouldn't exit the script
set +e

while IFS='  ' read -r expected_hash filepath; do
    # 跳过空行 Skip empty lines
    [ -z "$filepath" ] && continue

    TOTAL=$((TOTAL + 1))

    # 拒绝绝对路径与父目录穿越条目，防止畸形清单越界读取。
    # Reject absolute paths and parent traversal segments in the checksum manifest.
    case "$filepath" in
        /*|../*|*/../*|*/..|..)
            log_fail "非法路径条目 [Invalid path entry]: $filepath"
            FAIL_COUNT=$((FAIL_COUNT + 1))
            continue
            ;;
    esac

    # 检查文件是否存在 Check file existence
    if [ ! -f "$MODDIR/$filepath" ]; then
        log_fail "文件缺失 [Missing]: $filepath"
        FAIL_COUNT=$((FAIL_COUNT + 1))
        continue
    fi

    # 计算 SHA256 并比对 Compute SHA256 and compare
    actual_hash=$(sha256sum "$MODDIR/$filepath" | cut -d' ' -f1)
    if [ "$actual_hash" != "$expected_hash" ]; then
        log_fail "文件被篡改 [Altered]: $filepath"
        FAIL_COUNT=$((FAIL_COUNT + 1))
    fi
done < "$CHECKSUMS"

# 恢复调用者的 set -e 状态（不强制打开，避免污染安装脚本环境）
# Restore caller's set -e state (don't force it on, avoid polluting the installer)
if [ "$SET_E_ACTIVE" = "1" ]; then
    set -e
fi

# 结果汇总 Summary（中止提示交由 customize.sh 统一收口，不重复刷屏）
if [ "$TOTAL" -eq 0 ]; then
    log_fail "校验清单为空 [.sha256 is empty]"
    return 1 2>/dev/null || exit 1
elif [ "$FAIL_COUNT" -eq 0 ]; then
    log_ok "全部 $TOTAL 个文件校验通过 [All $TOTAL files verified]"
    return 0 2>/dev/null || exit 0
else
    log_fail "校验失败：$FAIL_COUNT/$TOTAL 个文件异常，请重新下载模块 [$FAIL_COUNT/$TOTAL files altered; re-download required]"
    return 1 2>/dev/null || exit 1
fi
