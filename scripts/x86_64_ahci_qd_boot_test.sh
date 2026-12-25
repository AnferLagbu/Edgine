#!/usr/bin/env bash
# B-04 QEMU AHCI 腿: q35 + ich9-ahci + ide-hd, 验证
#   - 端口识别为 NCQ depth=32, MSI 完成中断注册并触发
#   - 块队列一次积压 32 个请求, 驱动按 NCQ 多 tag 同时下发并全部完成
#   - NCQ 读写已安装 EGFS 盘, 复启能读回 uberblock (数据通路正确)
#   - 完成中断真实投递; ISR → Block softirq 的等待者记账由 host 单测覆盖
#
# 用法:
#   scripts/x86_64_ahci_qd_boot_test.sh ncq      # NCQ depth=32 正控制 (需 AHCI_QD_INSTALLED_IMG)
#   scripts/x86_64_ahci_qd_boot_test.sh ncq-off  # NCQ 强制关闭负控制
#   scripts/x86_64_ahci_qd_boot_test.sh wake       # 第二盘启动期节流 + 用户进程唤醒
#   scripts/x86_64_ahci_qd_boot_test.sh wake-fault # 唤醒 + 完成后超时/竞态负控制
#   scripts/x86_64_ahci_qd_boot_test.sh bench      # B-05 系统级块/EGFS 基准
#   scripts/x86_64_ahci_qd_boot_test.sh devmnt     # 默认镜像 + 空盘不写盘 + ramfs 救援 /dev 挂载
#   scripts/x86_64_ahci_qd_boot_test.sh installed  # 默认镜像 + AHCI_QD_INSTALLED_IMG 已安装盘直根两启
#
# 仅诊断用: 构建时点亮 ahci-qd-probe (+ ahci-ncq-off), 日常镜像不含.
set -euo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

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
    wake)
        FEATURES="ahci-wake"
        ;;
    wake-fault)
        FEATURES="ahci-wake-fault"
        ;;
    bench)
        FEATURES="ahci-wake"
        ;;
    devmnt)
        # 生产面腿: 不切任何诊断 feature, 用出货默认镜像跑带盘启动.
        FEATURES=""
        ;;
    installed)
        # 受控已安装盘直根腿: 不切诊断 feature, 消费外部安装器产出的盘镜像跑两启.
        FEATURES=""
        ;;
    *)
        echo "usage: $0 [ncq|ncq-off|wake|wake-fault|bench|devmnt|installed]" >&2
        exit 2
        ;;
esac

LOG_DIR="$ROOT/other/build/log"
IMG="$ROOT/other/build/ahci_qd.img"
SLOW_IMG="$ROOT/other/build/ahci_qd_slow.img"
BUILD_LOG="/tmp/ahci_qd_build_${MODE}.log"
WAKE_MARKER="$ROOT/other/build/x86_64/user/ahci-wake.flag"
BENCH_MARKER="$ROOT/other/build/x86_64/user/blk-bench.flag"
BENCH_DATA="$ROOT/other/build/x86_64/user/bench.dat"
mkdir -p "$LOG_DIR"

restore_normal_cpio() {
    rm -f "$WAKE_MARKER" "$BENCH_MARKER" "$BENCH_DATA"
    # 与 qemu_vt_test 同口径: 测试链里复原也要保留 SELFTEST_PAYLOAD 开关形态,
    # 否则本腿退出会把后续腿需要的 init 探针标记一起洗掉.
    local st_flag=""
    [ "${SELFTEST_PAYLOAD:-0}" = 1 ] && st_flag="--selftest-payload"
    python3 scripts/make_initramfs_cpio.py --arch x86_64 $st_flag \
        --out other/build/x86_64/user/initramfs.cpio >/dev/null 2>&1 || true
}

echo "[ahci-qd:${MODE}] build x86_64 with KERNEL_FEATURES=${FEATURES}"
make ARCH=x86_64 KERNEL_FEATURES="$FEATURES" all >"$BUILD_LOG" 2>&1

