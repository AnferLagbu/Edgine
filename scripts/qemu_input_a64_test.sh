#!/bin/bash
# ============================================================================
# Edgine GFX-1 evdev aarch64 端到端测试 (QEMU virt + virtio-keyboard-device)
#
# 验证:
#   - virtio-input (设备 ID 18) 探测、特性协商、eventq 预填与 GIC SPI 中断;
#   - /dev/input/event0 的 ioctl 子集 / -ENOTTY / -EINVAL / -ENOENT;
#   - 用户态阻塞 read 经 SPI → evdev 队列 → wake_token 唤醒, 收全 QEMU
#     `sendkey a` 产生的 KEY_A 按下/释放与两次 SYN_REPORT.
#
# 用法: ./scripts/qemu_input_a64_test.sh
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

KERNEL="other/build/aarch64/kernel-aarch64.img"
CPIO="other/build/aarch64/user/initramfs.cpio"
FLAG="other/build/aarch64/user/input-evdev.flag"
LOG="other/build/log/qemu_input_aarch64.log"
MON="/tmp/edgine_input_a64_${$}.mon"
QEMU_PID=""
CPIO_DIRTY=0

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ]; then
        rm -f "$FLAG"
        local st_flag=""
        [ "${SELFTEST_PAYLOAD:-0}" = 1 ] && st_flag="--selftest-payload"
        python3 scripts/make_initramfs_cpio.py --arch aarch64 \
            --src other/build/aarch64/user --out "$CPIO" $st_flag >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    restore_cpio
    rm -f "$MON"
}
trap cleanup EXIT INT TERM

echo "-> 构建含 evdev 探针的 aarch64 测试产物"
if ! make ARCH=aarch64 all user >/tmp/edgine_input_a64_build.log 2>&1; then
    echo "构建失败; 见 /tmp/edgine_input_a64_build.log" >&2
    tail -30 /tmp/edgine_input_a64_build.log >&2
    exit 1
fi
mkdir -p other/build/aarch64/user
: > "$FLAG"
CPIO_DIRTY=1
if ! python3 scripts/make_initramfs_cpio.py --arch aarch64 --selftest-payload \
    --src other/build/aarch64/user --out "$CPIO" >/tmp/edgine_input_a64_cpio.log 2>&1; then
    echo "重打 cpio 失败; 见 /tmp/edgine_input_a64_cpio.log" >&2
    exit 1
fi

[ -f "$KERNEL" ] || { echo "缺少 $KERNEL" >&2; exit 1; }
command -v qemu-system-aarch64 >/dev/null || { echo "缺少 qemu-system-aarch64" >&2; exit 1; }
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
            echo "QEMU 提前退出; 见 $LOG" >&2
            return 1
        fi
        sleep 0.1
    done
    echo "等待 '$marker' 超时 (${timeout_s}s)" >&2
    grep -a "\[EVDEV\]\|virtio-input" "$LOG" >&2 || true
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

echo "-> 启动 QEMU aarch64 (virtio-input 键盘)"
stdbuf -o0 qemu-system-aarch64 \
    -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
    -kernel "$KERNEL" -initrd "$CPIO" \
    -append "rdinit=/opt/edgine-test/bin/init-test" \
    -device virtio-keyboard-device \
    -serial stdio -display none -no-reboot \
    -monitor "unix:${MON},server,nowait" \
    > "$LOG" 2>/tmp/edgine_input_a64_qemu.out &
QEMU_PID=$!

wait_marker "\[EVDEV\] kbd-ready" 90 || exit 1
send_hmp "sendkey a"
wait_marker "\[EVDEV\] PASS" 20 || exit 1
if grep -q "\[EVDEV\] FAIL" "$LOG"; then
    echo "存在失败判据:" >&2
    grep -a "\[EVDEV\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ aarch64 virtio-input 通过: ioctl/read/poll + KEY_A 完整事件链"