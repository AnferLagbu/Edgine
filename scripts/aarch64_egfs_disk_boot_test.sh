#!/bin/bash
# ============================================================================
# aarch64 EGFS 空盘边界真跑腿 (临时 CI 接入版)
#
# 用途: 默认构建 + 真启动 + 真 virtio-blk 盘, 断言内核 boot 已不再把空盘
#       当安装目标:
#         - 空盘/无有效 uberblock ⇒ 不格式化、不注册磁盘 vdev、不解包安装,
#           打印 disks untouched 并回落 ramfs 救援/安装介质环境;
#         - 同盘二启仍保持空盘未写 (SHA-256 不变);
#         - 无盘仍走原有 memory mode + ramfs 引导路径.
#
#       已安装 EGFS 盘的直根两启验证由安装器产出的盘镜像驱动: 设置
#       AARCH64_EGFS_INSTALLED_IMG 后本脚本改跑已安装直根两启分支 (不新建/
#       不格式化目标盘, 只复制外部镜像后两启验证); 未设置时保留空盘边界三相.
#       本腿在 CI 中先锁住「空盘绝不写盘」这一新边界, 防止 boot 再次偷偷
#       格式化/安装.
#
# 三相判据 (缺一即红):
#   相 1 空盘首启: 设备注册 1 块 + `leaving disks untouched` + no valid installed
#        root + ramfs 挂载 + 引导载体恰解包 1 次 + EL0 + DEVMNT/PROCFS/MSYNC;
#        格式化/EGFS 挂载/root present/root installed 硬零; 盘镜像 SHA-256 不变.
#   相 2 同盘二启: 复用同一空盘, 判据同相 1; 盘镜像 SHA-256 仍不变 ⇒ 两启均未写盘.
#   相 3 无盘负控制: `EGFS: running in memory mode (no disk)` + ramfs 挂载 +
#        引导载体恰解包 1 次 + EL0 + DEVMNT/PROCFS/MSYNC; 任何 EGFS 直根标记硬零.
#
# 用法:
#   ./scripts/aarch64_egfs_disk_boot_test.sh [aarch64|all]   # 默认 aarch64
#   # x86_64 明确拒绝: 本腿判据对象是 aarch64 virtio-mmio 块设备 + aarch64.
# 环境变量:
#   AARCH64_EGFS_DISK_TIMEOUT  等待终态里程碑的上限秒数 (默认 120)
#   AARCH64_EGFS_DISK_SMP      核数 (默认 2)
#   AARCH64_EGFS_DISK_MB       空白盘容量 MiB (默认 128)
#   AARCH64_EGFS_INSTALLED_IMG 受控已安装 EGFS 盘镜像路径 (设置后跑直根两启分支)
#
# 退出码: 0 = 三相判据全符合, 1 = 任一判据红
# ============================================================================

set -uo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记.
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
        err "本腿判据对象是 aarch64 EGFS 空盘边界 (virtio-mmio 块设备); x86_64 走 PCI AHCI/NVMe, 不属本腿射程"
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
# S-6 防线: 启动前先确认产物 ELF 头是本架构.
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
DISK_ROOT_PREFIX='EGFS mounted at /'
DIRECT_BOOT='root is EGFS (direct boot), skip ramfs mount'
ROOT_PRESENT='EGFS root present'
ROOT_INSTALLED='EGFS root installed:'
ROOT_MISSING='EGFS root missing /init'
BLANK_NO_UBER='No valid uberblock on 1 disk(s); leaving disks untouched (installer required)'
BLANK_MEM='EGFS: running in memory mode (no valid installed root; disks untouched)'
RAMFS_BOOT='ramfs mount result=0'
CPIO_BLOB='initramfs from boot module'
FORMAT_FIRST='formatting first drive'
FORMAT_DONE='[EGFS] FORMAT: Complete'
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

disk_sha256() {
    sha256sum "$1" | awk '{print $1}'
}

