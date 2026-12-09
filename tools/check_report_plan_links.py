#!/usr/bin/env python3
"""检查 docs/report 下的报告是否都在发现登记册中有对应行。

判据：
- `docs/report/*.md` 每份报告都必须在 `docs/plan/report-findings-register.md`
  的登记表（`## 4. R4-2 ...` 之前）里有一行，第二列是该报告文件名。
- 登记册里的报告行必须指向真实存在的报告；重复登记同样报错。

用法:
    python3 tools/check_report_plan_links.py           # 只报告，有缺失仍 exit 0
    python3 tools/check_report_plan_links.py --strict  # 有缺失/悬空即 exit 1

R4-3 的“先 warning、稳定后阻断”：默认模式用于新增报告当批观察，CI full 走
`--strict`——当前 65/65 已登记，strict 基线已稳定；新增未登记报告会直接阻断。
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
REPORT_DIR = ROOT / "docs" / "report"
REGISTER = ROOT / "docs" / "plan" / "report-findings-register.md"
REGISTER_ROW = re.compile(r"^\|\s*\d+\s*\|\s*`([^`]+\.md)`\s*\|")


def registered_names(text: str) -> list[str]:
    # 只取正式登记表；R4-2 矩阵的单元格是“`file.md` §章节”，不会被该正则匹配。
    cut = text.split("## 4. R4-2", 1)[0]
    return [m.group(1) for line in cut.splitlines() if (m := REGISTER_ROW.match(line))]


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--strict", action="store_true", help="有缺失/悬空时 exit 1")
    args = parser.parse_args()

    if not REGISTER.is_file():
        print(f"[fail] 登记册不存在: {REGISTER.relative_to(ROOT)}")
        return 1 if args.strict else 0

    reports = sorted(p.name for p in REPORT_DIR.glob("*.md"))
    names = registered_names(REGISTER.read_text(encoding="utf-8"))
    registered = set(names)
    duplicated = sorted({n for n in names if names.count(n) > 1})
    missing = sorted(set(reports) - registered)
    stale = sorted(registered - set(reports))

    print(
        f"报告计划联动: {len(reports)} 份报告 / {len(registered)} 条登记; "
        f"缺失 {len(missing)} / 悬空 {len(stale)} / 重复 {len(duplicated)}"
    )
    for name in missing:
        print(f"  [missing] docs/report/{name} 未在 report-findings-register.md 登记")
    for name in stale:
        print(f"  [stale] 登记册指向不存在的 docs/report/{name}")
    for name in duplicated:
        print(f"  [duplicate] 登记册重复登记 {name}")

    if args.strict and (missing or stale or duplicated):
        return 1
    if missing or stale or duplicated:
        print("  [warn] 非 strict 模式只报警；CI full 使用 --strict 阻断")
    return 0


if __name__ == "__main__":
    sys.exit(main())
