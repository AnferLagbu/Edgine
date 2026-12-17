#!/bin/sh
# 重新生成 LC-2-d glibc 多库与 loader 搜索链夹具（不参与 CI 默认构建）。
#
# 需要：
#   CROSS_CC              aarch64 交叉 gcc（如 Fedora gcc-aarch64-linux-gnu）
#   CROSS_SYSROOT         Debian arm64 sysroot（含 libc6-dev 与 libm.so.6）
#   CROSS_TOOLS           可选：含 aarch64 as/ld 软链的目录
#   AARCH64_LIBZ          Debian arm64 libz1g 的 libz.so.1 实体文件
#   ARM64_LDCONFIG        Debian arm64 libc-bin 的 ldconfig 二进制
#
# 示例：
#   CROSS_CC=/tmp/lc2a-cross/usr/bin/aarch64-linux-gnu-gcc \
#   CROSS_SYSROOT=/tmp/lc2a-sysroot \
#   CROSS_TOOLS=/tmp/lc2a-tools \
#   AARCH64_LIBZ=/tmp/lc2d-extract/zlib/usr/lib/aarch64-linux-gnu/libz.so.1.3.1 \
#   ARM64_LDCONFIG=/tmp/lc2d-extract/libcbin/usr/sbin/ldconfig \
#   sh scripts/fixtures/build_glibc_search.sh
#
# 生成两个 fixture 目录下的：
#   glibc_search / glibc_runpath / glibc_rpath / glibc_cache
#   libm.so.6 / libz.so.1
#   liblc2d_{leaf,mid,top,cache}.so / liblc2d_route{,_runpath,_override}.so
#   ld.so.cache（只登记 /opt/lc2d/cachelib/liblc2d_cache.so，不登记默认路径库）
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${CROSS_CC:?set CROSS_CC to the aarch64 cross gcc}"
: "${CROSS_SYSROOT:?set CROSS_SYSROOT to the Debian arm64 sysroot}"
: "${AARCH64_LIBZ:?set AARCH64_LIBZ to arm64 libz.so.1 file}"
: "${ARM64_LDCONFIG:?set ARM64_LDCONFIG to arm64 ldconfig binary}"

src=$here/dynamic-glibc-x86_64
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

