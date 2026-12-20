#!/bin/bash
# E5.5 真实 USB 整盘物理重插后的持久化校验 (挂载读取 + fsck/scrub).
set -euo pipefail

REPO="$(cd "$(dirname "$0")/.." && pwd)"
DEV="${1:-${EGFS_USB_DEV:-}}"
if [ -z "$DEV" ]; then
    echo "用法: $0 /dev/disk/by-id/usb-<...>" >&2
    exit 2
fi
MNT="/tmp/egfs-usb-mnt"
SOCK="/tmp/egfs-usb.sock"
LOG="/tmp/egfs_usb_replug_verify.log"
FUSE_BIN="$REPO/other/target/release/egfs-fuse"
FSCK_BIN="$REPO/other/target/release/egfs-fsck"
SCRUB_BIN="$REPO/other/target/release/egfs-scrub"
PYTHON="/usr/bin/python3"
EXPECTED_HASH="$(cat /tmp/egfs_usb_expected_hash 2>/dev/null || echo f38435ca2a07d03b7817b65e45337b08f737c83a365f2553296a6987a99cc508)"
FUSE_PID=""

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
        if kill -0 "$FUSE_PID" 2>/dev/null; then kill "$FUSE_PID" 2>/dev/null || true; fi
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

echo "=== EGFS USB replug persistence verify ==="
ls -l "$DEV"
echo "canonical device: $(readlink -f "$DEV")"
rm -rf "$MNT"
mkdir -p "$MNT"
rm -f "$SOCK"
"$FUSE_BIN" mount "$DEV" "$MNT" --control-socket "$SOCK" &
FUSE_PID=$!
for _ in $(seq 1 100); do
    if mountpoint -q "$MNT"; then
        sleep 0.5
        break
    fi
    if ! kill -0 "$FUSE_PID" 2>/dev/null; then
        echo "ERROR: egfs-fuse 提前退出"
        wait "$FUSE_PID" || true
        FUSE_PID=""
        exit 1
    fi
    sleep 0.2
done
mountpoint -q "$MNT" || { echo "ERROR: 挂载超时"; exit 1; }
echo "mounted: $(mount | grep " $MNT " || true)"

test "$(cat "$MNT/a/b/c/small.txt")" = "v1-usb"
test "$(cat "$MNT/after-snap.txt")" = "after-snap"
actual_hash=$(sha256sum "$MNT/large.bin" | awk '{print $1}')
echo "large.bin sha256=$actual_hash"
test "$actual_hash" = "$EXPECTED_HASH"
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
print("sparse/xattr verified after replug:", st.st_size, head, tail)
PY
snapshot_out=$("$FUSE_BIN" ctl "$SOCK" list)
echo "snapshot list:"
echo "$snapshot_out"
echo "$snapshot_out" | grep -q "usb-snap1"
sync -f "$MNT" 2>/dev/null || sync
umount "$MNT" 2>/dev/null || fusermount3 -u "$MNT"
wait "$FUSE_PID" 2>/dev/null || true
FUSE_PID=""
rm -f "$SOCK"
echo "unmounted $MNT"

echo "--- fsck ---"
"$FSCK_BIN" "$DEV"
echo "--- scrub ---"
"$SCRUB_BIN" "$DEV"
echo "REPLUG_VERIFY_OK"