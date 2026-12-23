#!/usr/bin/env bash
# ============================================================================
# 原生 UEFI 引导真跑腿 (UB: EFI stub + UKI 直接启动, GPT/ESP 磁盘镜像)
#
# 用途: 用 OVMF (x86_64) / AAVMF (aarch64) 从 **GPT + FAT32 ESP 磁盘镜像**
#       直接启动 `edgine.efi` (PE32+ UKI: stub + .linux/.initrd/.cmdline,
#       aarch64 另含 .dtb/.dtbmeta), 验证不依赖 GRUB 的原生 UEFI 启动链:
#         - x86_64: stub 构造 MB2 信息块后降 32 位跳真实内核入口 0x101000;
#         - aarch64: stub 固定 0x40080000 装内核、回填 DTB initrd 后以 x0 跳
#           ELF e_entry 0x40080040.
#
#       判据 (缺一即红):
#         x86_64: stub 横幅 / MB2 magic 与 info=0x81000 / RSDP via MB2 /
#                 firmware reserved >= 10 / mem >= 400 MB / SMP=$SMP 上线 /
#                 Entering Ring 3 / KPTI EL0 high-half denied / SCHED SNAP END
#                 conserve=ok;
#         aarch64: stub 横幅 / entry=40080040 / mem=512 MB / SMP=$SMP 上线 /
#                 Entering EL0 / KPTI EL0 high-half denied / COW PASS /
#                 WASM PASS / SCHED SNAP END conserve=ok;
#         双架构负判据: 无 `[UEFI] FAIL:` 与内核 panic.
#
#       aarch64 的 `[TIME] FAIL` / 无 NIC 时 `[tcp] FAIL: socket()=-22` 是
#       既有平台已知限制, 不属于本腿判据 (本腿只判原生引导链与用户态可达).
#
# 用法:
#   ./scripts/uefi_native_test.sh [x86_64|aarch64|all]   # 默认 all
#   ./scripts/uefi_native_test.sh --probe [x86_64|aarch64|all]
# 环境变量:
#   UEFI_NATIVE_TIMEOUT   等待 SNAP END 的上限秒数 (默认 300; x86 全量探针
#                         在 TCG 下较慢, 预留余量)
#   UEFI_NATIVE_SMP       核数 (默认 2)
#   UEFI_OVMF_CODE / UEFI_OVMF_VARS       x86_64 固件覆盖
#   UEFI_AAVMF_CODE / UEFI_AAVMF_VARS     aarch64 固件覆盖
# 退出码: 0 = 判据全符合; 1 = 任一判据红或固件/工具缺失.
# ============================================================================

set -uo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

ARG="${1:-all}"
PROBE_ARCH="${2:-all}"
TIMEOUT="${UEFI_NATIVE_TIMEOUT:-300}"
SMP="${UEFI_NATIVE_SMP:-2}"
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

ok()   { echo -e "\033[0;32m✓ $1\033[0m"; }
err()  { echo -e "\033[0;31m✗ $1\033[0m"; }
info() { echo -e "\033[0;34m-> $1\033[0m"; }

OVMF_CODE=""
OVMF_VARS=""
OVMF_REASON=""
ovmf_discover() {
    local pairs=(
        "${UEFI_OVMF_CODE:-}|${UEFI_OVMF_VARS:-}"
        "/usr/share/OVMF/OVMF_CODE.fd|/usr/share/OVMF/OVMF_VARS.fd"
        "/usr/share/edk2/ovmf/OVMF_CODE.fd|/usr/share/edk2/ovmf/OVMF_VARS.fd"
        "/usr/share/edk2/ovmf/OVMF_CODE_4M.fd|/usr/share/edk2/ovmf/OVMF_VARS_4M.fd"
        "/usr/share/OVMF/OVMF_CODE_4M.fd|/usr/share/OVMF/OVMF_VARS_4M.fd"
        "/usr/share/qemu/OVMF_CODE.fd|/usr/share/qemu/OVMF_VARS.fd"
        "/usr/share/ovmf/OVMF_CODE.fd|/usr/share/ovmf/OVMF_VARS.fd"
    )
    local pair code vars
    for pair in "${pairs[@]}"; do
        code="${pair%%|*}"
        vars="${pair##*|}"
        [ -n "$code" ] && [ -n "$vars" ] || continue
        if [ -r "$code" ] && [ -r "$vars" ]; then
            OVMF_CODE="$code"
            OVMF_VARS="$vars"
            return 0
        fi
    done
    OVMF_REASON="OVMF 固件缺失: 已查 ${#pairs[@]} 组候选; 可用 UEFI_OVMF_CODE / UEFI_OVMF_VARS 指定"
    return 1
}

