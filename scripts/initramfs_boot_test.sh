#!/bin/bash
# ============================================================================
# initramfs 载体启动测试 (K-07b: 批1 载体 + 批2 execve 射程 + 批3 EEVDF 观测)
#
# 用途: 真构建 + 真启动, 断言 PID 1 是经**文件系统**
#       (cpio 归档 → ramfs `/init` → VFS 读出 → ELF 装载) 起来的.
#
#       D4 严格零嵌入后内嵌 `init.bin` 路径已删除, 本腿即**出货启动形态**;
#       D4-e 起 `initramfs` feature 已退役 (解包无条件执行), 故本腿构建默认镜像
#       (lockdep 常开), 不再切 KERNEL_FEATURES / KERNEL_NO_DEFAULT.
#       本腿断言九条判据 (缺一即红):
#         1. `[INITRAMFS] Unpacked N files` 且 N >= 7 —— 归档被解析且真落盘
#            (数量下限把"只有根目录/只有 /init 落盘"的嵌套目录回归钉住);
#         2. `init from /opt/edgine-test/bin/init-test` —— PID 1 由 rdinit 从 VFS 读出 (生产默认
#            `/init` 不参与; 回退路径打印的是 `Entering Ring 3 (init pid=...)`,
#            不含该串);
#         3. `[TIMERFD] PASS` —— 载体 init 真跑 timerfd 阻塞 read 与非阻塞 EAGAIN;
#         4. `[UACCESS] PASS` —— clone 的 TID 指向 `.text` 只读页时返回 EFAULT,
#            核态不进入裸 store/不停机 (U-1 根因回归锁);
#         5. `[THREAD] PASS` —— 载体加载的 init 真跑起来并打完 K-07a 线程组探针,
#            证明从文件系统读出的 ELF 与内嵌 ELF 等价可执行;
#         5b. `[TIDCLEAR] PASS` —— D7 S1: set_tid_address 登记字在退出时清零并
#            futex 唤醒, 只读 `.text` 坏指针静默跳过 (不触发内核 #PF);
#         5c. `[MSYNC] PASS` —— P8: 用户态 mmap(MAP_SHARED) 写页 → msync →
#            munmap/close → 重开读回, 并验证短文件末页按 stat.size 截断;
#         6. `[EXEC] PASS: cwd+root` 且无 `[EXEC] FAIL` —— K-07b 批2 的 execve
#            运行时射程: cwd 相对名 + chroot 视图绝对路径两条腿都 exec 成功,
#            载荷回读的 argv/envp/cwd 全部一致 (同时钉住归档权限位保留 ——
#            无 x 位即 EACCES). 聚合行只在两腿全过后由 init 父进程打印;
#         7. `[SCHED] SNAP END` 且 `conserve=ok` 无 `conserve=BAD` —— K-07b 批3
#            的 EEVDF 观测面在载体装载路径下同样可达且账目守恒.
#
# 构建面 = 出货默认 (D4-e): 历史上本腿取 `--no-default-features --features initramfs`
# (KERNEL_NO_DEFAULT=1), 理由是 A-1 常开 lockdep 后**内嵌 cpio** 的 x86_64 载体镜像
# 末尾达 0x413000, 越过 K-08 的 USER_CODE_BASE=0x400000 ⇒ 启动期 fail-closed.
# D3/D4 把 cpio 与 init.bin 全部移出镜像后该理由消失 (零嵌入镜像末尾远低于 4 MiB),
# 故本腿改跑出货默认配置: 载体链与 lockdep 常开面由同一次真启动一起覆盖.
# 既不切 feature, 也就无需尾部复原默认构建.
#
# 用法:
#   ./scripts/initramfs_boot_test.sh [x86_64|aarch64|all]   # 默认 all
# 环境变量:
#   INITRAMFS_BOOT_TIMEOUT  单次启动等待里程碑上限秒数 (默认 120;
#                           x86_64 全量 init 探针实测约 42s 才到 SNAP END,
#                           40s 默认预算余量不足, 宿主波动即假红)
#   INITRAMFS_BOOT_SMP      核数 (默认 2, 与线程组判据同口径)
#
# 退出码: 0 = 全部通过, 1 = 存在失败
# ============================================================================

