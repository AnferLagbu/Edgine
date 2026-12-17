#!/bin/sh
# 重新生成 LC-2-b glibc dlopen 夹具（不参与 CI 默认构建）。
#
# 需要：
#   CROSS_CC       aarch64 交叉 gcc（如 Fedora gcc-aarch64-linux-gnu）
#   CROSS_SYSROOT  Debian arm64 sysroot（含 libc6-dev 的头文件与库）
#   CROSS_TOOLS    可选：含 aarch64 as/ld 软链的目录
#
# 示例：
#   CROSS_CC=/tmp/lc2a-cross/usr/bin/aarch64-linux-gnu-gcc \
#   CROSS_SYSROOT=/tmp/lc2a-sysroot \
#   CROSS_TOOLS=/tmp/lc2a-tools \
#   sh scripts/fixtures/build_glibc_dlopen.sh
#
# 生成两个 fixture 目录下的 glibc_dlopen 与八个 libdl*.so；
# libdlmissingdep.so.1 只作为链接期桩存在，不进入仓库与 initramfs。
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
: "${CROSS_CC:?set CROSS_CC to the aarch64 cross gcc}"
: "${CROSS_SYSROOT:?set CROSS_SYSROOT to the Debian arm64 sysroot}"
src=$here/dynamic-glibc-x86_64
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cat > "$work/stub_missing.c" <<'EOF'
int probe_fake_dep(void) {
    return 1;
}
EOF
cat > "$work/stub_mutual_a.c" <<'EOF'
int probe_mutual_a_base(void) {
    return 7;
}
EOF
cat > "$work/stub_mutual_b.c" <<'EOF'
int probe_mutual_b(int value) {
    return value;
}
EOF

build_one() {
    _cc=$1
    _out=$2
    _interp=$3
    _flags=$4
    _stub=$work/$5
    _common="-O2 -Wall -Wextra -s -fPIC -fno-stack-protector -shared -nostdlib -Wl,--build-id=none"
    _stub_common="$_flags -O2 -Wall -Wextra -s -fPIC -fno-stack-protector -shared -nostdlib -Wl,--build-id=none"
    mkdir -p "$_out" "$_stub"

    $_cc $_stub_common -Wl,-soname,libdlmissingdep.so.1 \
        "$work/stub_missing.c" -o "$_stub/libdlmissingdep.so.1"
    $_cc $_stub_common -Wl,-soname,libdlmutuala.so \
        "$work/stub_mutual_a.c" -o "$_stub/libdlmutuala.so"
    $_cc $_stub_common -Wl,-soname,libdlmutualb.so \
        "$work/stub_mutual_b.c" -o "$_stub/libdlmutualb.so"

    for name in libdlglobal libdlconsumer libdltls libdlctor_dep; do
        $_cc $_flags $_common -Wl,-soname,"$name.so" \
            "$src/$name.c" -o "$_out/$name.so"
    done
    $_cc $_flags $_common -Wl,-soname,libdlctor.so \
        "$src/libdlctor.c" -L"$_out" \
        -Wl,--no-as-needed -Wl,-l:libdlctor_dep.so -Wl,--as-needed \
        -o "$_out/libdlctor.so"
    $_cc $_flags $_common -Wl,-soname,libdlmissing.so \
        "$src/libdlmissing.c" -L"$_stub" \
        -Wl,--no-as-needed -Wl,-l:libdlmissingdep.so.1 -Wl,--as-needed \
        -o "$_out/libdlmissing.so"
    $_cc $_flags $_common -Wl,-soname,libdlmutuala.so \
        "$src/libdlmutuala.c" -L"$_stub" \
        -Wl,--no-as-needed -Wl,-l:libdlmutualb.so -Wl,--as-needed \
        -o "$_out/libdlmutuala.so"
    $_cc $_flags $_common -Wl,-soname,libdlmutualb.so \
        "$src/libdlmutualb.c" -L"$_stub" \
        -Wl,--no-as-needed -Wl,-l:libdlmutuala.so -Wl,--as-needed \
        -o "$_out/libdlmutualb.so"
    $_cc $_flags -O2 -Wall -Wextra -s -fPIE -pie -Wl,--export-dynamic \
        -Wl,--build-id=none -Wl,--dynamic-linker="$_interp" \
        "$src/glibc_dlopen.c" -o "$_out/glibc_dlopen"
    chmod 755 "$_out/glibc_dlopen" "$_out"/libdl*.so
}

build_one gcc "$here/dynamic-glibc-x86_64" \
    "/lib64/ld-linux-x86-64.so.2" "" x86_64

s=$CROSS_SYSROOT
cross_flags="--sysroot=$s -isystem $s/usr/include/aarch64-linux-gnu -B$s/usr/lib/aarch64-linux-gnu -L$s/usr/lib/aarch64-linux-gnu -fno-link-libatomic"
PATH="${CROSS_TOOLS:+$CROSS_TOOLS:}$PATH" build_one "$CROSS_CC" \
    "$here/dynamic-glibc-aarch64" \
    "/lib/ld-linux-aarch64.so.1" "$cross_flags" aarch64

echo "已生成 LC-2-b glibc dlopen 夹具；请更新两个 fixture 目录的 SHA256SUMS。"