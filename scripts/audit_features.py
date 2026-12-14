#!/usr/bin/env python3
"""构建期开关总账对账（docs/plan/kernel-selftest-gating.md G2.5）。

单一事实来源仍是三个 Cargo.toml 的 ``[features]``；``config/features.toml``
只做登记与描述。本脚本双向对账，四类不一致都判红：

1. Cargo 有、清单无  -> 未登记（新开关绕过了总账）
2. 清单有、Cargo 无  -> 陈旧条目（开关已删，清单没跟）
3. ``default`` 集合不一致 -> 默认面漂移
4. ``kind = "test"`` 出现在 ``default`` 里 -> 测试开关混进出货面

用法::

    python3 scripts/audit_features.py            # 对账，红则退出码 1
    python3 scripts/audit_features.py --table    # 对账后打印开关表（make config-help）
"""

from __future__ import annotations

import sys
import tomllib
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent
REGISTRY = PROJECT_ROOT / "config" / "features.toml"
CRATE_MANIFESTS = {
    "kernel": PROJECT_ROOT / "src" / "kernel" / "Cargo.toml",
    "kernel-privileged": PROJECT_ROOT / "src" / "kernel" / "privileged" / "Cargo.toml",
    "kernel-functions": PROJECT_ROOT / "src" / "kernel" / "functions" / "Cargo.toml",
}
KINDS = ("prod", "debug", "test")


def load_toml(path: Path) -> dict:
    with path.open("rb") as handle:
        return tomllib.load(handle)


def cargo_features(path: Path) -> tuple[set[str], set[str]]:
    """返回 (具名 feature 集合, default 里的 feature 集合)。"""
    features = load_toml(path).get("features", {})
    named = {name for name in features if name != "default"}
    default = set(features.get("default", []))
    return named, default


def main() -> int:
    errors: list[str] = []
    registry = load_toml(REGISTRY)

    if registry.get("schema") != 1:
        errors.append(f"{REGISTRY}: schema 必须是 1，实际 {registry.get('schema')!r}")

    crates = registry.get("crates", {})
    unknown = set(crates) - set(CRATE_MANIFESTS)
    if unknown:
        errors.append(f"{REGISTRY}: 未知 crate 段 {sorted(unknown)}")

    rows: list[tuple[str, str, str, str, str, str]] = []
    for crate, manifest in CRATE_MANIFESTS.items():
        named, default = cargo_features(manifest)
        entries = crates.get(crate, {})

        if not isinstance(entries, dict):
            errors.append(f"{REGISTRY}: [crates.{crate}] 必须是表")
            continue

        missing = sorted(named - set(entries))
        stale = sorted(set(entries) - named)
        if missing:
            errors.append(f"{crate}: Cargo 有但清单未登记 -> {missing}")
        if stale:
            errors.append(f"{crate}: 清单有但 Cargo 已无（陈旧条目）-> {stale}")
        if "default" in entries:
            errors.append(f"{crate}: 清单不得登记 default 本身，请用 default = true 标记成员")

        declared_default: set[str] = set()
        for name, meta in entries.items():
            if not isinstance(meta, dict):
                errors.append(f"{crate}.{name}: 条目必须是内联表")
                continue
            kind = meta.get("kind")
            if kind not in KINDS:
                errors.append(f"{crate}.{name}: kind={kind!r} 不在 {KINDS}")
            for field in ("owner", "summary"):
                value = meta.get(field)
                if not isinstance(value, str) or not value.strip():
                    errors.append(f"{crate}.{name}: {field} 不能为空")
            for field in ("default", "in_p62"):
                if not isinstance(meta.get(field), bool):
                    errors.append(f"{crate}.{name}: {field} 必须是布尔")
            if meta.get("default") is True:
                declared_default.add(name)
                if kind == "test":
                    errors.append(f"{crate}.{name}: 测试开关不得进 default（G2 政策）")
            rows.append(
                (
                    crate,
                    name,
                    "on" if meta.get("default") is True else "off",
                    str(kind),
                    "Y" if meta.get("in_p62") is True else "-",
                    str(meta.get("summary", "")),
                )
            )

        if declared_default != default:
            errors.append(
                f"{crate}: default 集合不一致，Cargo={sorted(default)} 清单={sorted(declared_default)}"
            )

    # P-81 乙: 扫描面为 0 时禁止 PASS —— 总账为空说明 features.toml 未登记任何开关,
    # 或解析路径已失效. 此时「0 处不一致」只是分母自证 (与 P-81 甲 的 total=len(results) 同族).
    if not rows:
        print('扫描面为 0 (fail-closed, P-81 乙): 开关总账无任何条目 '
              '(features.toml 未登记开关或解析失效), 0 处不一致不等于通过', file=sys.stderr)
        return 2

    if "--table" in sys.argv[1:]:
        headers = ("crate", "feature", "default", "kind", "p62", "summary")
        rows.sort(key=lambda row: (row[0], row[1]))
        widths = [len(head) for head in headers]
        for row in rows:
            for index, cell in enumerate(row):
                widths[index] = max(widths[index], len(cell))
        print("  ".join(head.ljust(widths[index]) for index, head in enumerate(headers)))
        for row in rows:
            print("  ".join(cell.ljust(widths[index]) for index, cell in enumerate(row)))

    if errors:
        print(f"FAILED: {len(errors)} 处开关总账不一致", file=sys.stderr)
        for message in errors:
            print(f"  - {message}", file=sys.stderr)
        return 1

    total = len(rows)
    print(
        f"PASSED: {total} 个构建期开关与三个 Cargo.toml 双向一致 "
        f"(kernel {len(crates.get('kernel', {}))} / "
        f"privileged {len(crates.get('kernel-privileged', {}))} / "
        f"functions {len(crates.get('kernel-functions', {}))})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
