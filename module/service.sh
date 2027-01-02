#!/system/bin/sh
# 必须保持 LF 换行，供 Android sh 直接执行 Must remain LF-only
# TeeForge-CD Service Script
# 开机服务脚本 [Boot service script]
# Runs at boot via Magisk/KernelSU/APatch service.d

MODDIR=${0%/*}
CONFIG="/data/adb/teeforge/config.conf"
LOG_DIR="/data/adb/teeforge/logs"
TF="$MODDIR/runtime/teeforge"
HIDE="$MODDIR/runtime/teeforge-hide"

# 等待系统启动完成 Wait for system to boot
while [ "$(getprop sys.boot_completed)" != "1" ]; do
    sleep 1
done

mkdir -p "$LOG_DIR" 2>/dev/null

# 弱隐二次加固优先在 boot_completed=1 后第一时间执行，缩短厂商脚本写回属性后的暴露窗口。
# Run late weak-hiding pass immediately after boot_completed=1 before other tasks to minimize exposure.
if [ ! -x "$HIDE" ]; then
    echo "[$(date +%H:%M:%S 2>/dev/null)] [ERROR] $HIDE 不可执行 [not executable]" >>"$LOG_DIR/blhide.log" 2>/dev/null
else
    "$HIDE" --config "$CONFIG" --stage late >>"$LOG_DIR/blhide.log" 2>&1
fi

# 更新模块描述与目标应用配置；开机日志覆写到 boot.log，避免无限膨胀且便于排查开机异常。
# Update module description and target scope; overwrite boot.log each boot for bounded diagnostics.
"$TF" --config "$CONFIG" --update-desc >"$LOG_DIR/boot.log" 2>&1
"$TF" --config "$CONFIG" --generate >>"$LOG_DIR/boot.log" 2>&1
