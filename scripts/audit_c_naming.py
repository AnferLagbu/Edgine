#!/usr/bin/env python3
"""
I-07 C 风格命名残留 audit

目标: 防止 C 风格类型名/函数名 (u8_t/kfree/kmalloc) 在 Rust 代码中残留.

设计契约:
  - 类型名禁用 C 后缀: u8_t / u16_t / u32_t / u64_t / i8_t / i16_t / i32_t / i64_t
  - kmalloc/kfree 限 C-ABI extern "C" 函数使用, 不作为常规 Rust 标识符
  - 保留 Linux 兼容名 (如 sys_call_table) 由本脚本白名单
  - 函数名 snake_case **不在本腿射程**: 由 rustc `non_snake_case` (warn-by-default)
    执法, 四树 clippy 腿均带 `-D warnings` ⇒ 已是硬错 (门禁健康度收敛 批4 ⑥ 收敛).
    原本腿以正则「近似 non_snake_case」, 属重复执法且精度更差, 已删.

规则:
  - `u8_t` / `u32_t` / `i64_t` 等 C 类型后缀计数 = 0 (硬零, 见 C_TYPE_SUFFIX)
  - 其余 `*_t` 名字走**棘轮** (P-82 丙): 存量冻结在
    `scripts/audit_c_naming.t_suffix_baseline.json`, 只拦新增;
    基线收缩 (改名) 同样要红并重导快照 —— 否则棘轮会悄悄腐烂.
  - kmalloc/kfree 出现位置必须为 extern "C" 块或 #[no_mangle] 函数

退出码: 0 = 通过, 1 = 有违规, 2 = 基线缺失/不可读 (fail-closed)
"""

import json
import re
import sys
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent
# 覆盖根 (P-50 丙 扩根; kani-harness 整树退役后余三根): I-07「C 命名残留」此前只扫
# src/kernel, host-tests/ src/user/ 长期不在覆盖内. 逐根 fail-closed, 根缺失即返 1.
BASES = [
    PROJECT_ROOT / "src" / "kernel",
    PROJECT_ROOT / "host-tests",
    PROJECT_ROOT / "src" / "user",
]

# C 风格类型后缀 (用于类型别名/字段类型/参数)
C_TYPE_SUFFIX = re.compile(r"\b(?:u8|u16|u32|u64|i8|i16|i32|i64|usize|isize)_t\b")

# ── `*_t` 后缀棘轮 (P-82 丙) ────────────────────────────────────────
# 为什么不是「一律禁止」: 全树实测 23 个 `*_t` 名字里, 5 个是测试里的**文件名
# 字符串**(`/fd_meta_t` 等)、3 个只在注释里解释「与 C 版本 spinlock_t 兼容」、
# 14 个是 C 标准/ABI 名. 一律禁止会撞这三类, 而真正新增的类型名一个也抓不到 ——
# 所以走棘轮: 存量冻结, 只拦新增, 且必须在**名字位置**判断 (先剥字符串与行注释).
T_SUFFIX_BASELINE = PROJECT_ROOT / "scripts" / "audit_c_naming.t_suffix_baseline.json"

# C 标准 / Linux ABI 名: 改它们会破 ABI, 不属于「C 命名残留」的处置对象.
C_STD_ALLOW = frozenset({
    "uint8_t", "uint16_t", "uint32_t", "uint64_t",
    "int8_t", "int16_t", "int32_t", "int64_t",
    "size_t", "ssize_t", "pid_t", "uid_t", "gid_t", "mode_t", "dev_t", "off_t",
    "time_t", "clock_t", "suseconds_t", "sigset_t", "siginfo_t", "sigval_t",
    "timer_t", "idtype_t", "socklen_t", "sa_family_t", "pthread_attr_t", "id_t",
    "caddr_t", "nlink_t", "blksize_t", "blkcnt_t", "ino_t", "key_t", "rlim_t",
    "fsblkcnt_t", "fsfilcnt_t", "useconds_t",
})

T_SUFFIX_NAME = re.compile(r"\b([A-Za-z_][A-Za-z0-9_]*_t)\b")

# C 风格函数/方法名 (kfree/kmalloc 出现在 Rust 函数名中)
# 排除: extern "C" / #[no_mangle] / C-ABI 兼容导出
# 模式: 在 fn 关键字后出现 kmalloc/kfree 单词
FN_C_NAMING = re.compile(r"\bfn\s+[a-zA-Z_]*?(kfree|kmalloc)\b")

# 项目内部保留的"kmalloc/kfree"命名 (历史命名约定, 已文档化为非 C-ABI)
# 仅在 mm 命名空间下视为允许
LEGACY_KMALLOC_NAMES = frozenset({
    "get_kmalloc",
})

