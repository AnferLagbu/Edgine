#!/bin/bash
# E5.5 真实 USB 整盘“写入中拔盘”掉线测试.
# 交互步骤: 启动持续写入 -> 提示后立即拔下 U 盘 -> 脚本检测写入失败并卸载 ->
# 提示插回 U 盘并按回车 -> fsck/scrub + 重挂载校验原有数据.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DEV="${1:-${EGFS_USB_DEV:-}}"
if [ -z "$DEV" ]; then
    echo "用法: $0 /dev/disk/by-id/usb-<...>" >&2
    exit 2
fi
MNT="/tmp/egfs-usb-mnt"
SOCK="/tmp/egfs-usb.sock"
LOG="/tmp/egfs_usb_drop_test.log"
FUSE_BIN="$REPO/other/target/release/egfs-fuse"
FSCK_BIN="$REPO/other/target/release/egfs-fsck"
SCRUB_BIN="$REPO/other/target/release/egfs-scrub"
PYTHON="/usr/bin/python3"
EXPECTED_HASH="$(cat /tmp/egfs_usb_expected_hash 2>/dev/null || echo f38435ca2a07d03b7817b65e45337b08f737c83a365f2553296a6987a99cc508)"
FUSE_PID=""
WRITER_PID=""

exec > >(tee "$LOG") 2>&1

wait_fuse_exit() {
    if [ -n "$FUSE_PID" ]; then
        for _ in $(seq 1 50); do
            if ! kill -0 "$FUSE_PID" 2>/dev/null; then break; fi
            sleep 0.1
        done
        if kill -0 "$FUSE_PID" 2>/dev/null; then
            kill "$FUSE_PID" 2>/dev/null || true
            sleep 0.5
            kill -9 "$FUSE_PID" 2>/dev/null || true
            sleep 0.5
        fi
        if ! kill -0 "$FUSE_PID" 2>/dev/null; then
            wait "$FUSE_PID" 2>/dev/null || true
        else
            echo "WARN: egfs-fuse 进程仍未退出 (pid=$FUSE_PID)"
        fi
        FUSE_PID=""
    fi
    rm -f "$SOCK"
}

cleanup() {
    if [ -n "$WRITER_PID" ] && kill -0 "$WRITER_PID" 2>/dev/null; then
        kill -9 "$WRITER_PID" 2>/dev/null || true
    fi
    if mountpoint -q "$MNT" 2>/dev/null; then
        timeout 10 umount "$MNT" 2>/dev/null || fusermount3 -uz "$MNT" 2>/dev/null || true
    fi
    wait_fuse_exit
    chmod 0644 "$LOG" 2>/dev/null || true
}
trap cleanup EXIT

start_fuse() {
    if mountpoint -q "$MNT"; then
        echo "ERROR: $MNT 已经挂载"
        exit 1
    fi
    rm -f "$SOCK"
    rm -rf "$MNT"
    mkdir -p "$MNT"
    echo "--- starting egfs-fuse on $DEV ---"
    "$FUSE_BIN" mount "$DEV" "$MNT" --control-socket "$SOCK" &
    FUSE_PID=$!
    for _ in $(seq 1 100); do
        if mountpoint -q "$MNT"; then
            sleep 0.5
            echo "mounted: $(mount | grep " $MNT " || true)"
            return 0
        fi
        if ! kill -0 "$FUSE_PID" 2>/dev/null; then
            echo "ERROR: egfs-fuse 提前退出"
            wait "$FUSE_PID" || true
            FUSE_PID=""
            exit 1
        fi
        sleep 0.2
    done
    echo "ERROR: 挂载超时"
    exit 1
}

unmount_fuse() {
    sync -f "$MNT" 2>/dev/null || sync
    timeout 15 umount "$MNT" 2>/dev/null || fusermount3 -uz "$MNT" 2>/dev/null || true
    wait_fuse_exit
    echo "unmounted $MNT"
}

echo "=== EGFS USB write-interruption drop test ==="
ls -l "$DEV"
start_fuse