# ── 受控已安装盘直根两启 (AARCH64_EGFS_INSTALLED_IMG) ─────────────────────────
# 该分支仅消费外部安装器产出的已安装 EGFS 盘镜像, 不在脚本内格式化/安装;
# 复制到构建目录后同一镜像连续两启, 验证已安装根直根装载与持久化.
if [ -n "${AARCH64_EGFS_INSTALLED_IMG:-}" ]; then
    info "[aarch64] 受控已安装盘直根两启: $AARCH64_EGFS_INSTALLED_IMG"
    if [ ! -r "$AARCH64_EGFS_INSTALLED_IMG" ]; then
        err "[aarch64] 已安装盘镜像不可读: $AARCH64_EGFS_INSTALLED_IMG"
        exit 1
    fi
    DISK="other/build/aarch64/egfs_installed_disk.img"
    DISK_ARGS=(-drive "file=$DISK,if=none,id=vd0,format=raw" -device virtio-blk-device,drive=vd0)
    mkdir -p "$(dirname "$DISK")"
    if ! cp "$AARCH64_EGFS_INSTALLED_IMG" "$DISK"; then
        err "[aarch64] 已安装盘镜像复制失败: $DISK"
        exit 1
    fi
    INSTALLED_PRESENT='EGFS root present (installed root)'
    judge_installed_boot() {
        local log="$1" label="$2"
        need "$log" "virtio-blk: 1 device(s) registered" "$label: 注册 1 块已安装盘"
        need "$log" "${DISK_ROOT_PREFIX} (disk)" "$label: EGFS 直接挂 /"
        need "$log" "$DIRECT_BOOT" "$label: 走直根分支跳过 ramfs"
        need "$log" "$INSTALLED_PRESENT" "$label: 识别已安装根并装载 /init"
        need "$log" "$MILESTONE" "$label: 进入 EL0"
        need "$log" "$MSYNC_PASS" "$label: 已安装盘根上 msync 探针通过"
        need "$log" "$DEVMNT_PASS" "$label: 已安装盘根上 /dev 挂载可达"
        need "$log" "$PROCFS_PASS" "$label: 已安装盘根上 /proc 挂载可达"
        count_eq "$log" "$CPIO_BLOB" 0 "$label: 直根启动不得解包引导载体"
        forbid "$log" "$BLANK_NO_UBER" "$label: 不得回落空盘日志"
        forbid "$log" "$BLANK_MEM" "$label: 不得回落空盘 memory mode"
        forbid "$log" "$RAMFS_BOOT" "$label: 不得挂 ramfs 引导根"
        forbid "$log" "$FORMAT_FIRST" "$label: 不得格式化已安装盘"
        forbid "$log" "$FORMAT_DONE" "$label: 不得出现格式化完成日志"
        forbid "$log" "$ROOT_INSTALLED" "$label: 内核不得重新安装根"
        forbid "$log" "$ROOT_MISSING" "$label: 不得报缺 /init"
        forbid "$log" "EGFS mounted at /disk" "$label: 不得出现 /disk 双根"
        forbid "$log" "$MSYNC_FAIL" "$label: msync 探针失败"
        forbid "$log" "$DEVMNT_FAIL" "$label: /dev 挂载失败"
        forbid "$log" "$PROCFS_FAIL" "$label: /proc 挂载失败"
        forbid "$log" "virtio-blk: 请求超时" "$label: virtio-blk I/O 超时"
        forbid "$log" "EGFS mount failed" "$label: 挂载失败"
        forbid "$log" "kernel panic" "$label: kernel panic"
        forbid "$log" "[SWROOT]" "$label: 旧用户态切根路径已退役"
    }
    I1_LOG="$LOG_DIR/aarch64_egfs_installed_first_boot.log"
    boot_once "$I1_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"
    judge_installed_boot "$I1_LOG" "已安装直根首启"
    I2_LOG="$LOG_DIR/aarch64_egfs_installed_second_boot.log"
    boot_once "$I2_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"
    judge_installed_boot "$I2_LOG" "已安装直根二启"
    echo "================================================================"
    if [ "$FAILED" -ne 0 ]; then
        err "aarch64 已安装 EGFS 直根两启失败: $FAILED 项"
        exit 1
    fi
    ok "aarch64 已安装 EGFS 直根两启判据全符合"
    exit 0
