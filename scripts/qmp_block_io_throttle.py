#!/usr/bin/env python3
"""通过 QMP 设置 QEMU 块设备 IOPS 节流或读取块统计（B-04.2 唤醒探针用）。

用法:
    python3 scripts/qmp_block_io_throttle.py \
        --socket /tmp/ahci-wake-qmp.sock --device sd0 --iops 20

`iops=0` 表示恢复不限速；`--stats` 只读 `query-blockstats`。`device` 取
`query-block` 返回的 backend 名（本腿 `-drive if=none,id=sd1` 对应 `sd1`），
不是 qdev id `disk1`。

退出码：0 = 命令成功；1 = 连接/握手/命令失败。
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
import time


def connect(path: str, timeout: float) -> socket.socket:
    deadline = time.monotonic() + timeout
    last_error: OSError | None = None
    while time.monotonic() < deadline:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(path)
        except OSError as exc:
            last_error = exc
            sock.close()
            time.sleep(0.05)
            continue
        sock.settimeout(timeout)
        return sock
    raise OSError(f"cannot connect QMP socket {path}: {last_error}")


def read_message(stream) -> dict:
    line = stream.readline()
    if not line:
        raise OSError("QMP closed connection")
    return json.loads(line.decode("utf-8"))


def send_command(stream, payload: dict) -> dict:
    stream.write((json.dumps(payload) + "\r\n").encode("utf-8"))
    stream.flush()
    reply = read_message(stream)
    if "error" in reply:
        raise OSError(f"QMP {payload.get('execute')} failed: {reply['error']}")
    return reply


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, help="QMP UNIX socket path")
    parser.add_argument("--device", default="sd0", help="block backend name")
    parser.add_argument("--iops", required=True, type=int, help="read IOPS, 0 = unlimited")
    parser.add_argument("--iops-wr", type=int, default=0, help="write IOPS, 0 = unlimited")
    parser.add_argument("--stats", action="store_true", help="print blockstats instead of setting throttle")
    parser.add_argument("--timeout", type=float, default=5.0, help="connect/command timeout seconds")
    args = parser.parse_args()
    if args.iops < 0:
        parser.error("--iops must be >= 0")

    sock = connect(args.socket, args.timeout)
    try:
        stream = sock.makefile("rwb")
        greeting = read_message(stream)
        if "QMP" not in greeting:
            raise OSError(f"unexpected QMP greeting: {greeting}")
        send_command(stream, {"execute": "qmp_capabilities"})
        if args.stats:
            reply = send_command(stream, {"execute": "query-blockstats"})
            for entry in reply.get("return", []):
                stats = entry.get("stats", {})
                print(
                    "qmp-blockstats: device={} node={} rd_operations={} rd_bytes={} wr_operations={}".format(
                        entry.get("device"),
                        entry.get("node-name"),
                        stats.get("rd_operations"),
                        stats.get("rd_bytes"),
                        stats.get("wr_operations"),
                    ),
                    file=sys.stderr,
                )
            return 0
        send_command(
            stream,
            {
                "execute": "block_set_io_throttle",
                "arguments": {
                    "device": args.device,
                    "bps": 0,
                    "bps_rd": 0,
                    "bps_wr": 0,
                    "iops": args.iops,
                    "iops_rd": 0,
                    "iops_wr": args.iops_wr,
                    "iops_max": args.iops,
                    "iops_max_length": 1,
                },
            },
        )
        reply = send_command(stream, {"execute": "query-block"})
        for entry in reply.get("return", []):
            if entry.get("device") == args.device:
                inserted = entry.get("inserted", {})
                print(
                    "qmp-throttle: device={} iops={} iops_rd={} iops_wr={}".format(
                        args.device,
                        inserted.get("iops"),
                        inserted.get("iops_rd"),
                        inserted.get("iops_wr"),
                    ),
                    file=sys.stderr,
                )
    except (OSError, ValueError, json.JSONDecodeError) as exc:
        print(f"qmp_block_io_throttle: {exc}", file=sys.stderr)
        return 1
    finally:
        sock.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
