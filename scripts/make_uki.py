#!/usr/bin/env python3
"""把 UEFI stub 与 UKI 载荷 section 打包为单个 PE32+ EFI 应用.

用法:
    python3 scripts/make_uki.py --stub <stub.efi> --out <edgine.efi> \
        --section .linux=<kernel.bin> --section .initrd=<initramfs.cpio> \
        --section .cmdline=<cmdline.txt> [--section .dtb=... --section .dtbmeta=...]

说明:
  - stub 必须是 rustc 为 `*-unknown-uefi` 目标生成的 PE32+ EFI 应用;
  - 新 section 以只读初始化数据追加, 追加前按 FileAlignment 扩展 section
    header 区; 若原 header 余量不足, 同时搬运既有 section 的 raw 数据并修正
    PointerToRawData (不能假定 rustc 生成的 header slack 足够);
  - 输出不改变原 stub 的 AddressOfEntryPoint, 固件直接运行新 EFI 文件.
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path

PE32_PLUS_MAGIC = 0x20B
SECTION_HEADER_SIZE = 40


def align(value: int, alignment: int) -> int:
    if alignment <= 0 or alignment & (alignment - 1):
        raise ValueError(f"invalid alignment: {alignment}")
    return (value + alignment - 1) & ~(alignment - 1)


def _u16(data: bytearray, off: int) -> int:
    return struct.unpack_from("<H", data, off)[0]


def _u32(data: bytearray, off: int) -> int:
    return struct.unpack_from("<I", data, off)[0]


def _set_u16(data: bytearray, off: int, value: int) -> None:
    struct.pack_into("<H", data, off, value)


def _set_u32(data: bytearray, off: int, value: int) -> None:
    struct.pack_into("<I", data, off, value)


def pack_pe(stub: bytes, sections: list[tuple[str, bytes]]) -> bytes:
    """在 PE32+ 映像上追加只读 data section 并返回新映像字节."""
    data = bytearray(stub)
    if len(data) < 0x40 or data[0:2] != b"MZ":
        raise ValueError("stub is not a PE image (missing MZ)")
    pe_off = _u32(data, 0x3C)
    if pe_off + 24 > len(data) or data[pe_off : pe_off + 4] != b"PE\0\0":
        raise ValueError("stub is not a PE image (missing PE signature)")
    coff = pe_off + 4
    num = _u16(data, coff + 2)
    opt_size = _u16(data, coff + 16)
    opt = coff + 20
    if opt + opt_size > len(data) or opt_size < 64:
        raise ValueError("invalid optional header size")
    if _u16(data, opt) != PE32_PLUS_MAGIC:
        raise ValueError("stub is not PE32+")
    section_align = _u32(data, opt + 32)
    file_align = _u32(data, opt + 36)
    if file_align == 0:
        raise ValueError("invalid FileAlignment")
    size_image = _u32(data, opt + 56)
    size_headers = _u32(data, opt + 60)
    if size_headers > len(data) or size_headers < opt + opt_size:
        raise ValueError("invalid SizeOfHeaders")
    sect_table = opt + opt_size
    old_end = sect_table + num * SECTION_HEADER_SIZE
    if old_end > size_headers:
        raise ValueError("section table exceeds SizeOfHeaders")

    old_sections = []
    for i in range(num):
        hdr = sect_table + i * SECTION_HEADER_SIZE
        raw_size = _u32(data, hdr + 16)
        raw_ptr = _u32(data, hdr + 20)
        if raw_size and raw_ptr + raw_size > len(data):
            raise ValueError(f"existing section {i} raw data out of bounds")
        old_sections.append((hdr, raw_size, raw_ptr))

    new_end = sect_table + (num + len(sections)) * SECTION_HEADER_SIZE
    new_size_headers = align(new_end, file_align)
    if new_size_headers > len(data) and not old_sections:
        raise ValueError("stub too short for expanded headers")

    # 先复制 header 区 (含原 section 表); 空间不足时扩展并清零.
    out = bytearray(data[:size_headers])
    if new_size_headers > len(out):
        out.extend(b"\0" * (new_size_headers - len(out)))
    else:
        out = out[:new_size_headers]
    cursor = max(new_size_headers, size_headers)

    # 搬运既有 section 的 raw 数据 (header 区扩展后 PointerToRawData 必须更新).
    for hdr, raw_size, raw_ptr in old_sections:
        if raw_size == 0:
            continue
        dest = align(cursor, file_align)
        if dest > len(out):
            out.extend(b"\0" * (dest - len(out)))
        chunk = data[raw_ptr : raw_ptr + raw_size]
        out.extend(chunk)
        cursor = dest + raw_size
        _set_u32(out, hdr + 20, dest)
    if cursor < len(out):
        cursor = len(out)

    # 计算新 section 的虚拟地址起点: 取原 SizeOfImage 与各 section 末尾的较大值.
    max_va = max(size_image, new_size_headers)
    for i in range(num):
        hdr = sect_table + i * SECTION_HEADER_SIZE
        vsize = _u32(out, hdr + 8)
        vaddr = _u32(out, hdr + 12)
        raw_size = _u32(out, hdr + 16)
        max_va = max(max_va, vaddr + max(vsize, raw_size))

    for j, (name, payload) in enumerate(sections):
        if not name.startswith(".") or len(name) > 8:
            raise ValueError(f"section name must start with '.' and be <= 8 chars: {name!r}")
        vaddr = align(max_va, section_align)
        vsize = len(payload)
        raw_size = align(vsize, file_align)
        raw_ptr = align(cursor, file_align)
        if raw_ptr > len(out):
            out.extend(b"\0" * (raw_ptr - len(out)))
        out.extend(payload)
        if raw_size > vsize:
            out.extend(b"\0" * (raw_size - vsize))
        cursor = raw_ptr + raw_size
        hdr = sect_table + (num + j) * SECTION_HEADER_SIZE
        # VirtualSize, VirtualAddress, SizeOfRawData, PointerToRawData, ...
        struct.pack_into(
            "<8sIIIIIIHHI",
            out,
            hdr,
            name.encode("ascii").ljust(8, b"\0"),
            vsize,
            vaddr,
            raw_size,
            raw_ptr,
            0,
            0,
            0,
            0,
            0x40000040,  # IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
        )
        max_va = align(vaddr + vsize, section_align)

    _set_u16(out, coff + 2, num + len(sections))
    _set_u32(out, opt + 56, align(max_va, section_align))
    _set_u32(out, opt + 60, new_size_headers)
    return bytes(out)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="build Edgine UEFI UKI (PE32+)")
    parser.add_argument("--stub", required=True, type=Path)
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument(
        "--section",
        action="append",
        default=[],
        metavar="NAME=PATH",
        help="追加一个只读 section (可重复)",
    )
    args = parser.parse_args(argv)

    if not args.section:
        parser.error("at least one --section is required")
    sections: list[tuple[str, bytes]] = []
    seen: set[str] = set()
    for spec in args.section:
        if "=" not in spec:
            parser.error(f"invalid --section (expect NAME=PATH): {spec}")
        name, path_s = spec.split("=", 1)
        if name in seen:
            parser.error(f"duplicate section name: {name}")
        seen.add(name)
        path = Path(path_s)
        if not path.is_file():
            print(f"make_uki: section source missing: {path}", file=sys.stderr)
            return 2
        sections.append((name, path.read_bytes()))
    for required in (".linux", ".initrd", ".cmdline"):
        if required not in seen:
            print(f"make_uki: missing required section {required}", file=sys.stderr)
            return 2
    try:
        stub = args.stub.read_bytes()
        image = pack_pe(stub, sections)
    except (OSError, ValueError) as exc:
        print(f"make_uki: {exc}", file=sys.stderr)
        return 2
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_bytes(image)
    print(f"make_uki: {args.out} ({len(image)} bytes, {len(sections)} sections)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))