# 允许位置: 注释、字符串字面量、extern "C" 块、宏定义
ALLOW_LINE_MARKERS = (
    "//",  # 注释行
    "*",   # 多行注释
    'extern "C"',  # C-ABI 块
    'extern "system"',
    "#[no_mangle]",
)


def is_allowed_line(line: str, prev_lines: list[str] = None) -> bool:
    stripped = line.lstrip()
    if stripped.startswith("//"):
        return True
    if stripped.startswith("*"):
        return True
    if "extern \"C\"" in line or "extern \"system\"" in line:
        return True
    if "no_mangle" in line:
        return True
    # 检查前 3 行是否含 no_mangle 属性 (跨行属性场景)
    if prev_lines:
        for prev in prev_lines[-3:]:
            if "no_mangle" in prev:
                return True
            if "extern \"C\"" in prev or "extern \"system\"" in prev:
                return True
    return False


def strip_strings_and_comment(line: str) -> str:
    """剥掉字符串字面量与 `//` 行注释, 只留「名字位置」的文本.

    棘轮判的是标识符, 不是文本: 少了这层, 测试里的文件名 `"/fd_meta_t"` 与注释
    里「与 C 版本 `spinlock_t` 兼容」都会变成假阳性.
    """
    out: list[str] = []
    in_str = False
    i = 0
    while i < len(line):
        ch = line[i]
        if in_str:
            if ch == "\\":
                i += 2
                continue
            if ch == '"':
                in_str = False
            i += 1
            continue
        if ch == '"':
            in_str = True
            i += 1
            continue
        if ch == "/" and i + 1 < len(line) and line[i + 1] == "/":
            break
        out.append(ch)
        i += 1
    return "".join(out)