echo "--- 开始持续写入 drop.bin; 看到 PLEASE_UNPLUG_NOW 后请立即拔下 U 盘 ---"
(
    iter=0
    while true; do
        iter=$((iter + 1))
        if ! dd if=/dev/urandom of="$MNT/drop.bin" bs=1M count=8 conv=fsync status=none; then
            echo "WRITER_IO_ERROR iter=$iter"
            exit 7
        fi
        echo "WRITER_OK iter=$iter"
    done
) &
WRITER_PID=$!
sleep 1
echo "PLEASE_UNPLUG_NOW"

TIMED_OUT=0
for _ in $(seq 1 240); do
    if ! kill -0 "$WRITER_PID" 2>/dev/null; then
        break
    fi
    sleep 0.5
done
if kill -0 "$WRITER_PID" 2>/dev/null; then
    TIMED_OUT=1
    echo "ERROR: 等待写入失败超时（120 秒内未检测到拔盘），终止写入"
    kill -9 "$WRITER_PID" 2>/dev/null || true
fi
WRITER_RC=0
wait "$WRITER_PID" 2>/dev/null || WRITER_RC=$?
WRITER_PID=""
echo "WRITER_EXIT_CODE=$WRITER_RC"
if [ "$TIMED_OUT" -eq 1 ]; then
    echo "DROP_TEST_FAILED: 未检测到掉线"
    exit 1
fi

echo "--- 检测到写入失败，卸载已掉线的挂载 ---"
if mountpoint -q "$MNT" 2>/dev/null; then
    timeout 15 umount "$MNT" 2>/dev/null || echo "umount failed, fallback lazy unmount"
    if mountpoint -q "$MNT" 2>/dev/null; then
        fusermount3 -uz "$MNT" 2>/dev/null || true
    fi
fi
wait_fuse_exit
if mountpoint -q "$MNT" 2>/dev/null; then
    echo "ERROR: 无法卸载已掉线挂载点"
    exit 1
fi

echo "UNPLUG_DETECTED=OK"
echo "请现在把 U 盘插回 BIXI；等待系统识别后按回车继续..."
if [ -t 0 ]; then
    read -r _
else
    sleep 10
fi

for _ in $(seq 1 100); do
    if [ -e "$DEV" ]; then break; fi
    sleep 0.2
done
if [ ! -e "$DEV" ]; then
    echo "ERROR: 重新插入后未找到 $DEV"
    exit 1
fi
echo "replugged device: $(readlink -f "$DEV")"

echo "--- fsck after replug ---"
if ! "$FSCK_BIN" "$DEV"; then
    echo "DROP_TEST_FAILED: fsck 未通过"
    exit 1
fi
echo "--- scrub after replug ---"
if ! "$SCRUB_BIN" "$DEV"; then
    echo "DROP_TEST_FAILED: scrub 未通过"
    exit 1
fi

echo "--- remount and verify pre-existing data ---"
start_fuse
test "$(cat "$MNT/a/b/c/small.txt")" = "v1-usb"
test "$(cat "$MNT/after-snap.txt")" = "after-snap"
test "$(sha256sum "$MNT/large.bin" | awk '{print $1}')" = "$EXPECTED_HASH"
"$PYTHON" - "$MNT/sparse.bin" "$MNT/a/b/c/xattr.txt" <<'PY'
import os, sys
sparse, xattr_path = sys.argv[1], sys.argv[2]
st = os.stat(sparse)
assert st.st_size == 67108864, st.st_size
with open(sparse, "rb") as f:
    head = f.read(4)
    f.seek(67108860)
    tail = f.read(4)
assert head == b"HEAD", head
assert tail == b"TAIL", tail
assert os.getxattr(xattr_path, "user.egfs") == b"usb-ok"
print("sparse/xattr verified after drop:", st.st_size, head, tail)
PY
"$FUSE_BIN" ctl "$SOCK" list
if [ -e "$MNT/drop.bin" ]; then
    echo "drop.bin 残留大小: $(stat -c %s "$MNT/drop.bin") 字节"
else
    echo "drop.bin 未提交 (符合掉线语义)"
fi
unmount_fuse
echo "DROP_TEST_OK"