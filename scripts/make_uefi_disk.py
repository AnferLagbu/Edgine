#!/usr/bin/env python3
"""构造标准 GPT + FAT32 ESP 磁盘镜像，写入 Edgine UKI 与 BLS 条目。

用法:
    python3 scripts/make_uefi_disk.py <ARCH> [--out PATH]

实现说明:
- 不依赖 mkfs.vfat/特权挂载: 直接生成 MBR/GPT 结构与 FAT32 卷, 便于 CI
  无 root 环境重复构建.
- 分区类型为 UEFI 规范定义的 EFI System Partition GUID, 文件路径遵循
  UEFI removable media + Boot Loader Specification 约定:
    /EFI/BOOT/BOOTX64.EFI 或 /EFI/BOOT/BOOTAA64.EFI
    /EFI/Linux/edgine.efi
    /loader/entries/edgine.conf
"""
from __future__ import annotations

import argparse
import binascii
import json
import os
import struct
import sys

SECTOR = 512
DISK_SECTORS = 131072  # 64 MiB
ESP_START = 2048
ESP_GUID = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b"
DISK_GUID = "ed01e0d1-0b07-4b23-9f01-ed91e0e00101"
# 安装目标盘固定布局: ESP 36 MiB 后紧接 EGFS; 镜像脚本与内核 esp.rs 共用.
# 单簇 512B 时 36 MiB 可提供 72544 个数据簇, 满足 FAT32 规范 >=65525 簇下限.
INSTALL_ESP_SECTORS = 73728
INSTALL_EGFS_START = ESP_START + INSTALL_ESP_SECTORS
EGFS_GUID = "0fc63daf-8483-4772-8e79-3d69d8477de4"


def guid_bytes(text: str) -> bytes:
    """把标准文本 GUID 转为 GPT 混合端序 16 字节."""
    parts = text.replace("-", "")
    if len(parts) != 32:
        raise ValueError(f"bad guid: {text}")
    raw = bytes.fromhex(parts)
    return raw[3::-1] + raw[5:3:-1] + raw[7:5:-1] + raw[8:]


def crc32(data: bytes) -> int:
    return binascii.crc32(data) & 0xFFFFFFFF


def p16(v: int) -> bytes:
    return struct.pack("<H", v)


def p32(v: int) -> bytes:
    return struct.pack("<I", v)


def p64(v: int) -> bytes:
    return struct.pack("<Q", v)


def make_gpt(total_sectors: int, part_start: int) -> tuple[bytes, int, int]:
    """返回 (32 个 sector 的 GPT 头+分区表区镜像, 分区末 LBA, 分区表 CRC)."""
    last_usable = total_sectors - 34
    part_end = last_usable
    part_sectors = part_end - part_start + 1
    entries = bytearray(128 * 128)
    struct.pack_into(
        "<16s16sQQQ72s",
        entries,
        0,
        guid_bytes(ESP_GUID),
        guid_bytes("a001e0d1-0b07-4b23-9f01-ed91e0e00101"),
        part_start,
        part_end,
        0,
        "EFI System".encode("utf-16le"),
    )
    entries_crc = crc32(bytes(entries))

    def header(current: int, backup: int, entries_lba: int) -> bytes:
        h = bytearray(SECTOR)
        struct.pack_into(
            "<8sIIIIQQQQ16sQIII",
            h,
            0,
            b"EFI PART",
            0x00010000,
            92,
            0,
            0,
            current,
            backup,
            34,
            last_usable,
            guid_bytes(DISK_GUID),
            entries_lba,
            128,
            128,
            entries_crc,
        )
        struct.pack_into("<I", h, 16, crc32(bytes(h[:92])))
        return bytes(h)

    region = bytearray(33 * SECTOR)
    region[0:SECTOR] = header(1, total_sectors - 1, 2)
    region[SECTOR:] = entries
    return bytes(region), part_end, part_sectors


def make_protective_mbr(total_sectors: int) -> bytes:
    mbr = bytearray(SECTOR)
    # 分区项偏移 446: status=0, CHS 起始(3B), type=0xEE, CHS 结束(3B),
    # LBA 起始=1, LBA 扇区数=min(total-1, 0xFFFFFFFF).
    struct.pack_into("<B3sB3sII", mbr, 446, 0, b"\x00\x02\x00", 0xEE, b"\xff\xff\xff",
                     1, min(total_sectors - 1, 0xFFFFFFFF))
    mbr[510:512] = b"\x55\xaa"
    return bytes(mbr)


