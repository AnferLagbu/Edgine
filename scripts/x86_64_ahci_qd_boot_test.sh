#!/usr/bin/env bash
# B-04 QEMU AHCI 腿: q35 + ich9-ahci + ide-hd, 验证
#   - 端口识别为 NCQ depth=32, MSI 完成中断注册并触发
#   - 块队列一次积压 32 个请求, 驱动按 NCQ 多 tag 同时下发并全部完成
#   - NCQ 读写可格式化 EGFS, 复启能读回 uberblock (数据通路正确)
# 仅诊断用: 构建时点亮 ahci-qd-probe, 日常镜像不含该 feature.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

LOG_DIR="$ROOT/other/build/log"
IMG="$ROOT/other/build/ahci_qd.img"
mkdir -p "$LOG_DIR"

echo "[ahci-qd] build x86_64 with ahci-qd-probe"
make ARCH=x86_64 KERNEL_FEATURES=ahci-qd-probe all >/tmp/ahci_qd_build.log 2>&1

# shellcheck source=/dev/null
source scripts/boot_module.sh
boot_module_iso_x86 >>/tmp/ahci_qd_build.log 2>&1

# 每次重建空盘, 保证第一启必然走 FORMAT 分支; 第二启验证持久化.
dd if=/dev/zero of="$IMG" bs=1M count=128 status=none

run_once() {
    local tag="$1"
    local log="$LOG_DIR/ahci_qd_boot_${tag}.log"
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
            echo "[ahci-qd] FAIL: missing '$pattern' in $log" >&2
            exit 1
        fi
    done
}

# 第一启: 空盘格式化, 同时跑 QD32 探针.
LOG1="$(run_once format)"
need "$LOG1" \
    'AHCI: MSI completion IRQ enabled' \
    'NCQ 启用 depth=32' \
    'AHCI QD probe: submitted=32 completed=32' \
    'FORMAT: Complete' \
    '\[SWROOT\] PASS'

# 第二启: 同一盘读回 uberblock, 证明 NCQ 读写数据通路可持久化.
LOG2="$(run_once remount)"
need "$LOG2" \
    'AHCI QD probe: submitted=32 completed=32' \
    'Valid uberblock found' \
    'EGFS mounted at /disk' \
    '\[SWROOT\] PASS'

# 完成中断确实在跑 (至少注册后的首个 IRQ).
if ! grep -aqE '\[AHCI\] completion IRQ [0-9]+ fired' "$LOG2"; then
    echo "[ahci-qd] FAIL: no AHCI completion IRQ observed" >&2
    exit 1
fi

echo "[ahci-qd] PASS"
echo "  format:  $LOG1"
echo "  remount: $LOG2"