set -uo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"

ARCH="${1:-all}"
TIMEOUT="${INITRAMFS_BOOT_TIMEOUT:-120}" # 实测 x86_64 SNAP END 约 42s, 40s 余量不足
SMP="${INITRAMFS_BOOT_SMP:-2}"
RDINIT='rdinit=/opt/edgine-test/bin/init-test'
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

# 解包条目数下限: 根目录不计, `/init` + `/bin` + 6 个 `/bin/*` 用户态程序 = 8,
# 留 1 个余量 (某架构缺可选程序时仍成立).
MIN_UNPACKED=7

ok()   { echo -e "\033[0;32m✓ $1\033[0m"; }
err()  { echo -e "\033[0;31m✗ $1\033[0m"; }
info() { echo -e "\033[0;34m-> $1\033[0m"; }

case "$ARCH" in
    x86_64|aarch64|all) ;;
    *) err "用法: $0 [x86_64|aarch64|all]"; exit 1 ;;
esac

ARCH_LIST="$ARCH"
[ "$ARCH" = "all" ] && ARCH_LIST="x86_64 aarch64"

# 引导产物: x86 走 GRUB multiboot2 + module2 携 cpio; aarch64 走 -initrd (QEMU virt 经 DTB /chosen).
kernel_for_boot() {
    if [ "$1" = "x86_64" ]; then
        echo "other/build/x86_64/initramfs.iso"
    else
        echo "other/build/aarch64/kernel-aarch64.img"
    fi
}

# 内核本体产物 (供 verify_image_arch 校验内嵌 init.bin 的架构一致).
kernel_artifact_of() {
    if [ "$1" = "x86_64" ]; then
        echo "other/build/x86_64/kernel.bin"
    else
        echo "other/build/aarch64/kernel-aarch64.img"
    fi
}

qemu_of() { echo "qemu-system-$1"; }

# x86_64: 组 GRUB ISO —— multiboot2 载 kernel.bin + module2 载 cpio (boot-module 实际路径).
prepare_x86_grub_iso() {
    local idir="other/build/initramfs_isodir"
    rm -rf "$idir"; mkdir -p "$idir/boot/grub"
    cp other/build/x86_64/kernel.bin "$idir/boot/kernel.bin" || return 1
    cp other/build/x86_64/user/initramfs.cpio "$idir/boot/initramfs.cpio" || return 1
    cat > "$idir/boot/grub/grub.cfg" <<GEOF
set timeout=0
set default=0
insmod all_video
insmod gfxterm
set gfxmode=auto
terminal_output gfxterm
menuentry "Edgine" {
    set gfxpayload=keep
    multiboot2 /boot/kernel.bin ${RDINIT}
    module2 /boot/initramfs.cpio initramfs
}
GEOF
    command -v grub2-mkrescue >/dev/null 2>&1 || return 1
    grub2-mkrescue -o other/build/x86_64/initramfs.iso "$idir" >/dev/null 2>&1
}

qemu_args_of() {
    local arch="$1"
    if [ "$arch" = "x86_64" ]; then
        echo "-M q35 -m 512 -smp $SMP -cdrom other/build/x86_64/initramfs.iso"
    else
        echo "-M virt,gic-version=3 -cpu max -m 512 -smp $SMP -kernel other/build/aarch64/kernel-aarch64.img -initrd other/build/aarch64/user/initramfs.cpio -append $RDINIT"
    fi
}

