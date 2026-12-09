#!/usr/bin/env python3
"""检查 `let _ =` 对 effectful 返回值的静默丢弃 (R3-3).

扫描 `src/kernel/**/*.rs` 中 `let _ = <expr>;`，且表达式名匹配
`init/sync/flush/write/save/register`。存量条目冻结在
`tools/let-underscore-baseline.json`；新增条目必须带 `// 忽略理由：...`
（同一行或前 3 行）才能通过。格式化写入、`get_or_init`、纯函数引用等
非 effectful 形态不纳入。

用法:
    python3 tools/check_let_underscore.py
    python3 tools/check_let_underscore.py --write-baseline
    python3 tools/check_let_underscore.py --json
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCAN_ROOT = ROOT / "src" / "kernel"
BASELINE = ROOT / "tools" / "let-underscore-baseline.json"

KEYWORDS = re.compile(r"init|sync|flush|write|save|register", re.IGNORECASE)
# 非 effectful / 已由其他门禁覆盖的形态。
EXEMPT_HINTS = (
    "write!(",
    "writeln!(",
    "core::fmt::write",
    "core::fmt::Write::write_fmt",
    "get_or_init",
    "disable_interrupts",
    "let _ = (",
)
JUSTIFY_RE = re.compile(r"忽略理由\s*[：:]")
MAX_STATEMENT_LINES = 10


def iter_candidates() -> list[tuple[str, int, str]]:
    """返回 (repo-relative path, line, normalized statement)."""
    candidates: list[tuple[str, int, str]] = []
    for path in sorted(SCAN_ROOT.rglob("*.rs")):
        if "smoltcp" in path.parts or "tests" in path.parts:
            continue
        try:
            lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        except OSError:
            continue
        for index, line in enumerate(lines):
            match = re.match(r"^(\s*)let\s+_\s*=\s*(.*)$", line)
            if match is None:
                continue
            indent = len(match.group(1))
            statement = match.group(2).strip()
            end = index
            while ";" not in statement and end + 1 < len(lines):
                if end - index >= MAX_STATEMENT_LINES:
                    break
                next_line = lines[end + 1]
                next_indent = len(next_line) - len(next_line.lstrip())
                if (
                    statement
                    and next_indent <= indent
                    and not statement.endswith(("(", ",", "+", ".", "="))
                ):
                    break
                end += 1
                statement += " " + next_line.strip()
            statement = re.sub(r"\s+", " ", statement).strip()
            if ";" not in statement:
                continue
            if not KEYWORDS.search(statement):
                continue
            if any(hint in statement for hint in EXEMPT_HINTS):
                continue
            if "(" not in statement:
                # 函数引用/符号占位，不是调用。
                continue
            candidates.append((path.relative_to(ROOT).as_posix(), index + 1, statement))
    return candidates


def has_justification(lines: list[str], index: int) -> bool:
    for probe in range(max(0, index - 3), index + 1):
        if JUSTIFY_RE.search(lines[probe]):
            return True
    return False


def load_baseline() -> dict[str, int]:
    if not BASELINE.exists():
        return {}
    data = json.loads(BASELINE.read_text(encoding="utf-8"))
    entries = data.get("entries", {})
    if not isinstance(entries, dict):
        raise ValueError("baseline entries 必须是对象")
    return {str(key): int(value) for key, value in entries.items()}


def write_baseline(entries: dict[str, int]) -> None:
    payload = {
        "version": 1,
        "description": "R3-3 存量 let _ effectful 丢弃冻结清单；新增项须带 // 忽略理由。",
        "entries": dict(sorted(entries.items())),
    }
    BASELINE.write_text(
        json.dumps(payload, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


def scan() -> dict[str, object]:
    candidates = iter_candidates()
    baseline = load_baseline()
    remaining = dict(baseline)
    justified = 0
    frozen = 0
    violations: list[dict[str, object]] = []
    stale: list[str] = []
    seen: dict[str, int] = {}

    for rel, line_no, statement in candidates:
        fingerprint = f"{rel}|{statement}"
        seen[fingerprint] = seen.get(fingerprint, 0) + 1
        lines = (ROOT / rel).read_text(encoding="utf-8", errors="replace").splitlines()
        if has_justification(lines, line_no - 1):
            justified += 1
            continue
        if remaining.get(fingerprint, 0) > 0:
            remaining[fingerprint] -= 1
            frozen += 1
            continue
        violations.append({"file": rel, "line": line_no, "statement": statement})

    for key, count in remaining.items():
        if count > 0:
            stale.append(f"{key} (x{count})")

    return {
        "candidates": len(candidates),
        "justified": justified,
        "frozen": frozen,
        "violations": violations,
        "stale": stale,
        "seen": seen,
        "baseline_entries": len(baseline),
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--write-baseline", action="store_true", help="重写冻结基线")
    parser.add_argument("--json", action="store_true", help="输出 JSON")
    args = parser.parse_args()

    result = scan()
    if args.write_baseline:
        write_baseline(result["seen"])  # type: ignore[arg-type]
        print(f"已写入基线: {len(result['seen'])} 项 -> {BASELINE.relative_to(ROOT)}")
        return 0

    if args.json:
        print(
            json.dumps(
                {
                    key: value
                    for key, value in result.items()
                    if key not in {"seen", "baseline_entries"}
                },
                ensure_ascii=False,
                indent=2,
            )
        )
    else:
        print("let _ = effectful 丢弃检查 (R3-3)")
        print(f"  候选: {result['candidates']}")
        print(f"  忽略理由: {result['justified']}")
        print(f"  基线冻结: {result['frozen']}")
        print(f"  违规: {len(result['violations'])}")
        print(f"  基线失效: {len(result['stale'])}")
        for item in result["violations"]:  # type: ignore[union-attr]
            print(f"    NEW {item['file']}:{item['line']}: {item['statement']}")
        for item in result["stale"]:
            print(f"    STALE {item}")

    if result["violations"] or result["stale"]:
        return 1
    print("  PASS: 无新增 effectful 丢弃，基线无漂移")
    return 0


if __name__ == "__main__":
    sys.exit(main())
