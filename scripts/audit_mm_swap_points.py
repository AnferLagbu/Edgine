#!/usr/bin/env python3
"""mm 指针写点对账腿 (PF-12b).

## 为什么需要这条腿

跨进程 `/proc/<pid>/maps` 的安全性只依赖一条纪律：**`Process::mm` 的每一次
写 / 注销都必须与读侧的「进程表锁内 load + `mm_retain`」互斥**。漏掉一处
（例如 exec 换表忘了入锁），读者就可能 retain 到已被 `mm_release` 释放的
`MmStruct` —— 这是 UAF，但它在功能测试上完全不可见：QEMU 探针里进程不会
恰好在你读 maps 的那一刻 exec，单测也构造不出那个窗口。

所以这里不判「行为对不对」，只判**写点全集有没有变**：把当前源码里
`Process::mm` 的写点（`*.mm.store(`）与引用计数入口（`mm_retain(` /
`mm_release(`）按「文件 × 类别」计数，与 `scripts/mm_swap_points.json`
双向对账：

- 源码里多出来一处 → 红（新写点必须显式登记理由，不能顺手加）；
- 清单里的点消失 → 红（棘轮必须能收缩，否则会烂）；
- 清单条目 `reason` 为空 → 红（`--update-baseline` 只写空理由，强迫人工填）；
- 扫描面为 0 → 退出码 2（P-81 乙：不许「没扫到东西」也报绿）。

## 用法

    python3 scripts/audit_mm_swap_points.py                  # 门禁形态
    python3 scripts/audit_mm_swap_points.py --update-baseline # 唯一写入口

`--update-baseline` 会保留已有条目的 `reason`，新增条目一律写空串 —— 想让它
变绿，必须去 JSON 里写清「这个写点为什么安全」。
"""

import argparse
import json
import re
import sys
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent
SRC_ROOT = PROJECT_ROOT / "src" / "kernel"
BASELINE_PATH = PROJECT_ROOT / "scripts" / "mm_swap_points.json"

# 类别 → 正则. 注释先剥掉, 所以文档里提到 `mm_release` 不算写点.
PATTERNS = {
    "store": re.compile(r"\.mm\s*\.\s*store\s*\("),
    "retain": re.compile(r"\bmm_retain\s*\("),
    "release": re.compile(r"\bmm_release\s*\("),
}

KIND_DOC = {
    "store": "`Process::mm` 指针写入（含置空）",
    "retain": "`MmStruct` 引用计数自增",
    "release": "`MmStruct` 引用计数注销",
}


def strip_comments(text: str) -> str:
    """剥掉行注释（含 `///` / `//!`），保留字符串字面量内容.

    只需要挡住「注释里提到 mm_release」这类噪声，不做完整词法分析；字符串里
    的 `//`（如 URL）由 in_str 状态保住，避免把后半行代码吃掉。
    """
    out = []
    i = 0
    n = len(text)
    in_str = False
    while i < n:
        ch = text[i]
        if in_str:
            out.append(ch)
            if ch == "\\" and i + 1 < n:
                out.append(text[i + 1])
                i += 2
                continue
            if ch == '"':
                in_str = False
            i += 1
            continue
        if ch == '"':
            in_str = True
            out.append(ch)
            i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out)


def scan() -> tuple[dict[tuple[str, str], int], int]:
    """返回 ({(相对路径, 类别): 次数}, 扫描到的 .rs 文件数)."""
    counts: dict[tuple[str, str], int] = {}
    files = sorted(SRC_ROOT.rglob("*.rs"))
    for path in files:
        rel = path.relative_to(PROJECT_ROOT).as_posix()
        code = strip_comments(path.read_text(encoding="utf-8"))
        for kind, pat in PATTERNS.items():
            hits = len(pat.findall(code))
            if hits:
                counts[(rel, kind)] = hits
    return counts, len(files)


def load_baseline() -> dict[tuple[str, str], dict]:
    if not BASELINE_PATH.exists():
        fail(f"清单缺失: {BASELINE_PATH.relative_to(PROJECT_ROOT)} (fail-closed)")
    raw = json.loads(BASELINE_PATH.read_text(encoding="utf-8"))
    points = raw.get("points")
    if not isinstance(points, list) or not points:
        fail("清单为空或格式不对 (points 必须是非空数组, fail-closed)")
    table = {}
    for item in points:
        key = (item["file"], item["kind"])
        table[key] = item
    return table


def write_baseline(counts: dict[tuple[str, str], int]) -> int:
    old = {}
    if BASELINE_PATH.exists():
        raw = json.loads(BASELINE_PATH.read_text(encoding="utf-8"))
        for item in raw.get("points", []):
            old[(item["file"], item["kind"])] = item.get("reason", "")
    points = []
    added, removed = [], []
    for (file, kind), count in sorted(counts.items()):
        reason = old.get((file, kind), "")
        points.append({"file": file, "kind": kind, "count": count, "reason": reason})
        if (file, kind) not in old:
            added.append(f"{file} {kind}×{count}")
    for key in old:
        if key not in counts:
            removed.append(f"{key[0]} {key[1]}")
    doc = {
        "note": (
            "PF-12b mm 指针写点清单：`Process::mm` 的写点与 MmStruct 引用计数入口。"
            "新增条目必须写 reason（为什么该写点不需要进程表锁，或凭什么它是安全的），"
            "空 reason 即门禁红。唯一写入口 = python3 scripts/audit_mm_swap_points.py --update-baseline。"
        ),
        "points": points,
    }
    BASELINE_PATH.write_text(
        json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    print(f"[mm_swap_points] 清单已更新: {len(points)} 条")
    if added:
        print("[mm_swap_points] 新增 (reason 为空, 必须人工补): " + ", ".join(added))
    if removed:
        print("[mm_swap_points] 移除: " + ", ".join(removed))
    return 0


def fail(msg: str) -> None:
    print(f"❌ [mm_swap_points] {msg}")
    sys.exit(1)


def main() -> int:
    parser = argparse.ArgumentParser(description="mm 指针写点对账腿 (PF-12b)")
    parser.add_argument("--update-baseline", action="store_true", help="重写清单 (唯一写入口)")
    args = parser.parse_args()

    counts, scanned = scan()
    if scanned == 0:
        print("❌ [mm_swap_points] 扫描面为 0 (fail-closed, P-81 乙)")
        return 2
    if args.update_baseline:
        return write_baseline(counts)

    baseline = load_baseline()
    problems = []

    for (file, kind), count in sorted(counts.items()):
        item = baseline.get((file, kind))
        if item is None:
            problems.append(f"未登记写点: {file} {kind}×{count}")
        elif item["count"] != count:
            problems.append(
                f"计数漂移: {file} {kind} 清单 {item['count']} / 实际 {count}"
            )
        elif not str(item.get("reason", "")).strip():
            problems.append(f"理由为空: {file} {kind} (登记了但没说为什么安全)")
    for (file, kind) in baseline:
        if (file, kind) not in counts:
            problems.append(f"清单里的点已消失: {file} {kind} (棘轮收缩必须同步清单)")

    total = sum(counts.values())
    if problems:
        for p in problems:
            print(f"❌ [mm_swap_points] {p}")
        print(f"❌ [mm_swap_points] {len(problems)} 处不一致 (扫描 {scanned} 个文件)")
        return 1

    kinds = " / ".join(f"{k}{sum(v for (f, kk), v in counts.items() if kk == k)}" for k in KIND_DOC)
    print(
        f"✓ [mm_swap_points] {total} 处写点与清单逐项一致 ({kinds}; 扫描 {scanned} 个文件)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())