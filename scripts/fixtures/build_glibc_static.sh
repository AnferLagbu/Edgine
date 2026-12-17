#!/bin/sh
# 重新生成 LC-2-a 静态 glibc 夹具（不参与 CI 默认构建）。
#
# 需要：
#   X86_64_STATIC_LIB_DIR 指向含 x86_64 glibc `libc.a` 的目录
#                         （例如解包 Fedora glibc-static 后的 `usr/lib64`）
#   CROSS_CC              aarch64 交叉 gcc（如 Fedora gcc-aarch64-linux-gnu）
#   CROSS_SYSROOT         Debian arm64 sysroot（含 libc6-dev 的 crt1.o/libc.a）
#   CROSS_TOOLS           可选：含 `as`/`ld` 软链的目录；Fedora 交叉 gcc 在
#                         解包树中需要它来命中 aarch64 binutils
#
# 示例：
#   X86_64_STATIC_LIB_DIR=/tmp/lc2a-static-x64/usr/lib64 \
#   CROSS_CC=/tmp/lc2a-cross/usr/bin/aarch64-linux-gnu-gcc \
#   CROSS_SYSROOT=/tmp/lc2a-sysroot \
#   CROSS_TOOLS=/tmp/lc2a-tools \
#   sh scripts/fixtures/build_glibc_static.sh
#
# 生成两个夹具目录下的 `glibc_static`（静态 ET_EXEC，无 PT_INTERP/PT_DYNAMIC）。
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${X86_64_STATIC_LIB_DIR:?set X86_64_STATIC_LIB_DIR to the directory containing x86_64 libc.a}"
: "${CROSS_CC:?set CROSS_CC to the aarch64 cross gcc}"
: "${CROSS_SYSROOT:?set CROSS_SYSROOT to the Debian arm64 sysroot}"

src=$here/dynamic-glibc-x86_64/glibc_static.c

LIBRARY_PATH="$X86_64_STATIC_LIB_DIR" \
    gcc -O2 -Wall -Wextra -static -s -no-pie -Wl,--build-id=none \
        "$src" -o "$here/dynamic-glibc-x86_64/glibc_static"

s=$CROSS_SYSROOT
PATH="${CROSS_TOOLS:+$CROSS_TOOLS:}$PATH" \
    "$CROSS_CC" --sysroot="$s" \
        -isystem "$s/usr/include/aarch64-linux-gnu" \
        -B"$s/usr/lib/aarch64-linux-gnu" \
        -L"$s/usr/lib/aarch64-linux-gnu" \
        -fno-link-libatomic \
        -O2 -Wall -Wextra -static -s -no-pie -Wl,--build-id=none \
        "$src" -o "$here/dynamic-glibc-aarch64/glibc_static"

chmod 755 "$here/dynamic-glibc-x86_64/glibc_static" \
    "$here/dynamic-glibc-aarch64/glibc_static"
echo "已生成 LC-2-a 静态 glibc 夹具；请更新两个 fixture 目录的 SHA256SUMS。"