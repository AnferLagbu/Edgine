#!/bin/bash
# ============================================================================
# Edgine VT 键盘切换真跑测试 (QEMU x86_64)
#
# 验证: Ctrl+Alt+F2 从 VT 1 切到按需创建的 VT 2, Ctrl+Alt+F1 切回 VT 1;
#       Alt+Right 再进入 VT 2/3, Alt+Left 回到 VT 2/1.
# 判据: 串口出现 `[VT] switch: active=2`、`active=3` 与 `active=1`.
#
# 依赖: qemu-system-x86_64、python3、other/build/x86_64/edgine.iso.
# 用法: ./scripts/qemu_vt_test.sh
# ============================================================================

set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

ISO="other/build/x86_64/edgine.iso"
LOG="other/build/log/qemu_vt_x86_64.log"
MON="/tmp/edgine_vt_${$}.mon"
QEMU_PID=""

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    rm -f "$MON"
}
trap cleanup EXIT INT TERM

if [ ! -f "$ISO" ]; then
    echo "缺少 $ISO; 先跑 make ARCH=x86_64 iso" >&2
    exit 1
fi
command -v qemu-system-x86_64 >/dev/null || { echo "缺少 qemu-system-x86_64" >&2; exit 1; }
command -v python3 >/dev/null || { echo "缺少 python3" >&2; exit 1; }

mkdir -p "$(dirname "$LOG")"
rm -f "$LOG" "$MON"

echo "-> 启动 QEMU (VT 键盘切换)"
qemu-system-x86_64 \
    -serial "file:${LOG}" \
    -display none \
    -no-reboot \
    -m 512 -smp 2 \
    -cdrom "$ISO" \
    -monitor "unix:${MON},server,nowait" \
    >/tmp/edgine_vt_qemu.out 2>&1 &
QEMU_PID=$!

# 等控制台接管完成再送键, 避免 IRQ1 尚未接线时按键丢失.
for _ in $(seq 1 300); do
    if grep -q "GfxConsole initialized" "$LOG" 2>/dev/null; then
        break
    fi
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_vt_qemu.out" >&2
        exit 1
    fi
    sleep 0.1
done
if ! grep -q "GfxConsole initialized" "$LOG" 2>/dev/null; then
    echo "等待 GfxConsole initialized 超时" >&2
    exit 1
fi

python3 - "$MON" <<'PY'
import socket
import sys
import time

path = sys.argv[1]
for _ in range(200):
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(path)
        break
    except OSError:
        time.sleep(0.05)
else:
    raise SystemExit("连接 QEMU monitor 超时")

def send(cmd: str) -> None:
    s.sendall((cmd + "\n").encode())
    time.sleep(1.2)

send("sendkey ctrl-alt-f2")
send("sendkey ctrl-alt-f1")
# Alt+Left/Right 循环: VT1 -> VT2 -> VT3 -> VT2 -> VT1, 覆盖 13..16 同一循环路径.
send("sendkey alt-right")
send("sendkey alt-right")
send("sendkey alt-left")
send("sendkey alt-left")
s.close()
PY

sleep 1
if ! grep -q "\[VT\] switch: active=2" "$LOG" \
    || ! grep -q "\[VT\] switch: active=3" "$LOG" \
    || ! grep -q "\[VT\] switch: active=1" "$LOG"; then
    echo "VT 切换判据失败:" >&2
    grep -a "\[VT\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ VT 键盘切换通过: Ctrl+Alt+F2/F1 + Alt+Right/Left 循环"
