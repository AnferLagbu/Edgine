#!/bin/bash
# ============================================================================
# Edgine BPF-7..BPF-11 用户态全链路探针 (QEMU 双架构)
#
# 验证 `/opt/edgine-test/share/bpf-probe` 门控的 init-test 探针:
#   - Hash map 创建/更新/查询；
#   - 非法程序 + `BPF_LOG_LEVEL1` 验证失败返回 -EINVAL，日志含拒绝文案并 NUL 结尾；
#   - 合法 SocketFilter 程序带日志加载返回 fd，成功日志为确定性摘要；
#   - `BPF_OBJ_GET_INFO_BY_FD` 返回 type/name，`BPF_PROG_TEST_RUN` 执行返回 retval=1；
#   - 关闭程序 fd 后元数据查询返回 -EBADF，map 资源随之回收；
#   - BPF-8: bpffs 挂载、map/prog pin/get、重复 pin EEXIST、unpin 后 GET ENOENT；
#   - BPF-8: UDS SCM_RIGHTS 传递 map fd，关闭父端原 fd 后子进程接收并写新值，
#     父进程经 bpffs GET 看到共享对象新值；子进程改无能力 PWM 后 BPF 调用 EPERM；
#   - BPF-9: 第二 bpffs 挂载隔离与同对象双 pin 生命周期；
#   - BPF-10: bpffs 目录 readdir/pinned map 只读调试 read/写 fail-closed、
#     BPF_OBJ_GET BPF_F_RDONLY/WRONLY map 操作约束与 PIN 非零 flags EINVAL；
#   - BPF-11: UDS SO_ATTACH/DETACH_BPF、dgram/stream 过滤截断、分散 iov recvmsg、
#     被过滤丢弃的数据报/流段不交付其 SCM_RIGHTS；
#   - 成功标记 `[BPF] PASS: create_load_execute_close_chain`、
#     `[BPF] PASS: obj_pin_get_scm_rights` 与
#     `[BPF] PASS: uds_socket_filter_recvmsg_scm`.
#
# 用法: ./scripts/qemu_bpf_probe_test.sh [x86_64|aarch64|all] (默认 all)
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
        if grep -q "\[BPF\] FAIL" "$log" 2>/dev/null; then
            echo "探针报告失败:" >&2
            grep -a "\[BPF\]" "$log" >&2 || true
            return 1
        fi
        if grep -q "\[BPF\] PASS: create_load_execute_close_chain" "$log" 2>/dev/null \
            && grep -q "\[BPF\] PASS: obj_pin_get_scm_rights" "$log" 2>/dev/null \
            && grep -q "\[BPF\] PASS: uds_socket_filter_recvmsg_scm" "$log" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            echo "QEMU 提前退出, 未看到 BPF-7..BPF-11 PASS 标记" >&2
            tail -30 "$log" >&2 || true
            return 1
        fi
        sleep 0.1
        waited=$((waited + 1))
    done
    echo "等待 BPF-7..BPF-11 PASS 超时 (${timeout_s}s)" >&2
    grep -a "\[BPF\]" "$log" >&2 || true
    tail -20 "$log" >&2 || true
    return 1
}

run_arch() {
    local arch="$1"
    local log="$LOG_DIR/qemu_bpf_probe_${arch}.log"
    local build_log="/tmp/edgine_bpf_probe_build_${arch}.log"
    local cpio_log="/tmp/edgine_bpf_probe_cpio_${arch}.log"

    echo "-> [$arch] 构建含 BPF-7..BPF-11 探针标记的镜像"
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
    FLAG="other/build/$arch/user/bpf-probe.flag"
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
        TEST_ISO="other/build/x86_64/edgine-bpf-probe-test.iso"
        if ! boot_module_iso_x86 "$TEST_ISO"; then
            echo "[x86_64] 测试 ISO 组包失败" >&2
            return 1
        fi
        qemu-system-x86_64 -M q35 -vga std \
            -serial "file:$log" -display none -no-reboot \
            -m 512 -smp 2 -cdrom "$TEST_ISO" \
            >/tmp/edgine_bpf_probe_qemu_${arch}.out 2>&1 &
    else
        qemu-system-aarch64 -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
            -kernel "other/build/$arch/kernel-aarch64.img" -initrd "$CPIO" \
            -append "rdinit=/opt/edgine-test/bin/init-test" \
            -serial "file:$log" -display none -no-reboot \
            >/tmp/edgine_bpf_probe_qemu_${arch}.out 2>&1 &
    fi
    QEMU_PID=$!

    if ! wait_pass "$log"; then
        return 1
    fi
    echo "✓ [$arch] BPF-7..BPF-11 通过: 创建/加载/执行/bpffs 对象视图/UDS 接收过滤闭环"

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
