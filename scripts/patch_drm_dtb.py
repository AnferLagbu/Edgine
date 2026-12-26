#!/usr/bin/env python3
"""给 QEMU aarch64 virt 的 DTB 注入 `/chosen/simple-framebuffer`.

QEMU `virt` 没有默认显示设备, 不能像 x86 GRUB 那样交接 Multiboot2 帧缓冲.
GFX-2 的 simpledrm 探针需要 `/chosen/simple-framebuffer`:

  1. 从 `/memory` 顶部切出 8 MiB (默认 `0x5f800000..0x60000000`, 512 MiB RAM)
     作为显存, 同时把 `/memory` 的 `reg.size` 缩小, 避免 PMM 把显存当普通页分配;
  2. 在 `/chosen` 下写入 `simple-framebuffer` 节点 (1024x768, stride 4096,
     `x8r8g8b8` 即 `PixelFormat::Argb8888`), 与设备树 simple-framebuffer 合同一致.

只做扁平设备树解析/重写, 不依赖 dtc/fdt 外部库.
"""
from __future__ import annotations

import argparse
import struct
import sys

FDT_MAGIC = 0xD00DFEED
FDT_BEGIN_NODE = 1
FDT_END_NODE = 2
FDT_PROP = 3
FDT_NOP = 4
FDT_END = 9


class Node:
    def __init__(self, name: str):
        self.name = name
        self.props: list[tuple[str, bytes]] = []
        self.children: list[Node] = []

    def prop(self, name: str) -> bytes | None:
        for key, value in self.props:
            if key == name:
                return value
        return None

    def set_prop(self, name: str, value: bytes) -> None:
        for i, (key, _) in enumerate(self.props):
            if key == name:
                self.props[i] = (name, value)
                return
        self.props.append((name, value))

    def del_prop(self, name: str) -> None:
        self.props = [(k, v) for k, v in self.props if k != name]

    def child(self, name: str) -> Node | None:
        for node in self.children:
            if node.name == name:
                return node
        return None


def parse_dtb(data: bytes) -> tuple[Node, list[tuple[int, int]], int]:
    magic, totalsize, off_struct, off_strings, off_rsvmap, version, compat, boot_cpuid, size_strings, size_struct = struct.unpack_from(
        ">10I", data, 0
    )
    if magic != FDT_MAGIC:
        raise ValueError(f"bad FDT magic: {magic:#x}")
    if version < 16:
        raise ValueError(f"unsupported FDT version {version}")
    if totalsize > len(data):
        raise ValueError("truncated FDT")
    strings = data[off_strings : off_strings + size_strings]

    def string_at(offset: int) -> str:
        end = strings.index(b"\0", offset)
        return strings[offset:end].decode("ascii")

    rsv: list[tuple[int, int]] = []
    pos = off_rsvmap
    while pos + 16 <= len(data):
        addr, size = struct.unpack_from(">QQ", data, pos)
        pos += 16
        if addr == 0 and size == 0:
            break
        rsv.append((addr, size))

    pos = off_struct
    end = off_struct + size_struct
    stack: list[Node] = []
    root: Node | None = None
    while pos + 4 <= end:
        token = struct.unpack_from(">I", data, pos)[0]
        pos += 4
        if token == FDT_BEGIN_NODE:
            nul = data.index(b"\0", pos)
            name = data[pos:nul].decode("ascii")
            pos = (nul + 1 + 3) & ~3
            node = Node(name)
            if stack:
                stack[-1].children.append(node)
            else:
                root = node
            stack.append(node)
        elif token == FDT_END_NODE:
            if not stack:
                raise ValueError("unbalanced FDT_END_NODE")
            stack.pop()
        elif token == FDT_PROP:
            length, nameoff = struct.unpack_from(">II", data, pos)
            pos += 8
            value = data[pos : pos + length]
            pos = (pos + length + 3) & ~3
            if not stack:
                raise ValueError("property outside node")
            stack[-1].props.append((string_at(nameoff), value))
        elif token == FDT_NOP:
            continue
        elif token == FDT_END:
            break
        else:
            raise ValueError(f"unknown FDT token {token:#x} at {pos - 4:#x}")
    if root is None or stack:
        raise ValueError("malformed FDT node tree")
    return root, rsv, boot_cpuid


def _pad4(buf: bytearray) -> None:
    while len(buf) % 4:
        buf.append(0)


