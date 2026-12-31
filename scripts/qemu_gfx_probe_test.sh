#!/bin/bash
# ============================================================================
# Edgine GFX-5 图形 UAPI 探针端到端测试 (QEMU 双架构)
#
# 运行 `/opt/edgine-test/bin/gfx-probe`（仅 selftest 载荷），验证:
#   - userlib DRM/KMS 薄封装: VERSION/CAP/RESOURCES/MODE/MASTER/DUMB/ADDFB/
#     SETCRTC/PAGE_FLIP+vblank 事件/VBLANK/DROP;
#   - evdev 键鼠: KEY_K 与鼠标 REL_X/REL_Y 驱动光标更新并再次 PAGE_FLIP,
#     QEMU monitor 截图/显存断言绿色背景 + 白色光标移动;
#   - x86 VT: Ctrl+Alt+F2 切走控制台 → 截图非 GUI → Ctrl+Alt+F1 切回 →
#     KEY_R 触发重新 SET_MASTER/SETCRTC → VT-REACQUIRED → KEY_P 释放 master;
#   - owner kill: 子进程持有 master 并呈现青色帧 → SIGKILL 后自动释放,
#     新 fd 重新 SET_MASTER 成功且残留 FB 数恢复;
#   - panic 抢占 (x86 Bochs + KERNEL_FEATURES=gfx-panic-probe): GUI 持有显示权
#     时 EG_KGDB_ENTER 触发 panic, 控制台恢复 boot 模式并绘制顶部红色横幅.
#
# 显示腿: x86_64 Bochs/DISPI (normal + panic) + x86_64 cirrus simpledrm +
#         aarch64 DTB simple-framebuffer (virtio 键鼠).
#
# 用法: ./scripts/qemu_gfx_probe_test.sh [all|x86_64|aarch64|LEG]
#   LEG ∈ x86-bochs | x86-panic | x86-simpledrm | aarch64-simpledrm
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

SELECTOR="${1:-all}"
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

QEMU_PID=""
LOG=""
MON=""
CPIO=""
ARCH_ACTIVE=""
CPIO_DIRTY=0
ISO_DIRTY=""
DTB_BASE=""
DTB=""
SHOT_FILES=()
NEEDS_DEFAULT_KERNEL=0
RESTORED=0

restore_env() {
    if [ "$RESTORED" = 1 ]; then
        return
    fi
    RESTORED=1
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    QEMU_PID=""
    if [ "$CPIO_DIRTY" = 1 ] && [ -n "$ARCH_ACTIVE" ]; then
        rm -f "other/build/$ARCH_ACTIVE/user/gfx-uapi.flag" \
              "other/build/$ARCH_ACTIVE/user/gfx-panic.flag"
        python3 scripts/make_initramfs_cpio.py --arch "$ARCH_ACTIVE" \
            --src "other/build/$ARCH_ACTIVE/user" --out "other/build/$ARCH_ACTIVE/user/initramfs.cpio" \
            --selftest-payload >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
    if [ "$NEEDS_DEFAULT_KERNEL" = 1 ]; then
        # KERNEL_FEATURES 置空触发戳记失配，恢复默认内核构建
        make ARCH=x86_64 KERNEL_FEATURES= all >/dev/null 2>&1 || true
        NEEDS_DEFAULT_KERNEL=0
    fi
    if [ -n "$ISO_DIRTY" ]; then
        rm -f "$ISO_DIRTY"
        ISO_DIRTY=""
    fi
    if [ -n "$MON" ]; then rm -f "$MON"; fi
    if [ -n "$DTB_BASE" ]; then rm -f "$DTB_BASE"; fi
    if [ -n "$DTB" ]; then rm -f "$DTB"; fi
    if [ "${#SHOT_FILES[@]}" -gt 0 ]; then
        rm -f "${SHOT_FILES[@]}"
    fi
}
trap restore_env EXIT INT TERM

fail() {
    echo "FAIL: $*" >&2
    if [ -n "$LOG" ] && [ -f "$LOG" ]; then
        echo "--- 探针/内核日志尾部 ---" >&2
        grep -a "\[GFX\]\|\[GFX5\]\|\[VT\]\|PANIC\|\[DISPLAY\]" "$LOG" | tail -60 >&2 || tail -40 "$LOG" >&2 || true
    fi
    exit 1
}