def load_t_suffix_baseline() -> tuple[dict, str]:
    """读 `*_t` 棘轮基线; 读不到/格式坏一律 fail-closed (返回 ({}, 成因))."""
    try:
        payload = json.loads(T_SUFFIX_BASELINE.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return {}, f"缺基线快照 {T_SUFFIX_BASELINE.name}"
    except (OSError, json.JSONDecodeError) as exc:
        return {}, f"基线快照不可读: {exc}"
    entries = payload.get("entries")
    if not isinstance(entries, dict):
        return {}, "基线快照缺 entries 段"
    return entries, ""


def dump_t_suffix_baseline(counts: dict) -> str:
    payload = {
        "_meta": {
            "generated_by": "python3 scripts/audit_c_naming.py --update-baseline",
            "口径": "`*_t` 后缀的存量冻结 (P-82 丙 棘轮): 只拦新增, 不是豁免. "
                    "键为标识符名, 值为出现处数. C 标准/ABI 名不在基线内 (见 C_STD_ALLOW), "
                    "`u8_t` 一族由 C_TYPE_SUFFIX 硬零执法.",
            "note": "改名会让旧名变「基线过期」而红 —— 这是有意的: 收缩也必须重导快照.",
        },
        "totals": {"names": len(counts), "sites": sum(counts.values())},
        "entries": dict(sorted(counts.items())),
    }
    return json.dumps(payload, ensure_ascii=False, indent=2) + "\n"


def main() -> int:
    missing = [str(b.relative_to(PROJECT_ROOT)) for b in BASES if not b.exists()]
    if missing:
        print(f"error: 覆盖根缺失 (fail-closed, P-50 丙): {', '.join(missing)}", file=sys.stderr)
        return 1

    update_baseline = "--update-baseline" in sys.argv[1:]

    issues: list[str] = []
    read_errors: list[str] = []
    t_counts: dict[str, int] = {}

    baseline, baseline_err = load_t_suffix_baseline()
    if baseline_err and not update_baseline:
        print(f"error: {baseline_err} (fail-closed, P-82 丙)", file=sys.stderr)
        return 2

    rs_files = sorted(p for b in BASES for p in b.rglob("*.rs"))
    if not rs_files:
        print(
            "error: 扫描面为 0 (fail-closed, P-81 乙): audit_c_naming 未扫到任何 .rs 文件",
            file=sys.stderr,
        )
        return 2

    for rs_file in rs_files:
        try:
            content = rs_file.read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as exc:
            # P-60 丙: 原实现静默 continue ⇒ 读失败文件既不计数也不报错, 扫描面静默缩小.
            # 现按 fail-closed 处理: 点名单文件并在退出码中体现.
            read_errors.append(f"{rs_file.relative_to(PROJECT_ROOT)}: {exc}")
            continue

        rel = rs_file.relative_to(PROJECT_ROOT)

        lines = content.splitlines()
        # 预计算每行的 extern "C" 块嵌套深度 (O(n) 扫描)
        extern_depth = [0] * (len(lines) + 1)
        depth = 0
        for i, line in enumerate(lines):
            if 'extern "C"' in line and '{' in line:
                depth += 1
            elif depth > 0:
                depth += line.count('{') - line.count('}')
                depth = max(depth, 0)
            extern_depth[i + 1] = depth

        for lineno, line in enumerate(lines, start=1):
            prev_lines = lines[max(0, lineno-4):lineno-1]
            if is_allowed_line(line, prev_lines=prev_lines):
                continue

            in_extern_block = extern_depth[lineno]

            # `*_t` 棘轮计数: 名字位置 (剥字符串/行注释), 跳过 C 标准名与硬零族.
            # 三方树 (vendor/ 与 locked smoltcp) 不在射程: 它们不由本仓命名政策约束,
            # 实测 `set_t` 只在 smoltcp 里、`double_t` 只在 vendor/libm 的块注释里.
            if "vendor/" in str(rel) or "smoltcp/" in str(rel):
                continue
            stripped_line = strip_strings_and_comment(line)
            if stripped_line.lstrip().startswith(("/*", "*")):
                continue  # 块注释行/单行块注释
            for t_match in T_SUFFIX_NAME.finditer(stripped_line):
                t_name = t_match.group(1)
                if t_name in C_STD_ALLOW or C_TYPE_SUFFIX.fullmatch(t_name):
                    continue
                t_counts[t_name] = t_counts.get(t_name, 0) + 1

            # C 类型后缀
            if C_TYPE_SUFFIX.search(line):
                # 排除字符串中的 C 类型字面量
                m = C_TYPE_SUFFIX.search(line)
                if m:
                    # 排除 "C:\..." 之类路径
                    issues.append(
                        f"{rel}:{lineno}: C 风格类型后缀 `{m.group(0)}`: {line.strip()[:100]}"
                    )

            # C 风格函数名 (kmalloc/kfree 作为 fn 名)
            if FN_C_NAMING.search(line):
                # 排除调用点 (如 kmalloc_align(...)
                if re.search(r"\bfn\s+", line):
                    m = FN_C_NAMING.search(line)
                    if m:
                        # 项目内部保留名 (mm 命名空间下)
                        if "mm/kmalloc" in str(rel) or "mm/api.rs" in str(rel):
                            # 提取完整 fn 名
                            full_match = re.search(r"\bfn\s+([a-zA-Z_][a-zA-Z0-9_]*)\b", line)
                            if full_match and full_match.group(1) in LEGACY_KMALLOC_NAMES:
                                continue
                        # extern "C" 块内的 fn 声明 (FFI import)
                        if in_extern_block > 0:
                            continue
                        issues.append(
                            f"{rel}:{lineno}: C 风格 fn 命名 `{m.group(0)}`: {line.strip()[:100]}"
                        )

    if issues:
        print("I-07 audit FAILED:")
        for issue in issues[:50]:
            print(f"  {issue}")
        if len(issues) > 50:
            print(f"  ... and {len(issues) - 50} more")

    if read_errors:
        print(f"error: {len(read_errors)} 个文件读取失败 (fail-closed, P-60 丙):", file=sys.stderr)
        for read_err in read_errors[:20]:
            print(f"  {read_err}", file=sys.stderr)
        if len(read_errors) > 20:
            print(f"  ... and {len(read_errors) - 20} more", file=sys.stderr)

    # ── `*_t` 棘轮双向对账 ───────────────────────────────────────
    if update_baseline:
        T_SUFFIX_BASELINE.write_text(dump_t_suffix_baseline(t_counts), encoding="utf-8")
        print(f"基线快照已重写: {T_SUFFIX_BASELINE.name} "
              f"({len(t_counts)} 个名字 / {sum(t_counts.values())} 处)")
        return 1 if (issues or read_errors) else 0

    t_new = sorted(set(t_counts) - set(baseline))
    t_stale = sorted(set(baseline) - set(t_counts))
    if t_new:
        print(f"I-07 `_t` 棘轮: 新增 {len(t_new)} 个 `*_t` 名字 (基线未登记):")
        for name in t_new[:20]:
            print(f"  ✗ {name} ({t_counts[name]} 处)")
        issues.append(f"新增 `*_t` 命名 {len(t_new)} 个")
    if t_stale:
        print(f"I-07 `_t` 棘轮: 基线里 {len(t_stale)} 个名字已消失 (快照过期):")
        for name in t_stale[:20]:
            print(f"  ✗ {name} (基线 {baseline[name]} 处 / 当前 0)")
        issues.append(f"`*_t` 基线过期 {len(t_stale)} 个")

    if issues or read_errors:
        return 1

    print(f"I-07 audit PASSED: 0 C 风格命名残留 (`*_t` 棘轮 {len(t_counts)} 个存量名字)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
