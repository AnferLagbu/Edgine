#!/bin/bash
# ============================================================================
# g1_external_test.sh — G1 发布门槛: 外部静态 musl 单线程程序闭环 (x86_64)
#
# 判据 (docs/report/kernel-0.1-milestone.md §一 / v0.1-release-closure.md §0.1):
#   非本项目编写的单线程静态程序, 由内核 execve 装载, 完成
#   write / brk / mmap / read / write / close / pipe / fork / wait4 / exit_group,
#   以及一次真实 mount 后的 open/read; 全程无 panic、无假成功.
#
# 做法:
#   1. 用仓库外 Zig 工具链 (ZIG_BIN 或 PATH 中的 zig) 编译
#      scripts/fixtures/g1_external_probe.c -> x86_64-linux-musl 静态 ELF;
#   2. 复制本架构 user 产物目录, 仅把 opt/edgine-test/bin/exectest 换成外部探针, 重打 cpio;
#   3. 以该 cpio 组 G1 专用 GRUB module2 ISO (不碰共享 boot_module.iso);
#   4. QEMU 启动, 由 init 的现有 exec 双腿 (cwd / chroot-root) 各执行一次探针;
#   5. fail-closed 断言: 每条腿都出现 [G1] PASS, 且无 [G1] FAIL / panic;
#   6. 保留串口日志、探针哈希/文件类型/工具链版本供发布证据引用.
#
# 用法:
#   ZIG_BIN=/path/to/zig scripts/g1_external_test.sh
#   G1_TIMEOUT=120 scripts/g1_external_test.sh
# 退出: 0 = G1 PASS; 非 0 = FAIL (日志路径与首条失败行已打印).
# ============================================================================
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT" || exit 1

ARCH="${G1_ARCH:-x86_64}"
OUT="$ROOT/other/build/g1"
SRC="$ROOT/scripts/fixtures/g1_external_probe.c"
ZIG_BIN="${ZIG_BIN:-}"
if [ -z "$ZIG_BIN" ]; then
    ZIG_BIN="$(command -v zig || true)"
fi
if [ -z "$ZIG_BIN" ] || [ ! -x "$ZIG_BIN" ]; then
    echo "[G1] FAIL: 未找到 zig; 设 ZIG_BIN 指向仓库外 Zig 0.13 工具链" >&2
    exit 2
fi

mkdir -p "$OUT"
BIN="$OUT/g1_probe_${ARCH}"
CPIO="$OUT/initramfs-g1-${ARCH}.cpio"
ISO="$OUT/g1_external-${ARCH}.iso"
LOG="$OUT/g1_serial-${ARCH}.log"
META="$OUT/g1_probe_${ARCH}.meta"

echo "[G1] zig: $("$ZIG_BIN" version)"
echo "[G1] 编译外部静态 musl 探针 ($ARCH)..."
if ! "$ZIG_BIN" cc -target "${ARCH}-linux-musl" -static -O2 -s \
        -Wall -Wextra -Werror -o "$BIN" "$SRC"; then
    echo "[G1] FAIL: 外部探针编译失败" >&2
    exit 2
fi

{
    echo "zig_version=$("$ZIG_BIN" version)"
    echo "target=${ARCH}-linux-musl"
    echo "compile=$ZIG_BIN cc -target ${ARCH}-linux-musl -static -O2 -s -Wall -Wextra -Werror"
    echo "size=$(stat -c %s "$BIN")"
    echo "sha256=$(sha256sum "$BIN" | awk '{print $1}')"
    echo "file=$(file -b "$BIN")"
} | tee "$META"

USER_DIR="$ROOT/other/build/$ARCH/user"
KERNEL="$ROOT/other/build/$ARCH/kernel.bin"
if [ "$ARCH" = "x86_64" ]; then
    KERNEL="$ROOT/other/build/$ARCH/kernel.bin"
else
    KERNEL="$ROOT/other/build/$ARCH/kernel-aarch64.img"
fi
if [ ! -d "$USER_DIR" ] || [ ! -f "$KERNEL" ]; then
    echo "[G1] FAIL: 缺少 $ARCH 基线产物; 先 make ARCH=$ARCH all" >&2
    exit 2