def build_dtb(root: Node, rsv: list[tuple[int, int]], boot_cpuid: int) -> bytes:
    strings = bytearray()
    name_offsets: dict[str, int] = {}

    def name_off(name: str) -> int:
        if name not in name_offsets:
            name_offsets[name] = len(strings)
            strings.extend(name.encode("ascii") + b"\0")
        return name_offsets[name]

    body = bytearray()

    def emit(node: Node) -> None:
        body.extend(struct.pack(">I", FDT_BEGIN_NODE))
        body.extend(node.name.encode("ascii") + b"\0")
        _pad4(body)
        for name, value in node.props:
            body.extend(struct.pack(">III", FDT_PROP, len(value), name_off(name)))
            body.extend(value)
            _pad4(body)
        for child in node.children:
            emit(child)
        body.extend(struct.pack(">I", FDT_END_NODE))

    emit(root)
    body.extend(struct.pack(">I", FDT_END))

    rsvmap = bytearray()
    for addr, size in rsv:
        rsvmap.extend(struct.pack(">QQ", addr, size))
    rsvmap.extend(struct.pack(">QQ", 0, 0))

    header_size = 40
    off_rsvmap = (header_size + 7) & ~7
    off_struct = off_rsvmap + len(rsvmap)
    off_struct = (off_struct + 3) & ~3
    off_strings = off_struct + len(body)
    total = off_strings + len(strings)
    header = struct.pack(
        ">10I",
        FDT_MAGIC,
        total,
        off_struct,
        off_strings,
        off_rsvmap,
        17,
        16,
        boot_cpuid,
        len(strings),
        len(body),
    )
    out = bytearray(header)
    out.extend(b"\0" * (off_rsvmap - len(out)))
    out.extend(rsvmap)
    out.extend(b"\0" * (off_struct - len(out)))
    out.extend(body)
    out.extend(strings)
    assert len(out) == total
    return bytes(out)


def patch(data: bytes, width: int, height: int, fb_size: int) -> bytes:
    root, rsv, boot_cpuid = parse_dtb(data)
    if root.prop("compatible") is None:
        pass
    chosen = root.child("chosen")
    if chosen is None:
        raise ValueError("DTB 缺少 /chosen 节点")
    memory = None
    for child in root.children:
        if child.name == "memory" or child.name.startswith("memory@"):
            memory = child
            break
    if memory is None:
        raise ValueError("DTB 缺少 /memory 节点")
    reg = memory.prop("reg")
    if reg is None or len(reg) < 16:
        raise ValueError("/memory/reg 缺少 64 位地址/长度")
    base, size = struct.unpack_from(">QQ", reg, 0)
    if fb_size <= 0 or size <= fb_size:
        raise ValueError(f"RAM 大小 {size:#x} 不足以切出 {fb_size:#x} 显存")
    fb_addr = base + size - fb_size
    new_mem = bytearray(reg)
    struct.pack_into(">QQ", new_mem, 0, base, size - fb_size)
    memory.set_prop("reg", bytes(new_mem))

    for child in list(chosen.children):
        if child.name == "simple-framebuffer":
            chosen.children.remove(child)
    fb = Node("simple-framebuffer")
    fb.set_prop("compatible", b"simple-framebuffer\0")
    fb.set_prop("reg", struct.pack(">QQ", fb_addr, fb_size))
    fb.set_prop("width", struct.pack(">I", width))
    fb.set_prop("height", struct.pack(">I", height))
    ptr_size = 4
    stride = ((width * ptr_size + 63) // 64) * 64
    fb.set_prop("stride", struct.pack(">I", stride))
    fb.set_prop("format", b"x8r8g8b8\0")
    chosen.children.append(fb)

    out = build_dtb(root, rsv, boot_cpuid)
    # 解析回环自检, 防止地址布局/字符串块写错.
    parse_dtb(out)
    print(
        f"patched DTB: memory={base:#x}+{size - fb_size:#x}, "
        f"framebuffer={fb_addr:#x}+{fb_size:#x}, mode={width}x{height}@{stride}"
    )
    return out


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--in", dest="src", required=True)
    ap.add_argument("--out", dest="dst", required=True)
    ap.add_argument("--width", type=int, default=1024)
    ap.add_argument("--height", type=int, default=768)
    ap.add_argument("--fb-size", type=lambda s: int(s, 0), default=8 * 1024 * 1024)
    args = ap.parse_args()
    with open(args.src, "rb") as f:
        data = f.read()
    out = patch(data, args.width, args.height, args.fb_size)
    with open(args.dst, "wb") as f:
        f.write(out)


if __name__ == "__main__":
    sys.exit(main())
