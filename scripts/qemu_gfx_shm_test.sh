#!/bin/bash
# ============================================================================
# Edgine GFX-4 共享缓冲与 fd 传递端到端测试 (QEMU 双架构)
#
# 验证 `/opt/edgine-test/share/gfx-shm` 门控的 init-test 探针:
#   - memfd_create 名字/flags 负控制与 ftruncate 共享对象精确长度;
#   - UDS `SCM_RIGHTS` 跨进程传递 memfd, 非法 fd/畸形 cmsg/fd 表满/控制缓冲
#     截断的失败路径不污染后续消息;
#   - 父进程 `mmap(MAP_SHARED)` 写入后经 `SCM_RIGHTS` 传给子进程, 子进程映射
#     读到初值、写入的新值对父进程既有映射可见, 关闭接收 fd 后映射仍有效;
#   - 成功标记 `[GFX4] PASS: scm_rights+memfd_shared+negative_lifecycle`.
#
# 用法: ./scripts/qemu_gfx_shm_test.sh [x86_64|aarch64|all] (默认 all)
# ============================================================================

set -euo pipefail
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

ARCH="${1:-all}"
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

QEMU_PID=""
QEMU_ARCH=""
TEST_ISO=""
FLAG=""
CPIO=""
CPIO_DIRTY=0

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ] && [ -n "$CPIO" ] && [ -n "$FLAG" ]; then
        rm -f "$FLAG"
        python3 scripts/make_initramfs_cpio.py --arch "$QEMU_ARCH" \
            --src "other/build/$QEMU_ARCH/user" --out "$CPIO" --selftest-payload \
            >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    QEMU_PID=""
    restore_cpio
    if [ -n "$TEST_ISO" ]; then
        rm -f "$TEST_ISO"
    fi
}
trap cleanup EXIT INT TERM

wait_pass() {
    local log="$1"
    local timeout_s="${TIMEOUT_QEMU:-120}"
    local waited=0
    while [ "$waited" -lt $((timeout_s * 10)) ]; do
        if grep -q "\[GFX4\] FAIL" "$log" 2>/dev/null; then
            echo "探针报告失败:" >&2
            grep -a "\[GFX4\]" "$log" >&2 || true
            return 1
        fi
        if grep -q "\[GFX4\] PASS: scm_rights+memfd_shared+negative_lifecycle" "$log" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            echo "QEMU 提前退出, 未看到 GFX-4 PASS 标记" >&2
            tail -30 "$log" >&2 || true
            return 1
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    echo "等待 GFX-4 PASS 超时 (${timeout_s}s)" >&2
    grep -a "\[GFX4\]" "$log" >&2 || true
    tail -20 "$log" >&2 || true
    return 1
}

run_arch() {
    local arch="$1"
    local log="$LOG_DIR/qemu_gfx_shm_${arch}.log"
    local build_log="/tmp/edgine_gfx_shm_build_${arch}.log"
    local cpio_log="/tmp/edgine_gfx_shm_cpio_${arch}.log"

    echo "-> [$arch] 构建含 GFX-4 探针标记的镜像"
    if ! make ARCH="$arch" all user >"$build_log" 2>&1; then
        echo "[$arch] 构建失败; 见 $build_log" >&2
        tail -30 "$build_log" >&2
        return 1
    fi
    command -v "qemu-system-$arch" >/dev/null || {
        echo "缺少 qemu-system-$arch" >&2
        return 1
    }

    QEMU_ARCH="$arch"
    FLAG="other/build/$arch/user/gfx-shm.flag"
    CPIO="other/build/$arch/user/initramfs.cpio"
    mkdir -p "other/build/$arch/user"
    : > "$FLAG"
    CPIO_DIRTY=1
    if ! python3 scripts/make_initramfs_cpio.py --arch "$arch" --selftest-payload \
        --src "other/build/$arch/user" --out "$CPIO" >"$cpio_log" 2>&1; then
        echo "[$arch] 重打 cpio 失败; 见 $cpio_log" >&2
        return 1
    fi

    rm -f "$log"
    if [ "$arch" = "x86_64" ]; then
        TEST_ISO="other/build/x86_64/edgine-gfx-shm-test.iso"
        if ! boot_module_iso_x86 "$TEST_ISO"; then
            echo "[x86_64] 测试 ISO 组包失败" >&2
            return 1
        fi
        qemu-system-x86_64 -M q35 -vga std \
            -serial "file:$log" -display none -no-reboot \
            -m 512 -smp 2 -cdrom "$TEST_ISO" \
            >/tmp/edgine_gfx_shm_qemu_${arch}.out 2>&1 &
    else
        qemu-system-aarch64 -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
            -kernel "other/build/$arch/kernel-aarch64.img" -initrd "$CPIO" \
            -append "rdinit=/opt/edgine-test/bin/init-test" \
            -serial "file:$log" -display none -no-reboot \
            >/tmp/edgine_gfx_shm_qemu_${arch}.out 2>&1 &
    fi
    QEMU_PID=$!

    if ! wait_pass "$log"; then
        return 1
    fi
    echo "✓ [$arch] GFX-4 通过: SCM_RIGHTS + memfd 共享缓冲 + 负控制生命周期"

    kill "$QEMU_PID" 2>/dev/null || true
    wait "$QEMU_PID" 2>/dev/null || true
    QEMU_PID=""
    restore_cpio
    if [ -n "$TEST_ISO" ]; then
        rm -f "$TEST_ISO"
        TEST_ISO=""
    fi
    return 0
}

case "$ARCH" in
    x86_64|aarch64)
        run_arch "$ARCH"
        ;;
    all)
        run_arch x86_64
        run_arch aarch64
        ;;
    *)
        echo "用法: $0 [x86_64|aarch64|all]" >&2
        exit 2
        ;;
esac