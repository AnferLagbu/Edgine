#!/usr/bin/env python3
"""生成 aarch64 UEFI stub 使用的最小 QEMU virt DTB 模板与 initrd 回填元数据.

用法:
    python3 scripts/make_uefi_dtb.py --out <edgine.dtb> --meta <edgine.dtbmeta> \
        --cmdline "console=ttyAMA0 rdinit=/opt/edgine-test/bin/init-test" [--smp 2]

输出:
  - DTB 符合 Devicetree Spec v0.4 (FDT v17), 含 memory/chosen/cpus/psci/
    PL011 UART/GICv3/PL031 节点, 供内核 `src/kernel/privileged/dtb.rs` 解析;
  - `.dtbmeta` 是 8 字节小端 u32 对: (linux,initrd-start 值偏移,
    linux,initrd-end 值偏移), 由 aarch64 stub 在复制 DTB 后按大端 8 字节回填
    实际 initrd 物理地址, 避免在 stub 中硬编码 DTB 布局偏移.

SIMPLIFIED: 本模板绑定当前 QEMU virt 平台假设 (memory 0x40000000, 512 MiB,
GICv3 0x08000000/0x080a0000, PL011 0x09000000, PL031 0x09010000); 影响面:
真机需替换为板级 DTB/ACPI 交接; 何时扩展: 真机启动列入排期时改为从固件
配置表取 DTB 或接受外部 DTB 模板.
"""

from __future__ import annotations

import argparse
import struct
import sys
from pathlib import Path


class Fdt:
    def __init__(self) -> None:
        self.struct = bytearray()
        self.strings = bytearray()
        self.string_offsets: dict[str, int] = {}
        self.value_offsets: dict[str, int] = {}

    def _string_offset(self, name: str) -> int:
        if name not in self.string_offsets:
            self.string_offsets[name] = len(self.strings)
            self.strings += name.encode("ascii") + b"\0"
        return self.string_offsets[name]

    def begin(self, name: str) -> None:
        self.struct += struct.pack(">I", 1) + name.encode("ascii") + b"\0"
        while len(self.struct) % 4:
            self.struct += b"\0"

    def end(self) -> None:
        self.struct += struct.pack(">I", 2)

    def prop(self, name: str, value: bytes, mark: str | None = None) -> None:
        value_off = len(self.struct) + 12
        self.struct += struct.pack(">III", 3, len(value), self._string_offset(name)) + value
        while len(self.struct) % 4:
            self.struct += b"\0"
        if mark is not None:
            self.value_offsets[mark] = value_off

    def finish(self) -> tuple[bytes, int]:
        self.struct += struct.pack(">I", 9)
        header_size = 40
        rsvmap = struct.pack(">QQ", 0, 0)
        off_rsvmap = header_size
        off_struct = off_rsvmap + len(rsvmap)
        off_strings = off_struct + len(self.struct)
        total = off_strings + len(self.strings)
        header = struct.pack(
            ">IIIIIIIIII",
            0xD00DFEED,
            total,
            off_struct,
            off_strings,
            off_rsvmap,
            17,
            16,
            0,
            len(self.strings),
            len(self.struct),
        )
        return header + rsvmap + bytes(self.struct) + bytes(self.strings), off_struct


def build_dtb(cmdline: str, smp: int, mem_base: int, mem_size: int) -> tuple[bytes, bytes]:
    if not 1 <= smp <= 8:
        raise ValueError("smp must be in 1..=8")
    if mem_base & 0xFFFF or mem_size == 0 or mem_size & 0xFFFF:
        raise ValueError("memory base/size must be 64 KiB aligned")
    fdt = Fdt()
    fdt.begin("")
    fdt.prop("#address-cells", struct.pack(">I", 2))
    fdt.prop("#size-cells", struct.pack(">I", 2))
    fdt.prop("compatible", b"edgine,qemu-virt\0")
    fdt.prop("model", b"Edgine QEMU virt\0")
    fdt.begin(f"memory@{mem_base:x}")
    fdt.prop("device_type", b"memory\0")
    fdt.prop("reg", struct.pack(">QQ", mem_base, mem_size))
    fdt.end()
    fdt.begin("chosen")
    fdt.prop("bootargs", cmdline.encode("ascii") + b"\0")
    fdt.prop("linux,initrd-start", struct.pack(">Q", 0), "initrd_start")
    fdt.prop("linux,initrd-end", struct.pack(">Q", 0), "initrd_end")
    fdt.end()
    fdt.begin("cpus")
    fdt.prop("#address-cells", struct.pack(">I", 1))
    fdt.prop("#size-cells", struct.pack(">I", 0))
    for cpu in range(smp):
        fdt.begin(f"cpu@{cpu}")
        fdt.prop("device_type", b"cpu\0")
        fdt.prop("reg", struct.pack(">I", cpu))
        fdt.prop("compatible", b"arm,cortex-a72\0")
        fdt.end()
    fdt.end()
    fdt.begin("psci")
    fdt.prop("compatible", b"arm,psci-1.0\0")
    fdt.prop("method", b"hvc\0")
    fdt.prop("cpu_on", struct.pack(">I", 0xC4000003))
    fdt.end()
    fdt.begin("uart@9000000")
    fdt.prop("compatible", b"arm,pl011\0arm,primecell\0")
    fdt.prop("reg", struct.pack(">QQ", 0x09000000, 0x1000))
    fdt.end()
    fdt.begin("gic@8000000")
    fdt.prop("compatible", b"arm,gic-v3\0")
    fdt.prop("#interrupt-cells", struct.pack(">I", 3))
    fdt.prop("#address-cells", struct.pack(">I", 0))
    fdt.prop("reg", struct.pack(">QQQQ", 0x08000000, 0x10000, 0x080A0000, 0x40000))
    fdt.end()
    fdt.begin("rtc@9010000")
    fdt.prop("compatible", b"arm,pl031\0arm,primecell\0")
    fdt.prop("reg", struct.pack(">QQ", 0x09010000, 0x1000))
    fdt.end()
    fdt.end()
    blob, off_struct = fdt.finish()
    start_off = off_struct + fdt.value_offsets["initrd_start"]
    end_off = off_struct + fdt.value_offsets["initrd_end"]
    meta = struct.pack("<II", start_off, end_off)
    return blob, meta


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="generate aarch64 UEFI minimal DTB template")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--meta", required=True, type=Path)
    parser.add_argument("--cmdline", required=True)
    parser.add_argument("--smp", type=int, default=2)
    parser.add_argument("--mem-base", type=lambda v: int(v, 0), default=0x40000000)
    parser.add_argument("--mem-size", type=lambda v: int(v, 0), default=0x20000000)
    args = parser.parse_args(argv)
    try:
        if any(ord(ch) >= 0x80 for ch in args.cmdline):
            raise ValueError("cmdline must be ASCII")
        blob, meta = build_dtb(args.cmdline, args.smp, args.mem_base, args.mem_size)
    except ValueError as exc:
        print(f"make_uefi_dtb: {exc}", file=sys.stderr)
        return 2
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_bytes(blob)
    args.meta.write_bytes(meta)
    print(f"make_uefi_dtb: {args.out} ({len(blob)} bytes), meta start/end offsets="
          f"{struct.unpack('<II', meta)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))