build_artifacts() {
    local arch="$1"
    local features="$2"
    local build_log="/tmp/edgine_gfx_probe_build_${arch}_${features:-default}.log"
    echo "-> [$arch] 构建 (KERNEL_FEATURES=${features:-默认})"
    if [ -n "$features" ]; then
        if ! make ARCH="$arch" KERNEL_FEATURES="$features" all user >"$build_log" 2>&1; then
            tail -40 "$build_log" >&2 || true
            fail "[$arch] 构建失败 ($build_log)"
        fi
        if [ "$arch" = "x86_64" ]; then
            NEEDS_DEFAULT_KERNEL=1
            RESTORED=0
        fi
    else
        if ! make ARCH="$arch" all user >"$build_log" 2>&1; then
            tail -40 "$build_log" >&2 || true
            fail "[$arch] 构建失败 ($build_log)"
        fi
    fi
    command -v "qemu-system-$arch" >/dev/null || fail "缺少 qemu-system-$arch"
    command -v python3 >/dev/null || fail "缺少 python3"
}

prepare_cpio() {
    local arch="$1"
    local panic_flag="$2"
    local cpio_log="/tmp/edgine_gfx_probe_cpio_${arch}.log"
    mkdir -p "other/build/$arch/user"
    : > "other/build/$arch/user/gfx-uapi.flag"
    if [ "$panic_flag" = 1 ]; then
        : > "other/build/$arch/user/gfx-panic.flag"
    else
        rm -f "other/build/$arch/user/gfx-panic.flag"
    fi
    CPIO_DIRTY=1
    if ! python3 scripts/make_initramfs_cpio.py --arch "$arch" --selftest-payload \
        --src "other/build/$arch/user" --out "other/build/$arch/user/initramfs.cpio" >"$cpio_log" 2>&1; then
        cat "$cpio_log" >&2 || true
        fail "[$arch] 重打 selftest cpio 失败"
    fi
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
time.sleep(0.25)
s.close()
PY
}

wait_marker() {
    local marker="$1"
    local timeout_s="$2"
    local min_count="${3:-1}"
    local waited=0
    while [ "$waited" -lt $((timeout_s * 10)) ]; do
        if grep -aq "\[GFX\] FAIL\|\[GFX5\] FAIL" "$LOG" 2>/dev/null; then
            fail "探针报告失败，等待标记: $marker"
        fi
        if [ "$(grep -a "$marker" "$LOG" 2>/dev/null | wc -l)" -ge "$min_count" ]; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            fail "QEMU 提前退出，等待标记: $marker"
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    fail "等待 '$marker' 超时 (${timeout_s}s, count>=$min_count)"
}

marker_count() {
    local marker="$1"
    grep -a "$marker" "$LOG" 2>/dev/null | wc -l || true
}

take_shot() {
    local shot="$1"
    rm -f "$shot"
    send_hmp "screendump $shot"
    local waited=0
    while [ "$waited" -lt 50 ]; do
        if [ -s "$shot" ]; then
            return 0
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    fail "screendump 未生成: $shot"
}

parse_mode() {
    sed -n 's/.*\[GFX\] MODE \([0-9][0-9]*x[0-9][0-9]*\).*/\1/p' "$LOG" | tail -1
}

check_ppm_pixel() {
    local ppm="$1"
    local want="$2"
    local want_size="$3"
    python3 - "$ppm" "$want" "$want_size" <<'PY'
import sys
path, want, want_size = sys.argv[1], sys.argv[2], sys.argv[3]
data = open(path, "rb").read()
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
if len(pix) != 3:
    raise SystemExit("PPM raster 过短")
got = f"{pix[0]},{pix[1]},{pix[2]}"
# QEMU cirrus 的 screendump 会把 800x600 报成 800x599（少最后一行），
# 首行内容仍是帧缓冲第 0 行；允许高度少 1 行，宽度必须精确匹配.
mw, mh = map(int, want_size.split("x"))
if w != mw or not (mh - 1 <= h <= mh):
    raise SystemExit(f"分辨率不符: 期望 {want_size}, 实际 {w}x{h}")
if got != want:
    raise SystemExit(f"像素不符: 期望 {want}, 实际 {got} ({w}x{h})")
print(f"✓ screendump {w}x{h} 首像素 = {got}")
PY
}