fi

# ── 相 1: 空白盘首启 (绝不写盘 → 回落 ramfs 救援) ────────────────────────────
info "[aarch64] 相 1: 新建 ${DISK_MB}MiB 空白盘, 首启判不写盘 + ramfs 救援..."
mkdir -p "$(dirname "$DISK")"
if ! dd if=/dev/zero of="$DISK" bs=1M count="$DISK_MB" status=none; then
    err "[aarch64] 空白盘创建失败: $DISK"
    exit 1
fi
P1_SHA_BEFORE="$(disk_sha256 "$DISK")"
P1_LOG="$LOG_DIR/aarch64_egfs_disk_first_boot.log"
boot_once "$P1_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"

need "$P1_LOG" "virtio-blk: 1 device(s) registered" "virtio-blk 发现并注册 1 块盘"
need "$P1_LOG" "$BLANK_NO_UBER" "空盘被判无有效 uberblock 且明确不写盘"
need "$P1_LOG" "$BLANK_MEM" "有盘无有效根回落 memory mode 并说明 disks untouched"
need "$P1_LOG" "$RAMFS_BOOT" "空盘回落 ramfs 救援根"
need "$P1_LOG" "$MILESTONE" "空盘救援路径仍进 EL0 跑用户态"
need "$P1_LOG" "$MSYNC_PASS" "ramfs 救援根上 msync 探针通过"
need "$P1_LOG" "$DEVMNT_PASS" "ramfs 救援根上 devfs 挂载可达"
need "$P1_LOG" "$PROCFS_PASS" "ramfs 救援根上 procfs 挂载可达"
count_eq "$P1_LOG" "$CPIO_BLOB" 1 "空盘救援引导载体恰解包一次"
forbid "$P1_LOG" "$FORMAT_FIRST" "内核不得格式化空盘"
forbid "$P1_LOG" "$FORMAT_DONE" "内核不得出现格式化完成日志"
forbid "$P1_LOG" "${DISK_ROOT_PREFIX} (disk)" "空盘不得宣称 EGFS 直根挂载"
forbid "$P1_LOG" "$DIRECT_BOOT" "空盘不得走已安装 EGFS 直根分支"
forbid "$P1_LOG" "$ROOT_PRESENT" "空盘不得误判根已安装"
forbid "$P1_LOG" "$ROOT_INSTALLED" "内核不得安装 boot-module 到空盘根"
forbid "$P1_LOG" "$ROOT_MISSING" "回落救援路径不该以缺根失败收场"
forbid "$P1_LOG" "$MSYNC_FAIL" "ramfs 救援根上 msync 探针失败"
forbid "$P1_LOG" "$DEVMNT_FAIL" "ramfs 救援根上 /dev 挂载失败"
forbid "$P1_LOG" "$PROCFS_FAIL" "ramfs 救援根上 /proc 挂载失败"
forbid "$P1_LOG" "virtio-blk: 请求超时" "virtio-blk I/O 超时"
forbid "$P1_LOG" "EGFS mount failed" "挂载失败 (NUL 终止 bug 回归锁)"
forbid "$P1_LOG" "[SWROOT]" "旧用户态切根路径已退役"
P1_SHA_AFTER="$(disk_sha256 "$DISK")"
if [ "$P1_SHA_BEFORE" = "$P1_SHA_AFTER" ]; then
    ok "[aarch64] 相 1 空白盘 SHA-256 未变 (内核未写盘)"
else
    err "[aarch64] 相 1 空白盘内容发生变化: $P1_SHA_BEFORE -> $P1_SHA_AFTER"
    FAILED=$((FAILED + 1))
fi

# ── 相 2: 同盘二启 (仍为空盘, 仍不得写盘/格式化/安装) ───────────────────────
info "[aarch64] 相 2: 同盘二启, 判仍保持空盘未写..."
P2_SHA_BEFORE="$(disk_sha256 "$DISK")"
P2_LOG="$LOG_DIR/aarch64_egfs_disk_second_boot.log"
boot_once "$P2_LOG" "$PROCFS_PASS" "${DISK_ARGS[@]}"