# 一次载体启动: 起 QEMU, 轮询关键判据, 全齐即提前收尾.
boot_and_check() {
    local arch="$1"
    local log="$LOG_DIR/initramfs_boot_${arch}.log"
    local image
    image="$(kernel_for_boot "$arch")"

    if [ ! -f "$image" ]; then
        err "[$arch] 引导产物缺失: $image"
        return 1
    fi
    command -v "$(qemu_of "$arch")" >/dev/null 2>&1 || {
        err "[$arch] 未找到 $(qemu_of "$arch")"
        return 1
    }

    : > "$log"
    # shellcheck disable=SC2046  # qemu_args_of 输出需按空格分词为多个参数
    "$(qemu_of "$arch")" $(qemu_args_of "$arch") \
        -serial "file:$log" -display none -no-reboot >/dev/null 2>&1 &
    local qpid=$!

    local marker_unpack="\[INITRAMFS\] Unpacked"
    local marker_carrier="init from /opt/edgine-test/bin/init-test"
    local marker_timerfd="\[TIMERFD\] PASS"
    local marker_uaccess="\[UACCESS\] PASS"
    local marker_thread="\[THREAD\] PASS"
    # D7 S1: set_tid_address 退出清理 —— 好指针清零唤醒, 只读坏指针静默.
    local marker_tidclear="\[TIDCLEAR\] PASS"
    # P8 msync 端到端: 共享文件页写回后重开读回, 短文件末页不扩页.
    local marker_msync="\[MSYNC\] PASS"
    # 判据取 init 父进程的聚合行 (`cwd+root` 两腿全过才打印). 不能只查
    # `[EXEC] PASS` —— 载荷每腿都会打印 `[EXEC] PASS: <腿> argv+envp+cwd`,
    # 首腿通过即会让轮询提前收尾, root 腿与聚合行随之被切掉 (假绿).
    local marker_exec="\[EXEC\] PASS: cwd+root"
    # W-7: 载体下 wasm 端到端 —— init fork + exec /opt/edgine-test/share/hello.wasm, 内核按 \0asm
    # 分派装载用户态 wasmi 运行时, 由它跑完模块, wstatus 0 才打印 PASS.
    local marker_wasm="\[WASM\] PASS:"
    # K-07b 批3: 载体 init 在睡醒后触发 EEVDF 观测导出, 命中 END 行且账目
    # 守恒即证明观测面在载体装载路径下同样可达.
    local marker_snap="\[SCHED\] SNAP END"
    local rc=1
    local _i
    # 日志含 NUL (内核日志与探针逐字符并发写串口), 必须 grep -a, 否则按二进制处理
    # 匹配行不输出.
    for _i in $(seq 1 $((TIMEOUT * 10))); do
        if grep -aq "$marker_carrier" "$log" && grep -aq "$marker_timerfd" "$log" \
            && grep -aq "$marker_uaccess" "$log" && grep -aq "$marker_thread" "$log" \
            && grep -aq "$marker_tidclear" "$log" && grep -aq "$marker_msync" "$log" \
            && grep -aq "$marker_exec" "$log" && grep -aq "$marker_snap" "$log"; then
            rc=0
            break
        fi
        kill -0 "$qpid" 2>/dev/null || break
        sleep 0.1
    done

    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true

    if ! grep -aq "$marker_unpack" "$log"; then
        err "[$arch] 未出现解包里程碑 '$marker_unpack' (日志: $log)"
        return 1
    fi
    local unpacked
    unpacked=$(grep -ao "Unpacked [0-9]\+" "$log" | tail -1 | cut -d' ' -f2)
    if [ -z "$unpacked" ] || [ "$unpacked" -lt "$MIN_UNPACKED" ]; then
        err "[$arch] 解包条目数不足: '${unpacked:-?}' < $MIN_UNPACKED (嵌套目录未落盘?)"
        return 1
    fi
    ok "[$arch] 解包里程碑: $unpacked 条目 (>= $MIN_UNPACKED)"

    if ! grep -aq "$marker_carrier" "$log"; then
        err "[$arch] 未出现载体里程碑 '$marker_carrier' —— PID 1 仍走内嵌 init.bin (日志: $log)"
        return 1
    fi
    ok "[$arch] PID 1 由载体加载: $(grep -a "$marker_carrier" "$log" | tail -1)"

    if ! grep -aq "$marker_thread" "$log"; then
        err "[$arch] 载体加载的 init 未打完线程组探针 '$marker_thread' (日志: $log)"
        return 1
    fi
    if ! grep -aq "$marker_timerfd" "$log"; then
        err "[$arch] 载体 init 未打完 timerfd e2e '$marker_timerfd' (日志: $log)"
        return 1
    fi
    ok "[$arch] timerfd e2e: $(grep -a "$marker_timerfd" "$log" | tail -1)"

    if ! grep -aq "$marker_uaccess" "$log"; then
        err "[$arch] 只读 TID uaccess 回归未通过 '$marker_uaccess' (日志: $log)"
        return 1
    fi
    ok "[$arch] uaccess 只读 TID: $(grep -a "$marker_uaccess" "$log" | tail -1)"

    if ! grep -aq "$marker_msync" "$log"; then
        err "[$arch] msync 端到端探针未通过 '$marker_msync' (日志: $log)"
        return 1
    fi
    ok "[$arch] msync 端到端: $(grep -a "$marker_msync" "$log" | tail -1)"

    ok "[$arch] 载体 init 运行判据: $(grep -a "$marker_thread" "$log" | tail -1)"

    if ! grep -aq "$marker_snap" "$log"; then
        err "[$arch] 载体 init 未触发 EEVDF 观测导出 '$marker_snap' (日志: $log)"
        return 1
    fi
    if ! grep -aq "conserve=ok" "$log" || grep -aq "conserve=BAD" "$log"; then
        err "[$arch] EEVDF 观测账目守恒判据失败 (期待 conserve=ok 且无 conserve=BAD)"
        return 1
    fi
    ok "[$arch] EEVDF 观测导出且账目守恒 (K-07b 批3)"

    if ! grep -aq "$marker_exec" "$log"; then
        err "[$arch] execve 运行时探针未通过 '$marker_exec' (日志: $log)"
        return 1
    fi
    # 失败行出现即红: 即便 PASS 行来自另一条腿, 单腿失败也不得被掩盖.
    if grep -aq "\[EXEC\] FAIL" "$log"; then
        err "[$arch] execve 运行时探针存在失败腿: $(grep -a "\[EXEC\] FAIL" "$log" | tail -1)"
        return 1
    fi
    ok "[$arch] execve 运行时判据: $(grep -a "$marker_exec" "$log" | tail -1)"

    if ! grep -aq "$marker_wasm" "$log"; then
        err "[$arch] wasm 载体探针未通过 '$marker_wasm' (日志: $log)"
        return 1
    fi
    if grep -aq "\[WASM\] FAIL" "$log"; then
        err "[$arch] wasm 载体探针失败: $(grep -a "\[WASM\] FAIL" "$log" | tail -1)"
        return 1
    fi
    ok "[$arch] wasm 进程级载体端到端通过 (W-7)"

    return "$rc"
}

