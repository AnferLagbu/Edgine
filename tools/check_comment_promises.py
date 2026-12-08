#!/usr/bin/env python3
"""注释承诺索引与 SIMPLIFIED 三段格式检查 (R3-1).

背景: `docs/report/comment-promise-inventory.md` 实测 222 处「承诺 / 已知缺口 / 简化」
注释, 但没有任何机器可读索引; 且 `SIMPLIFIED` 的第三段「何时需扩展」几乎全缺.
本工具把注释承诺变成可复现的 JSON 索引, 并把「新增 SIMPLIFIED 必须三段完整」做成
可阻断检查; 既有未达标项由侧车基线冻结, 只拦新增.

口径:
- 扫描 `src/kernel/**/*.rs`, 排除 vendored `smoltcp` 与 `target`;
- 只认行首注释 (`//` / `///` / `//!`), 不扫描字符串/文档正文;
- `SIMPLIFIED` 条目按连续注释块聚合, 便于检查三段格式;
- 缺口关键词按行登记, 作为债索引, 不参与格式阻断.

用法:
  python3 tools/check_comment_promises.py                 # 检查 + 写索引
  python3 tools/check_comment_promises.py --update-baseline
  python3 tools/check_comment_promises.py --json /tmp/x.json
  python3 tools/check_comment_promises.py --self-test

退出码: 0 = 通过; 1 = 新增未三段 / 基线失配; 2 = 扫描根或基线缺失.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import sys
import tempfile
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent
SCAN_ROOT = REPO_ROOT / "src" / "kernel"
BASELINE = SCRIPT_DIR / "comment-promise-baseline.json"
DEFAULT_JSON = REPO_ROOT / "other" / "build" / "log" / "comment-promise-index.json"

# 与 report 的强信号口径一致; 「尚未」「后续」是弱信号, 不登记.
GAP_KEYWORDS = (
    "未实现",
    "未实装",
    "暂不支持",
    "未接线",
    "不接线",
    "待实现",
    "留待",
    "单独立项",
    "残留边界",
)

COMMENT_PREFIX = re.compile(r"^\s*//[/!]?\s?")
SIMPLIFIED = "SIMPLIFIED"
THIRD_SEGMENT = re.compile(r"(何时|触发|扩展)")
SEGMENT_SPLIT = re.compile(r"[;；]")


def iter_rs_files(root: Path):
    for path in sorted(root.rglob("*.rs")):
        parts = path.relative_to(root).parts
        if "smoltcp" in parts or "target" in parts:
            continue
        yield path


def normalized(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def digest(text: str) -> str:
    return hashlib.sha256(normalized(text).encode("utf-8")).hexdigest()[:16]


def is_comment(line: str) -> bool:
    return COMMENT_PREFIX.match(line) is not None


def strip_comment(line: str) -> str:
    return COMMENT_PREFIX.sub("", line, count=1).strip()


def display_path(path: Path) -> str:
    try:
        return str(path.relative_to(REPO_ROOT))
    except ValueError:
        return str(path)


def collect(path: Path):
    """返回 (simplified_entries, gap_entries)."""
    simplified, gaps = [], []
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    index = 0
    while index < len(lines):
        line = lines[index]
        if not is_comment(line):
            index += 1
            continue
        body = strip_comment(line)
        if SIMPLIFIED in body:
            block = [body]
            cursor = index + 1
            while cursor < len(lines) and is_comment(lines[cursor]):
                next_body = strip_comment(lines[cursor])
                if SIMPLIFIED in next_body:
                    break
                block.append(next_body)
                cursor += 1
            text = "\n".join(block)
            simplified.append(
                {
                    "file": display_path(path),
                    "line": index + 1,
                    "text": text,
                    "sha256": digest(text),
                }
            )
            index = cursor
            continue
        for keyword in GAP_KEYWORDS:
            if keyword in body:
                gaps.append(
                    {
                        "file": display_path(path),
                        "line": index + 1,
                        "keyword": keyword,
                        "text": body,
                    }
                )
                break
        index += 1
    return simplified, gaps


def format_ok(text: str) -> bool:
    parts = [part.strip() for part in SEGMENT_SPLIT.split(text)]
    return len(parts) >= 3 and bool(parts[2]) and THIRD_SEGMENT.search(parts[2]) is not None


def scan():
    if not SCAN_ROOT.is_dir():
        raise SystemExit(f"扫描根不存在: {SCAN_ROOT}")
    simplified, gaps = [], []
    for path in iter_rs_files(SCAN_ROOT):
        found_simplified, found_gaps = collect(path)
        simplified.extend(found_simplified)
        gaps.extend(found_gaps)
    return simplified, gaps


def load_baseline():
    if not BASELINE.is_file():
        raise SystemExit(f"基线不存在: {BASELINE} (先运行 --update-baseline)")
    data = json.loads(BASELINE.read_text(encoding="utf-8"))
    hashes = data.get("unformatted_sha256")
    if not isinstance(hashes, list):
        raise SystemExit(f"基线格式错误: {BASELINE}")
    return set(hashes)


def write_baseline(simplified):
    unformatted = sorted({item["sha256"] for item in simplified if not format_ok(item["text"])})
    BASELINE.write_text(
        json.dumps(
            {
                "unformatted_sha256": unformatted,
                "count": len(unformatted),
                "note": "R3-1 冻结的存量未三段 SIMPLIFIED；新增项必须三段完整",
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )
    return unformatted


def write_index(simplified, gaps, target: Path):
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(
        json.dumps(
            {
                "scan_root": str(SCAN_ROOT.relative_to(REPO_ROOT)),
                "simplified": simplified,
                "gaps": gaps,
                "counts": {
                    "simplified": len(simplified),
                    "gaps_by_line": len(gaps),
                    "strong_signal_total": len(simplified) + len(gaps),
                },
            },
            ensure_ascii=False,
            indent=2,
        )
        + "\n",
        encoding="utf-8",
    )


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "src" / "kernel"
        root.mkdir(parents=True)
        (root / "a.rs").write_text(
            "// SIMPLIFIED: 只写一段; 缺第三段\n"
            "// SIMPLIFIED: 简化点; 影响面; 触发条件 = 真实用户态需求出现\n"
            "\n"
            "// 这里未实现, 登记为缺口\n",
            encoding="utf-8",
        )
        simplified, gaps = [], []
        for path in iter_rs_files(root):
            one, two = collect(path)
            simplified.extend(one)
            gaps.extend(two)
        assert len(simplified) == 2, simplified
        assert len(gaps) == 1, gaps
        assert not format_ok(simplified[0]["text"])
        assert format_ok(simplified[1]["text"])
        assert simplified[0]["sha256"] != simplified[1]["sha256"]
    print("self-test: 2 SIMPLIFIED / 1 gap / 格式判别正确")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--json", type=Path, default=DEFAULT_JSON, help="索引输出路径")
    parser.add_argument("--update-baseline", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.self_test:
        return self_test()

    simplified, gaps = scan()
    unformatted = [item for item in simplified if not format_ok(item["text"])]

    if args.update_baseline:
        write_baseline(simplified)
        write_index(simplified, gaps, args.json)
        print(
            f"baseline: {len(unformatted)} 条存量未三段 SIMPLIFIED 已冻结; "
            f"索引: {args.json} ({len(simplified)} simplified / {len(gaps)} gaps)"
        )
        return 0

    baseline = load_baseline()
    current = {item["sha256"] for item in unformatted}
    new = sorted(current - baseline)
    stale = sorted(baseline - current)

    write_index(simplified, gaps, args.json)
    print(
        f"comment-promise index: {len(simplified)} SIMPLIFIED / {len(gaps)} gaps; "
        f"未三段 {len(unformatted)} (新增 {len(new)}, 基线残留 {len(stale)})"
    )
    if new:
        print("新增未三段 SIMPLIFIED:", file=sys.stderr)
        for sha in new:
            for item in unformatted:
                if item["sha256"] == sha:
                    print(f"  {item['file']}:{item['line']} {item['text'][:120]}", file=sys.stderr)
                    break
    if stale:
        print(f"基线中 {len(stale)} 条已不存在; 若为清理, 运行 --update-baseline", file=sys.stderr)
    return 1 if new or stale else 0


if __name__ == "__main__":
    raise SystemExit(main())
