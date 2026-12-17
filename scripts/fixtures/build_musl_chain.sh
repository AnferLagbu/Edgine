#!/bin/sh
# 重新生成 LC-1-d 的 musl 多级 NEEDED 链夹具（不参与 CI 默认构建）。
#
# 需要 Zig 0.13 安装树（只借它的 musl 头文件、crt 源与 lld）：
#   ZIG=/path/to/zig-linux-x86_64-0.13.0/zig \
#   ZIG_ROOT=/path/to/zig-linux-x86_64-0.13.0 \
#   sh scripts/fixtures/build_musl_chain.sh
#
# 生成：
#   musl_chain         主程序，NEEDED=libone.so
#   libone.so          一级库，NEEDED=libtwo.so，返回 1 + libtwo
#   libtwo.so          二级库，NEEDED=libc.musl-*.so.1，返回 100
#   libone_override.so / libtwo_override.so
#                      与默认库同 SONAME 的覆盖副本（2 + 200），供
#                      LD_LIBRARY_PATH=/opt/lc1d/override 时装载
#
# 主程序链接本目录已有的 Alpine musl loader/libc 副本；库与主程序都只保留
# 最小 NEEDED，不把 Zig 或构建期网络带入 CI。
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ZIG=${ZIG:?set ZIG to the Zig 0.13 binary}
ZIG_ROOT=${ZIG_ROOT:?set ZIG_ROOT to the Zig 0.13 installation root}
work=${TMPDIR:-/tmp}/edgine-musl-chain.$$
trap 'rm -rf "$work"' EXIT INT TERM
mkdir -p "$work"

compile_c() {
    target=$1
    src=$2
    obj=$3
    shift 3
    "$ZIG" cc -target "$target" -fPIC -fno-builtin "$@" -c "$src" -o "$obj"
}

build_one() {
    arch=$1
    target=$2
    loader=$3
    fixture=$here/dynamic-musl-$arch
    libc="$fixture/libc.musl-$arch.so.1"

    # 默认二级库：只 NEEDED libc，返回值 100。
    compile_c "$target" "$fixture/libchain_two.c" "$work/libtwo-default-$arch.o" \
        -DCHAIN_TWO=100
    "$ZIG" ld.lld -shared -s -soname libtwo.so \
        -o "$fixture/libtwo.so" "$work/libtwo-default-$arch.o" "$libc"

    # 默认一级库：NEEDED libtwo.so，返回值 1 + 100 = 101。
    compile_c "$target" "$fixture/libchain_one.c" "$work/libone-default-$arch.o" \
        -DCHAIN_ONE=1
    "$ZIG" ld.lld -shared -s -soname libone.so \
        -o "$fixture/libone.so" "$work/libone-default-$arch.o" \
        "$fixture/libtwo.so"

    # LD_LIBRARY_PATH 覆盖副本：同 SONAME，但返回值 2 + 200 = 202。
    compile_c "$target" "$fixture/libchain_two.c" "$work/libtwo-override-$arch.o" \
        -DCHAIN_TWO=200
    "$ZIG" ld.lld -shared -s -soname libtwo.so \
        -o "$fixture/libtwo_override.so" "$work/libtwo-override-$arch.o" "$libc"
    compile_c "$target" "$fixture/libchain_one.c" "$work/libone-override-$arch.o" \
        -DCHAIN_ONE=2
    "$ZIG" ld.lld -shared -s -soname libone.so \
        -o "$fixture/libone_override.so" "$work/libone-override-$arch.o" \
        "$fixture/libtwo_override.so"

    # 主程序：PIE + PT_INTERP，只直接 NEEDED libc 与 libone。
    "$ZIG" cc -target "$target" -c "$ZIG_ROOT/lib/libc/musl/crt/Scrt1.c" \
        -o "$work/Scrt1-$arch.o" \
        -D'hidden=__attribute__((visibility("hidden")))' \
        -D'weak=__attribute__((weak))' \
        -I"$ZIG_ROOT/lib/libc/musl/src/internal" \
        -I"$ZIG_ROOT/lib/libc/musl/arch/$arch" \
        -I"$ZIG_ROOT/lib/libc/musl/include"
    "$ZIG" cc -target "$target" -c "$fixture/musl_chain.c" \
        -o "$work/musl_chain-$arch.o" \
        -I"$ZIG_ROOT/lib/libc/musl/include"
    "$ZIG" ld.lld -s -pie --dynamic-linker="/lib/$loader" \
        -o "$fixture/musl_chain" \
        "$work/Scrt1-$arch.o" "$work/musl_chain-$arch.o" \
        "$libc" "$fixture/libone.so"

    chmod 755 "$fixture/musl_chain" "$fixture/libone.so" "$fixture/libtwo.so" \
        "$fixture/libone_override.so" "$fixture/libtwo_override.so"
}

build_one x86_64 x86_64-linux-musl ld-musl-x86_64.so.1
build_one aarch64 aarch64-linux-musl ld-musl-aarch64.so.1

echo "已生成 LC-1-d 夹具；请更新两个 fixture 目录的 SHA256SUMS。"