build_one() {
    _arch=$1
    _cc=$2
    _out=$3
    _interp=$4
    _flags=$5
    _libm=$6
    _libz=$7
    _libdir=$8
    _common="-O2 -Wall -Wextra -s -fPIC -fno-stack-protector -shared -nostdlib -Wl,--build-id=none"
    _loader=$(basename "$_interp")
    mkdir -p "$_out"

    # 真实 libm / libz 副本；单架构各一份，由 loader 默认路径解析.
    cp -L "$_libm" "$_out/libm.so.6"
    cp -L "$_libz" "$_out/libz.so.1"

    # 默认路径上的三级 NEEDED 链：top -> mid -> leaf.
    $_cc $_flags $_common -Wl,-soname,liblc2d_leaf.so \
        "$src/liblc2d_leaf.c" -o "$_out/liblc2d_leaf.so"
    $_cc $_flags $_common -Wl,-soname,liblc2d_mid.so \
        "$src/liblc2d_mid.c" -L"$_out" \
        -Wl,--no-as-needed -Wl,-l:liblc2d_leaf.so -Wl,--as-needed \
        -o "$_out/liblc2d_mid.so"
    $_cc $_flags $_common -Wl,-soname,liblc2d_top.so \
        "$src/liblc2d_top.c" -L"$_out" \
        -Wl,--no-as-needed -Wl,-l:liblc2d_mid.so -Wl,--as-needed \
        -o "$_out/liblc2d_top.so"

    # 同一 SONAME 的三份判别副本：默认路径 201 / RUNPATH 301 / override 401.
    $_cc $_flags $_common -DROUTE_VALUE=201 \
        -Wl,-soname,liblc2d_route.so \
        "$src/liblc2d_route.c" -o "$_out/liblc2d_route.so"
    $_cc $_flags $_common -DROUTE_VALUE=301 \
        -Wl,-soname,liblc2d_route.so \
        "$src/liblc2d_route.c" -o "$_out/liblc2d_route_runpath.so"
    $_cc $_flags $_common -DROUTE_VALUE=401 \
        -Wl,-soname,liblc2d_route.so \
        "$src/liblc2d_route.c" -o "$_out/liblc2d_route_override.so"

    # 只登记在 ld.so.cache 的库.
    $_cc $_flags $_common -Wl,-soname,liblc2d_cache.so \
        "$src/liblc2d_cache.c" -o "$_out/liblc2d_cache.so"

    # glibc_search: 无 RPATH/RUNPATH，直接 NEEDED libm/libz/top.
    $_cc $_flags -O2 -Wall -Wextra -s -fPIE -pie -Wl,--build-id=none \
        -Wl,--dynamic-linker="$_interp" \
        "$src/glibc_search.c" -L"$_out" -Wl,-rpath-link,"$_out" \
        -Wl,--no-as-needed \
        -Wl,-l:libm.so.6 -Wl,-l:libz.so.1 -Wl,-l:liblc2d_top.so \
        -Wl,--as-needed -o "$_out/glibc_search"

    # glibc_runpath: DT_RUNPATH=/opt/lc2d/runpath（LD_LIBRARY_PATH 可覆盖）.
    $_cc $_flags -O2 -Wall -Wextra -s -fPIE -pie -Wl,--build-id=none \
        -Wl,--dynamic-linker="$_interp" \
        "$src/glibc_runpath.c" -L"$_out" -Wl,--no-as-needed \
        -Wl,-l:liblc2d_route.so -Wl,--as-needed \
        -Wl,-rpath,/opt/lc2d/runpath -Wl,--enable-new-dtags \
        -o "$_out/glibc_runpath"

    # glibc_rpath: 传统 DT_RPATH=/opt/lc2d/runpath（优先于 LD_LIBRARY_PATH）.
    $_cc $_flags -O2 -Wall -Wextra -s -fPIE -pie -Wl,--build-id=none \
        -Wl,--dynamic-linker="$_interp" \
        "$src/glibc_rpath.c" -L"$_out" -Wl,--no-as-needed \
        -Wl,-l:liblc2d_route.so -Wl,--as-needed \
        -Wl,-rpath,/opt/lc2d/runpath -Wl,--disable-new-dtags \
        -o "$_out/glibc_rpath"

    # glibc_cache: 只 NEEDED cache 库，无任何 RPATH/RUNPATH.
    $_cc $_flags -O2 -Wall -Wextra -s -fPIE -pie -Wl,--build-id=none \
        -Wl,--dynamic-linker="$_interp" \
        "$src/glibc_cache.c" -L"$_out" -Wl,--no-as-needed \
        -Wl,-l:liblc2d_cache.so -Wl,--as-needed \
        -o "$_out/glibc_cache"

    # 生成只含 cache 库条目的 /etc/ld.so.cache：暂存根只放 libc、loader
    # 与 cachelib，不把 libm/libz/chain/route 写进 cache，确保默认路径与
    # RUNPATH 场景不靠 cache 伪装命中.
    _stage=$work/cache-root-$_arch
    mkdir -p "$_stage/$_libdir" "$_stage/opt/lc2d/cachelib" "$_stage/etc"
    cp "$_out/libc.so.6" "$_stage/$_libdir/"
    cp "$_out/$_loader" "$_stage/$_libdir/"
    cp "$_out/liblc2d_cache.so" "$_stage/opt/lc2d/cachelib/"
    printf '/opt/lc2d/cachelib\n' > "$_stage/etc/ld.so.conf"
    if [ "$_arch" = "x86_64" ]; then
        ldconfig -r "$_stage" -X >/dev/null
    else
        qemu-aarch64-static -L "$CROSS_SYSROOT" "$ARM64_LDCONFIG" \
            -r "$_stage" -X >/dev/null
    fi
    cp "$_stage/etc/ld.so.cache" "$_out/ld.so.cache"

    chmod 755 "$_out/glibc_search" "$_out/glibc_runpath" "$_out/glibc_rpath" \
        "$_out/glibc_cache" "$_out"/liblc2d_*.so
}

build_one x86_64 gcc "$here/dynamic-glibc-x86_64" \
    "/lib64/ld-linux-x86-64.so.2" "" \
    "/lib64/libm.so.6" "/lib64/libz.so.1" "/lib64"

s=$CROSS_SYSROOT
cross_flags="--sysroot=$s -isystem $s/usr/include/aarch64-linux-gnu -B$s/usr/lib/aarch64-linux-gnu -L$s/usr/lib/aarch64-linux-gnu -fno-link-libatomic"
PATH="${CROSS_TOOLS:+$CROSS_TOOLS:}$PATH" \
    build_one aarch64 "$CROSS_CC" "$here/dynamic-glibc-aarch64" \
        "/lib/ld-linux-aarch64.so.1" "$cross_flags" \
        "$s/usr/lib/aarch64-linux-gnu/libm.so.6" "$AARCH64_LIBZ" "/lib"

echo "已生成 LC-2-d glibc 搜索链夹具；请更新两个 fixture 目录的 SHA256SUMS。"