# wake 腿只注入零字节标记并重打 cpio；不移入新载荷，避免把 cpio 安装面的
# 既有尾段问题混进 B-04.2 判据。退出时恢复普通 cpio，防止标记泄漏到其他腿。
if [ "$MODE" = "wake" ] || [ "$MODE" = "wake-fault" ]; then
    : >"$WAKE_MARKER"
    trap restore_normal_cpio EXIT
    python3 scripts/make_initramfs_cpio.py --arch x86_64 --selftest-payload \
        --out other/build/x86_64/user/initramfs.cpio >>"$BUILD_LOG" 2>&1
fi

# B-05 基准腿: 标记 + 4 MiB 预置数据文件一起进 cpio. 数据文件由引导安装面
# 写入 EGFS, 基准只读, 不把写路径建立成本算进读延迟.
if [ "$MODE" = "bench" ]; then
    : >"$BENCH_MARKER"
    dd if=/dev/zero of="$BENCH_DATA" bs=1M count=4 status=none
    trap restore_normal_cpio EXIT
    python3 scripts/make_initramfs_cpio.py --arch x86_64 --selftest-payload \
        --out other/build/x86_64/user/initramfs.cpio >>"$BUILD_LOG" 2>&1
fi

# shellcheck source=/dev/null
source scripts/boot_module.sh
boot_module_iso_x86 >>"$BUILD_LOG" 2>&1

# 内核 boot 不再准备空白盘: devmnt 腿重建空盘验证「不写盘 + ramfs 救援」;
# 诊断腿(ncq/wake/bench)与受控 installed 腿必须通过 AHCI_QD_INSTALLED_IMG
# 提供已安装 EGFS 盘.
if [ "$MODE" = "devmnt" ]; then
    dd if=/dev/zero of="$IMG" bs=1M count=128 status=none
else
    if [ -z "${AHCI_QD_INSTALLED_IMG:-}" ]; then
        echo "[ahci-qd:${MODE}] requires AHCI_QD_INSTALLED_IMG (installed EGFS disk image); kernel boot no longer prepares a blank disk" >&2
        exit 2
    fi
    cp "$AHCI_QD_INSTALLED_IMG" "$IMG"
fi

run_once() {
    local tag="$1"
    local log="$LOG_DIR/ahci_qd_boot_${MODE}_${tag}.log"
    rm -f "$log"
    timeout 120 qemu-system-x86_64 \
        -M q35 -display none -no-reboot -m 512 -smp 2 -boot order=d \
        -serial "file:$log" \
        -cdrom other/build/x86_64/boot_module.iso \
        -drive "file=$IMG,if=none,id=sd0,format=raw" \
        -device ide-hd,drive=sd0,bus=ide.0 >/dev/null 2>&1 || true
    echo "$log"
}

# devmnt 腿: 看到判据行就结束 QEMU. 本腿只关心用户态启动面, 没有探针要等,
# 让 QEMU 跑满 120s 超时纯属浪费 (整套审计只有这一腿带盘, 见 ci/audit.sh).
run_until() {
    local tag="$1"
    local pattern="$2"
    local log="$LOG_DIR/ahci_qd_boot_${MODE}_${tag}.log"
    rm -f "$log"
    timeout 120 qemu-system-x86_64 \
        -M q35 -display none -no-reboot -m 512 -smp 2 -boot order=d \
        -serial "file:$log" \
        -cdrom other/build/x86_64/boot_module.iso \
        -drive "file=$IMG,if=none,id=sd0,format=raw" \
        -device ide-hd,drive=sd0,bus=ide.0 >/dev/null 2>&1 &
    local qpid=$!
    if ! wait_log "$log" "$pattern" 2400; then
        echo "[ahci-qd:${MODE}] FAIL: '$pattern' timeout" >&2
        tail -40 "$log" >&2 || true
        kill "$qpid" 2>/dev/null || true
        wait "$qpid" 2>/dev/null || true
        exit 1
    fi
    sleep 0.2
    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true
    echo "$log"
}

# 轮询日志出现正则；超时返回 1，由调用方打印现场。
wait_log() {
    local log="$1"
    local pattern="$2"
    local limit="${3:-600}"
    local i
    for i in $(seq 1 "$limit"); do
        if grep -aqE "$pattern" "$log" 2>/dev/null; then
            return 0
        fi
        sleep 0.05
    done
    return 1
}