class Fat32Builder:
    """极简 FAT32 镜像构造器: 支持 8.3 名字、LFN 条目、目录与连续簇文件."""

    def __init__(self, part_sectors: int, hidden_sectors: int):
        self.part_sectors = part_sectors
        self.hidden_sectors = hidden_sectors
        self.boot_reserved = 32
        self.sectors_per_cluster = 1
        self.cluster_size = SECTOR
        self.num_fats = 2
        # 估算 FAT 大小: (数据簇数+2)*4, 迭代收敛.
        fat_size = 1
        for _ in range(16):
            data_start = self.boot_reserved + self.num_fats * fat_size
            clusters = max(1, (part_sectors - data_start) // self.sectors_per_cluster)
            need = ((clusters + 2) * 4 + SECTOR - 1) // SECTOR
            if need <= fat_size:
                break
            fat_size = need
        self.fat_size = fat_size
        self.data_start = self.boot_reserved + self.num_fats * fat_size
        self.clusters = (part_sectors - self.data_start) // self.sectors_per_cluster
        self.image = bytearray(part_sectors * SECTOR)
        self.fat = [0] * (self.clusters + 2)
        self.fat[0] = 0x0FFFFF00 | 0xF8
        self.fat[1] = 0x0FFFFFFF
        self.next_cluster = 2
        self.root_cluster = self.alloc_clusters(1)

    def alloc_clusters(self, count: int) -> int:
        if count <= 0:
            return 0
        start = self.next_cluster
        if start + count > self.clusters + 2:
            raise ValueError("FAT32 image out of space")
        for c in range(start, start + count):
            self.fat[c] = c + 1 if c + 1 < start + count else 0x0FFFFFFF
        self.next_cluster += count
        return start

    def cluster_offset(self, cluster: int) -> int:
        return (self.data_start + (cluster - 2) * self.sectors_per_cluster) * SECTOR

    def write_cluster(self, cluster: int, data: bytes) -> None:
        if len(data) > self.cluster_size:
            raise ValueError("cluster payload too large")
        off = self.cluster_offset(cluster)
        self.image[off:off + len(data)] = data

    def make_dir(self, name83: bytes, entries: list[tuple[str, int, int]]) -> int:
        cluster = self.alloc_clusters(1)
        buf = bytearray(self.cluster_size)
        idx = 0
        for entry in entries:
            if idx >= 16:
                raise ValueError("directory too large for one cluster")
            buf[idx * 32:(idx + 1) * 32] = entry
            idx += 1
        self.write_cluster(cluster, bytes(buf))
        return cluster

    @staticmethod
    def sfn_checksum(name83: bytes) -> int:
        if len(name83) != 11:
            raise ValueError("name must be 11-byte 8.3")
        total = 0
        for byte in name83:
            total = (((total & 1) << 7) | (total >> 1)) + byte
            total &= 0xFF
        return total

    @staticmethod
    def lfn_entries(long_name: str, short_name: bytes) -> list[bytes]:
        """构造 FAT32 LFN 目录项 (物理顺序为高序号到低序号)."""
        units = [ord(ch) for ch in long_name]
        if not units or len(units) > 255:
            raise ValueError("bad LFN length")
        checksum = Fat32Builder.sfn_checksum(short_name)
        count = (len(units) + 1 + 12) // 13
        out: list[bytes] = []
        for seq in range(count, 0, -1):
            ent = bytearray(32)
            ent[0] = (0x40 | seq) if seq == count else seq
            ent[11] = 0x0F
            ent[12] = 0
            ent[13] = checksum
            start = (seq - 1) * 13
            for pos in range(13):
                idx = start + pos
                if idx < len(units):
                    unit = units[idx]
                elif idx == len(units):
                    unit = 0
                else:
                    unit = 0xFFFF
                if pos < 5:
                    off = 1 + pos * 2
                elif pos < 11:
                    off = 14 + (pos - 5) * 2
                else:
                    off = 28 + (pos - 11) * 2
                struct.pack_into("<H", ent, off, unit)
            out.append(bytes(ent))
        return out

    @staticmethod
    def dirent(name83: bytes, attr: int, cluster: int, size: int) -> bytes:
        if len(name83) != 11:
            raise ValueError(f"name must be 11-byte 8.3: {name83!r}")
        ent = bytearray(32)
        ent[0:11] = name83
        ent[11] = attr
        struct.pack_into("<H", ent, 20, (cluster >> 16) & 0xFFFF)
        struct.pack_into("<H", ent, 26, cluster & 0xFFFF)
        struct.pack_into("<I", ent, 28, size)
        return bytes(ent)

    def add_file(self, data: bytes) -> tuple[int, int]:
        clusters = max(1, (len(data) + self.cluster_size - 1) // self.cluster_size)
        start = self.alloc_clusters(clusters if data else 0)
        if data:
            off = self.cluster_offset(start)
            self.image[off:off + len(data)] = data
        return start, len(data)

    def finalize(self, volume_label: bytes) -> bytes:
        bs = bytearray(SECTOR)
        bs[0:3] = b"\xeb\x58\x90"
        bs[3:11] = b"EDGINE  "
        struct.pack_into("<H", bs, 11, SECTOR)
        bs[13] = self.sectors_per_cluster
        struct.pack_into("<H", bs, 14, self.boot_reserved)
        bs[16] = self.num_fats
        struct.pack_into("<H", bs, 17, 0)  # root entries (FAT32)
        struct.pack_into("<H", bs, 19, 0)  # total16
        bs[21] = 0xF8
        struct.pack_into("<H", bs, 22, 0)  # fat16
        struct.pack_into("<H", bs, 24, 63)
        struct.pack_into("<H", bs, 26, 255)
        struct.pack_into("<I", bs, 28, self.hidden_sectors)
        struct.pack_into("<I", bs, 32, self.part_sectors)
        struct.pack_into("<I", bs, 36, self.fat_size)
        struct.pack_into("<H", bs, 40, 0)  # flags
        struct.pack_into("<H", bs, 42, 0)  # version
        struct.pack_into("<I", bs, 44, self.root_cluster)
        struct.pack_into("<H", bs, 48, 1)  # fsinfo
        struct.pack_into("<H", bs, 50, 6)  # backup boot
        bs[64] = 0x80
        bs[65] = 0
        bs[66] = 0x29
        struct.pack_into("<I", bs, 67, 0x45444745)
        bs[71:82] = volume_label.ljust(11, b" ")
        bs[82:90] = b"FAT32   "
        bs[510:512] = b"\x55\xaa"
        for sec in (0, 6):
            self.image[sec * SECTOR:(sec + 1) * SECTOR] = bytes(bs)
        fsinfo = bytearray(SECTOR)
        struct.pack_into("<I", fsinfo, 0, 0x41615252)
        struct.pack_into("<I", fsinfo, 484, 0x61417272)
        struct.pack_into("<I", fsinfo, 488, max(0, self.clusters - (self.next_cluster - 2)))
        struct.pack_into("<I", fsinfo, 492, self.next_cluster)
        struct.pack_into("<I", fsinfo, 508, 0xAA550000)
        for sec in (1, 7):
            self.image[sec * SECTOR:(sec + 1) * SECTOR] = bytes(fsinfo)
        fat_bytes = bytearray(self.fat_size * SECTOR)
        for i, val in enumerate(self.fat):
            struct.pack_into("<I", fat_bytes, i * 4, val)
        for i in range(self.num_fats):
            off = (self.boot_reserved + i * self.fat_size) * SECTOR
            self.image[off:off + len(fat_bytes)] = fat_bytes
        return bytes(self.image)


def build_fat_esp(part_sectors: int, hidden_sectors: int, uki: bytes,
                  boot_name: bytes) -> bytes:
    b = Fat32Builder(part_sectors, hidden_sectors)
    # 先分配目录簇, 再写文件与目录项 (目录项必须晚于子簇分配完成).
    root = b.root_cluster
    efi_c = b.alloc_clusters(1)
    boot_c = b.alloc_clusters(1)
    linux_c = b.alloc_clusters(1)
    loader_c = b.alloc_clusters(1)
    entries_c = b.alloc_clusters(1)
    # fallback 与规范 UKI 必须是两条独立簇链, 不能共享簇.
    fb_c, fb_len = b.add_file(uki)
    uki_c, uki_len = b.add_file(uki)
    bls = (
        b"title Edgine\n"
        b"sort-key edgine\n"
        b"version 1\n"
        b"linux /EFI/Linux/edgine.efi\n"
    )
    bls_c, bls_len = b.add_file(bls)

    def dir_buf(cluster: int, parent: int, entries: list[bytes]) -> None:
        buf = bytearray(b.cluster_size)
        idx = 0
        # FAT 根目录不写 "." 与 ".."; 子目录的 ".." 指向根时簇号必须为 0.
        if cluster != root:
            dotdot = 0 if parent == root else parent
            for name, c, size in [(b".          ", cluster, 0), (b"..         ", dotdot, 0)]:
                buf[idx * 32:(idx + 1) * 32] = b.dirent(name, 0x10, c, size)
                idx += 1
        for raw in entries:
            buf[idx * 32:(idx + 1) * 32] = raw
            idx += 1
        if idx > 16:
            raise ValueError("dir overflow")
        b.write_cluster(cluster, bytes(buf))

    dir_buf(root, 0, [
        b.dirent(b"EDGINE_ESP ", 0x08, 0, 0),
        b.dirent(b"EFI        ", 0x10, efi_c, 0),
        b.dirent(b"LOADER     ", 0x10, loader_c, 0),
    ])
    dir_buf(efi_c, root, [
        b.dirent(b"BOOT       ", 0x10, boot_c, 0),
        b.dirent(b"LINUX      ", 0x10, linux_c, 0),
    ])
    dir_buf(boot_c, efi_c, [
        b.dirent(boot_name, 0x20, fb_c, fb_len),
    ])
    dir_buf(linux_c, efi_c, [
        b.dirent(b"EDGINE  EFI", 0x20, uki_c, uki_len),
    ])
    dir_buf(loader_c, root, [
        b.dirent(b"ENTRIES    ", 0x10, entries_c, 0),
    ])
    bls_short = b"EDGINE~1CON"
    dir_buf(entries_c, loader_c, [
        *Fat32Builder.lfn_entries("edgine.conf", bls_short),
        b.dirent(bls_short, 0x20, bls_c, bls_len),
    ])
    return b.finalize(b"EDGINE_ESP")


def boot_manifest(arch: str, uki_len: int, part_sectors: int, total_sectors: int = DISK_SECTORS) -> dict:
    """返回 UB-5 安装器共享的启动布局清单 (JSON 可序列化).

    该清单是宿主打包脚本与安装器之间的唯一布局契约: 磁盘/ESP 写入面与
    FHS 挂载映射 (`/boot/efi` 挂 ESP, `/boot` 留给旧引导内核产物) 必须同源.
    """
    if arch == "x86_64":
        boot_path = "/EFI/BOOT/BOOTX64.EFI"
    elif arch == "aarch64":
        boot_path = "/EFI/BOOT/BOOTAA64.EFI"
    else:
        raise ValueError(f"unsupported arch: {arch}")
    return {
        "schema": 1,
        "arch": arch,
        "disk": {
            "size_bytes": total_sectors * SECTOR,
            "sector_size": SECTOR,
            "esp_start_lba": ESP_START,
            "esp_sectors": part_sectors,
            "esp_type_guid": ESP_GUID,
            "install_esp_sectors": INSTALL_ESP_SECTORS,
            "egfs_start_lba": INSTALL_EGFS_START,
            "egfs_type_guid": EGFS_GUID,
        },
        "esp": {
            "volume_label": "EDGINE_ESP",
            "files": [
                {"path": boot_path, "role": "fallback", "size": uki_len},
                {"path": "/EFI/Linux/edgine.efi", "role": "uki", "size": uki_len},
                {"path": "/loader/entries/edgine.conf", "role": "bls-entry"},
            ],
        },
        "fhs": {
            "install_root_mode": "fhs3",
            "boot_dir": "/boot",
            "esp_mount": "/boot/efi",
            "targets": {
                "native_uki": "/boot/efi/EFI/Linux/edgine.efi",
                "native_fallback": f"/boot/efi{boot_path}",
                "bls_entry": "/boot/efi/loader/entries/edgine.conf",
            },
        },
    }


def build_image(arch: str, out: str, uki_path: str | None = None, disk_mib: int = 64) -> None:
    if arch == "x86_64":
        boot_name = b"BOOTX64 EFI"
    elif arch == "aarch64":
        boot_name = b"BOOTAA64EFI"
    else:
        raise SystemExit(f"unsupported arch: {arch}")
    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if uki_path is None:
        uki_path = os.path.join(root, "other", "build", arch, "edgine.efi")
    if not os.path.isfile(uki_path):
        raise SystemExit(f"missing UKI: {uki_path}; run make ARCH={arch} uki first")
    with open(uki_path, "rb") as f:
        uki = f.read()
    if uki[:2] != b"MZ":
        raise SystemExit("UKI is not a PE image")

    total_sectors = disk_mib * 2048
    gpt_region, part_end, part_sectors = make_gpt(total_sectors, ESP_START)
    fat = build_fat_esp(part_sectors, ESP_START, uki, boot_name)

    disk = bytearray(total_sectors * SECTOR)
    disk[0:SECTOR] = make_protective_mbr(total_sectors)
    # 主 GPT 头在 LBA1, 分区表在 LBA2..33.
    disk[SECTOR:34 * SECTOR] = gpt_region
    disk[ESP_START * SECTOR:(ESP_START + part_sectors) * SECTOR] = fat
    # 备份分区表与备份头.
    backup_entries_lba = total_sectors - 33
    disk[backup_entries_lba * SECTOR:(backup_entries_lba + 32) * SECTOR] = gpt_region[SECTOR:]
    # 备份头: 重算 current/backup/entries_lba/crc.
    bh = bytearray(SECTOR)
    bh[0:8] = b"EFI PART"
    struct.pack_into("<IIIIQQQQ16sQIII", bh, 8,
                     0x00010000, 92, 0, 0,
                     total_sectors - 1, 1, 34, total_sectors - 34,
                     guid_bytes(DISK_GUID), backup_entries_lba, 128, 128,
                     crc32(gpt_region[SECTOR:]))
    struct.pack_into("<I", bh, 16, crc32(bytes(bh[:92])))
    disk[(total_sectors - 1) * SECTOR:total_sectors * SECTOR] = bytes(bh)

    os.makedirs(os.path.dirname(os.path.abspath(out)), exist_ok=True)
    tmp = out + ".tmp"
    with open(tmp, "wb") as f:
        f.write(disk)
    os.replace(tmp, out)

    # 回读校验: GPT 签名、分区类型、FAT32 启动扇区与 UKI 首 2 字节.
    with open(out, "rb") as f:
        check = f.read()
    if check[510:512] != b"\x55\xaa" or check[SECTOR:SECTOR + 8] != b"EFI PART":
        raise SystemExit("verify: bad GPT signature")
    if check[2 * SECTOR:2 * SECTOR + 16] != guid_bytes(ESP_GUID):
        raise SystemExit("verify: bad partition type GUID")
    esp_off = ESP_START * SECTOR
    if check[esp_off + 510:esp_off + 512] != b"\x55\xaa" or check[esp_off + 82:esp_off + 90] != b"FAT32   ":
        raise SystemExit("verify: bad FAT32 boot sector")
    lfn_area = check[esp_off:esp_off + 8 * 1024 * 1024]
    if ("edgin".encode("utf-16le") not in lfn_area
            or "e.conf".encode("utf-16le") not in lfn_area):
        raise SystemExit("verify: missing LFN edgine.conf entry")
    manifest_path = out + ".manifest.json"
    manifest_tmp = manifest_path + ".tmp"
    with open(manifest_tmp, "w", encoding="utf-8") as f:
        json.dump(boot_manifest(arch, len(uki), part_sectors, total_sectors), f,
                  ensure_ascii=False, indent=2, sort_keys=True)
        f.write("\n")
    os.replace(manifest_tmp, manifest_path)
    print(f"make_uefi_disk: {out} ({len(check)} bytes, ESP start LBA {ESP_START}, {part_sectors} sectors)")
    print(f"make_uefi_disk: manifest {manifest_path}")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("arch", choices=["x86_64", "aarch64"])
    ap.add_argument("--out", default=None)
    ap.add_argument("--uki", default=None, help="alternate UKI path (default edgine.efi)")
    ap.add_argument("--disk-mib", type=int, default=64, help="disk image size in MiB")
    args = ap.parse_args()
    out = args.out or os.path.join(
        os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
        "other", "build", args.arch, "edgine-uefi.img")
    build_image(args.arch, out, args.uki, args.disk_mib)


if __name__ == "__main__":
    main()