need "$P2_LOG" "$BLANK_NO_UBER" "二启仍判空盘无有效 uberblock 且不写盘"
need "$P2_LOG" "$BLANK_MEM" "二启有盘无有效根仍回落 memory mode"
need "$P2_LOG" "$RAMFS_BOOT" "二启仍挂 ramfs 救援根"
need "$P2_LOG" "$MILESTONE" "二启从 ramfs 救援根进 EL0"
need "$P2_LOG" "$MSYNC_PASS" "二启 ramfs 根上 msync 探针通过"
need "$P2_LOG" "$DEVMNT_PASS" "二启 ramfs 根上 devfs 仍可挂载"
need "$P2_LOG" "$PROCFS_PASS" "二启 ramfs 根上 procfs 仍可挂载"
count_eq "$P2_LOG" "$CPIO_BLOB" 1 "二启救援载体恰解包一次"
forbid "$P2_LOG" "$FORMAT_FIRST" "二启重新格式化空盘"
forbid "$P2_LOG" "$FORMAT_DONE" "二启出现格式化完成日志"
forbid "$P2_LOG" "${DISK_ROOT_PREFIX} (disk)" "二启不得把空盘挂成 EGFS 根"
forbid "$P2_LOG" "$DIRECT_BOOT" "二启不得走已安装 EGFS 直根"
forbid "$P2_LOG" "$ROOT_PRESENT" "二启不得误判根已安装"
forbid "$P2_LOG" "$ROOT_INSTALLED" "二启不得安装磁盘根"
forbid "$P2_LOG" "$MSYNC_FAIL" "二启 msync 探针失败"
forbid "$P2_LOG" "$DEVMNT_FAIL" "二启 /dev 挂载失败"
forbid "$P2_LOG" "$PROCFS_FAIL" "二启 /proc 挂载失败"
forbid "$P2_LOG" "virtio-blk: 请求超时" "二启 virtio-blk I/O 超时"
forbid "$P2_LOG" "[SWROOT]" "旧用户态切根路径已退役"
P2_SHA_AFTER="$(disk_sha256 "$DISK")"
if [ "$P2_SHA_BEFORE" = "$P2_SHA_AFTER" ]; then
    ok "[aarch64] 相 2 空白盘 SHA-256 未变 (二启仍未写盘)"
else
    err "[aarch64] 相 2 空白盘内容发生变化: $P2_SHA_BEFORE -> $P2_SHA_AFTER"
    FAILED=$((FAILED + 1))
fi

# ── 相 3: 无盘负控制 (memory mode, 保持原无盘路径) ────────────────────────────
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
forbid "$P3_LOG" "${DISK_ROOT_PREFIX} (disk)" "无盘不得宣称 EGFS 直根挂载"
forbid "$P3_LOG" "$DIRECT_BOOT" "无盘不得走 EGFS 直根分支"
forbid "$P3_LOG" "$ROOT_INSTALLED" "无盘却宣称装了磁盘根"
forbid "$P3_LOG" "$ROOT_PRESENT" "无盘却宣称磁盘根已存在"
forbid "$P3_LOG" "$ROOT_MISSING" "无盘却报已挂载根缺 init"
forbid "$P3_LOG" "$BLANK_NO_UBER" "无盘不应出现有盘无 uberblock 日志"
forbid "$P3_LOG" "$MSYNC_FAIL" "无盘 msync 探针失败"
forbid "$P3_LOG" "$DEVMNT_FAIL" "无盘 /dev 挂载失败"
forbid "$P3_LOG" "$PROCFS_FAIL" "无盘 /proc 挂载失败"
forbid "$P3_LOG" "[SWROOT]" "旧用户态切根路径已退役"

echo "================================================================"
if [ "$FAILED" -ne 0 ]; then
    err "aarch64 EGFS 空盘边界真跑腿失败: $FAILED 项"
    exit 1
fi
ok "aarch64 EGFS 空盘边界三相判据全符合"
exit 0