# wake 二启：sd1 在启动期已限 20 IOPS，sd0 不节流；等用户探针 READY 后
# 用 QMP 只读块统计，等 PASS/FAIL 再统计一次，最后结束 QEMU。
run_wake_once() {
    local tag="$1"
    local log="$LOG_DIR/ahci_qd_boot_${MODE}_${tag}.log"
    local qlog="/tmp/ahci_qd_wake_qemu_${tag}.log"
    local sock="/tmp/ahci_qd_wake_qmp_${tag}.sock"
    rm -f "$log" "$qlog" "$sock"
    timeout 90 qemu-system-x86_64 \
        -M q35 -display none -no-reboot -m 512 -smp 1 -boot order=d \
        -serial "file:$log" \
        -cdrom other/build/x86_64/boot_module.iso \
        -drive "file=$IMG,if=none,id=sd0,format=raw" \
        -device ide-hd,drive=sd0,id=disk0,bus=ide.0 \
        -drive "file=$SLOW_IMG,if=none,id=sd1,format=raw,throttling.iops-total=20,throttling.iops-total-max=20,throttling.iops-total-max-length=1" \
        -device ide-hd,drive=sd1,id=disk1,bus=ide.1 \
        -qmp "unix:$sock,server=on,wait=off" >"$qlog" 2>&1 &
    local qpid=$!
    if ! wait_log "$log" '\[AHCI-WAKE\] READY' 1200; then
        echo "[ahci-qd:${MODE}] FAIL: wake probe READY timeout" >&2
        tail -40 "$log" >&2 || true
        kill "$qpid" 2>/dev/null || true
        wait "$qpid" 2>/dev/null || true
        exit 1
    fi
    python3 scripts/qmp_block_io_throttle.py --socket "$sock" --device sd1 --iops 0 --stats || true
    if ! wait_log "$log" '\[AHCI-WAKE\] (PASS|FAIL)' 600; then
        echo "[ahci-qd:${MODE}] FAIL: wake probe completion timeout" >&2
        tail -40 "$log" >&2 || true
    fi
    python3 scripts/qmp_block_io_throttle.py --socket "$sock" --device sd1 --iops 0 --stats || true
    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true
    rm -f "$sock"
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

# devmnt: 出货默认镜像 + 空盘两启. 判据只取用户态启动面 (空盘不写盘 + memory
# mode 回落 ramfs 救援 / 生产 /dev 与 /proc 挂载), 不涉及 NCQ 与块队列;
# 看到 [PROCFS] 终态即收工, 不让 QEMU 空转.
if [ "$MODE" = "devmnt" ]; then
    DEV_SHA_BEFORE="$(sha256sum "$IMG" | awk '{print $1}')"
    LOG1="$(run_until blank '\[PROCFS\] (PASS|FAIL)')"
    need "$LOG1" \
        'No valid uberblock on 1 disk\(s\); leaving disks untouched \(installer required\)' \
        'EGFS: running in memory mode \(no valid installed root; disks untouched\)' \
        'ramfs mount result=0' \
        '\[MSYNC\] PASS' \
        '\[DEVMNT\] PASS' \
        '\[PROCFS\] PASS: /proc procfs mounted'
    forbid "$LOG1" 'formatting first drive' 'FORMAT: Complete' 'Valid uberblock found' \
        'EGFS mounted at /' 'root is EGFS \(direct boot\)' 'EGFS root present' \
        'EGFS root installed:' 'kernel panic' \
        '\[MSYNC\] FAIL' '\[DEVMNT\] FAIL' '\[PROCFS\] FAIL' '\[SWROOT\]'
    LOG2="$(run_until blank2 '\[PROCFS\] (PASS|FAIL)')"
    need "$LOG2" \
        'No valid uberblock on 1 disk\(s\); leaving disks untouched \(installer required\)' \
        'EGFS: running in memory mode \(no valid installed root; disks untouched\)' \
        'ramfs mount result=0' \
        '\[MSYNC\] PASS' \
        '\[DEVMNT\] PASS' \
        '\[PROCFS\] PASS: /proc procfs mounted'
    forbid "$LOG2" 'formatting first drive' 'FORMAT: Complete' 'Valid uberblock found' \
        'EGFS mounted at /' 'root is EGFS \(direct boot\)' 'EGFS root present' \
        'EGFS root installed:' 'kernel panic' \
        '\[MSYNC\] FAIL' '\[DEVMNT\] FAIL' '\[PROCFS\] FAIL' '\[SWROOT\]'
    DEV_SHA_AFTER="$(sha256sum "$IMG" | awk '{print $1}')"
    if [ "$DEV_SHA_BEFORE" != "$DEV_SHA_AFTER" ]; then
        echo "[ahci-qd:${MODE}] FAIL: blank disk changed during rescue boots" >&2
        exit 1
    fi
    echo "[ahci-qd:${MODE}] PASS"
    echo "  blank:  $LOG1"
    echo "  blank2: $LOG2"
    exit 0
fi

# installed: 受控已安装盘 + 默认镜像直根两启. 只消费外部安装器产出的盘镜像,
# 不在脚本内格式化/安装; 看到 [PROCFS] 终态即收工, 不跑满 QEMU 超时.
judge_installed_log() {
    local log="$1"
    need "$log" \
        'EGFS mounted at / \(disk\)' \
        'root is EGFS \(direct boot\), skip ramfs mount' \
        'EGFS root present \(installed root\)' \
        '\[MSYNC\] PASS' \
        '\[DEVMNT\] PASS' \
        '\[PROCFS\] PASS: /proc procfs mounted'
    forbid "$log" 'formatting first drive' 'FORMAT: Complete' 'EGFS root installed:' \
        'No valid uberblock' 'running in memory mode' \
        'ramfs mount result=0' 'EGFS mounted at /disk' 'initramfs from boot module' \
        'kernel panic' '\[MSYNC\] FAIL' '\[DEVMNT\] FAIL' '\[PROCFS\] FAIL' '\[SWROOT\]'
}

if [ "$MODE" = "installed" ]; then
    INSTALLED_LOG1="$(run_until installed_first '\[PROCFS\] (PASS|FAIL)')"
    judge_installed_log "$INSTALLED_LOG1"
    INSTALLED_LOG2="$(run_until installed_remount '\[PROCFS\] (PASS|FAIL)')"
    judge_installed_log "$INSTALLED_LOG2"
    echo "[ahci-qd:${MODE}] PASS"
    echo "  installed: $INSTALLED_LOG1"
    echo "  remount:   $INSTALLED_LOG2"
    exit 0
fi

# 第一启(已安装盘): 读回有效 uberblock 并直接挂根, 同时跑 QD 探针；wake 腿首启
# 不节流, 只让唤醒探针在无节流下先跑一遍。
LOG1="$(run_once format)"

# 生产 /dev 挂载 (dev_mount) 的带盘判据: EGFS 直根启动后 devfs 仍要可见,
# 且 /dev/null 可打开. 与直根判据同属用户态启动面, 与 NCQ 模式无关, 故在
# 所有模式下统一判定 (bench 早退前也已覆盖).
need "$LOG1" '\[DEVMNT\] PASS'
forbid "$LOG1" '\[DEVMNT\] FAIL'

# bench 只跑第一启: EGFS 当前单 BP 对象无法持久化 4 MiB 读文件, 第二启
# 读回的是最后一次 256 B 写留下的块; 不把该已知限制伪装成 remount 读数.
if [ "$MODE" = "bench" ]; then
    need "$LOG1" \
        '\[BLK-BENCH\] START' \
        'phase=raw-512b-qd1' \
        'phase=egfs-seq1m-qd1' \
        'phase=egfs-rand4k-qd1' \
        'phase=egfs-rand4k-qd8' \
        'phase=egfs-rand4k-qd32' \
        'phase=egfs-mix70-30-qd1' \
        '\[BLK-BENCH\] PASS' \
        'EGFS root present \(installed root\)' \
        'EGFS mounted at / \(disk\)'
    forbid "$LOG1" '\[BLK-BENCH\] FAIL' '\[BLK-BENCH\] SKIP'
    echo "[ahci-qd:${MODE}] PASS"
    echo "  format:  $LOG1"
    exit 0
fi
# wake 腿第二启把同一格式化盘克隆为节流盘, 挂到 ide.1; 探针读最后一块
# AHCI 盘 (sd1), 启动盘 sd0 保持不限速, 避免启动期被节流拖死.
if [ "$MODE" = "wake" ] || [ "$MODE" = "wake-fault" ]; then
    cp "$IMG" "$SLOW_IMG"
fi
# 第二启: 同一盘读回 uberblock, 证明读写数据通路可持久化；wake 腿把克隆盘
# 挂到 ide.1 并由启动期节流把探针读拉到跨调度窗口。
if [ "$MODE" = "wake" ] || [ "$MODE" = "wake-fault" ]; then
    LOG2="$(run_wake_once remount)"
else
    LOG2="$(run_once remount)"
fi

need "$LOG2" '\[DEVMNT\] PASS'
forbid "$LOG2" '\[DEVMNT\] FAIL'

if [ "$MODE" = "ncq" ]; then
    need "$LOG1" \
        'AHCI: MSI completion IRQ enabled' \
        'NCQ 启用 depth=32' \
        'AHCI QD probe: submitted=32 completed=32' \
        'Valid uberblock found' \
        'EGFS root present \(installed root\)' \
        'EGFS mounted at / \(disk\)'
    need "$LOG2" \
        'AHCI QD probe: submitted=32 completed=32' \
        'Valid uberblock found' \
        'EGFS mounted at / \(disk\)' \
        'EGFS root present \(installed root\)'
    # 完成中断必须真实投递; 启动期内核线程的块 I/O 在 IF=0 上下文,
    # 等待走轮询 (见 process_current_is_kernel), 故本腿不断言 woke 日志,
    # ISR → Block softirq 的唤醒记账由 host 单测覆盖.
    need "$LOG1" '\[AHCI\] completion IRQ [0-9]+ fired'
    if ! grep -aqE '\[AHCI\] completion IRQ [0-9]+ fired' "$LOG2"; then
        echo "[ahci-qd:${MODE}] FAIL: no AHCI completion IRQ observed" >&2
        exit 1
    fi
else
    # wake 腿走 NCQ 正控制；下面的 if 仅对 ncq-off 做负控制判据.
    if [ "$MODE" = "ncq-off" ]; then
        need "$LOG1" \
            'NCQ 回退单命令 depth=1' \
            'AHCI QD probe: submitted=1 completed=1' \
            'Valid uberblock found' \
            'EGFS root present \(installed root\)' \
            'EGFS mounted at / \(disk\)'
        need "$LOG2" \
            'AHCI QD probe: submitted=1 completed=1' \
            'Valid uberblock found' \
            'EGFS mounted at / \(disk\)' \
            'EGFS root present \(installed root\)'
        # 强制关闭后不得出现 depth=32 / 32 并发完成读数.
        forbid "$LOG1" 'NCQ 启用 depth=32' 'submitted=32 completed=32'
        forbid "$LOG2" 'NCQ 启用 depth=32' 'submitted=32 completed=32'
    fi
fi

if [ "$MODE" = "wake" ] || [ "$MODE" = "wake-fault" ]; then
    need "$LOG1" \
        'AHCI: MSI completion IRQ enabled' \
        'NCQ 启用 depth=32' \
        'Valid uberblock found' \
        'EGFS root present \(installed root\)' \
        'EGFS mounted at / \(disk\)' \
        '\[AHCI-WAKE\] PASS'
    need "$LOG2" \
        'Valid uberblock found' \
        'EGFS mounted at / \(disk\)' \
        'EGFS root present \(installed root\)' \
        '\[AHCI-WAKE\] PASS' \
        '\[AHCI\] completion IRQ woke pid=[0-9]+'
    forbid "$LOG1" '\[AHCI-WAKE\] FAIL'
    forbid "$LOG2" '\[AHCI-WAKE\] FAIL'
fi

if [ "$MODE" = "wake-fault" ]; then
    need "$LOG2" \
        '\[AHCI-QD\] injected post-completion timeout' \
        'NCQ 批失败: completed=false' \
        '\[AHCI-WAKE\] FAULT PASS' \
        '\[AHCI-QD\] injected completion race' \
        '\[AHCI-WAKE\] RACE PASS' \
        '\[AHCI-WAKE\] PASS completed=128'
    forbid "$LOG2" '\[AHCI-WAKE\] (FAULT|RACE) FAIL'
fi

echo "[ahci-qd:${MODE}] PASS"
echo "  format:  $LOG1"
echo "  remount: $LOG2"