check_ppm_not_pixel() {
    local ppm="$1"
    local want_size="$2"
    local forbidden="$3"
    python3 - "$ppm" "$want_size" "$forbidden" <<'PY'
import sys
path, want_size, forbidden = sys.argv[1], sys.argv[2], sys.argv[3]
data = open(path, "rb").read()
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
first = data[pos:pos + 3]
got = f"{first[0]},{first[1]},{first[2]}"
mw, mh = map(int, want_size.split("x"))
if w != mw or not (mh - 1 <= h <= mh):
    raise SystemExit(f"分辨率不符: 期望 {want_size}, 实际 {w}x{h}")
if got == forbidden:
    raise SystemExit(f"画面仍为被抢占 GUI 色 {got}")
print(f"✓ screendump {w}x{h} 已非 GUI 色 {got}")
PY
}

ppm_white_bbox() {
    local ppm="$1"
    local want_size="$2"
    python3 - "$ppm" "$want_size" <<'PY'
import sys
path, want_size = sys.argv[1], sys.argv[2]
data = open(path, "rb").read()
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
w, h = int(tokens[1]), int(tokens[2])
mw, mh = map(int, want_size.split("x"))
if w != mw or not (mh - 1 <= h <= mh):
    raise SystemExit(f"光标截图分辨率不符: {w}x{h} 期望 {want_size}")
pos += 1
raster = data[pos:pos + w * h * 3]
min_x = min_y = 10**9
max_x = max_y = -1
count = 0
for y in range(h):
    row = y * w * 3
    for x in range(w):
        i = row + x * 3
        r, g, b = raster[i], raster[i + 1], raster[i + 2]
        if r >= 250 and g >= 250 and b >= 250:
            count += 1
            if x < min_x:
                min_x = x
            if x > max_x:
                max_x = x
            if y < min_y:
                min_y = y
            if y > max_y:
                max_y = y
if count < 16:
    raise SystemExit(f"未发现白色光标像素 (count={count})")
print(f"{min_x},{min_y},{max_x},{max_y}")
PY
}

check_raw_pixel() {
    local bin="$1"
    local want="$2"
    python3 - "$bin" "$want" <<'PY'
import sys
path, want = sys.argv[1], sys.argv[2]
data = open(path, "rb").read(16)
if len(data) < 4:
    raise SystemExit(f"pmemsave 文件过短: {len(data)}")
got = ",".join(str(b) for b in data[:4])
if got != want:
    raise SystemExit(f"显存首像素不符: 期望 {want}, 实际 {got}")
print(f"✓ pmemsave 首像素 = {got}")
PY
}

start_x86_qemu() {
    local vga="$1"
    local iso="$2"
    stdbuf -o0 qemu-system-x86_64 -M q35 -vga "$vga" \
        -serial "file:$LOG" -display none -no-reboot \
        -m 512 -smp 2 -cdrom "$iso" \
        -monitor "unix:${MON},server,nowait" \
        >"/tmp/edgine_gfx_probe_${ARCH_ACTIVE}_qemu.out" 2>&1 &
    QEMU_PID=$!
}

# x86 公共交互链: 输入 → 光标移动 → (可选 VT) → owner kill → 正常收尾.
run_x86_normal_chain() {
    local mode="$1"
    local shot_input="$2"
    local shot_cursor="$3"
    local shot_vt2="$4"
    local shot_vt1="$5"
    local shot_owner="$6"
    local shot_killed="$7"

    wait_marker "\[GFX\] INPUT-READY" 120
    mode="$(parse_mode)"
    [ -n "$mode" ] || fail "未能解析 [GFX] MODE"
    take_shot "$shot_input"
    check_ppm_pixel "$shot_input" "0,255,0" "$mode"
    local bbox_before
    bbox_before="$(ppm_white_bbox "$shot_input" "$mode")"

    send_hmp "sendkey k"
    send_hmp "mouse_move 12 -7"
    wait_marker "\[GFX\] INPUT[[:space:]]" 20
    take_shot "$shot_cursor"
    check_ppm_pixel "$shot_cursor" "0,255,0" "$mode"
    local bbox_after
    bbox_after="$(ppm_white_bbox "$shot_cursor" "$mode")"
    [ "$bbox_before" != "$bbox_after" ] || fail "键鼠事件后白色光标位置未变化 ($bbox_before)"
    echo "✓ [$ARCH_ACTIVE] 输入更新光标: bbox $bbox_before -> $bbox_after"

    wait_marker "\[GFX\] VT-READY" 15
    local vt2_before vt1_before
    vt2_before="$(marker_count "\[VT\] switch: active=2")"
    send_hmp "sendkey ctrl-alt-f2"
    wait_marker "\[VT\] switch: active=2" 15 $((vt2_before + 1))
    take_shot "$shot_vt2"
    check_ppm_not_pixel "$shot_vt2" "$mode" "0,255,0"
    vt1_before="$(marker_count "\[VT\] switch: active=1")"
    send_hmp "sendkey ctrl-alt-f1"
    wait_marker "\[VT\] switch: active=1" 15 $((vt1_before + 1))
    send_hmp "sendkey r"
    wait_marker "\[GFX\] VT-REACQUIRED" 20
    take_shot "$shot_vt1"
    check_ppm_pixel "$shot_vt1" "0,255,0" "$mode"
    echo "✓ [$ARCH_ACTIVE] VT 切走/切回后重新 SET_MASTER + SETCRTC 恢复 GUI"

    send_hmp "sendkey p"
    wait_marker "\[GFX\] OWNER-READY" 25
    take_shot "$shot_owner"
    check_ppm_pixel "$shot_owner" "0,255,255" "$mode"
    wait_marker "\[GFX\] OWNER-KILLED" 25
    take_shot "$shot_killed"
    check_ppm_not_pixel "$shot_killed" "$mode" "0,255,255"
    wait_marker "\[GFX5\] PASS: drm_uapi_probe" 25
}

