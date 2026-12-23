#!/usr/bin/env bash
# 生成标准 GPT + FAT32 ESP 的 Edgine UEFI 磁盘镜像.
# 用法: scripts/make_uefi_disk.sh [x86_64|aarch64]
set -euo pipefail

ARCH="${1:-x86_64}"
case "$ARCH" in
  x86_64|aarch64) ;;
  *)
    echo "make_uefi_disk: unsupported arch: $ARCH" >&2
    exit 2
    ;;
esac

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(dirname "$SCRIPT_DIR")"
UKI="$REPO_DIR/other/build/$ARCH/edgine.efi"
OUT="$REPO_DIR/other/build/$ARCH/edgine-uefi.img"

if [ ! -f "$UKI" ]; then
  echo "make_uefi_disk: missing $UKI; run 'make ARCH=$ARCH uki' first" >&2
  exit 1
fi

python3 "$SCRIPT_DIR/make_uefi_disk.py" "$ARCH" --out "$OUT"
echo "make_uefi_disk: OK $OUT"