AAVMF_CODE=""
AAVMF_VARS=""
AAVMF_REASON=""
aavmf_discover() {
    local pairs=(
        "${UEFI_AAVMF_CODE:-}|${UEFI_AAVMF_VARS:-}"
        "/usr/share/AAVMF/AAVMF_CODE.fd|/usr/share/AAVMF/AAVMF_VARS.fd"
        "/usr/share/edk2/aarch64/AAVMF_CODE.fd|/usr/share/edk2/aarch64/AAVMF_VARS.fd"
        "/usr/share/edk2/aarch64/QEMU_EFI-pflash.raw|/usr/share/edk2/aarch64/vars-template-pflash.raw"
        "/usr/share/qemu/AAVMF_CODE.fd|/usr/share/qemu/AAVMF_VARS.fd"
        "/usr/share/aavmf/AAVMF_CODE.fd|/usr/share/aavmf/AAVMF_VARS.fd"
    )
    local pair code vars
    for pair in "${pairs[@]}"; do
        code="${pair%%|*}"
        vars="${pair##*|}"
        [ -n "$code" ] && [ -n "$vars" ] || continue
        if [ -r "$code" ] && [ -r "$vars" ]; then
            AAVMF_CODE="$code"
            AAVMF_VARS="$vars"
            return 0
        fi
    done
    AAVMF_REASON="AAVMF 固件缺失: 已查 ${#pairs[@]} 组候选; 可用 UEFI_AAVMF_CODE / UEFI_AAVMF_VARS 指定"
    return 1
}

fw_for_arch() {
    case "$1" in
        x86_64)
            if ovmf_discover; then echo "x86_64 OK CODE=$OVMF_CODE VARS=$OVMF_VARS"; return 0; fi
            echo "x86_64 MISSING $OVMF_REASON"; return 1 ;;
        aarch64)
            if aavmf_discover; then echo "aarch64 OK CODE=$AAVMF_CODE VARS=$AAVMF_VARS"; return 0; fi
            echo "aarch64 MISSING $AAVMF_REASON"; return 1 ;;
    esac
    return 1
}

case "$ARG" in
    --probe)
        rc=0
        if [ "$PROBE_ARCH" = "all" ]; then
            fw_for_arch x86_64 || rc=1
            fw_for_arch aarch64 || rc=1
        else
            fw_for_arch "$PROBE_ARCH" || rc=1
        fi
        exit "$rc"
        ;;
    x86_64|aarch64|all) ;;
    *) err "用法: $0 [x86_64|aarch64|all|--probe]"; exit 1 ;;
esac

require_pattern() {
    local log="$1" pat="$2" desc="$3"
    if grep -aqE "$pat" "$log"; then
        ok "$desc"
        return 0
    fi
    err "$desc (缺模式: $pat)"
    return 1
}