run_x86_bochs_normal() {
    ARCH_ACTIVE="x86_64"
    build_artifacts x86_64 ""
    prepare_cpio x86_64 0
    LOG="$LOG_DIR/qemu_gfx_probe_x86_bochs.log"
    MON="/tmp/edgine_gfx_probe_x86_${$}.mon"
    local iso="other/build/x86_64/edgine-gfx-probe-test.iso"
    ISO_DIRTY="$iso"
    boot_module_iso_x86 "$iso" || fail "[x86_64] 测试 ISO 组包失败"
    local s_in="/tmp/edgine_gfx_in_${$}.ppm" s_cur="/tmp/edgine_gfx_cur_${$}.ppm"
    local s_vt2="/tmp/edgine_gfx_vt2_${$}.ppm" s_vt1="/tmp/edgine_gfx_vt1_${$}.ppm"
    local s_own="/tmp/edgine_gfx_own_${$}.ppm" s_kill="/tmp/edgine_gfx_kill_${$}.ppm"
    SHOT_FILES=("$s_in" "$s_cur" "$s_vt2" "$s_vt1" "$s_own" "$s_kill")
    rm -f "$LOG" "$MON" "${SHOT_FILES[@]}"
    echo "-> [x86-bochs] 启动 QEMU (q35 + std/Bochs KMS)"
    start_x86_qemu std "$iso"
    run_x86_normal_chain "" "$s_in" "$s_cur" "$s_vt2" "$s_vt1" "$s_own" "$s_kill"
    grep -aq "\[GFX\] VBLANK[[:space:]]" "$LOG" || fail "Bochs 腿缺少成功的 [GFX] VBLANK"
    echo "✓ [x86-bochs] GFX-5 normal 腿通过"
    restore_env
    RESTORED=0
    SHOT_FILES=()
}

