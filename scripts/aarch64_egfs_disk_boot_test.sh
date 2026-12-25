#!/bin/bash
# ============================================================================
# aarch64 EGFS 磁盘直根真跑腿 (D5 专项门禁)
#
# 用途: 默认构建 + 真启动 + 真 virtio-blk 盘, 断言 aarch64 的「virtio-blk
#       legacy 初始化 → EGFS 发现盘 → 空盘自格式化 → EGFS 直接挂 / → 只解包
#       一次 / 二启跳过解包 → 进 EL0」整链真在跑.
#
#       拓扑 (EGFS 直接根): 有盘且非 egfs.memory=1 时内核把 EGFS 直接挂到 "/", 不挂
#       ramfs 与 /disk 双树; 空盘首启在 EGFS 根上只解包一次 boot-module cpio, 已安装
#       盘直接读盘上 /init 不再解包. 无盘 memory mode / 安装器介质保留 ramfs 引导根.
#
#       三相判据 (缺一即红):
#         相 1 空盘首启: 设备注册 1 块 + `formatting first drive` + `FORMAT: Complete`
#              + `EGFS mounted at / (disk)` + `root is EGFS (direct boot)` +
#              `EGFS root installed:` + `/init read back` + `[MSYNC] PASS` + EL0 +
#              `[DEVMNT] PASS` + `[PROCFS] PASS`; 引导载体只允许解包 1 次;
#              `ramfs mount result=0` / `EGFS mounted at /disk` / `EGFS root present` /
#              timeout / mount failed / install incomplete 硬零.
#         相 2 同盘二启: `Valid uberblock found` + `EGFS mounted at / (disk)` +
#              `root is EGFS (direct boot)` + `EGFS root present (skip install)` +
#              `[MSYNC] PASS` + EL0 + DEVMNT/PROCFS; 引导载体解包次数必须为 0;
#              `formatting first drive` / `EGFS root installed:` / `ramfs mount result=0` /
#              `/disk` 挂载行硬零 —— 证明盘上 uberblock 与已安装根被直接启动, 不覆盖用户改动.
#         相 3 无盘负控制: `EGFS: running in memory mode (no disk)` +
#              `ramfs mount result=0` + 引导载体恰解包 1 次 + EL0 + `[SWROOT]` 旧路径硬零;
#              `EGFS mounted at /` / `EGFS root present` / `EGFS root installed:` 硬零 ——
#              证明磁盘直根分支不是无条件接管, 无盘仍走 ramfs 引导.
#
# 盘镜像每次由本腿新建空白 raw 盘 (内核自格式化, 无需 host mkfs 工具).
#
# 用法:
#   ./scripts/aarch64_egfs_disk_boot_test.sh [aarch64|all]   # 默认 aarch64
#   # x86_64 明确拒绝 (非"跳过"): x86 走 PCI AHCI/NVMe, 本腿判据对象是 virtio-mmio
#   # 块设备 + aarch64, 在 x86_64 上跑会得到零判据的空绿.
# 环境变量:
#   AARCH64_EGFS_DISK_TIMEOUT  等待终态里程碑的上限秒数 (默认 120, 含格式化)
#   AARCH64_EGFS_DISK_SMP      核数 (默认 2, 与既有 aarch64 启动门禁同口径)
#   AARCH64_EGFS_DISK_MB       空白盘容量 MiB (默认 128, 与 D5 实测同口径)
#
# 退出码: 0 = 三相判据全符合, 1 = 任一判据红
# ============================================================================

set -uo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

ARCH="${1:-aarch64}"
TIMEOUT="${AARCH64_EGFS_DISK_TIMEOUT:-120}"
SMP="${AARCH64_EGFS_DISK_SMP:-2}"
DISK_MB="${AARCH64_EGFS_DISK_MB:-128}"
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

ok()   { echo -e "\033[0;32m✓ $1\033[0m"; }
err()  { echo -e "\033[0;31m✗ $1\033[0m"; }
info() { echo -e "\033[0;34m-> $1\033[0m"; }

case "$ARCH" in
    aarch64|all) ;;
    x86_64)
        err "本腿判据对象是 aarch64 EGFS 直根 (virtio-mmio 块设备); x86_64 走 PCI AHCI/NVMe, 不属本腿射程"
        exit 1
        ;;
    *) err "用法: $0 [aarch64|all]"; exit 1 ;;
esac

