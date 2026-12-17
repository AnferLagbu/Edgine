#!/bin/sh
# 重新生成 LC-2-c glibc 小型用户态夹具（不参与 CI 默认构建）。
#
# 需要：
#   LC2C_DEBS_DIR  含 Debian trixie amd64 / arm64 .deb 的目录：
#                  coreutils、bash、python3.13-minimal、libpython3.13-minimal、
#                  libpython3.13-stdlib、libtinfo6、libselinux1、libcap2、
#                  libacl1、libattr1、libpcre2-8-0、libexpat1
#   ar / tar       解包 .deb（不依赖 dpkg-deb）
#
# 示例：
#   LC2C_DEBS_DIR=/tmp/lc2c-debs sh scripts/fixtures/build_glibc_lc2c.sh
#
# 产物布局（每个架构一个目录，模拟 guest 内的 FHS 路径）：
#   scripts/fixtures/lc2c-glibc-x86_64/{bin,lib64,usr}
#   scripts/fixtures/lc2c-glibc-aarch64/{bin,lib,usr}
#   - bin/{ls,cat,cp,mv,rm,bash}：Debian 13 (trixie) 发行版原包二进制
#   - usr/bin/python3.13：Debian 13 python3.13-minimal 主程序（静态链入 libpython）
#   - usr/lib/python3.13/：python3.13 -c 所需的 stdlib 子集（22 个 .py 源文件）
#   - lib64|lib/：coreutils/bash/python 的 Debian 闭包依赖（7 个 .so）
#
# libc.so.6 / ld-linux / libm.so.6 / libz.so.1 复用 dynamic-glibc-<arch> 既有夹具；
# 本目录不重复收录，也不改写既有 SHA256SUMS。
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${LC2C_DEBS_DIR:?set LC2C_DEBS_DIR to the directory containing Debian trixie .deb files}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# 从包文件名前缀与架构后缀定位 .deb；缺包即失败，避免静默生成残缺夹具.
find_deb() {
    _pkg=$1
    _arch=$2
    set -- "$LC2C_DEBS_DIR/${_pkg}_"*"_${_arch}.deb"
    [ -f "$1" ] || { echo "缺少 Debian 包: ${_pkg} (${_arch})" >&2; exit 1; }
    printf '%s\n' "$1"
}

extract_arch() {
    _arch=$1
    _out=$work/$_arch
    mkdir -p "$_out"
    for _pkg in coreutils bash python3.13-minimal libpython3.13-minimal \
        libpython3.13-stdlib libtinfo6 libselinux1 libcap2 libacl1 libattr1 \
        libpcre2-8-0 libexpat1; do
        _deb=$(find_deb "$_pkg" "$_arch")
        _tmp=$work/deb-$_arch-$_pkg
        mkdir -p "$_tmp"
        (cd "$_tmp" && ar x "$_deb" && tar -xf data.tar.* -C "$_out")
        rm -rf "$_tmp"
    done
}

# python3.13 -c 'import math,json,os; ...' 启动与运行所需的最小 stdlib 源文件.
# 由 Debian libpython3.13-stdlib 中按 -v 导入轨迹裁得；架构无关，两架构共用同一列表.
PY_STDLIB_FILES='collections/__init__.py
copyreg.py
encodings/aliases.py
encodings/__init__.py
encodings/utf_8.py
enum.py
functools.py
json/decoder.py
json/encoder.py
json/__init__.py
json/scanner.py
keyword.py
linecache.py
operator.py
os.py
reprlib.py
re/_casefix.py
re/_compiler.py
re/_constants.py
re/__init__.py
re/_parser.py
types.py'

# 7 个闭包依赖库（libc / loader / libm / libz 在 dynamic-glibc-<arch> 已存在）.
EXTRA_LIBS='libselinux.so.1
libcap.so.2
libacl.so.1
libattr.so.1
libpcre2-8.so.0
libtinfo.so.6
libexpat.so.1'

copy_arch() {
    _arch=$1
    _debian_arch=$2
    _libdir_name=$3
    _src=$work/$_debian_arch
    _out=$here/lc2c-glibc-$_arch
    _debian_lib=$_src/usr/lib/$_libdir_name
    _guest_lib=$([ "$_arch" = x86_64 ] && echo lib64 || echo lib)

    rm -rf "$_out"
    mkdir -p "$_out/bin" "$_out/usr/bin" "$_out/usr/lib/python3.13" "$_out/$_guest_lib"

    for _name in ls cat cp mv rm bash; do
        cp "$_src/usr/bin/$_name" "$_out/bin/$_name"
        chmod 755 "$_out/bin/$_name"
    done
    cp "$_src/usr/bin/python3.13" "$_out/usr/bin/python3.13"
    chmod 755 "$_out/usr/bin/python3.13"

    for _lib in $EXTRA_LIBS; do
        [ -f "$_debian_lib/$_lib" ] || {
            echo "缺少依赖库: $_debian_lib/$_lib" >&2
            exit 1
        }
        cp "$_debian_lib/$_lib" "$_out/$_guest_lib/$_lib"
    done

    for _rel in $PY_STDLIB_FILES; do
        _dir=$(dirname "$_out/usr/lib/python3.13/$_rel")
        mkdir -p "$_dir"
        cp "$_src/usr/lib/python3.13/$_rel" "$_out/usr/lib/python3.13/$_rel"
    done

    (cd "$_out" && find bin "$_guest_lib" usr -type f -print \
        | LC_ALL=C sort | xargs sha256sum > SHA256SUMS)
}

extract_arch amd64
extract_arch arm64
copy_arch x86_64 amd64 x86_64-linux-gnu
copy_arch aarch64 arm64 aarch64-linux-gnu

echo "已生成 LC-2-c 双架构 glibc 小型用户态夹具；SHA256SUMS 已同步。"