run_x86_bochs_panic() {
    ARCH_ACTIVE="x86_64"
    build_artifacts x86_64 "gfx-panic-probe"
    prepare_cpio x86_64 1
    LOG="$LOG_DIR/qemu_gfx_probe_x86_panic.log"
    MON="/tmp/edgine_gfx_panic_${$}.mon"
    local iso="other/build/x86_64/edgine-gfx-probe-panic.iso"
    ISO_DIRTY="$iso"
    boot_module_iso_x86 "$iso" || fail "[x86_64] panic 测试 ISO 组包失败"
    local shot="/tmp/edgine_gfx_panic_${$}.ppm"
    SHOT_FILES=("$shot")
    rm -f "$LOG" "$MON" "$shot"
    echo "-> [x86-panic] 启动 QEMU (gfx-panic-probe)"
    start_x86_qemu std "$iso"
    wait_marker "\[GFX\] INPUT-READY" 120
    local mode
    mode="$(parse_mode)"
    send_hmp "sendkey k"
    send_hmp "mouse_move 12 -7"
    wait_marker "\[GFX\] INPUT[[:space:]]" 20
    grep -aq "\[GFX\] VBLANK[[:space:]]" "$LOG" || fail "panic 腿缺少成功的 [GFX] VBLANK"
    wait_marker "\[GFX\] VT-READY" 15
    local vt2_before vt1_before
    vt2_before="$(marker_count "\[VT\] switch: active=2")"
    send_hmp "sendkey ctrl-alt-f2"
    wait_marker "\[VT\] switch: active=2" 15 $((vt2_before + 1))
    vt1_before="$(marker_count "\[VT\] switch: active=1")"
    send_hmp "sendkey ctrl-alt-f1"
    wait_marker "\[VT\] switch: active=1" 15 $((vt1_before + 1))
    send_hmp "sendkey r"
    wait_marker "\[GFX\] VT-REACQUIRED" 20
    send_hmp "sendkey p"
    wait_marker "\[GFX\] OWNER-READY" 25
    wait_marker "\[GFX\] OWNER-KILLED" 25
    wait_marker "\[GFX\] PANIC-READY" 20
    wait_marker "\[GFX\] PANIC-TRIGGER" 20
    wait_marker "KERNEL PANIC" 20
    grep -aq "\[PANIC LOC\]" "$LOG" || fail "panic 日志缺少 [PANIC LOC]"
    # panic 先经串口转储寄存器，再绘制图形控制台；screendump 前等待绘制完成.
    sleep 2
    take_shot "$shot"
    check_ppm_pixel "$shot" "180,0,0" "$mode"
    echo "✓ [x86-panic] GUI 持有显示权时 panic 抢占: boot 模式恢复 + 顶部红条"
    restore_env
    # panic 腿使用过自定义 feature 内核；restore_env 已复原默认内核与 cpio.
    RESTORED=0
    NEEDS_DEFAULT_KERNEL=0
    SHOT_FILES=()
}

run_x86_simpledrm() {
    ARCH_ACTIVE="x86_64"
    build_artifacts x86_64 ""
    prepare_cpio x86_64 0
    LOG="$LOG_DIR/qemu_gfx_probe_x86_simpledrm.log"
    MON="/tmp/edgine_gfx_sd_${$}.mon"
    local iso="other/build/x86_64/edgine-gfx-probe-sd.iso"
    ISO_DIRTY="$iso"
    boot_module_iso_x86 "$iso" || fail "[x86_64] simpledrm 测试 ISO 组包失败"
    local s_in="/tmp/edgine_gfx_sdin_${$}.ppm" s_cur="/tmp/edgine_gfx_sdcur_${$}.ppm"
    local s_vt2="/tmp/edgine_gfx_sdvt2_${$}.ppm" s_vt1="/tmp/edgine_gfx_sdvt1_${$}.ppm"
    local s_own="/tmp/edgine_gfx_sdown_${$}.ppm" s_kill="/tmp/edgine_gfx_sdkill_${$}.ppm"
    SHOT_FILES=("$s_in" "$s_cur" "$s_vt2" "$s_vt1" "$s_own" "$s_kill")
    rm -f "$LOG" "$MON" "${SHOT_FILES[@]}"
    echo "-> [x86-simpledrm] 启动 QEMU (q35 + cirrus, 期望 simpledrm 固定帧缓冲)"
    start_x86_qemu cirrus "$iso"
    run_x86_normal_chain "" "$s_in" "$s_cur" "$s_vt2" "$s_vt1" "$s_own" "$s_kill"
    grep -aq "simpledrm" "$LOG" || fail "x86 simpledrm 腿未看到 simpledrm 后端日志"
    grep -aq "\[GFX\] VBLANK-UNSUPPORTED" "$LOG" || fail "simpledrm 腿应报告 WAIT_VBLANK -EINVAL"
    echo "✓ [x86-simpledrm] GFX-5 normal 腿通过"
    restore_env
    RESTORED=0
    SHOT_FILES=()
}