run_arch() {
    local arch="$1"
    local qemu code vars build_log boot_log disk vars_run
    local fails=0

    case "$arch" in
        x86_64)
            qemu="qemu-system-x86_64"
            ovmf_discover || { err "$OVMF_REASON"; return 1; }
            code="$OVMF_CODE"
            vars="$OVMF_VARS"
            ;;
        aarch64)
            qemu="qemu-system-aarch64"
            aavmf_discover || { err "$AAVMF_REASON"; return 1; }
            code="$AAVMF_CODE"
            vars="$AAVMF_VARS"
            ;;
    esac
    command -v "$qemu" >/dev/null 2>&1 || { err "未找到 $qemu"; return 1; }

    build_log="$LOG_DIR/uefi_native_build_${arch}.log"
    boot_log="$LOG_DIR/uefi_native_${arch}.log"
    disk="other/build/$arch/edgine-uefi.img"
    vars_run="other/build/$arch/uefi_native_vars.fd"

    info "[$arch] 构建 UKI + GPT/ESP 磁盘镜像 (原生 UEFI, SELFTEST_PAYLOAD=1)"
    if ! make ARCH="$arch" SELFTEST_PAYLOAD=1 KERNEL_FEATURES=kernel_selftest uefi-disk >"$build_log" 2>&1; then
        err "[$arch] 构建失败 (日志: $build_log)"
        tail -20 "$build_log" >&2 || true
        return 1
    fi
    [ -s "$disk" ] || { err "[$arch] 缺少磁盘镜像: $disk"; return 1; }
    [ -s "other/build/$arch/edgine.efi" ] || { err "[$arch] 缺少 UKI: other/build/$arch/edgine.efi"; return 1; }
    mkdir -p "other/build/$arch"
    cp "$vars" "$vars_run" || { err "[$arch] VARS 拷贝失败: $vars -> $vars_run"; return 1; }

    : > "$boot_log"
    info "[$arch] 启动 $qemu (固件 CODE=$code, 超时 ${TIMEOUT}s)"
    local qemu_args=(
        -m 512 -smp "$SMP" -nic none
        -drive "if=pflash,format=raw,readonly=on,file=$code"
        -drive "if=pflash,format=raw,file=$vars_run"
        -drive "format=raw,if=virtio,file=$disk"
        -serial "file:$boot_log"
        -display none -no-reboot
    )
    if [ "$arch" = "x86_64" ]; then
        qemu_args=(-M q35 "${qemu_args[@]}")
    else
        qemu_args=(-M virt,gic-version=3 -cpu max "${qemu_args[@]}")
    fi
    "$qemu" "${qemu_args[@]}" >/dev/null 2>&1 &
    local qpid=$!
    local waited=0
    while [ "$waited" -lt "$TIMEOUT" ]; do
        if grep -aqE '\[SCHED\] SNAP END .*conserve=ok' "$boot_log" 2>/dev/null; then
            break
        fi
        kill -0 "$qpid" 2>/dev/null || break
        sleep 2
        waited=$((waited + 2))
    done
    if kill -0 "$qpid" 2>/dev/null; then
        kill "$qpid" 2>/dev/null || true
        wait "$qpid" 2>/dev/null || true
    fi

    if [ "$arch" = "x86_64" ]; then
        require_pattern "$boot_log" '\[UEFI\] Edgine UKI stub x86_64' "stub 横幅" || fails=$((fails + 1))
        require_pattern "$boot_log" 'Multiboot: magic=0x36D76289 info=0x81000' "MB2 信息块由 stub 交付" || fails=$((fails + 1))
        require_pattern "$boot_log" 'RSDP found via Multiboot2' "ACPI RSDP 经 MB2 tag 送达" || fails=$((fails + 1))
        require_pattern "$boot_log" 'Boot firmware reserved regions: (1[0-9]|[2-9][0-9])' "firmware 保留区 >= 10" || fails=$((fails + 1))
        local mem_mb
        mem_mb=$(grep -aoE 'Boot info: mem=[0-9]+ MB' "$boot_log" | head -1 | grep -oE '[0-9]+' || echo 0)
        if [ "${mem_mb:-0}" -ge 400 ]; then ok "内存图权威 (mem=${mem_mb} MB)"; else err "内存图 mem=${mem_mb} MB < 400"; fails=$((fails + 1)); fi
        require_pattern "$boot_log" "\\[SMP\\] online CPUs: ${SMP}" "SMP=${SMP} 上线" || fails=$((fails + 1))
        require_pattern "$boot_log" 'Entering Ring 3 \(init from /opt/edgine-test/bin/init-test' "进入 Ring 3 用户态" || fails=$((fails + 1))
        require_pattern "$boot_log" '\[KPTI\] EL0 kernel high-half access denied' "KPTI 高低半区隔离" || fails=$((fails + 1))
        require_pattern "$boot_log" "\\[SCHED\\] SNAP END cpus=${SMP} .*conserve=ok" "调度快照 SNAP END conserve=ok" || fails=$((fails + 1))
    else
        require_pattern "$boot_log" '\[UEFI\] Edgine UKI stub aarch64' "stub 横幅" || fails=$((fails + 1))
        require_pattern "$boot_log" '\[UEFI\] entry=0*40080040' "固定内核入口 0x40080040" || fails=$((fails + 1))
        require_pattern "$boot_log" 'Boot info: mem=512 MB' "DTB 内存图 512 MB" || fails=$((fails + 1))
        require_pattern "$boot_log" "\\[SMP\\] online CPUs: ${SMP}" "SMP=${SMP} 上线" || fails=$((fails + 1))
        require_pattern "$boot_log" 'Entering EL0 \(init from /opt/edgine-test/bin/init-test' "进入 EL0 用户态" || fails=$((fails + 1))
        require_pattern "$boot_log" '\[KPTI\] EL0 kernel high-half access denied' "KPTI 高低半区隔离" || fails=$((fails + 1))
        require_pattern "$boot_log" '\[COW\] PASS' "COW 探针" || fails=$((fails + 1))
        require_pattern "$boot_log" '\[WASM\] PASS: exec\+run' "WASM 探针" || fails=$((fails + 1))
        require_pattern "$boot_log" "\\[SCHED\\] SNAP END cpus=${SMP} .*conserve=ok" "调度快照 SNAP END conserve=ok" || fails=$((fails + 1))
    fi
    if grep -aqE '\[UEFI\] FAIL:|KERNEL PANIC|Kernel panic|panicked at|TRIPLE FAULT' "$boot_log"; then
        err "日志出现启动失败/panic 标记"
        grep -aE '\[UEFI\] FAIL:|KERNEL PANIC|Kernel panic|panicked at|TRIPLE FAULT' "$boot_log" | head -3 >&2 || true
        fails=$((fails + 1))
    fi
    if grep -aqE '\[SCHED\] SNAP END .*conserve=BAD' "$boot_log"; then
        err "调度快照 conserve=BAD"
        fails=$((fails + 1))
    fi

    if [ "$fails" -eq 0 ]; then
        ok "[$arch] 原生 UEFI 引导通过 (日志: $boot_log)"
        return 0
    fi
    err "[$arch] 原生 UEFI 引导失败 (日志: $boot_log)"
    return 1
}

case "$ARG" in
    all)
        rc=0
        run_arch x86_64 || rc=1
        run_arch aarch64 || rc=1
        exit "$rc"
        ;;
    x86_64|aarch64)
        run_arch "$ARG"
        exit $?
        ;;
esac