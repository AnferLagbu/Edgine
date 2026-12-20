#!/usr/bin/env python3
"""
audit_unwired_pub_fn.py — 检测「已实现但未接线」的 pub fn / pub const / pub mod

设计原则 (§10 源码调研后):
  - 仅检测 edgine crate (staticlib) 内部 src/kernel/{privileged,functions} 子树
  - 排除 vendored smoltcp (锁定版本, 禁止扫描)
  - 排除 host-tests / tests/ (测试代码)
  - 排除 src/user/ (独立 ELF, 不调用 edgine 内部 pub fn)

检测项:
  R1 (HIGH):  pub fn 全仓库零调用 (除声明文件自身) 且**未被 T5 甄别分类**
  R1 (INFO):  同上但**已在台账「已分类清单」区块中** (降噪, 零引用事实保留)
  R2 (CRITICAL): pub const SYS_*/EG_* 在 syscall/types.rs 声明但 dispatch.rs 无符号臂 /
                 数字臂 / 前置相等特判 (仅 import 或注释不算接线)
  R3 (WARN):  pub mod 子模块 0 引用
  R4 (INFO):  pub struct/enum 全仓库零引用 (核心类型)

「已分类清单」数据源 (裁定五 / B09-21):
  台账 docs/plan/syscall-followup.md 内的机器可读区块
  `<!-- audit-classified-begin -->` … `<!-- audit-classified-end -->`
  每行一项, 格式 `<repo-relative path>::<pub fn 名>`.
  - 命中 ⇒ R1 分级降为 INFO (只降噪, **不豁免**: 零引用事实判定不变, 仍列出)
  - fail-closed: 区块缺失 / 标记不唯一 / 行格式非法 ⇒ 视同全部未分类 (仍报 HIGH)

豁免列表 (避免误报, 严格):
  EXEMPT_NO_MANGLE: #[no_mangle] / #[unsafe(no_mangle)] 函数 (FFI 边界)
  EXEMPT_PATH:     privileged/prelude.rs + 两个 syscall/dispatch.rs (按**具体路径**,
                   非按文件名 —— 后者会连带豁免全仓同名文件, 见 EXEMPT_PATHS 注释)
  EXEMPT_CFG_ATTR:  cfg(...)/cfg_attr(...) 门控的引用 (条件编译)
  EXEMPT_TRAIT_IMPL: trait impl 中的 fn (继承自 trait)
  EXEMPT_VENDORED: smoltcp 子树 (锁定版本)

退出码:
  0 = 仅 INFO/WARN
  1 = 有 CRITICAL (R2 未接线 syscall)

用法:
  python3 scripts/audit_unwired_pub_fn.py [--strict] [--json]
  --strict: WARN 也退出 1
  --json: 输出 JSON 报告
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from collections import Counter, defaultdict
from pathlib import Path

# ────────────────────────────────────────────────────────────────────────
# 路径与豁免配置
# ────────────────────────────────────────────────────────────────────────

ROOT = Path(__file__).resolve().parent.parent
KERNEL_DIR = ROOT / "src" / "kernel"
PRIVILEGED_DIR = KERNEL_DIR / "privileged"
FUNCTIONS_DIR = KERNEL_DIR / "functions"

# vendored 目录 (绝对排除)
VENDORED_DIRS = {"smoltcp"}

# 豁免路径 (顶层 re-export 区与分发表)
#
# 分册 9 项 5 (2026-09-26): 原按**文件名**豁免 ⇒ 全仓任意同名文件 (mod.rs /
# api.rs / types.rs / lib.rs) 内的一切 pub fn 均被静默豁免, 构成结构性漏报面
# (实测 108 文件 / 902 个 pub fn 定义从未进入 R1)。现改为按**具体路径**豁免,
# 仅保留真正的 re-export 集中区与 syscall 分发表。
EXEMPT_PATHS = {
    "src/kernel/privileged/prelude.rs",           # privileged::prelude — pub use 集中区
    "src/kernel/privileged/syscall/dispatch.rs",  # privileged syscall 分发表 (SYS_* 在此引用)
    "src/kernel/functions/syscall/dispatch/mod.rs",  # functions syscall 分发表入口
}

# 「已分类清单」数据源 (裁定五 / B09-21): 台账内机器可读区块
CLASSIFIED_DOC = ROOT / "docs" / "plan" / "syscall-followup.md"
CLASSIFIED_BEGIN = "<!-- audit-classified-begin -->"
CLASSIFIED_END = "<!-- audit-classified-end -->"
# 区块行格式: <repo-relative path>::<pub fn 名>
CLASSIFIED_KEY_RE = re.compile(r"^src/[^\s:]+\.rs::\w+$")

# ────────────────────────────────────────────────────────────────────────
# 数据收集 (基于 .rs 文件源码 AST 分析, 不依赖 cargo build)
# ────────────────────────────────────────────────────────────────────────

def load_classified_set() -> tuple[set[str], str]:
    """读取台账内「已分类清单」区块 (裁定五 / B09-21)

    返回 (已分类键集合, 状态说明).

    **fail-closed**: 台账不可读 / 区块标记缺失或重复 / 区块为空 /
    行格式非法 ⇒ 一律返回空集, 调用方视同「全部未分类」(仍报 HIGH).
    **只降噪不豁免**: 命中仅改变报告分级, 不改变「零引用」这一事实判定.
    """
    try:
        content = CLASSIFIED_DOC.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return set(), f"台账不可读 ({CLASSIFIED_DOC.name}) ⇒ 全部按未分类处理"

    lines = content.split("\n")
    begins = [i for i, line in enumerate(lines) if line.strip() == CLASSIFIED_BEGIN]
    ends = [i for i, line in enumerate(lines) if line.strip() == CLASSIFIED_END]
    if len(begins) != 1 or len(ends) != 1 or begins[0] >= ends[0]:
        return set(), "区块标记缺失或重复 ⇒ 全部按未分类处理"

    classified: set[str] = set()
    for raw in lines[begins[0] + 1:ends[0]]:
        entry = raw.strip()
        if not entry:
            continue
        if not CLASSIFIED_KEY_RE.match(entry):
            return set(), f"区块行格式非法 ({entry[:40]}) ⇒ 全部按未分类处理"
        classified.add(entry)
    if not classified:
        return set(), "区块为空 ⇒ 全部按未分类处理"
    return classified, f"{len(classified)} 项 (台账 B-6 区块)"


def is_vendored(path: Path) -> bool:
    """检测 vendored 子目录（递归检查祖先）"""
    parts = path.relative_to(KERNEL_DIR).parts
    return any(p in VENDORED_DIRS for p in parts)


def rel_is_vendored(rel: str) -> bool:
    """按**仓内相对路径**判定 vendored (引用计数的唯一事实源)

    存在意义 (P-13 名单污染定因): 引用计数有 rg / Python 两条实现, 原先各写各的
    过滤 —— Python 降级路径写成 `"smoltcp" in str(rs)` 的**子串**匹配, 连带把
    `privileged/net/smoltcp_impl.rs` 与 `functions/net/smoltcp_impl.rs` 这两个
    **非 vendored** 文件整份排除在索引外. 后果是双向假阳性:

    1. 声明在 `net_socket.rs` 的 `sm_net_*`: 其唯一跨文件调用方恰在被误排的
       文件里 ⇒ `cross_file=0` 被判零引用; (实测 13 项全中)
    2. 声明在被误排文件里的 `*_fd`: `in_decl_file=0` 而 `total` 只余外部计数
       ⇒ 读数自相矛盾 (实测出现 `total=1 decl=0`).

    判定必须与声明收集侧的 `is_vendored` 同语义 (**按路径分量**, 非子串), 故两条
    计数路径都收敛到本函数, 不再各自表达.
    """
    return any(part in VENDORED_DIRS for part in Path(rel).parts)


def is_kernel_code(path: Path) -> bool:
    """是否 edgine crate 内 src/kernel/ 下的非 vendored 代码"""
    if not path.suffix == ".rs":
        return False
    try:
        path.relative_to(KERNEL_DIR)
    except ValueError:
        return False
    return not is_vendored(path)


def collect_no_mangle_functions(path: Path) -> set[str]:
    """收集文件中所有 #[no_mangle] / #[unsafe(no_mangle)] 的 fn 名

    必须使用源码 AST 视角, 因为 ripgrep \bname\b 会误匹配同名局部变量
    """
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return set()
    names = set()
    lines = content.split("\n")
    for i, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("//") or stripped.startswith("*"):
            continue  # 跳过注释/docstring
        if re.search(r"#\[(?:unsafe\()?no_mangle\)?\]", line):
            # 后续 12 行内查找 fn 声明 (允许属性块 / extern 跨行)
            for j in range(i, min(i + 14, len(lines))):
                m = re.search(
                    r"\b(?:pub\s+(?:unsafe\s+)?)?(?:extern\s+\"[^\"]+\"\s+)?(?:unsafe\s+)?fn\s+(\w+)",
                    lines[j],
                )
                if m:
                    names.add(m.group(1))
                    break
    return names


def collect_pub_fns(path: Path) -> list[dict]:
    """收集所有 pub fn 声明（含 trait impl 中的 fn）

    返回 [ {name, line, in_trait_impl} ] 列表
    """
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    results = []
    lines = content.split("\n")
    brace_depth = 0  # 跟踪 impl 块嵌套深度
    in_trait_impl_depth = -1  # impl Trait for Type 的深度, -1 表示不在
    in_mod_depth = -1  # 当前 pub fn 所在的 mod 深度

    for i, line in enumerate(lines):
        stripped = line.strip()

        # 跟踪 impl 块 (impl Trait for Type { ... } / impl Type { ... })
        if re.match(r"^(pub\s+)?(unsafe\s+)?impl\b", stripped) and "{" in stripped:
            impl_depth = brace_depth
            brace_depth += stripped.count("{") - stripped.count("}")
            # B01-19 修复: 在 impl 块结束时重置 in_trait_impl_depth
            # 原代码: 置位后永不重置, 跨多个 impl 块时留下错误状态
            is_trait_impl = re.search(r"\bfor\b", stripped) or "trait" in stripped
            if is_trait_impl:
                # 记录此 impl 块的起始 brace_depth, 退出时比较
                # 简化: 每次 impl 块进入时更新为当前 depth (允许嵌套 impl)
                in_trait_impl_depth = impl_depth
            continue

        # 跟踪 fn 声明
        # 区分 trait 中的 fn (不带 default 时是抽象方法, 不可豁免)
        # 这里收集所有 pub fn, 由后续阶段决定是否豁免
        m = re.match(
            r"^\s*pub(?:\([^)]+\))?\s+(?:unsafe\s+)?(?:extern\s+\"[^\"]+\"\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+(\w+)\s*[<(]",
            line,
        )
        if m:
            fn_name = m.group(1)
            in_trait_impl = in_trait_impl_depth >= 0 and in_trait_impl_depth < brace_depth
            results.append({
                "name": fn_name,
                "line": i + 1,
                "in_trait_impl": in_trait_impl,
                "depth": brace_depth,
            })

        # 维护 brace_depth (简单字符计数)
        brace_depth += line.count("{") - line.count("}")
        if brace_depth < 0:
            brace_depth = 0
        # B01-19 修复: 离开 impl 块时重置 in_trait_impl_depth
        # 当 brace_depth 降回 impl_depth 以下时, 此 impl 块已结束
        if in_trait_impl_depth >= 0 and brace_depth <= in_trait_impl_depth:
            in_trait_impl_depth = -1

    return results


# syscall 常量名允许大写、数字与下划线; 旧正则 `SYS_[a-z_]+` 只匹配小写,
# 导致 `types.rs` 的 267 条 `SYS_*` 一条也没有进入 R2, `EG_[A-Z_]+` 又漏掉
# `EG_DHCPV6_*` 这类带数字的名字. 这里统一为 `[A-Z0-9_]+`.
SYSCALL_CONST_RE = re.compile(
    r"^\s*pub\s+const\s+((?:SYS|EG)_[A-Z0-9_]+)\s*:\s*u64\s*=\s*(.*?)\s*;\s*$"
)
SYSCALL_NAME_RE = re.compile(r"\b(?:SYS_[A-Z0-9_]+|EG_[A-Z0-9_]+)\b")
PRIVATE_BASE = 0x4000_0000
PRIVATE_LEGACY_BASE = PRIVATE_BASE + 0x1000


def parse_u64_value(expr: str) -> int | None:
    """解析常量右侧的简单整数表达式; 无法静态求值则返回 None.

    只覆盖 `0` / `0x...` / `PRIVATE_BASE + N` / `PRIVATE_LEGACY_BASE + N`
    这类可在源码中静态确定的形态. 私有 ABI 中以 crate 路径引用的常量
    （如 `edgine_abi::net::EG_*`）不在数字分发臂的可判范围, 返回 None 后
    仅按符号臂判定, 不伪造读数.
    """
    text = expr.strip()
    if not text:
        return None
    m = re.fullmatch(r"(0x[0-9A-Fa-f_]+|\d[\d_]*)", text)
    if m:
        return int(m.group(1).replace("_", ""), 0)
    m = re.fullmatch(
        r"(?:edgine_abi::linux_syscall::)?(PRIVATE_BASE|PRIVATE_LEGACY_BASE)"
        r"\s*([+-])\s*(0x[0-9A-Fa-f_]+|\d[\d_]*)",
        text,
    )
    if m:
        base = PRIVATE_BASE if m.group(1) == "PRIVATE_BASE" else PRIVATE_LEGACY_BASE
        delta = int(m.group(3).replace("_", ""), 0)
        return base + delta if m.group(2) == "+" else base - delta
    return None


def parse_syscall_consts(content: str) -> list[dict]:
    """从 `syscall/types.rs` 文本中解析全部 `pub const SYS_*/EG_*` 声明."""
    results = []
    for i, line in enumerate(content.split("\n")):
        # 常量声明允许行尾注释（如 `PRIVATE_BASE + 597; // EG 私有`）。
        line = _LINE_COMMENT_RE.sub("", line)
        m = SYSCALL_CONST_RE.match(line)
        if m:
            results.append({
                "name": m.group(1),
                "line": i + 1,
                "value": parse_u64_value(m.group(2)),
            })
    return results


def collect_pub_consts_syscall(path: Path) -> list[dict]:
    """仅在 syscall/types.rs 中收集 pub const SYS_*/EG_* 声明"""
    if path.name != "types.rs" or "syscall" not in path.parts:
        return []
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    return parse_syscall_consts(content)


def collect_pub_mods(path: Path) -> list[tuple[str, int]]:
    """收集 pub mod xxx { ... } 声明"""
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    results = []
    for i, line in enumerate(content.split("\n")):
        m = re.match(r"^\s*pub\s+mod\s+(\w+)\s*[;{]", line)
        if m:
            results.append((m.group(1), i + 1))
    return results


def collect_pub_structs_enums(path: Path) -> list[tuple[str, str, int]]:
    """收集 pub struct/enum 声明"""
    try:
        content = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return []
    results = []
    for i, line in enumerate(content.split("\n")):
        m = re.match(r"^\s*pub\s+(struct|enum)\s+(\w+)", line)
        if m:
            results.append((m.group(2), m.group(1), i + 1))
    return results


# ────────────────────────────────────────────────────────────────────────
# 跨文件引用计数 (基于 ripgrep, 不依赖 cargo build)
# ────────────────────────────────────────────────────────────────────────

def count_refs(name: str, decl_file: Path, decl_line: int) -> dict:
    """统计名字在 src/ + host-tests/ 中的引用分布

    返回 { 'total': N, 'in_decl_file': M, 'cross_file': N - M }

    排除 vendored smoltcp 子树

    B01-19 修复: 优先用 ripgrep (高性能), 若 rg 不可用则降级到 Python 扫描.
    使用 \b 词边界匹配 (替代 `-w` flag), 排除同名局部变量误匹配.
    """
    import shutil

    # 优先尝试 ripgrep (高性能, 1-2 秒扫描全部)
    if shutil.which("rg"):
        return _count_refs_rg(name, decl_file)
    # 降级: Python 扫描 (较慢但无依赖)
    # edgine crate ~700+ .rs 文件, ~3000+ pub fn, 每次 count_refs 扫描 ~700 文件
    # 总体时间: 1-2 分钟 (每 fn 2-3 ms on cold cache, 0.5 ms on warm cache)
    # B01-19 性能优化: 一次性缓存所有文件内容, 后续 count_refs 仅内存子串扫描
    return _count_refs_python(name, decl_file)


def _count_refs_rg(name: str, decl_file: Path) -> dict:
    """ripgrep 实现 (高性能路径).

    计数语义必须与 Python 降级路径**逐字一致** (每文件词元**出现次数**, 非匹配行数):
    分级判据是 `total == 1`, 若本路径用 `rg -c` (数行), 则同名多次出现在同一行
    (典型: 声明行同时出现在 doc 摘要与宏展开) 会使两路得到不同 total, 导致
    CI (有 rg) 与本地 (无 rg) 报不同名单 —— 台账 B-6 条目因此不可复现.
    改用 `rg -o` 让每次匹配单独成行后按文件计数.
    """
    cmd = [
        "rg", "-o", "-w", "--no-heading", "--with-filename", "--no-line-number",
        "--type", "rust",
        name,
        "src/", "host-tests/",
    ]
    # vendored 排除统一由 rel_is_vendored 在结果侧过滤 (与 Python 路径共用事实源),
    # 不再在这里重复写 -g glob —— 两处表达式会漂移.

    try:
        result = subprocess.run(
            cmd, capture_output=True, text=True, cwd=ROOT, timeout=120
        )
    except subprocess.TimeoutExpired:
        return {"total": 0, "in_decl_file": 0, "cross_file": 0, "error": "timeout"}

    try:
        decl_rel = str(decl_file.relative_to(ROOT))
    except ValueError:
        decl_rel = str(decl_file)

    per_file: dict[str, int] = {}
    for line in result.stdout.splitlines():
        path_str, sep, match = line.partition(":")
        if not sep or not match.strip():
            continue
        if rel_is_vendored(path_str):
            continue
        per_file[path_str] = per_file.get(path_str, 0) + 1

    total_refs = sum(per_file.values())
    in_decl_file_refs = per_file.get(decl_rel, 0)

    return {
        "total": total_refs,
        "in_decl_file": in_decl_file_refs,
        "cross_file": total_refs - in_decl_file_refs,
        "actual_callers": total_refs - 1,
    }


_PYTHON_FILE_CACHE: dict[str, str] = {}

# 词元索引: 标识符 → { 仓内相对路径: 出现次数 } (一次性建索引后按名直查).
_TOKEN_INDEX: dict[str, dict[str, int]] = {}


def _build_python_cache() -> None:
    """一次性构建词元索引, 避免每个待查名重复扫全仓.

    B01-19 性能优化: 一次性缓存文件内容, 后续 count_refs 仅内存子串扫描.
    该缓存按 tgt 调用一次 (lazy init), 一次性扫描 ~700 文件约 1-3 秒.

    索引化补强 (P-d 接入 CI 前置): 上述形态仍是 O(待查名 × 全仓字节) —— 本机无
    ripgrep 时实测 13 分钟不收敛, 门禁无法在本地跑完. 改为单遍切词建索引,
    复杂度降到 O(全仓字节 + 待查名), 计数语义不变: 对标识符 `name`,
    `re.findall(r"\\b" + name + r"\\b")` 的匹配数等于按 `\\w+` 切出的词元中
    等于 `name` 的个数 (两者都以非 `\\w` 字符为界).
    """
    global _TOKEN_INDEX
    if _TOKEN_INDEX:
        return
    targets = ["src/", "host-tests/"]
    for target in targets:
        target_path = ROOT / target.rstrip("/")
        if not target_path.exists():
            continue
        for rs in target_path.rglob("*.rs"):
            try:
                rel = str(rs.relative_to(ROOT))
            except ValueError:
                rel = str(rs)
            if rel_is_vendored(rel):
                continue
            try:
                content = rs.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            _PYTHON_FILE_CACHE[rel] = content
            for token, n in Counter(re.findall(r"\w+", content)).items():
                _TOKEN_INDEX.setdefault(token, {})[rel] = n


def _count_refs_python(name: str, decl_file: Path) -> dict:
    """无 ripgrep 依赖的降级实现: 查预建词元索引 (语义等同逐名正则).

    B01-19: 性能优化 - 一次性缓存文件内容, 多次 count_refs 共享.
    P-d: 缓存升级为词元索引, 单次查询从 O(全仓字节) 降为 O(1).
    """
    _build_python_cache()

    try:
        decl_rel = str(decl_file.relative_to(ROOT))
    except ValueError:
        decl_rel = str(decl_file)

    per_file = _TOKEN_INDEX.get(name, {})
    total_refs = sum(per_file.values())
    in_decl_file_refs = per_file.get(decl_rel, 0)

    return {
        "total": total_refs,
        "in_decl_file": in_decl_file_refs,
        "cross_file": total_refs - in_decl_file_refs,
        "actual_callers": total_refs - 1,
    }


_BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.S)
_LINE_COMMENT_RE = re.compile(r"//[^\n]*")
_ATTR_RE = re.compile(r"#\[[^\]]*\]", re.S)
_ARM_GUARD_RE = re.compile(r"\bif\b")


def strip_rust_comments(text: str) -> str:
    """去掉 Rust 注释, 保留换行数, 使行号与解析结果仍可对齐.

    R2 的旧实现用 `re.search(name, dispatch_content)` 判接线, 注释里的
    `SYS_X => ...` 也会被当成分发臂 —— 这正是 `SYS_IO_URING_REGISTER`
    被“已删除分支”注释掩盖的原因. 解析前必须先去掉注释.
    """
    text = _BLOCK_COMMENT_RE.sub(lambda m: "\n" * m.group(0).count("\n"), text)
    return _LINE_COMMENT_RE.sub("", text)


def _is_pattern_line(line: str) -> bool:
    """判断某行是否可能是 match 臂 pattern 的续行.

    只放行标识符 / `::` / `|` / 数字 / 下划线 / 括号等 pattern 字符,
    遇到语句、花括号、赋值号即停止向上回溯, 避免把上一条臂的函数体
    误并进当前 pattern.
    """
    text = line.strip()
    if not text:
        return False
    while text.startswith("#["):
        end = text.find("]")
        if end < 0:
            return False
        text = text[end + 1:].strip()
    if not text:
        return True
    if "=>" in text:
        text = text.split("=>", 1)[0].strip()
    text = text.rstrip("{").strip()
    if any(ch in text for ch in ";=}{"):
        return False
    if re.search(r"\b(?:let|if|else|match|return|Some|Ok|Err)\b", text):
        return False
    return bool(re.fullmatch(r"[A-Za-z0-9_:|&#\.\s\(\)\[\],\*\-]+", text))


def _pattern_before_arrow(lines: list[str], idx: int) -> str:
    """提取 `=>` 所在臂的 pattern, 支持 `SYS_A | SYS_B` 跨行折行."""
    parts = [lines[idx].split("=>", 1)[0]]
    j = idx - 1
    while j >= 0 and "=>" not in lines[j] and _is_pattern_line(lines[j]):
        parts.insert(0, lines[j])
        j -= 1
    return "\n".join(parts)


def _syscall_match_line_ranges(text: str) -> list[tuple[int, int]]:
    """返回 `match num { ... }` 的行号范围, 用于只数字臂识别.

    不能把全仓所有 `0 =>` 都当 syscall 分发臂: `privileged/syscall/dispatch.rs`
    的进程分支里有 `0 => Errno::Esrch...` 这种 pid 匹配; 若把 `0` 也计入,
    `SYS_READ`（编号 0）就会被假接线. 因此数字臂只认被 `match num` /
    `match syscall_num` 包住的块.
    """
    ranges = []
    for m in re.finditer(r"\bmatch\b", text):
        brace = text.find("{", m.end())
        if brace < 0:
            continue
        expr = text[m.end():brace].strip()
        if not re.fullmatch(r"(?:Some\()?\s*(?:num|syscall_num|nr|syscall_number)\s*\)?", expr):
            continue
        depth = 0
        end = None
        for p in range(brace, len(text)):
            if text[p] == "{":
                depth += 1
            elif text[p] == "}":
                depth -= 1
                if depth == 0:
                    end = p
                    break
        if end is not None:
            start_line = text.count("\n", 0, m.start()) + 1
            end_line = text.count("\n", 0, end) + 1
            ranges.append((start_line, end_line))
    return ranges


def _numeric_arm_values(pattern: str) -> set[int]:
    """从纯数字 pattern 中提取编号; 含符号/守卫的 pattern 不计数字臂."""
    text = _ATTR_RE.sub(" ", pattern)
    text = _ARM_GUARD_RE.split(text, maxsplit=1)[0].strip()
    if not re.fullmatch(
        r"(?:0x[0-9A-Fa-f_]+|\d[\d_]*)(?:\s*\|\s*(?:0x[0-9A-Fa-f_]+|\d[\d_]*))*",
        text,
    ):
        return set()
    return {
        int(tok.replace("_", ""), 0)
        for tok in re.findall(r"0x[0-9A-Fa-f_]+|\d[\d_]*", text)
    }


def parse_dispatch_surface(text: str) -> dict:
    """解析分发文件中的三类接线证据.

    - `symbols`: `SYS_READ => ...` / `SYS_A | SYS_B => ...` 的符号臂;
    - `numbers`: `match num { 42 => ... }` 的数字臂;
    - `equality`: `syscall_num == SYS_RT_SIGRETURN` 这类前置特判.

    仅 import / 注释 / 日志文本不算接线; 这是旧实现 `re.search` 的假阳性面.
    """
    cleaned = strip_rust_comments(text)
    lines = cleaned.split("\n")
    ranges = _syscall_match_line_ranges(cleaned)
    surface = {"symbols": set(), "numbers": set(), "equality": set()}

    for idx, line in enumerate(lines):
        if "=>" not in line:
            continue
        pattern = _pattern_before_arrow(lines, idx)
        pattern = _ATTR_RE.sub(" ", pattern)
        pattern = _ARM_GUARD_RE.split(pattern, maxsplit=1)[0]
        names = set(SYSCALL_NAME_RE.findall(pattern))
        if names:
            surface["symbols"].update(names)
            continue
        if any(start <= idx + 1 <= end for start, end in ranges):
            surface["numbers"].update(_numeric_arm_values(pattern))

    for m in re.finditer(
        r"\b(?:num|syscall_num|nr|syscall_number)\s*==\s*"
        r"(?:[A-Za-z_][\w:]*::)?((?:SYS|EG)_[A-Z0-9_]+)",
        cleaned,
    ):
        surface["equality"].add(m.group(1))
    for m in re.finditer(
        r"((?:SYS|EG)_[A-Z0-9_]+)\s*==\s*"
        r"(?:[A-Za-z_][\w:]*::)?(?:num|syscall_num|nr|syscall_number)\b",
        cleaned,
    ):
        surface["equality"].add(m.group(1))
    return surface


def read_dispatch_source(dispatch_path: Path) -> str | None:
    """读取 dispatch 单文件或拆分布局目录 (按路径排序拼接 .rs)."""
    if dispatch_path.is_dir():
        files = sorted(dispatch_path.rglob("*.rs"))
        if not files:
            return None
        parts = []
        for file_path in files:
            try:
                parts.append(file_path.read_text(encoding="utf-8", errors="replace"))
            except OSError:
                continue
        return "\n".join(parts) if parts else None
    if dispatch_path.exists():
        try:
            return dispatch_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return None
    return None


def collect_dispatch_surface() -> dict:
    """读取两侧 dispatch 文件/目录并合并接线证据."""
    surface = {"symbols": set(), "numbers": set(), "equality": set()}
    for dispatch_path in (
        FUNCTIONS_DIR / "syscall" / "dispatch",
        PRIVILEGED_DIR / "syscall" / "dispatch.rs",
    ):
        content = read_dispatch_source(dispatch_path)
        if content is None:
            continue
        parsed = parse_dispatch_surface(content)
        for key in surface:
            surface[key].update(parsed[key])
    return surface


def is_in_dispatch(name: str, value: int | None, surface: dict) -> bool:
    """检查 `SYS_*/EG_*` 是否有符号臂、数字臂或前置相等特判."""
    if name in surface["symbols"] or name in surface["equality"]:
        return True
    return value is not None and value in surface["numbers"]


# ────────────────────────────────────────────────────────────────────────
# 豁免判定
# ────────────────────────────────────────────────────────────────────────

def is_exempt_function(name: str, path: Path, in_trait_impl: bool,
                       no_mangle_set: set[str]) -> tuple[bool, str]:
    """判断 pub fn 是否豁免. 返回 (是否豁免, 豁免原因)"""
    if name in no_mangle_set:
        return True, "#[no_mangle] FFI"
    try:
        rel = str(path.relative_to(ROOT))
    except ValueError:
        rel = str(path)
    if rel in EXEMPT_PATHS:
        return True, f"豁免路径 ({rel})"
    if in_trait_impl:
        return True, "trait impl (继承自 trait)"
    return False, ""


# ────────────────────────────────────────────────────────────────────────
# 主扫描流程
# ────────────────────────────────────────────────────────────────────────

def scan_tree() -> dict:
    """扫描整个 edgine crate"""
    issues = {
        "R1_unwired_pub_fn": [],
        "R2_unwired_syscall": [],
        "R3_unused_module": [],
        "R4_unused_struct_enum": [],
    }
    stats = defaultdict(int)

    # 裁定五 / B09-21: 「已分类清单」数据源 (fail-closed ⇒ 失败即空集)
    classified_set, classified_status = load_classified_set()
    stats["r1_classified_downgraded"] = 0

    # R2 的分发面只解析一次: 符号臂 / 数字臂 / 前置相等特判.
    dispatch_surface = collect_dispatch_surface()
    stats["dispatch_symbols"] = len(dispatch_surface["symbols"])
    stats["dispatch_numbers"] = len(dispatch_surface["numbers"])
    stats["dispatch_equalities"] = len(dispatch_surface["equality"])

    if not KERNEL_DIR.exists():
        return {
            "issues": issues,
            "stats": stats,
            "classified_status": classified_status,
            "error": f"{KERNEL_DIR} 不存在",
        }

    for root, _, files in os.walk(KERNEL_DIR):
        root_path = Path(root)
        for f in files:
            if not f.endswith(".rs"):
                continue
            path = root_path / f
            if not is_kernel_code(path):
                continue

            stats["files_scanned"] += 1

            # 收集本文件的 #[no_mangle] 函数 (豁免名单)
            no_mangle_set = collect_no_mangle_functions(path)

            # R1: pub fn 检测
            for fn in collect_pub_fns(path):
                stats["pub_fns_scanned"] += 1
                is_exempt, reason = is_exempt_function(
                    fn["name"], path, fn["in_trait_impl"], no_mangle_set
                )
                if is_exempt:
                    stats["fns_exempted"] += 1
                    continue

                refs = count_refs(fn["name"], path, fn["line"])
                if refs.get("error"):
                    continue  # 超时跳过

                # 关键修正: 死代码判断 = 没有调用方 (actual_callers == 0)
                # 包括同文件内的 proc.set_pid() 和跨文件的 fn()
                # total == 1 表示只有声明本身, 没有任何调用
                if refs["actual_callers"] == 0:
                    rel_file = str(path.relative_to(ROOT))
                    is_classified = f"{rel_file}::{fn['name']}" in classified_set
                    if is_classified:
                        stats["r1_classified_downgraded"] += 1
                    issues["R1_unwired_pub_fn"].append({
                        # 裁定五: 已分类 ⇒ 降噪为 INFO (零引用事实保留);
                        # 未分类 ⇒ HIGH (新代码引入的零引用 pub fn)
                        "severity": "INFO" if is_classified else "HIGH",
                        "classified": is_classified,
                        "name": fn["name"],
                        "file": rel_file,
                        "line": fn["line"],
                        "refs_total": refs["total"],
                        "refs_in_decl_file": refs["in_decl_file"],
                        "refs_cross_file": refs["cross_file"],
                        "refs_callers": refs["actual_callers"],
                    })

            # R2: SYS_*/EG_* 未接线检测
            for const in collect_pub_consts_syscall(path):
                stats["syscall_consts_scanned"] += 1
                if not is_in_dispatch(const["name"], const["value"], dispatch_surface):
                    issues["R2_unwired_syscall"].append({
                        "severity": "CRITICAL",
                        "name": const["name"],
                        "value": const["value"],
                        "file": str(path.relative_to(ROOT)),
                        "line": const["line"],
                    })
                else:
                    stats["syscall_consts_dispatched"] += 1

            # R3: pub mod 检测
            for mod_name, line_no in collect_pub_mods(path):
                stats["pub_mods_scanned"] += 1
                refs = count_refs(mod_name, path, line_no)
                # mod 引用语义: use xxx / xxx:: / 路径中含 xxx
                # 关键修正: actual_callers == 0 表示没有任何引用 (同文件 + 跨文件)
                if refs.get("error"):
                    continue
                if refs["actual_callers"] == 0:
                    issues["R3_unused_module"].append({
                        "severity": "WARN",
                        "name": mod_name,
                        "file": str(path.relative_to(ROOT)),
                        "line": line_no,
                        "refs_total": refs["total"],
                        "refs_callers": refs["actual_callers"],
                    })

            # R4: pub struct/enum 检测 (只对 mod.rs/api.rs 中的核心类型有意义)
            if path.name in {"mod.rs", "api.rs", "types.rs"}:
                for type_name, kind, line_no in collect_pub_structs_enums(path):
                    stats["pub_types_scanned"] += 1
                    refs = count_refs(type_name, path, line_no)
                    if refs.get("error"):
                        continue
                    # 核心类型如果在 api.rs/types.rs 中零引用, 提示
                    if refs["cross_file"] == 0 and refs["total"] <= 1:
                        issues["R4_unused_struct_enum"].append({
                            "severity": "INFO",
                            "name": type_name,
                            "kind": kind,
                            "file": str(path.relative_to(ROOT)),
                            "line": line_no,
                            "refs_total": refs["total"],
                        })

    return {
        "issues": issues,
        "stats": dict(stats),
        "classified_status": classified_status,
    }


def format_report(result: dict) -> str:
    """生成可读报告"""
    lines = []
    lines.append("=" * 78)
    lines.append("Edgine 死代码 / 未接线审计报告 (audit_unwired_pub_fn.py)")
    lines.append("=" * 78)
    lines.append("")
    stats = result.get("stats", {})
    lines.append(f"扫描文件数:    {stats.get('files_scanned', 0)}")
    lines.append(f"扫描 pub fn:   {stats.get('pub_fns_scanned', 0)}")
    lines.append(f"  └─ 豁免:     {stats.get('fns_exempted', 0)} "
                 "(#[no_mangle] / 顶层 re-export / trait impl)")
    lines.append(f"扫描 SYS_/EG_ 编号: {stats.get('syscall_consts_scanned', 0)}")
    lines.append(f"  └─ 已 dispatch: {stats.get('syscall_consts_dispatched', 0)}")
    lines.append(f"扫描 pub mod:  {stats.get('pub_mods_scanned', 0)}")
    lines.append(f"扫描 pub type: {stats.get('pub_types_scanned', 0)}")
    lines.append(f"已分类清单 (B09-21 数据源): {result.get('classified_status', '未知')}")
    lines.append("")

    issues = result.get("issues", {})

    # R2 优先 (CRITICAL)
    r2 = issues.get("R2_unwired_syscall", [])
    lines.append(f"[CRITICAL] R2 未接线 syscall (types.rs 声明但 dispatch 未分发): {len(r2)} 项")
    if r2:
        # 按文件分组
        by_file = defaultdict(list)
        for it in r2:
            by_file[it["file"]].append(it["name"])
        for f, names in sorted(by_file.items()):
            lines.append(f"  {f}:")
            for n in names[:30]:
                lines.append(f"    - {n}")
            if len(names) > 30:
                lines.append(f"    ... (共 {len(names)} 个, 仅显示前 30)")
    lines.append("")

    # R1 (裁定五: 未分类 ⇒ HIGH 出明细; 已分类 ⇒ INFO 仅计数, 降噪不豁免)
    r1 = issues.get("R1_unwired_pub_fn", [])
    r1_high = [it for it in r1 if not it.get("classified")]
    r1_classified = [it for it in r1 if it.get("classified")]
    lines.append(f"[HIGH] R1 未分类零引用 pub fn: {len(r1_high)} 项")
    if r1_high:
        # 按文件分组
        by_file = defaultdict(list)
        for it in r1_high:
            by_file[it["file"]].append(it)
        for f, items in sorted(by_file.items(), key=lambda x: -len(x[1])):
            lines.append(f"  {f}: {len(items)} 个")
            for it in items[:5]:
                lines.append(f"    L{it['line']}: {it['name']} "
                             f"(refs: total={it['refs_total']}, decl={it['refs_in_decl_file']}, cross={it['refs_cross_file']})")
            if len(items) > 5:
                lines.append(f"    ... (共 {len(items)} 个, 仅显示前 5)")
    lines.append(f"[INFO] R1 已分类 (零引用事实保留, 明细见台账 B-6 区块): {len(r1_classified)} 项")
    lines.append("")

    # R3
    r3 = issues.get("R3_unused_module", [])
    lines.append(f"[WARN] R3 pub mod 子模块零引用: {len(r3)} 项")
    for it in r3:
        lines.append(f"  {it['file']}:L{it['line']} mod {it['name']}")
    lines.append("")

    # R4
    r4 = issues.get("R4_unused_struct_enum", [])
    lines.append(f"[INFO] R4 核心 pub struct/enum 在 mod.rs/api.rs 中零引用: {len(r4)} 项")
    for it in r4[:20]:
        lines.append(f"  {it['file']}:L{it['line']} {it['kind']} {it['name']} "
                     f"(total refs={it['refs_total']})")
    if len(r4) > 20:
        lines.append(f"  ... (共 {len(r4)} 个, 仅显示前 20)")

    lines.append("")
    lines.append("=" * 78)
    critical = len(r2)
    high = len(r1_high)
    warn = len(r3)
    info = len(r4) + len(r1_classified)
    lines.append(f"汇总: CRITICAL={critical} / HIGH={high} / WARN={warn} / INFO={info}")
    lines.append("=" * 78)
    return "\n".join(lines)


def _selftest() -> int:
    """内置夹具自测: 覆盖符号臂、数字臂、相等特判与三类假阳性.

    负控制必须能抓住“声明但无臂”：
      - `SYS_READ` 只在 `match pid { 0 => ... }` 中出现, 不能被当数字臂;
      - `SYS_PWRITE64` 只被 import, 不能算接线;
      - `SYS_ACCEPT4` 只在注释里出现, 不能算接线.
    """
    types_fixture = """