run_aarch64_simpledrm() {
    ARCH_ACTIVE="aarch64"
    build_artifacts aarch64 ""
    prepare_cpio aarch64 0
    LOG="$LOG_DIR/qemu_gfx_probe_aarch64.log"
    MON="/tmp/edgine_gfx_a64_${$}.mon"
    local pix_in="/tmp/edgine_gfx_a64_in_${$}.bin"
    local pix_owner="/tmp/edgine_gfx_a64_own_${$}.bin"
    local pix_kill="/tmp/edgine_gfx_a64_kill_${$}.bin"
    SHOT_FILES=("$pix_in" "$pix_owner" "$pix_kill")
    DTB_BASE="/tmp/edgine_gfx_a64_base_${$}.dtb"
    DTB="/tmp/edgine_gfx_a64_${$}.dtb"
    rm -f "$LOG" "$MON" "$DTB_BASE" "$DTB" "${SHOT_FILES[@]}"
    qemu-system-aarch64 -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
        -machine "dumpdtb=${DTB_BASE}" >/dev/null 2>&1 || true
    [ -s "$DTB_BASE" ] || fail "生成 virt 基线 DTB 失败"
    python3 scripts/patch_drm_dtb.py --in "$DTB_BASE" --out "$DTB" \
        --width 1024 --height 768 --fb-size 0x800000 >/tmp/edgine_gfx_a64_dtb.log 2>&1 || {
        cat /tmp/edgine_gfx_a64_dtb.log >&2 || true
        fail "patch_drm_dtb 失败"
    }
    echo "-> [aarch64-simpledrm] 启动 QEMU (DTB simple-framebuffer + virtio 键鼠)"
    stdbuf -o0 qemu-system-aarch64 -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
        -dtb "$DTB" \
        -kernel "other/build/aarch64/kernel-aarch64.img" \
        -initrd "other/build/aarch64/user/initramfs.cpio" \
        -append "rdinit=/opt/edgine-test/bin/init-test" \
        -device virtio-keyboard-device -device virtio-mouse-device \
        -serial "file:$LOG" -display none -no-reboot \
        -monitor "unix:${MON},server,nowait" \
        >"/tmp/edgine_gfx_probe_aarch64_qemu.out" 2>&1 &
    QEMU_PID=$!

    wait_marker "\[GFX\] INPUT-READY" 120
    send_hmp "pmemsave 0x5f800000 16 \"${pix_in}\""
    check_raw_pixel "$pix_in" "0,255,0,255"

    send_hmp "sendkey k"
    send_hmp "mouse_move 12 -7"
    wait_marker "\[GFX\] INPUT[[:space:]]" 20
    grep -aq "\[GFX\] CURSOR x=" "$LOG" || fail "aarch64 探针未输出 CURSOR"
    local cursor_line
    cursor_line="$(grep -a "\[GFX\] CURSOR x=" "$LOG" | tail -1)"
    [ "$cursor_line" != "[GFX] CURSOR x=509 y=381" ] || fail "aarch64 键鼠事件未更新光标坐标 ($cursor_line)"

    wait_marker "\[GFX\] OWNER-READY" 25
    send_hmp "pmemsave 0x5f800000 16 \"${pix_owner}\""
    check_raw_pixel "$pix_owner" "255,255,0,255"
    wait_marker "\[GFX\] OWNER-KILLED" 25
    send_hmp "pmemsave 0x5f800000 16 \"${pix_kill}\""
    check_raw_pixel "$pix_kill" "0,0,0,255"
    grep -aq "\[GFX\] VBLANK-UNSUPPORTED" "$LOG" || fail "aarch64 simpledrm 腿应报告 WAIT_VBLANK -EINVAL"
    # TM-1 范围拆表/范围 TLB 失效与 TM-2 ASID 切换去全刷后，aarch64 清理两个
    # 3MB dumb 映射不再逐页 shootdown；保留 150s 收尾窗口仅作为 QEMU 负载
    # 抖动余量，不再掩盖逐页失效慢路径.
    wait_marker "\[GFX5\] PASS: drm_uapi_probe" 150
    echo "✓ [aarch64-simpledrm] GFX-5 normal 腿通过 (simpledrm + virtio 键鼠 + owner kill)"
    restore_env
    RESTORED=0
    SHOT_FILES=()
}

run_selected() {
    case "$1" in
        all)
            run_x86_bochs_normal
            run_x86_simpledrm
            run_x86_bochs_panic
            run_aarch64_simpledrm
            ;;
        x86_64)
            run_x86_bochs_normal
            run_x86_simpledrm
            run_x86_bochs_panic
            ;;
        aarch64)
            run_aarch64_simpledrm
            ;;
        x86-bochs) run_x86_bochs_normal ;;
        x86-panic) run_x86_bochs_panic ;;
        x86-simpledrm) run_x86_simpledrm ;;
        aarch64-simpledrm) run_aarch64_simpledrm ;;
        *)
            echo "用法: $0 [all|x86_64|aarch64|x86-bochs|x86-panic|x86-simpledrm|aarch64-simpledrm]" >&2
            exit 2
            ;;
    esac
}

run_selected "$SELECTOR"
echo "✓ GFX-5 QEMU 探针测试通过: $SELECTOR"
