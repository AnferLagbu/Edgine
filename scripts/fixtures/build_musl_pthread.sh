#!/bin/sh
# 重新生成 LC-1-a 的真实 musl pthread 探针（不参与 CI 默认构建）。
#
# 需要 Zig 0.13 安装树（只借它的 musl 头文件、crt 源与 lld）：
#   ZIG=/path/to/zig-linux-x86_64-0.13.0/zig \
#   ZIG_ROOT=/path/to/zig-linux-x86_64-0.13.0 \
#   sh scripts/fixtures/build_musl_pthread.sh
#
# 说明：目标 libc 不重新编译，直接链接本目录已有的 Alpine musl
# loader/libc 副本；因此产物与运行时 fixture 的字节契约保持一致。
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ZIG=${ZIG:?set ZIG to the Zig 0.13 binary}
ZIG_ROOT=${ZIG_ROOT:?set ZIG_ROOT to the Zig 0.13 installation root}
work=${TMPDIR:-/tmp}/edgine-musl-pthread.$$
trap 'rm -rf "$work"' EXIT INT TERM
mkdir -p "$work"

build_one() {
    arch=$1
    target=$2
    loader=$3
    fixture=$here/dynamic-musl-$arch

    "$ZIG" cc -target "$target" -c "$ZIG_ROOT/lib/libc/musl/crt/Scrt1.c" \
        -o "$work/Scrt1.o" \
        -D'hidden=__attribute__((visibility("hidden")))' \
        -D'weak=__attribute__((weak))' \
        -I"$ZIG_ROOT/lib/libc/musl/src/internal" \
        -I"$ZIG_ROOT/lib/libc/musl/arch/$arch" \
        -I"$ZIG_ROOT/lib/libc/musl/include"
    "$ZIG" cc -target "$target" -c "$fixture/musl_pthread.c" \
        -o "$work/musl_pthread.o" \
        -I"$ZIG_ROOT/lib/libc/musl/include"
    "$ZIG" ld.lld -s -pie --dynamic-linker="/lib/$loader" \
        -o "$fixture/musl_pthread" \
        "$work/Scrt1.o" "$work/musl_pthread.o" \
        "$fixture/libc.musl-$arch.so.1"
    chmod 755 "$fixture/musl_pthread"
}

build_one x86_64 x86_64-linux-musl ld-musl-x86_64.so.1
build_one aarch64 aarch64-linux-musl ld-musl-aarch64.so.1

echo "已生成 musl_pthread；请更新两个 fixture 目录的 SHA256SUMS。"
