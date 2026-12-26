#!/bin/bash
# ============================================================================
# Edgine GFX-2 DRM/KMS legacy 端到端测试 (QEMU x86_64 simpledrm)
#
# 验证 `/dev/dri/card0`:
#   - VERSION / GET_CAP / GETRESOURCES / GETENCODER / GETCONNECTOR / GETCRTC;
#   - SET_MASTER 所有权冲突 (EACCES) 与非 master 缓冲构造;
#   - CREATE_DUMB / MAP_DUMB / mmap(MAP_SHARED) / ADDFB(2) / SETCRTC;
#   - 双缓冲 PAGE_FLIP 完成事件 (poll + read) 与页翻转前后色块像素断言
#     (QEMU monitor screendump 解析 PPM);
#   - WAIT_VBLANK 不支持 / 未知 ioctl ENOTTY / 非法参数负控制;
#   - RMFB、DROP_MASTER、close fd / 进程退出自动回收与重开 master 校验.
#
# 用法: ./scripts/qemu_drm_test.sh
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

ISO="other/build/x86_64/edgine.iso"
TEST_ISO="other/build/x86_64/edgine-drm-test.iso"
LOG="other/build/log/qemu_drm_x86_64.log"
MON="/tmp/edgine_drm_${$}.mon"
QEMU_PID=""
CPIO="other/build/x86_64/user/initramfs.cpio"
FLAG="other/build/x86_64/user/gfx-drm.flag"
CPIO_DIRTY=0
SHOT_A="/tmp/edgine_drm_a_${$}.ppm"
SHOT_B="/tmp/edgine_drm_b_${$}.ppm"

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ]; then
        rm -f "$FLAG"
        python3 scripts/make_initramfs_cpio.py --arch x86_64 \
            --src other/build/x86_64/user --out "$CPIO" --selftest-payload >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    restore_cpio
    rm -f "$MON" "$TEST_ISO" "$SHOT_A" "$SHOT_B"
}
trap cleanup EXIT INT TERM

echo "-> 构建含 DRM 探针的 x86_64 测试 ISO"
if ! make ARCH=x86_64 all user >/tmp/edgine_drm_build.log 2>&1; then
    echo "构建失败; 见 /tmp/edgine_drm_build.log" >&2
    tail -30 /tmp/edgine_drm_build.log >&2
    exit 1
fi
mkdir -p other/build/x86_64/user
: > "$FLAG"
CPIO_DIRTY=1
if ! python3 scripts/make_initramfs_cpio.py --arch x86_64 --selftest-payload \
    --src other/build/x86_64/user --out "$CPIO" >/tmp/edgine_drm_cpio.log 2>&1; then
    echo "重打 cpio 失败; 见 /tmp/edgine_drm_cpio.log" >&2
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
rm -f "$LOG" "$MON" "$SHOT_A" "$SHOT_B"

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
            echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_drm_qemu.out" >&2
            return 1
        fi
        sleep 0.1
    done
    echo "等待 '$marker' 超时 (${timeout_s}s)" >&2
    grep -a "\[DRM\]" "$LOG" >&2 || true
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

check_ppm_pixel() {
    local ppm="$1"
    local want="$2"
    python3 - "$ppm" "$want" <<'PY'
import sys

path, want = sys.argv[1], sys.argv[2]
with open(path, "rb") as f:
    data = f.read()
pos = 0
tokens = []
while len(tokens) < 4:
    while pos < len(data) and chr(data[pos]).isspace():
        pos += 1
    if data[pos:pos + 1] == b"#":
        while pos < len(data) and data[pos] != 10:
            pos += 1
        continue
    start = pos
    while pos < len(data) and not chr(data[pos]).isspace():
        pos += 1
    tokens.append(data[start:pos])
if tokens[0] != b"P6":
    raise SystemExit(f"不是 P6 PPM: {tokens[0]!r}")
w, h = int(tokens[1]), int(tokens[2])
pos += 1  # 单一空白分隔符后是 binary raster
pix = data[pos:pos + 3]
if len(pix) != 3:
    raise SystemExit(f"PPM raster 过短 ({w}x{h})")
got = f"{pix[0]},{pix[1]},{pix[2]}"
if got != want:
    raise SystemExit(f"像素不符: 期望 {want}, 实际 {got} ({w}x{h})")
print(f"✓ screendump {w}x{h} 首像素 = {got}")
PY
}

echo "-> 启动 QEMU (DRM/KMS simpledrm 全链路)"
stdbuf -o0 qemu-system-x86_64 \
    -M q35 -vga std \
    -serial stdio \
    -display none \
    -no-reboot \
    -m 512 -smp 2 \
    -cdrom "$ISO" \
    -monitor "unix:${MON},server,nowait" \
    > "$LOG" 2>/tmp/edgine_drm_qemu.out &
QEMU_PID=$!

wait_marker "\[DRM\] frame-a-ready" 90 || exit 1
send_hmp "screendump ${SHOT_A}"
check_ppm_pixel "$SHOT_A" "255,0,0"
wait_marker "\[DRM\] frame-b-ready" 15 || exit 1
send_hmp "screendump ${SHOT_B}"
check_ppm_pixel "$SHOT_B" "0,255,0"
wait_marker "\[DRM\] PASS" 20 || exit 1
if grep -q "\[DRM\] FAIL" "$LOG"; then
    echo "存在失败判据:" >&2
    grep -a "\[DRM\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ x86_64 simpledrm DRM 通过: ioctl/master/dumb/mmap/setcrtc/flip/event/screendump/cleanup"
