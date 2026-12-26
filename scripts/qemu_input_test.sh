#!/bin/bash
# ============================================================================
# Edgine GFX-1 evdev 输入端到端测试 (QEMU x86_64)
#
# 验证 `/dev/input/event0`(PS/2 键盘) 与 `/dev/input/event1`(PS/2 鼠标):
#   - EVIOCGVERSION / EVIOCGID / EVIOCGNAME / EVIOCGBIT 正例, 未知 ioctl -ENOTTY,
#     小缓冲 read -EINVAL, 不存在节点 -ENOENT;
#   - 键盘阻塞 read 由 IRQ1 → evdev 队列 → wake_token 唤醒, 收全 KEY_A 按下/释放;
#   - Ctrl+Alt+F2 热键被键盘驱动消费 (VT 切到 2, 事件流无 KEY_F2);
#   - 鼠标移动 REL_X/REL_Y, 左键按下/释放与 SYN_REPORT.
#
# 依赖: qemu-system-x86_64、python3、grub2-mkrescue、make.
# 用法: ./scripts/qemu_input_test.sh
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

ISO="other/build/x86_64/edgine.iso"
TEST_ISO="other/build/x86_64/edgine-input-test.iso"
LOG="other/build/log/qemu_input_x86_64.log"
MON="/tmp/edgine_input_${$}.mon"
QEMU_PID=""
CPIO="other/build/x86_64/user/initramfs.cpio"
FLAG="other/build/x86_64/user/input-evdev.flag"
CPIO_DIRTY=0

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ]; then
        rm -f "$FLAG"
        local st_flag=""
        [ "${SELFTEST_PAYLOAD:-0}" = 1 ] && st_flag="--selftest-payload"
        python3 scripts/make_initramfs_cpio.py --arch x86_64 \
            --src other/build/x86_64/user --out "$CPIO" $st_flag >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    restore_cpio
    rm -f "$MON" "$TEST_ISO"
}
trap cleanup EXIT INT TERM

echo "-> 构建含 evdev 探针的测试 ISO"
if ! make ARCH=x86_64 all user >/tmp/edgine_input_build.log 2>&1; then
    echo "构建失败; 见 /tmp/edgine_input_build.log" >&2
    tail -30 /tmp/edgine_input_build.log >&2
    exit 1
fi
mkdir -p other/build/x86_64/user
: > "$FLAG"
CPIO_DIRTY=1
if ! python3 scripts/make_initramfs_cpio.py --arch x86_64 --selftest-payload \
    --src other/build/x86_64/user --out "$CPIO" >/tmp/edgine_input_cpio.log 2>&1; then
    echo "重打 cpio 失败; 见 /tmp/edgine_input_cpio.log" >&2
    exit 1
fi
if ! boot_module_iso_x86 "$TEST_ISO"; then
    echo "测试 ISO 组包失败" >&2
    exit 1
fi
ISO="$TEST_ISO"
restore_cpio

[ -f "$ISO" ] || { echo "缺少 $ISO" >&2; exit 1; }
command -v qemu-system-x86_64 >/dev/null || { echo "缺少 qemu-system-x86_64" >&2; exit 1; }
command -v python3 >/dev/null || { echo "缺少 python3" >&2; exit 1; }

mkdir -p "$(dirname "$LOG")"
rm -f "$LOG" "$MON"

wait_marker() {
    local marker="$1"
    local timeout_s="$2"
    for _ in $(seq 1 $((timeout_s * 10))); do
        if grep -q "\[EVDEV\] FAIL" "$LOG" 2>/dev/null; then
            echo "探针报告失败:" >&2
            grep -a "\[EVDEV\]" "$LOG" >&2 || true
            return 1
        fi
        if grep -q "$marker" "$LOG" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_input_qemu.out" >&2
            return 1
        fi
        sleep 0.1
    done
    echo "等待 '$marker' 超时 (${timeout_s}s)" >&2
    grep -a "\[EVDEV\]" "$LOG" >&2 || true
    return 1
}

send_hmp() {
    python3 - "$MON" "$1" <<'PY'
import socket
import sys
import time

path, cmd = sys.argv[1], sys.argv[2]
for _ in range(200):
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(path)
        break
    except OSError:
        time.sleep(0.05)
else:
    raise SystemExit("连接 QEMU monitor 超时")
s.sendall((cmd + "\n").encode())
time.sleep(0.2)
s.close()
PY
}

echo "-> 启动 QEMU (evdev 输入全链路)"
stdbuf -o0 qemu-system-x86_64 \
    -serial stdio \
    -display none \
    -no-reboot \
    -m 512 -smp 2 \
    -cdrom "$ISO" \
    -monitor "unix:${MON},server,nowait" \
    > "$LOG" 2>/tmp/edgine_input_qemu.out &
QEMU_PID=$!

# 1) 键盘阻塞读
wait_marker "\[EVDEV\] kbd-ready" 60 || exit 1
send_hmp "sendkey a"
wait_marker "\[EVDEV\] hotkey-ready" 15 || exit 1

# 2) VT 热键消费 (同时验证 VT 真的切换, 证明热键链路生效)
send_hmp "sendkey ctrl-alt-f2"
wait_marker "\[EVDEV\] mouse-move-ready" 15 || exit 1

# 3) 鼠标移动
send_hmp "mouse_move 12 -7"
wait_marker "\[EVDEV\] mouse-move-ok" 15 || exit 1

# 4) 鼠标左键按下/释放
wait_marker "\[EVDEV\] mouse-btn-ready" 5 || exit 1
send_hmp "mouse_button 1"
wait_marker "\[EVDEV\] mouse-btn-ok" 15 || exit 1
wait_marker "\[EVDEV\] mouse-btnup-ready" 5 || exit 1
send_hmp "mouse_button 0"
wait_marker "\[EVDEV\] mouse-btnup-ok" 15 || exit 1

wait_marker "\[EVDEV\] PASS" 15 || exit 1
if grep -q "\[EVDEV\] FAIL" "$LOG"; then
    echo "存在失败判据:" >&2
    grep -a "\[EVDEV\]" "$LOG" >&2 || true
    exit 1
fi
if ! grep -q "\[VT\] switch: active=2" "$LOG"; then
    echo "Ctrl+Alt+F2 热键未触发 VT2 切换:" >&2
    grep -a "\[VT\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ evdev 通过: ioctl/read/poll/热键消费 + PS/2 键盘/鼠标全链路"