FAILED=0
for arch in $ARCH_LIST; do
    echo "================================================================"
    info "[$arch] 出货默认构建 (boot-module 载体)..."
    # D4-e: 不切 KERNEL_FEATURES / KERNEL_NO_DEFAULT —— 零嵌入后 K-08 理由已消失,
    # 本腿直接跑出货默认镜像 (lockdep 常开), 载体链与默认配置同一次真启动覆盖.
    if ! make ARCH="$arch" all >"$LOG_DIR/initramfs_build_${arch}.log" 2>&1; then
        err "[$arch] 默认构建失败 (日志: $LOG_DIR/initramfs_build_${arch}.log)"
        FAILED=$((FAILED + 1))
        continue
    fi
    # x86_64: 组 GRUB module2 ISO (cpio 不再嵌入内核, 须由引导器作模块交付).
    if [ "$arch" = "x86_64" ]; then
        if ! prepare_x86_grub_iso; then
            err "[x86_64] GRUB module2 ISO 组包失败 (需 grub2-mkrescue)"
            FAILED=$((FAILED + 1))
            continue
        fi
    fi
    # S-6 防线③: 启动前先确认镜像内嵌的本架构用户态产物一致
    if ! python3 scripts/verify_image_arch.py --arch "$arch" \
        --image "$(kernel_artifact_of "$arch")" \
        --init "other/build/$arch/user/init.bin"; then
        err "[$arch] 镜像架构自检未通过 — 拒绝在不可信镜像上跑门禁"
        FAILED=$((FAILED + 1))
        continue
    fi
    if ! boot_and_check "$arch"; then
        FAILED=$((FAILED + 1))
    fi
done

# D4-e: 本腿构建的就是出货默认镜像, 无 feature 切换 ⇒ 无需尾部复原.

echo "================================================================"
if [ "$FAILED" -ne 0 ]; then
    err "initramfs 载体腿失败: $FAILED 项 (K-07b 批1)"
    exit 1
fi
ok "initramfs 载体腿全部通过 (K-07b 批1)"
exit 0