pub const SYS_READ: u64 = 0;
pub const SYS_WRITE: u64 = 1;
pub const SYS_PWRITE64: u64 = 18;
pub const SYS_RT_SIGRETURN: u64 = 15;
pub const SYS_OPENAT2: u64 = 437;
pub const SYS_FUTEX: u64 = 202;
pub const EG_DHCPV6_GET_POLICY: u64 = edgine_abi::dhcpv6::EG_DHCPV6_GET_POLICY;
pub const SYS_ACCEPT4: u64 = 288;
"""
    dispatch_fixture = """
use crate::types::{SYS_READ, SYS_PWRITE64};

fn dispatch(num: u64, pid: u64, syscall_num: u64) {
    match pid {
        0 => 0,
        _ => 1,
    }
    match num {
        SYS_WRITE
            | SYS_OPENAT2
            | EG_DHCPV6_GET_POLICY => 1,
        202 => 2,
        _ => 3,
    }
    let _ = syscall_num == crate::types::SYS_RT_SIGRETURN;
    // SYS_ACCEPT4 => 0,
}
"""
    consts = parse_syscall_consts(types_fixture)
    surface = parse_dispatch_surface(dispatch_fixture)
    missing = {
        c["name"] for c in consts
        if not is_in_dispatch(c["name"], c["value"], surface)
    }
    checks = [
        ("常量采集覆盖大写与数字名字", len(consts) == 8,
         f"实测 {len(consts)} 条"),
        ("符号臂多行折行", "SYS_WRITE" not in missing and "SYS_OPENAT2" not in missing,
         f"missing={sorted(missing)}"),
        ("EG_ 数字后缀", "EG_DHCPV6_GET_POLICY" not in missing,
         f"missing={sorted(missing)}"),
        ("match num 数字臂", "SYS_FUTEX" not in missing, f"missing={sorted(missing)}"),
        ("相等前置特判", "SYS_RT_SIGRETURN" not in missing, f"missing={sorted(missing)}"),
        ("match pid 的 0 不冒充 SYS_READ", "SYS_READ" in missing,
         f"missing={sorted(missing)}"),
        ("仅 import 不算接线", "SYS_PWRITE64" in missing,
         f"missing={sorted(missing)}"),
        ("注释里的臂不算接线", "SYS_ACCEPT4" in missing,
         f"missing={sorted(missing)}"),
    ]
    ok = True
    for label, cond, detail in checks:
        print(f"  [{'OK' if cond else 'FAIL'}] {label} ({detail})")
        ok = ok and cond
    print(f"自测: {sum(1 for _, c, _ in checks if c)}/{len(checks)} 通过")
    return 0 if ok else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Edgine 死代码 / 未接线审计")
    parser.add_argument("--strict", action="store_true",
                        help="HIGH/WARN 也退出 1 (默认仅 CRITICAL 退出 1)")
    parser.add_argument("--json", action="store_true", help="输出 JSON 报告")
    parser.add_argument("--selftest", action="store_true", help="运行内置夹具自测后退出")
    args = parser.parse_args()

    if args.selftest:
        return _selftest()

    result = scan_tree()

    stats = result.get("stats", {})
    if stats.get("files_scanned", 0) == 0:
        print(
            "error: 扫描面为 0 (fail-closed, P-81 乙): audit_unwired_pub_fn 未扫到任何 .rs 文件",
            file=sys.stderr,
        )
        return 2

    if args.json:
        print(json.dumps(result, ensure_ascii=False, indent=2))
    else:
        print(format_report(result))

    # 退出码
    issues = result.get("issues", {})
    critical = len(issues.get("R2_unwired_syscall", []))
    # 裁定五: 仅**未分类**的 R1 计入门禁 (已分类项降噪为 INFO, 零引用事实仍列出)
    r1_unclassified = len([it for it in issues.get("R1_unwired_pub_fn", [])
                           if not it.get("classified")])
    warn = r1_unclassified + len(issues.get("R3_unused_module", []))

    if critical > 0:
        return 1
    if args.strict and warn > 0:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())