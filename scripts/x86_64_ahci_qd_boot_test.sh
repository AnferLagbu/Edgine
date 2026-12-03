#!/usr/bin/env bash
# B-04 QEMU AHCI 腿: q35 + ich9-ahci + ide-hd, 验证
#   - 端口识别为 NCQ depth=32, MSI 完成中断注册并触发
#   - 块队列一次积压 32 个请求, 驱动按 NCQ 多 tag 同时下发并全部完成
#   - NCQ 读写可格式化 EGFS, 复启能读回 uberblock (数据通路正确)
#   - 完成中断真实投递; ISR → Block softirq 的等待者记账由 host 单测覆盖
#
# 用法:
#   scripts/x86_64_ahci_qd_boot_test.sh          # 默认 NCQ depth=32 正控制
#   scripts/x86_64_ahci_qd_boot_test.sh ncq-off  # NCQ 强制关闭负控制
#
# 仅诊断用: 构建时点亮 ahci-qd-probe (+ ahci-ncq-off), 日常镜像不含.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

MODE="${1:-ncq}"
case "$MODE" in
    ncq)
        FEATURES="ahci-qd-probe"
        ;;
    ncq-off)
        FEATURES="ahci-qd-probe ahci-ncq-off"
        ;;
    *)
        echo "usage: $0 [ncq|ncq-off]" >&2
        exit 2
        ;;
esac

LOG_DIR="$ROOT/other/build/log"
IMG="$ROOT/other/build/ahci_qd.img"
BUILD_LOG="/tmp/ahci_qd_build_${MODE}.log"
mkdir -p "$LOG_DIR"

echo "[ahci-qd:${MODE}] build x86_64 with KERNEL_FEATURES=${FEATURES}"
make ARCH=x86_64 KERNEL_FEATURES="$FEATURES" all >"$BUILD_LOG" 2>&1

# shellcheck source=/dev/null
source scripts/boot_module.sh
boot_module_iso_x86 >>"$BUILD_LOG" 2>&1

# 每次重建空盘, 保证第一启必然走 FORMAT 分支; 第二启验证持久化.
dd if=/dev/zero of="$IMG" bs=1M count=128 status=none

run_once() {
    local tag="$1"
    local log="$LOG_DIR/ahci_qd_boot_${MODE}_${tag}.log"
    rm -f "$log"
    timeout 60 qemu-system-x86_64 \
        -M q35 -display none -no-reboot -m 512 -smp 2 \
        -serial "file:$log" \
        -cdrom other/build/x86_64/boot_module.iso \
        -drive "file=$IMG,if=none,id=sd0,format=raw" \
        -device ide-hd,drive=sd0,bus=ide.0 >/dev/null 2>&1 || true
    echo "$log"
}

need() {
    local log="$1"
    shift
    local pattern
    for pattern in "$@"; do
        if ! grep -aqE "$pattern" "$log"; then
            echo "[ahci-qd:${MODE}] FAIL: missing '$pattern' in $log" >&2
            exit 1
        fi
    done
}

forbid() {
    local log="$1"
    shift
    local pattern
    for pattern in "$@"; do
        if grep -aqE "$pattern" "$log"; then
            echo "[ahci-qd:${MODE}] FAIL: unexpected '$pattern' in $log" >&2
            exit 1
        fi
    done
}

# 第一启: 空盘格式化, 同时跑 QD 探针.
LOG1="$(run_once format)"
# 第二启: 同一盘读回 uberblock, 证明读写数据通路可持久化.
LOG2="$(run_once remount)"

if [ "$MODE" = "ncq" ]; then
    need "$LOG1" \
        'AHCI: MSI completion IRQ enabled' \
        'NCQ 启用 depth=32' \
        'AHCI QD probe: submitted=32 completed=32' \
        'FORMAT: Complete' \
        '\[SWROOT\] PASS'
    need "$LOG2" \
        'AHCI QD probe: submitted=32 completed=32' \
        'Valid uberblock found' \
        'EGFS mounted at /disk' \
        '\[SWROOT\] PASS'
    # 完成中断必须真实投递; 启动期内核线程的块 I/O 在 IF=0 上下文,
    # 等待走轮询 (见 process_current_is_kernel), 故本腿不断言 woke 日志,
    # ISR → Block softirq 的唤醒记账由 host 单测覆盖.
    need "$LOG1" '\[AHCI\] completion IRQ [0-9]+ fired'
    if ! grep -aqE '\[AHCI\] completion IRQ [0-9]+ fired' "$LOG2"; then
        echo "[ahci-qd:${MODE}] FAIL: no AHCI completion IRQ observed" >&2
        exit 1
    fi
else
    need "$LOG1" \
        'NCQ 回退单命令 depth=1' \
        'AHCI QD probe: submitted=1 completed=1' \
        'FORMAT: Complete' \
        '\[SWROOT\] PASS'
    need "$LOG2" \
        'AHCI QD probe: submitted=1 completed=1' \
        'Valid uberblock found' \
        'EGFS mounted at /disk' \
        '\[SWROOT\] PASS'
    # 强制关闭后不得出现 depth=32 / 32 并发完成读数.
    forbid "$LOG1" 'NCQ 启用 depth=32' 'submitted=32 completed=32'
    forbid "$LOG2" 'NCQ 启用 depth=32' 'submitted=32 completed=32'
fi

echo "[ahci-qd:${MODE}] PASS"
echo "  format:  $LOG1"
echo "  remount: $LOG2"