IMAGE="other/build/aarch64/kernel-aarch64.img"
DISK="other/build/aarch64/egfs_disk.img"
DISK_ARGS=(-drive "file=$DISK,if=none,id=vd0,format=raw" -device virtio-blk-device,drive=vd0)

# D4: 统一 boot-with-module 载体 (cpio 经引导器交付, 不嵌入内核).
source scripts/boot_module.sh

# ── 构建 (默认核; cpio 经 boot-module 交付, 不嵌入内核) ──────────────────────
info "[aarch64] boot-module 构建 (出货默认核)..."
BUILD_LOG="$LOG_DIR/aarch64_egfs_disk_build.log"
if ! boot_module_build aarch64 >"$BUILD_LOG" 2>&1; then
    err "[aarch64] 构建失败 (日志: $BUILD_LOG)"
    exit 1
fi
# S-6 防线: 启动前先确认产物 ELF 头是本架构 (零嵌入后镜像不含用户态字节, 判据在产物侧)
if ! python3 scripts/verify_image_arch.py --arch aarch64 \
    --image "$IMAGE" \
    --init "other/build/aarch64/user/init.bin"; then
    err "[aarch64] 镜像架构自检未通过 — 拒绝在不可信镜像上跑门禁"
    exit 1
fi
command -v qemu-system-aarch64 >/dev/null 2>&1 || {
    err "未找到 qemu-system-aarch64"
    exit 1
}

# ── 启动 helper ─────────────────────────────────────────────────────────────
# 日志含 NUL (内核日志与探针逐字符并发写串口), 所有 grep 必须带 -a.
MILESTONE='Entering EL0'
ROOT_DISK='EGFS mounted at / (disk)'
DIRECT_BOOT='root is EGFS (direct boot), skip ramfs mount'
ROOT_PRESENT='EGFS root present (skip install)'
ROOT_INSTALLED='EGFS root installed:'
ROOT_READBACK='/init read back'
ROOT_INCOMPLETE='EGFS root install incomplete'
RAMFS_BOOT='ramfs mount result=0'
CPIO_BLOB='initramfs from boot module'
MSYNC_PASS='[MSYNC] PASS'
MSYNC_FAIL='[MSYNC] FAIL'
DEVMNT_PASS='[DEVMNT] PASS'
DEVMNT_FAIL='[DEVMNT] FAIL'
PROCFS_PASS='[PROCFS] PASS: /proc procfs mounted'
PROCFS_FAIL='[PROCFS] FAIL'
_dead() { ! kill -0 "$1" 2>/dev/null; }

# boot_once <log> <终态标记> [qemu 额外参数...]
boot_once() {
    local log="$1" until="$2"; shift 2
    : > "$log"
    qemu-system-aarch64 \
        -M virt,gic-version=3 -cpu max -m 512 -smp "$SMP" \
        $(boot_module_carrier_args aarch64) "$@" \
        -serial "file:$log" -display none -no-reboot >/dev/null 2>&1 &
    local qpid=$!
    local _i
    for _i in $(seq 1 $((TIMEOUT * 10))); do
        # 终态到 / 明确失败签名出现 / 进程自己退出 (停机形态) 即提前收尾.
        if grep -qaF "$until" "$log" \
            || grep -qaF "$MSYNC_FAIL" "$log" \
            || grep -qaF "$DEVMNT_FAIL" "$log" \
            || grep -qaF "$PROCFS_FAIL" "$log" \
            || grep -qaF "EGFS mount failed" "$log" \
            || grep -qaF "virtio-blk: 请求超时" "$log" \
            || _dead "$qpid"; then
            break
        fi
        sleep 0.1
    done
    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true
}

FAILED=0

# 计数取数: 结果必须是非负十进制读数. grep 真错 (日志不可读等) 时输出为空/非数字,
# 此时**不得**读成 "0 条" —— 硬零判据会把"测不出"当成"通过".
count_of() {
    local log="$1" pattern="$2" n
    n=$(grep -caF "$pattern" "$log" 2>/dev/null || true)
    case "$n" in
        '' | *[!0-9]*) return 1 ;;
        *) printf '%s\n' "$n" ;;
    esac
}

need() {
    local log="$1" needle="$2" desc="$3"
    if grep -qaF "$needle" "$log"; then
        ok "[aarch64] $desc: $(grep -aF "$needle" "$log" | tail -1)"
    else
        err "[aarch64] $desc —— 未出现 '$needle' (日志: $log)"
        FAILED=$((FAILED + 1))
    fi
}