fi

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/g1-stage.XXXXXX")"
IDIR="$(mktemp -d "${TMPDIR:-/tmp}/g1-iso.XXXXXX")"
cleanup() { rm -rf "$STAGE" "$IDIR"; }
trap cleanup EXIT

cp -a "$USER_DIR/." "$STAGE/"
cp "$BIN" "$STAGE/exectest.bin"

echo "[G1] 重打注入外部探针的 initramfs..."
if ! python3 scripts/make_initramfs_cpio.py --arch "$ARCH" --selftest-payload --src "$STAGE" --out "$CPIO" >"$OUT/cpio-${ARCH}.log" 2>&1; then
    echo "[G1] FAIL: cpio 重打失败 (见 $OUT/cpio-${ARCH}.log)" >&2
    exit 2
fi

if [ "$ARCH" = "x86_64" ]; then
    mkdir -p "$IDIR/boot/grub"
    cp "$KERNEL" "$IDIR/boot/kernel.bin"
    cp "$CPIO" "$IDIR/boot/initramfs.cpio"
    cat > "$IDIR/boot/grub/grub.cfg" <<'GEOF'
set timeout=0
set default=0
insmod all_video
insmod gfxterm
set gfxmode=auto
terminal_output gfxterm
menuentry "Edgine" {
    set gfxpayload=keep
    multiboot2 /boot/kernel.bin
    module2 /boot/initramfs.cpio initramfs
}
GEOF
    command -v grub2-mkrescue >/dev/null 2>&1 || { echo "[G1] FAIL: 缺 grub2-mkrescue" >&2; exit 2; }
    if ! grub2-mkrescue -o "$ISO" "$IDIR" >"$OUT/grub-${ARCH}.log" 2>&1; then
        echo "[G1] FAIL: ISO 组包失败 (见 $OUT/grub-${ARCH}.log)" >&2
        exit 2
    fi
    QEMU_ARGS=(-m 512 -smp 2 -cdrom "$ISO")
else
    QEMU_ARGS=(-M virt,gic-version=3 -cpu max -m 512 -smp 2 -kernel "$KERNEL" -initrd "$CPIO")
fi

TIMEOUT_S="${G1_TIMEOUT:-90}"
echo "[G1] QEMU $ARCH 启动 (timeout=${TIMEOUT_S}s)..."
rm -f "$LOG"
timeout "$TIMEOUT_S" qemu-system-"$ARCH" \
    -serial "file:${LOG}" \
    -display none \
    -no-reboot \
    "${QEMU_ARGS[@]}" >/dev/null 2>&1 || true
if [ ! -s "$LOG" ]; then
    echo "[G1] FAIL: 串口日志为空" >&2
    exit 1
fi

PASS_COUNT="$(grep -c '^\[G1\] PASS: external-static-musl' "$LOG" || true)"
FAIL_LINES="$(grep -n '^\[G1\] FAIL' "$LOG" || true)"
EXEC_LINE="$(grep -n '^\[EXEC\] PASS' "$LOG" || true)"
PANIC_LINES="$(grep -nE 'panic|PANIC|kernel BUG|BUG:' "$LOG" || true)"

echo "[G1] 串口 $(wc -l < "$LOG") 行; [G1] PASS=$PASS_COUNT"
echo "[G1] 日志: $LOG"
echo "[G1] 探针: SHA256 $(sha256sum "$BIN" | awk '{print $1}') size=$(stat -c %s "$BIN")"
if [ -n "$FAIL_LINES" ]; then
    echo "$FAIL_LINES" | sed 's/^/[G1] 失败行 /' >&2
fi

if [ "$PASS_COUNT" -ge 2 ] && [ -n "$EXEC_LINE" ] && [ -z "$FAIL_LINES" ] && [ -z "$PANIC_LINES" ]; then
    echo "[G1] PASS: external-static-musl loop (2/2 legs)"
    exit 0
fi

echo "[G1] FAIL: pass=$PASS_COUNT exec='$EXEC_LINE' fail='$FAIL_LINES' panic='$PANIC_LINES'" >&2
exit 1
