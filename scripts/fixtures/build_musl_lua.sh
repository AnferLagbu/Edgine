#!/bin/sh
# 重新生成 LC-1-c 的真实 Lua 5.4 动态解释器（不参与 CI 默认构建）。
#
# 只使用 Lua 源码的 portable C 路径：-DLUA_USE_POSIX，不启用 readline 与
# dlopen，因此产物只 NEEDED libc.musl-*.so.1，把 LC-1-c 的失败面留在真实
# 解释器/VFS/内存，而不是额外库搜索；多库链留给 LC-1-d。
#
# 需要 Zig 0.13 安装树，以及解压后的 Lua 5.4.6 源码：
#   ZIG=/path/to/zig-linux-x86_64-0.13.0/zig \
#   ZIG_ROOT=/path/to/zig-linux-x86_64-0.13.0 \
#   LUA_SRC=/path/to/lua-5.4.6/src \
#   sh scripts/fixtures/build_musl_lua.sh
#
# 上游源码：https://www.lua.org/ftp/lua-5.4.6.tar.gz
# 源码 sha256: 7d5ea1b9cb6aa0b59ca3dde1c6adcb57ef83a1ba8e5432c0ecd06bf439b3ad88
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ZIG=${ZIG:?set ZIG to the Zig 0.13 binary}
ZIG_ROOT=${ZIG_ROOT:?set ZIG_ROOT to the Zig 0.13 installation root}
LUA_SRC=${LUA_SRC:?set LUA_SRC to the Lua 5.4.6 src directory}
work=${TMPDIR:-/tmp}/edgine-musl-lua.$$
trap 'rm -rf "$work"' EXIT INT TERM
mkdir -p "$work"

build_one() {
    arch=$1
    target=$2
    loader=$3
    fixture=$here/dynamic-musl-$arch

    "$ZIG" cc -target "$target" -c "$ZIG_ROOT/lib/libc/musl/crt/Scrt1.c" \
        -o "$work/Scrt1-$arch.o" \
        -D'hidden=__attribute__((visibility("hidden")))' \
        -D'weak=__attribute__((weak))' \
        -I"$ZIG_ROOT/lib/libc/musl/src/internal" \
        -I"$ZIG_ROOT/lib/libc/musl/arch/$arch" \
        -I"$ZIG_ROOT/lib/libc/musl/include"
    mkdir -p "$work/obj-$arch"
    for source in "$LUA_SRC"/*.c; do
        base=$(basename "$source" .c)
        # luac 有独立 main，不能和 lua.c 同时进入解释器映像.
        [ "$base" = luac ] && continue
        "$ZIG" cc -target "$target" -O2 -fPIE -DLUA_USE_POSIX \
            -I"$LUA_SRC" -c "$source" -o "$work/obj-$arch/$base.o"
    done
    "$ZIG" ld.lld -s -pie --dynamic-linker="/lib/$loader" \
        -o "$fixture/lua" \
        "$work/Scrt1-$arch.o" "$work"/obj-"$arch"/*.o \
        "$fixture/libc.musl-$arch.so.1"
    chmod 755 "$fixture/lua"
}

build_one x86_64 x86_64-linux-musl ld-musl-x86_64.so.1
build_one aarch64 aarch64-linux-musl ld-musl-aarch64.so.1

echo "已生成 lua；请更新两个 fixture 目录的 SHA256SUMS。"
