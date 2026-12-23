#!/bin/bash
# ============================================================================
# EGDF 用户态驱动 E2E 门禁（x86_64 + QEMU edu）
#
# 证明链：
#   1. feature 构建把 QEMU edu (1234:11e8) 的 BAR0/INTx 注册为可接管节点；
#   2. init 以 EG_EGDF_DRIVER 完成 COUNT → NODE_AT → INFO → BIND → MAP；
#   3. 用户态读 edu ID、ALIVE 写读反码，写 IRQ_RAISE 触发真实 INTx；
#   4. SIGUSR1 到达后读 IRQ_STATUS、写设备 ACK、syscall ACK 解屏蔽；
#   5. UNMAP → UNBIND，最终 INFO 不再报告 bound/mapped。
#
# 普通构建没有 capable 节点，init 打印 `[EGDF-USER] SKIP`；本脚本只接受 PASS。
# 退出后恢复默认构建，避免 feature 产物污染后续门禁。
# ============================================================================

set -euo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
LOG_DIR="other/build/log"
LOG="$LOG_DIR/egdf_user_driver.log"
mkdir -p "$LOG_DIR"

RED='\033[0;31m'
GREEN='\033[0;32m'
NC='\033[0m'
ok()  { echo -e "${GREEN}✓ $1${NC}"; }
err() { echo -e "${RED}✗ $1${NC}"; }

NEED_RESTORE=0
restore_default() {
    if [ "$NEED_RESTORE" = "1" ]; then
        unset KERNEL_FEATURES
        make ARCH=x86_64 all >/dev/null 2>&1 || true
    fi
}
trap restore_default EXIT

echo "-> 构建 x86_64 + KERNEL_FEATURES=egdf-testdev"
export KERNEL_FEATURES=egdf-testdev
make ARCH=x86_64 all >/dev/null 2>&1
NEED_RESTORE=1

# D4: cpio 经 boot-module 交付；测试 ISO 复用共享 boot_module.iso.
source scripts/boot_module.sh
boot_module_iso_x86

rm -f "$LOG"
echo "-> 启动 QEMU（edu + -nic none）"
timeout 15 qemu-system-x86_64 \
    -serial "file:${LOG}" \
    -display none \
    -no-reboot \
    -m 512 \
    -nic none \
    -device edu \
    -cdrom other/build/x86_64/boot_module.iso \
    >/dev/null 2>&1 || true

if [ ! -s "$LOG" ]; then
    err "日志为空，内核未进入 Rust 入口"
    exit 1
fi

if ! grep -q '\[EGDF-TEST\] edu node=' "$LOG"; then
    err "未注册 edu 测试节点（检查 PCI BAR/IRQ 或 feature 构建）"
    grep -E '\[EGDF-TEST\]|EGDF: [0-9]+ device' "$LOG" | tail -5 || true
    exit 1
fi
ok "edu 测试节点已注册"

if ! grep -q '\[EGDF-USER\] PASS: bind/map/irq/ack/unbind' "$LOG"; then
    err "用户态驱动证明链未通过"
    grep -E '\[EGDF-USER\]|\[EGDF-TEST\]' "$LOG" | tail -8 || true
    exit 1
fi
ok "用户态驱动证明链通过"

echo "日志: $LOG"
grep -E '\[EGDF-TEST\]|\[EGDF-USER\]' "$LOG" | tail -4