forbid() {
    local log="$1" needle="$2" desc="$3" n
    if ! n=$(count_of "$log" "$needle"); then
        err "[aarch64] $desc 取数失败 (日志: $log) —— 测不出不等于硬零"
        FAILED=$((FAILED + 1))
    elif [ "$n" -eq 0 ]; then
        ok "[aarch64] $desc 硬零 ('$needle')"
    else
        err "[aarch64] $desc —— 出现 $n 条 '$needle' (日志: $log)"
        FAILED=$((FAILED + 1))
    fi
}

# count_eq <log> <needle> <expected> <desc> — 精确次数判据 (非负整数, 取数失败即红).
count_eq() {
    local log="$1" needle="$2" expected="$3" desc="$4" n
    if ! n=$(count_of "$log" "$needle"); then
        err "[aarch64] $desc 取数失败 (日志: $log)"
        FAILED=$((FAILED + 1))
    elif [ "$n" -eq "$expected" ]; then
        ok "[aarch64] $desc = $expected"
    else
        err "[aarch64] $desc —— 期望 $expected 条, 实得 $n 条 '$needle' (日志: $log)"
        FAILED=$((FAILED + 1))
    fi
}

# ── 相 1: 空白盘首启 (自格式化 → EGFS 直根挂 / → 只解包一次 → 进 EL0) ─────────
info "[aarch64] 相 1: 新建 ${DISK_MB}MiB 空白盘, 首启走自格式化..."
mkdir -p "$(dirname "$DISK")"
if ! dd if=/dev/zero of="$DISK" bs=1M count="$DISK_MB" status=none; then
    err "[aarch64] 空白盘创建失败: $DISK"
    exit 1
fi
P1_LOG="$LOG_DIR/aarch64_egfs_disk_first_boot.log"
boot_once "$P1_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"

need "$P1_LOG" "virtio-blk: 1 device(s) registered" "virtio-blk 发现并注册 1 块盘"
need "$P1_LOG" "formatting first drive" "空盘被判无有效 uberblock (真走格式化分支)"
need "$P1_LOG" "[EGFS] FORMAT: Complete" "EGFS 自格式化完成"
need "$P1_LOG" "$ROOT_DISK" "EGFS 直接挂到 / (disk)"
need "$P1_LOG" "$DIRECT_BOOT" "内核选择 EGFS 直根并跳过 ramfs 挂载"
need "$P1_LOG" "$ROOT_INSTALLED" "空盘首启把载体一次安装到 EGFS 根"
need "$P1_LOG" "$ROOT_READBACK" "安装后回读 /init 成功 (写路径真落盘)"
need "$P1_LOG" "$MSYNC_PASS" "EGFS 直根上 msync/ftruncate 探针通过"
need "$P1_LOG" "$MILESTONE" "从 EGFS 直根进 EL0 跑用户态"
need "$P1_LOG" "$DEVMNT_PASS" "EGFS 直根上 devfs 挂在 /dev 且 /dev/null 可达"
need "$P1_LOG" "$PROCFS_PASS" "EGFS 直根上生产 init 把 procfs 挂到 /proc"
count_eq "$P1_LOG" "$CPIO_BLOB" 1 "首启引导载体只解包一次"
forbid "$P1_LOG" "$RAMFS_BOOT" "EGFS 直根路径不得再挂 ramfs"
forbid "$P1_LOG" "EGFS mounted at /disk" "不得回到 /disk 双树拓扑"
forbid "$P1_LOG" "$ROOT_PRESENT" "空白盘首启不得误判根已安装"
forbid "$P1_LOG" "$MSYNC_FAIL" "EGFS 直根上 msync 探针失败"
forbid "$P1_LOG" "$DEVMNT_FAIL" "EGFS 直根上 /dev 挂载失败"
forbid "$P1_LOG" "$PROCFS_FAIL" "EGFS 直根上 /proc 挂载失败"
forbid "$P1_LOG" "virtio-blk: 请求超时" "virtio-blk I/O 超时 (D5-PR legacy 初始化序回归锁)"
forbid "$P1_LOG" "EGFS mount failed" "挂载失败 (NUL 终止 bug 回归锁)"
forbid "$P1_LOG" "$ROOT_INCOMPLETE" "解压计数非零但 /init 读不回 (静默丢数据)"
forbid "$P1_LOG" "[SWROOT]" "旧用户态切根路径已退役"

# ── 相 2: 同盘二启 (读既有 uberblock, 不得重新格式化/重装/解包) ───────────────
info "[aarch64] 相 2: 同盘二启, 判 uberblock 与已安装根真落盘..."
P2_LOG="$LOG_DIR/aarch64_egfs_disk_second_boot.log"
boot_once "$P2_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"

