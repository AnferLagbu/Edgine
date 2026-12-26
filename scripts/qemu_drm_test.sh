#!/bin/bash
# ============================================================================
# Edgine GFX-3 DRM/KMS 端到端测试 (QEMU x86_64 Bochs/DISPI 最小 KMS)
#
# 验证 `/dev/dri/card0`:
#   - VERSION / GET_CAP / GETRESOURCES / GETENCODER / GETCONNECTOR / GETCRTC;
#   - 三模式枚举 (800x600/1024x768/1280x720 32bpp) 与首选模式标记;
#   - SET_MASTER 所有权冲突 (EACCES) 与非 master 缓冲构造;
#   - CREATE_DUMB / MAP_DUMB / mmap(MAP_SHARED) / ADDFB(2) / SETCRTC;
#   - VRAM dumb buffer + 双缓冲 PAGE_FLIP 完成事件 (poll + read);
#   - Bochs DISPI 模式切换 + Y_OFFSET 硬件翻页, QEMU monitor screendump
#     逐阶段断言分辨率与红/绿/蓝/黄纯色像素;
#   - WAIT_VBLANK (相对/绝对递增、EVENT 事件) 与非法参数负控制;
#   - 不支持模式 / 超出 VRAM / 非 master flip / 已销毁 FB / 非法 ADDFB2;
#   - RMFB、DROP_MASTER、close fd / 进程退出自动回收与重开 master 校验,
#     退出后控制台恢复 800x600 文本模式.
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
SHOT_M2A="/tmp/edgine_drm_m2a_${$}.ppm"
SHOT_M2B="/tmp/edgine_drm_m2b_${$}.ppm"
SHOT_C="/tmp/edgine_drm_c_${$}.ppm"
SHOT_RESTORE="/tmp/edgine_drm_restore_${$}.ppm"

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
    rm -f "$MON" "$TEST_ISO" "$SHOT_A" "$SHOT_B" "$SHOT_M2A" "$SHOT_M2B" "$SHOT_C" "$SHOT_RESTORE"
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
rm -f "$LOG" "$MON" "$SHOT_A" "$SHOT_B" "$SHOT_M2A" "$SHOT_M2B" "$SHOT_C" "$SHOT_RESTORE"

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
    local want_size="${3:-}"
    python3 - "$ppm" "$want" "$want_size" <<'PYEOF_INNER'
import sys

path, want, want_size = sys.argv[1], sys.argv[2], sys.argv[3]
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
if want_size and f"{w}x{h}" != want_size:
    raise SystemExit(f"分辨率不符: 期望 {want_size}, 实际 {w}x{h}")
print(f"✓ screendump {w}x{h} 首像素 = {got}")
PYEOF_INNER
}

check_ppm_restored() {
    local ppm="$1"
    local want_size="$2"
    local forbidden="$3"
    python3 - "$ppm" "$want_size" "$forbidden" <<'PYEOF_INNER'
import sys

path, want_size, forbidden = sys.argv[1], sys.argv[2], sys.argv[3]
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
pos += 1
pix = data[pos:pos + 3]
got = f"{pix[0]},{pix[1]},{pix[2]}"
if f"{w}x{h}" != want_size:
    raise SystemExit(f"控制台分辨率未恢复: 期望 {want_size}, 实际 {w}x{h}")
if got == forbidden:
    raise SystemExit(f"控制台仍停留在 GUI 纯色帧 {got}")
print(f"✓ 退出后控制台恢复 {w}x{h} (首像素 {got})")
PYEOF_INNER
}

echo "-> 启动 QEMU (DRM/KMS Bochs/DISPI 全链路)"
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
check_ppm_pixel "$SHOT_A" "255,0,0" "800x600"
wait_marker "\[DRM\] frame-b-ready" 15 || exit 1
send_hmp "screendump ${SHOT_B}"
check_ppm_pixel "$SHOT_B" "0,255,0" "800x600"
wait_marker "\[DRM\] KMS modes=3 preferred=800x600" 15 || exit 1
wait_marker "\[DRM\] kms-mode2-a-ready" 15 || exit 1
send_hmp "screendump ${SHOT_M2A}"
check_ppm_pixel "$SHOT_M2A" "0,0,255" "1024x768"
wait_marker "\[DRM\] kms-mode2-b-ready" 15 || exit 1
send_hmp "screendump ${SHOT_M2B}"
check_ppm_pixel "$SHOT_M2B" "255,255,0" "1024x768"
wait_marker "\[DRM\] kms-back-ready" 15 || exit 1
send_hmp "screendump ${SHOT_C}"
check_ppm_pixel "$SHOT_C" "0,255,0" "800x600"
wait_marker "\[DRM\] PASS" 25 || exit 1
send_hmp "screendump ${SHOT_RESTORE}"
check_ppm_restored "$SHOT_RESTORE" "800x600" "0,255,0"
if grep -q "\[DRM\] FAIL" "$LOG"; then
    echo "存在失败判据:" >&2
    grep -a "\[DRM\]" "$LOG" >&2 || true
    exit 1
fi

echo "✓ x86_64 Bochs KMS 通过: modes/vblank/modeset/flip/event/vram/screendump/console-restore"
