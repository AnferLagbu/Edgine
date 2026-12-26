#!/bin/bash
# ============================================================================
# Edgine GFX-2/3 DRM/KMS legacy 端到端测试 (QEMU aarch64 simpledrm 回归)
#
# QEMU virt 无默认显示设备; 测试用 `scripts/patch_drm_dtb.py` 给 virt DTB 注入
# `/chosen/simple-framebuffer` 并把顶部 8 MiB RAM 从 `/memory` 切给显存
# (`0x5f800000`, x8r8g8b8 = Argb8888, 1024x768). 验证:
#   - `/dev/dri/card0` 全量 legacy ioctl 链路与所有权/事件/回收 (同 x86 探针);
#   - 双缓冲 SETCRTC / PAGE_FLIP 后 QEMU monitor `pmemsave` 读显存首像素,
#     断言红/绿色块切换 (aarch64 无 QEMU 显示表面, 故不用 screendump).
#
# 用法: ./scripts/qemu_drm_a64_test.sh
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

KERNEL="other/build/aarch64/kernel-aarch64.img"
CPIO="other/build/aarch64/user/initramfs.cpio"
FLAG="other/build/aarch64/user/gfx-drm.flag"
LOG="other/build/log/qemu_drm_aarch64.log"
DTB_BASE="/tmp/edgine_drm_a64_base_${$}.dtb"
DTB="/tmp/edgine_drm_a64_${$}.dtb"
MON="/tmp/edgine_drm_a64_${$}.mon"
QEMU_PID=""
CPIO_DIRTY=0
FB_ADDR="0x5f800000"
PIX_A="/tmp/edgine_drm_a64_a_${$}.bin"
PIX_B="/tmp/edgine_drm_a64_b_${$}.bin"

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ]; then
        rm -f "$FLAG"
        python3 scripts/make_initramfs_cpio.py --arch aarch64 \
            --src other/build/aarch64/user --out "$CPIO" --selftest-payload >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    restore_cpio
    rm -f "$DTB_BASE" "$DTB" "$MON" "$PIX_A" "$PIX_B"
}
trap cleanup EXIT INT TERM

echo "-> 构建含 DRM 探针的 aarch64 测试产物"
if ! make ARCH=aarch64 all user >/tmp/edgine_drm_a64_build.log 2>&1; then
    echo "构建失败; 见 /tmp/edgine_drm_a64_build.log" >&2
    tail -30 /tmp/edgine_drm_a64_build.log >&2
    exit 1
fi
mkdir -p other/build/aarch64/user
: > "$FLAG"
CPIO_DIRTY=1
if ! python3 scripts/make_initramfs_cpio.py --arch aarch64 --selftest-payload \
    --src other/build/aarch64/user --out "$CPIO" >/tmp/edgine_drm_a64_cpio.log 2>&1; then
    echo "重打 cpio 失败; 见 /tmp/edgine_drm_a64_cpio.log" >&2
    exit 1
fi

[ -f "$KERNEL" ] || { echo "缺少 $KERNEL" >&2; exit 1; }
command -v qemu-system-aarch64 >/dev/null || { echo "缺少 qemu-system-aarch64" >&2; exit 1; }
command -v python3 >/dev/null || { echo "缺少 python3" >&2; exit 1; }

rm -f "$DTB_BASE" "$DTB" "$MON" "$PIX_A" "$PIX_B" "$LOG"
rm -f "$DTB_BASE"
qemu-system-aarch64 \
    -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
    -machine "dumpdtb=${DTB_BASE}" \
    >/dev/null 2>&1 || true
[ -s "$DTB_BASE" ] || { echo "生成 virt 基线 DTB 失败" >&2; exit 1; }
python3 scripts/patch_drm_dtb.py --in "$DTB_BASE" --out "$DTB" \
    --width 1024 --height 768 --fb-size 0x800000 >/tmp/edgine_drm_a64_dtb.log 2>&1 || {
    cat /tmp/edgine_drm_a64_dtb.log >&2
    exit 1
}

mkdir -p "$(dirname "$LOG")"

wait_marker() {
    local marker="$1"
    local timeout_s="$2"
    for _ in $(seq 1 $((timeout_s * 10))); do
        if grep -q "\[DRM\] FAIL" "$LOG" 2>/dev/null; then
            echo "探针报告失败:" >&2
            grep -a "\[DRM\]" "$LOG" >&2 || true
            return 1
        fi
        if grep -q "$marker" "$LOG" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_drm_a64_qemu.out" >&2
            return 1
        fi
        sleep 0.1
    done
    echo "等待 '$marker' 超时 (${timeout_s}s)" >&2
    grep -a "\[DRM\]\|\[DISPLAY\]" "$LOG" >&2 || true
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

check_raw_pixel() {
    local bin="$1"
    local want="$2"
    python3 - "$bin" "$want" <<'PY'
import sys

path, want = sys.argv[1], sys.argv[2]
with open(path, "rb") as f:
    data = f.read()
if len(data) < 4:
    raise SystemExit(f"pmemsave 文件过短: {len(data)}")
got = ",".join(str(b) for b in data[:4])
if got != want:
    raise SystemExit(f"显存首像素不符: 期望 {want}, 实际 {got}")
print(f"✓ pmemsave 首像素 = {got}")
PY
}

echo "-> 启动 QEMU aarch64 (simpledrm + DTB simple-framebuffer)"
stdbuf -o0 qemu-system-aarch64 \
    -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
    -dtb "$DTB" \
    -kernel "$KERNEL" -initrd "$CPIO" \
    -append "rdinit=/opt/edgine-test/bin/init-test" \
    -serial stdio -display none -no-reboot \
    -monitor "unix:${MON},server,nowait" \
    > "$LOG" 2>/tmp/edgine_drm_a64_qemu.out &
QEMU_PID=$!

wait_marker "\[DRM\] frame-a-ready" 90 || exit 1
send_hmp "pmemsave ${FB_ADDR} 16 \"${PIX_A}\""
check_raw_pixel "$PIX_A" "0,0,255,255"
wait_marker "\[DRM\] frame-b-ready" 15 || exit 1
send_hmp "pmemsave ${FB_ADDR} 16 \"${PIX_B}\""
check_raw_pixel "$PIX_B" "0,255,0,255"
wait_marker "\[DRM\] PASS" 20 || exit 1
if grep -q "\[DRM\] FAIL" "$LOG"; then
    echo "存在失败判据:" >&2
    grep -a "\[DRM\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ aarch64 simpledrm DRM 通过: ioctl/master/dumb/mmap/setcrtc/flip/event/pmemsave/cleanup"
