#!/usr/bin/env python3
"""检查源码注释里的当前态文件路径是否仍能落到仓库内真实文件。

判据与 ``tools/check_doc_paths.py`` 同源（后缀匹配），但只扫源码注释，且
**排除历史迁移注记**：带“原 / 曾 / 迁 / 历史 / 已删 / 退役”等词的句子是在
记录迁移事实，路径失效不构成“当前文档说谎”。当前态路径若在仓库任意位置
找不到同后缀文件，即视为漂移并返回非零。

用法:
    python3 tools/check_comment_paths.py          # 报告读数
    python3 tools/check_comment_paths.py --strict # 有漂移即 exit 1
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "src" / "kernel"
SKIP_PARTS = {".git", "other", "target", "smoltcp"}
HISTORICAL = ("曾", "原", "旧", "迁", "历史", "已删", "退役", "搬", "不再", "替代", "下沉")
PATH_PAT = re.compile(r"`([A-Za-z0-9_./-]+\.(?:rs|md|sh|py|toml|ld|S|asm))`")


def repo_files() -> list[Path]:
    return [
        p
        for p in ROOT.rglob("*")
        if p.is_file() and not (SKIP_PARTS & set(p.parts))
    ]


def resolves(token: str, files: list[Path]) -> bool:
    if token.startswith("/"):
        return True  # 外部绝对路径（/tmp 探针等）不在仓库新鲜度射程
    if token.count(".") > 1:
        return True  # `.c/.h/.S` 这类扩展名清单不是单一路径
    rel = token[4:] if token.startswith("src/") else token
    return any(str(p) == token or str(p).endswith("/" + rel) for p in files)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--strict", action="store_true", help="有漂移时 exit 1")
    args = parser.parse_args()

    files = repo_files()
    drifted: list[tuple[Path, int, str]] = []
    for path in sorted(SRC.rglob("*.rs")):
        if "smoltcp" in path.parts:
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        for lineno, line in enumerate(text.splitlines(), 1):
            if not line.lstrip().startswith("//"):
                continue
            if any(word in line for word in HISTORICAL):
                continue
            for match in PATH_PAT.finditer(line):
                token = match.group(1)
                if "/" not in token:
                    continue
                if not resolves(token, files):
                    drifted.append((path.relative_to(ROOT), lineno, token))

    print(f"当前态注释路径检查: {len(drifted)} 条漂移")
    for path, lineno, token in drifted:
        print(f"  {path}:{lineno} -> `{token}`")
    if args.strict and drifted:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
