#!/usr/bin/env python3
"""把 Multiboot2 头里的帧缓冲请求 tag (type 5) 换成基础信息请求 tag (type 1).

用途: 生成"纯 VGA 文本"诊断介质.

背景: GRUB 2.12 的 multiboot2 装载器不消费 `gfxpayload` (实测显式请求
`1024x768x32` 与 `text` 都沿用菜单已设的模式), 而只要内核头部有帧缓冲请求 tag,
装载器就会主动设置一个图形模式. 于是"菜单里加一条文本条目"无法让机器留在文本
模式; 唯一可靠的办法是让内核**不请求**帧缓冲.

做法: 把 20 字节的帧缓冲请求 tag (type 5, 头部 8 + width/height/depth 12) 原样
改成同尺寸的基础信息请求 tag (type 1, 头部 8 + 3 个 tag id × 4), 请求
`4 = basic meminfo` / `5 = bootdev` / `6 = mmap`. 三者都是装载器默认就会给出的
信息, 因此内核拿到的引导信息与默认构建等价, 只是没有帧缓冲描述; 头部校验和只覆盖
magic / architecture / header_length 三个字, 不受影响.

结果: 装载器不设图形模式 -> 机器保持固件遗留的 VGA 文本模式 -> 内核 `vga_text`
控制台 (`privileged/console/vga_text.rs`) 直接出字.

用法:
    python3 scripts/mb2_strip_fb_request.py <输入 kernel.bin> <输出文件>

退出码: 0 = 头部存在且 tag 已改写; 2 = 头部/tag 缺失 (fail-closed, 不产出半成品).
"""

from __future__ import annotations

import struct
import sys

MB2_MAGIC = 0xE85250D6
#: 帧缓冲请求 tag 的类型号 (spec 3.6.11)
TAG_FRAMEBUFFER_REQUEST = 5
#: 基础信息请求 tag 的类型号 (spec 3.6.5)
TAG_INFORMATION_REQUEST = 1
#: 请求的 tag id: basic meminfo / bootdev / mmap —— 装载器默认即提供
REQUESTED_TAG_IDS = (4, 5, 6)
#: MB2 头必须落在镜像前 32 KiB 内且 8 字节对齐 (spec 3.1.2)
SEARCH_LIMIT = 32 * 1024
ALIGN = 8


def find_header(data: bytes) -> int | None:
    """返回 MB2 头的文件偏移; 找不到合法头部时返回 None."""
    magic = struct.pack("<I", MB2_MAGIC)
    start = 0
    while True:
        off = data.find(magic, start)
        if off < 0 or off >= SEARCH_LIMIT:
            return None
        start = off + 1
        if off % ALIGN != 0:
            continue
        if off + 16 > len(data):
            return None
        arch, length, checksum = struct.unpack_from("<III", data, off + 4)
        total = (MB2_MAGIC + arch + length + checksum) & 0xFFFFFFFF
        if total == 0 and 16 <= length <= SEARCH_LIMIT:
            return off
    return None


def strip_fb_request(data: bytearray) -> int | None:
    """把帧缓冲请求 tag 就地改写为同尺寸的基础信息请求 tag; 返回其文件偏移."""
    header = find_header(data)
    if header is None:
        return None
    length = struct.unpack_from("<I", data, header + 8)[0]
    end = header + length
    pos = header + 16
    while pos + 8 <= end:
        tag_type, _flags, tag_size = struct.unpack_from("<HHI", data, pos)
        if tag_type == 0:
            return None
        if tag_size < 8 or pos + tag_size > end:
            return None
        if tag_type == TAG_FRAMEBUFFER_REQUEST:
            expected = 8 + 4 * len(REQUESTED_TAG_IDS)
            if tag_size != expected:
                # 尺寸不符时不猜: 保持 fail-closed, 避免产出语义不明的镜像
                print(
                    f"错误: 帧缓冲请求 tag 尺寸 {tag_size} != {expected}, 拒绝改写",
                    file=sys.stderr,
                )
                return None
            struct.pack_into("<H", data, pos, TAG_INFORMATION_REQUEST)
            for i, tag_id in enumerate(REQUESTED_TAG_IDS):
                struct.pack_into("<I", data, pos + 8 + 4 * i, tag_id)
            return pos
        pos = (pos + tag_size + ALIGN - 1) & ~(ALIGN - 1)
    return None


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("用法: mb2_strip_fb_request.py <输入> <输出>", file=sys.stderr)
        return 1
    with open(argv[1], "rb") as src:
        data = bytearray(src.read())
    off = strip_fb_request(data)
    if off is None:
        print("错误: 未找到可改写的帧缓冲请求 tag (type 5), 拒绝产出", file=sys.stderr)
        return 2
    with open(argv[2], "wb") as dst:
        dst.write(data)
    print(f"已把帧缓冲请求 tag @0x{off:x} 改写为信息请求 tag {REQUESTED_TAG_IDS}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
