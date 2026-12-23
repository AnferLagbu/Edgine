#!/bin/bash
# ============================================================================
# 内核启动期自测闸门 (docs/plan/kernel-selftest-gating.md G5, D2 裁甲)
#
# 双侧判据:
#   默认构建 (负向)  strings: "Framebuffer Self-Test" 计数 == 0
#                    启动日志: 无 `[DISPLAY] self-test`、无 `[SMP] TLB probe`
#   自测构建 (正向)  strings 计数 >= 1
#                    启动日志: `[DISPLAY] self-test: ALL PASSED` 且
#                              `[SMP] TLB probe PASS`（须 -smp 2, 单核只会 SKIP）
#
# 负向腿同时断言 `Edgine initialized` 与 `[DEVMNT]`：证镜像真的进了用户态且 init
# 走到了生产路径，而不是「没启动所以没有自检行」的假绿；并断言 init 探针行缺席
# （`[MSYNC]` / `[TIMERFD]` / `[COMPAT]`），即 G6 丙 的构建期负向面。
# 本脚本的两条腿都显式 SELFTEST_PAYLOAD=0：full 档会把该变量 export 给所有 QEMU
# 腿，若在此继承就会把探针标记带进"生产镜像"，负向判据自证自败。
#
# 缺陷注入（人工，读数记入提交说明）: 临时拆掉 G3 的门控（模块 cfg + 调用/结论两对 cfg）
# 后重跑，默认构建 strings 计数由 0 变 1、负向腿判红（实测读数 1）；恢复后真绿。
#
# 退出时恢复默认构建，避免 feature 产物污染后续门禁（同 egdf 专项腿口径）。
#
# 用法: ./scripts/kernel_selftest_test.sh [x86_64]   # 默认 x86_64
# 退出码: 0 = 双侧判据全部符合
# ============================================================================

set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

ARCH="${1:-x86_64}"
LOG_DIR="other/build/log"
NEG_LOG="$LOG_DIR/kernel_selftest_negative.log"
POS_LOG="$LOG_DIR/kernel_selftest_positive.log"
MARKER="Framebuffer Self-Test"
FLAT="other/build/${ARCH}/kernel.flat"

RED='\033[0;31m'
GREEN='\033[0;32m'
BLUE='\033[0;34m'
NC='\033[0m'
ok()   { echo -e "${GREEN}✓ $1${NC}"; }
err()  { echo -e "${RED}✗ $1${NC}"; }
info() { echo -e "${BLUE}-> $1${NC}"; }

if [ "$ARCH" != "x86_64" ]; then
    err "本腿当前只覆盖 x86_64（aarch64 的正向腿依赖独立引导打包，未接入）"
    exit 1
fi

mkdir -p "$LOG_DIR"

NEED_RESTORE=0
restore_default() {
    if [ "$NEED_RESTORE" = "1" ]; then
        unset KERNEL_FEATURES
        make ARCH="$ARCH" all >/dev/null 2>&1 || true
    fi
}
trap restore_default EXIT

# 启动一次 QEMU，日志落文件；$1=日志路径，$2=额外参数（如 "-smp 2"）
boot_once() {
    local log="$1"
    shift
    rm -f "$log"
    # shellcheck disable=SC2086  # 额外参数需按空格分词
    timeout 25 qemu-system-x86_64 \
        -serial "file:${log}" \
        -display none \
        -no-reboot \
        -m 512 \
        -nic none \
        "$@" \
        -cdrom other/build/x86_64/boot_module.iso \
        >/dev/null 2>&1 || true
    [ -s "$log" ]
}

count_marker() {
    strings -a "$FLAT" | grep -c "$MARKER" || true
}

# ── 负向: 默认构建 ────────────────────────────────────────────────
info "负向腿: 默认构建 x86_64"
unset KERNEL_FEATURES
SELFTEST_PAYLOAD=0 make ARCH="$ARCH" all >/dev/null 2>&1 || { err "默认构建失败"; exit 1; }
NEED_RESTORE=1

NEG_COUNT="$(count_marker)"
if [ "$NEG_COUNT" != "0" ]; then
    err "默认镜像仍含自检串（计数 ${NEG_COUNT}），G3 的 #[cfg] 有漏网"
    exit 1
fi
ok "默认镜像 strings 计数 = 0"

source scripts/boot_module.sh
boot_module_iso_x86
boot_once "$NEG_LOG" || { err "默认构建启动日志为空"; exit 1; }

if ! grep -aq 'Edgine initialized' "$NEG_LOG"; then
    err "默认构建未进入用户态（负向腿无法判定，按失败处理）"
    tail -5 "$NEG_LOG" || true
    exit 1
fi
if grep -aq '\[DISPLAY\] self-test' "$NEG_LOG"; then
    err "默认启动日志出现 [DISPLAY] self-test"
    grep -a '\[DISPLAY\] self-test' "$NEG_LOG" | tail -3 || true
    exit 1
fi
if grep -aq '\[SMP\] TLB probe' "$NEG_LOG"; then
    err "默认启动日志出现 [SMP] TLB probe"
    exit 1
fi
if ! grep -aq '\[DEVMNT\]' "$NEG_LOG"; then
    err "默认启动未打印 [DEVMNT]（init 未走到生产路径）"
    tail -5 "$NEG_LOG" || true
    exit 1
fi
for tag in MSYNC TIMERFD COMPAT; do
    if grep -aq "\[$tag\]" "$NEG_LOG"; then
        err "默认启动日志出现 [$tag]（init 探针未被 /opt/edgine-test/share/selftest 标记挡住）"
        exit 1
    fi
done
ok "默认启动无内核自检行、无 init 探针行（生产路径已到 [DEVMNT]）"

# ── 正向: feature 构建 ────────────────────────────────────────────
info "正向腿: KERNEL_FEATURES=kernel_selftest"
export KERNEL_FEATURES=kernel_selftest
SELFTEST_PAYLOAD=0 make ARCH="$ARCH" all >/dev/null 2>&1 || { err "feature 构建失败"; exit 1; }
boot_module_iso_x86

POS_COUNT="$(count_marker)"
if [ "$POS_COUNT" -lt 1 ]; then
    err "自测镜像未含自检串，feature 转发链断了"
    exit 1
fi
ok "自测镜像 strings 计数 = ${POS_COUNT}"

boot_once "$POS_LOG" -smp 2 || { err "自测构建启动日志为空"; exit 1; }

if ! grep -aq '\[DISPLAY\] self-test: ALL PASSED' "$POS_LOG"; then
    err "自测构建未打印 [DISPLAY] self-test: ALL PASSED"
    grep -a '\[DISPLAY\]' "$POS_LOG" | tail -5 || true
    exit 1
fi
ok "显示整屏自检真跑且通过"

if ! grep -aq '\[SMP\] TLB probe PASS' "$POS_LOG"; then
    err "自测构建未打印 [SMP] TLB probe PASS（需 -smp 2）"
    grep -a '\[SMP\]' "$POS_LOG" | tail -5 || true
    exit 1
fi
ok "跨核 TLB 探针真跑且通过"

echo "日志: $NEG_LOG / $POS_LOG"