need "$P2_LOG" "Valid uberblock found" "二启读回有效 uberblock"
need "$P2_LOG" "$ROOT_DISK" "二启 EGFS 仍直接挂到 /"
need "$P2_LOG" "$DIRECT_BOOT" "二启仍走 EGFS 直根"
need "$P2_LOG" "$ROOT_PRESENT" "二启盘上 /init 仍在 (跳过安装)"
need "$P2_LOG" "$MSYNC_PASS" "二启 EGFS 根上 msync/ftruncate 探针通过"
need "$P2_LOG" "$MILESTONE" "二启从 EGFS 直根进 EL0"
need "$P2_LOG" "$DEVMNT_PASS" "二启 EGFS 根上 /dev 仍可挂载"
need "$P2_LOG" "$PROCFS_PASS" "二启 EGFS 根上 /proc 仍可挂载"
count_eq "$P2_LOG" "$CPIO_BLOB" 0 "二启不重复解包引导载体"
forbid "$P2_LOG" "formatting first drive" "二启重新格式化 (uberblock 未持久化)"
forbid "$P2_LOG" "$ROOT_INSTALLED" "二启重装磁盘根 (会覆盖用户改动, 幂等失效)"
forbid "$P2_LOG" "$RAMFS_BOOT" "二启不得挂 ramfs"
forbid "$P2_LOG" "EGFS mounted at /disk" "二启不得回到 /disk 双树"
forbid "$P2_LOG" "$MSYNC_FAIL" "二启 msync 探针失败"
forbid "$P2_LOG" "$DEVMNT_FAIL" "二启 /dev 挂载失败"
forbid "$P2_LOG" "$PROCFS_FAIL" "二启 /proc 挂载失败"
forbid "$P2_LOG" "virtio-blk: 请求超时" "二启 virtio-blk I/O 超时"
forbid "$P2_LOG" "[SWROOT]" "旧用户态切根路径已退役"

# ── 相 3: 无盘负控制 (memory mode, EGFS 直根分支不得无条件接管) ──────────────
info "[aarch64] 相 3: 摘盘负控制, 判无盘路径无回归..."
P3_LOG="$LOG_DIR/aarch64_egfs_disk_nodisk.log"
boot_once "$P3_LOG" "$PROCFS_PASS"

need "$P3_LOG" "EGFS: running in memory mode (no disk)" "无盘走 memory mode"
need "$P3_LOG" "$RAMFS_BOOT" "无盘挂 ramfs 引导根"
need "$P3_LOG" "$MILESTONE" "无盘路径仍进 EL0"
need "$P3_LOG" "$MSYNC_PASS" "无盘 ramfs 根上 msync 探针通过"
need "$P3_LOG" "$DEVMNT_PASS" "无盘时 devfs 挂在引导根 /dev 且 /dev/null 可达"
need "$P3_LOG" "$PROCFS_PASS" "无盘时生产 init 仍把 procfs 挂到 /proc"
count_eq "$P3_LOG" "$CPIO_BLOB" 1 "无盘引导载体恰解包一次"
forbid "$P3_LOG" "$ROOT_DISK" "无盘不得宣称 EGFS 直根挂载"
forbid "$P3_LOG" "$DIRECT_BOOT" "无盘不得走 EGFS 直根分支"
forbid "$P3_LOG" "$ROOT_INSTALLED" "无盘却宣称装了磁盘根"
forbid "$P3_LOG" "$ROOT_PRESENT" "无盘却宣称磁盘根已存在"
forbid "$P3_LOG" "$ROOT_INCOMPLETE" "无盘却报磁盘根安装不完整"
forbid "$P3_LOG" "EGFS mounted at /" "无盘却挂上 EGFS 根"
forbid "$P3_LOG" "$MSYNC_FAIL" "无盘 msync 探针失败"
forbid "$P3_LOG" "$DEVMNT_FAIL" "无盘 /dev 挂载失败"
forbid "$P3_LOG" "$PROCFS_FAIL" "无盘 /proc 挂载失败"
forbid "$P3_LOG" "[SWROOT]" "旧用户态切根路径已退役"

echo "================================================================"
if [ "$FAILED" -ne 0 ]; then
    err "aarch64 EGFS 磁盘直根真跑腿失败: $FAILED 项"
    exit 1
fi
ok "aarch64 EGFS 磁盘直根三相判据全符合"
exit 0
