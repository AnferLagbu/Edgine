#!/bin/bash
# E5.5 真实 USB 整盘验收: 挂载 -> 混合负载 -> 卸载重挂 -> fsck/scrub.
# 仅用于已经格式化为 EGFS v2 的 USB 整盘; 需要在 BIXI 上以 root 执行.
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DEV="${1:-${EGFS_USB_DEV:-}}"
if [ -z "$DEV" ]; then
    echo "用法: $0 /dev/disk/by-id/usb-<...>" >&2
    exit 2
fi
MNT="/tmp/egfs-usb-mnt"
SOCK="/tmp/egfs-usb.sock"
LOG="/tmp/egfs_usb_acceptance.log"
FUSE_BIN="$REPO/other/target/release/egfs-fuse"
FSCK_BIN="$REPO/other/target/release/egfs-fsck"
SCRUB_BIN="$REPO/other/target/release/egfs-scrub"
PYTHON="/usr/bin/python3"
FUSE_PID=""
LARGE_HASH=""

exec > >(tee "$LOG") 2>&1

stop_fuse() {
    if mountpoint -q "$MNT" 2>/dev/null; then
        sync -f "$MNT" 2>/dev/null || sync
        umount "$MNT" 2>/dev/null || fusermount3 -u "$MNT" 2>/dev/null || fusermount3 -uz "$MNT" 2>/dev/null || true
    fi
    if [ -n "$FUSE_PID" ]; then
        for _ in $(seq 1 50); do
            if ! kill -0 "$FUSE_PID" 2>/dev/null; then break; fi
            sleep 0.1
        done
        if kill -0 "$FUSE_PID" 2>/dev/null; then
            kill "$FUSE_PID" 2>/dev/null || true
        fi
        wait "$FUSE_PID" 2>/dev/null || true
        FUSE_PID=""
    fi
    rm -f "$SOCK"
}

cleanup() {
    stop_fuse
    chmod 0644 "$LOG" 2>/dev/null || true
}
trap cleanup EXIT

start_fuse() {
    if mountpoint -q "$MNT"; then
        echo "ERROR: $MNT 已经处于挂载状态"
        exit 1
    fi
    rm -f "$SOCK"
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
            echo "ERROR: egfs-fuse 在挂载完成前退出"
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
    umount "$MNT" 2>/dev/null || fusermount3 -u "$MNT"
    if [ -n "$FUSE_PID" ]; then
        for _ in $(seq 1 100); do
            if ! kill -0 "$FUSE_PID" 2>/dev/null; then break; fi
            sleep 0.1
        done
        if kill -0 "$FUSE_PID" 2>/dev/null; then
            echo "WARN: egfs-fuse 在卸载后仍存活, 发送 TERM"
            kill "$FUSE_PID" 2>/dev/null || true
        fi
        wait "$FUSE_PID" 2>/dev/null || true
        FUSE_PID=""
    fi
    rm -f "$SOCK"
    echo "unmounted $MNT"
}

echo "=== EGFS USB E5.5 acceptance ==="
echo "device: $DEV"
ls -l "$DEV"
if mountpoint -q "$MNT"; then
    echo "ERROR: $MNT 已挂载, 请先卸载"
    exit 1
fi
rm -rf "$MNT"

echo "--- stage 1: write mixed workload ---"
start_fuse
mkdir -p "$MNT/a/b/c"
printf 'v1-usb\n' > "$MNT/a/b/c/small.txt"
dd if=/dev/urandom of="$MNT/large.bin" bs=1M count=8 status=none
LARGE_HASH=$(sha256sum "$MNT/large.bin" | awk '{print $1}')
echo "large.bin sha256=$LARGE_HASH"
printf '%s\n' "$LARGE_HASH" > /tmp/egfs_usb_expected_hash
chmod 0644 /tmp/egfs_usb_expected_hash
truncate -s 67108864 "$MNT/sparse.bin"
printf 'HEAD' | dd of="$MNT/sparse.bin" bs=1 seek=0 conv=notrunc status=none
printf 'TAIL' | dd of="$MNT/sparse.bin" bs=1 seek=67108860 conv=notrunc status=none
"$PYTHON" - "$MNT/a/b/c/xattr.txt" <<'PY'
import os, sys
path = sys.argv[1]
with open(path, "w", encoding="utf-8") as f:
    f.write("xattr-file\n")
os.setxattr(path, "user.egfs", b"usb-ok")
print("xattr:", os.getxattr(path, "user.egfs"))
PY
echo "snapshot create:"
"$FUSE_BIN" ctl "$SOCK" create usb-snap1
echo "snapshot list:"
"$FUSE_BIN" ctl "$SOCK" list
printf 'after-snap\n' > "$MNT/after-snap.txt"
sync -f "$MNT" 2>/dev/null || sync
echo "stage 1 files:"
find "$MNT" -maxdepth 5 -printf '%y %s %p\n' | sort
unmount_fuse

echo "--- stage 2: remount and verify ---"
start_fuse
test "$(cat "$MNT/a/b/c/small.txt")" = "v1-usb"
test "$(sha256sum "$MNT/large.bin" | awk '{print $1}')" = "$LARGE_HASH"
test "$(cat "$MNT/after-snap.txt")" = "after-snap"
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
print("sparse/xattr verified:", st.st_size, head, tail)
PY
echo "snapshot list after remount:"
"$FUSE_BIN" ctl "$SOCK" list
sync -f "$MNT" 2>/dev/null || sync
unmount_fuse

echo "--- stage 3: fsck ---"
"$FSCK_BIN" "$DEV"
echo "--- stage 4: scrub ---"
"$SCRUB_BIN" "$DEV"
echo "ACCEPTANCE_OK"