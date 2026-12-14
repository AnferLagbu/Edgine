#!/usr/bin/env python3
"""
P-81 丙: 退化突变体检 —— "检测器坏了, 自测会不会红"的自动验证.

## 为什么要有这个脚本

P-81 甲/乙 把「分母塌缩」与「空扫描面 fail-open」两类静默补上了, 但它们证明的是
**当下这一版**判据可信; 判据本身将来退化 (函数体被改空、判据恒真、分支被短路)
时, 唯一的外部锚点就是自测。自测自己有没有判别力, 只能靠注入退化来验:

    把检测器的核心函数体改成恒空 / 恒绿, 自测必须转红。
    自测仍然全绿 ⇒ 这个检测器的自测是摆设 (P-50 ③ 同族病灶)。

外部评审提出的原话是「对每个有自测的检测器自动跑一遍」, 本脚本即该体; 但**不是
常驻门禁** —— 一轮全量约 40 s, 定位是「大改审计脚本之后跑一次」的体检, 与 §2.3
七门槛分开 (裁定见 docs/plan/unresolved-issues-2026-08-09.md 第二十七轮).

## 判据

每个变异项是一条 (脚本, 函数, 退化体, 自测入口, 期望的失败文案):

- `KILLED` (通过): 自测退出码非 0, 且**期望的那条断言**真出现在 `❌` 行里。
  只判退出码不够 —— 变异若把自测自身搞崩 (KeyError / TypeError), 退出码同样非 0,
  但那不是判别力, 是把被测对象炸了。
- `SURVIVED` (失败): 自测全绿, 或退出码非 0 但期望断言没红。
- `BROKEN` (硬失败, RC=2): 变异点不存在 / 语法不可解析 —— 变异没打上去,
  「存活」结论会失真, 所以不参与统计, 直接 fail-closed。

## 实现约束

- **不碰工作区**: 每次变异在 `tempfile.mkdtemp()` 里重建一棵树, `src/` / `host-tests/`
  / `docs/` / `tools/` / `ci/` 用硬链接 (`os.link`), `scripts/` 真拷贝 (自测会往临时
  路径写侧车)。变异文件先 `unlink` 再写, 杜绝顺着硬链接改到真仓库。
- **变异形态只有一种**: 顶层函数体整体替换为给定语句 (`return []` / `return 0` …)。
  刻意不做「改一个正则」那类精细变异 —— 目的是问「这个函数还在不在起作用」,
  不是做 fault-location。
- `--inject` 是自证钩子: 临时追加一条**必然存活**的变异项, 用来验证本脚本的
  `SURVIVED` 判定不是恒杀 (见负控制记录)。

## 用法

    python3 scripts/tests/audit_mutation_health.py            # 全量体检
    python3 scripts/tests/audit_mutation_health.py --list      # 只列变异项
    python3 scripts/tests/audit_mutation_health.py --only safe # 按 id 子串过滤
    python3 scripts/tests/audit_mutation_health.py --inject \\
        "scripts/audit_tcb_ratio.py::main::return 0::report"
"""
from __future__ import annotations

import argparse
import ast
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent.parent
SLACK = 1.0

# 每次重建的树: 前五个树硬链接 (只读面), scripts 真拷贝 (自测会写临时侧车)
HARDLINK_TREES = ("src", "host-tests", "docs", "tools", "ci")
COPY_TREES = ("scripts",)
ROOT_FILES = ("AGENTS.md", "README.md", "Makefile")


def _m(
    mid: str,
    file: str,
    func: str,
    body: str,
    mode: str,
    expect: str,
    why: str,
    cmd: tuple[str, ...] = (),
    needs_git: bool = False,
) -> dict:
    """构造一条变异项."""
    return {
        "id": mid,
        "file": file,
        "func": func,
        "body": body,
        "mode": mode,
        "expect": expect,
        "why": why,
        "cmd": cmd,
        "needs_git": needs_git,
    }


# ── 变异清单 ──────────────────────────────────────────────────────────
# mode=suite: 跑 scripts/tests/audit_selftest.py (14 用例), 断言 expect 那行转红
# mode=builtin: 跑脚本自带 --self-test, 断言退出码非 0 (其自测逐项打印 ❌)
MUTANTS: list[dict] = [
    _m(
        "suite/functions_boundary",
        "scripts/audit_functions_boundary.py",
        "check_forbidden_imports",
        "return []",
        "suite",
        "检测 pub use 禁止模块",
        "functions 边界: 边界检查退化为恒空",
    ),
    _m(
        "suite/deadlock_matrix_scan",
        "scripts/audit_deadlock_matrix.py",
        "scan_file",
        "return []",
        "suite",
        "检测 spin 路径别名类型",
        "锁序矩阵: 单文件扫描退化为恒空",
    ),
    _m(
        "suite/deadlock_static_order",
        "scripts/audit_deadlock_matrix.py",
        "analyze_static_lock_order",
        "return [], []",
        "suite",
        "词法 / 跨函数 / 回调包装各派生对应 kind",
        "静态锁序: 倒序检测退化为恒空 (附带棘轮腿一同宽松)",
    ),
    _m(
        "suite/block_registration",
        "scripts/audit_block_registration.py",
        "main",
        "return 0",
        "suite",
        "检测 egdf_register_block_dev 违规调用",
        "块设备注册: 整个入口恒绿",
    ),
    _m(
        "suite/audit_unsafe",
        "tools/audit_unsafe.py",
        "scan_file",
        "return []",
        "suite",
        "extern 缺 SAFETY 判红",
        "SAFETY 归集: 单文件扫描退化为恒空",
    ),
    _m(
        "suite/coupling_cycles",
        "scripts/audit_coupling.py",
        "detect_circular_deps",
        "return [], {}",
        "suite",
        "跨行 use 与 pub use 成边, 注释内的 use 不成边",
        "循环依赖: 环检测退化为恒空 (边的读出仍对, 环面全放行)",
    ),
    _m(
        "suite/coupling_cross_layer",
        "scripts/audit_coupling.py",
        "check_internal_access",
        "return []",
        "suite",
        "跨层拦同名模块内部导入与 syscall::raw, 具名豁免与 api 出口放行",
        "跨层内部访问: 整条判据退化为恒空",
    ),
    _m(
        "suite/vacuous_needle",
        "scripts/audit_vacuous_needle.py",
        "violations_of",
        "return []",
        "suite",
        "违规条目带可定位的 文件/行/方法/针",
        "恒真针审计: 违规判定层退化为恒空",
    ),
    _m(
        "suite/safety_debt",
        "scripts/audit_safety_debt.py",
        "main",
        "return 0",
        "suite",
        "侧车缺失 ⇒ fail-closed RC=2",
        "SAFETY 存量棘轮: 入口恒绿 (三档退出码全失效)",
    ),
    _m(
        "suite/safety_content",
        "scripts/audit_safety_content.py",
        "main",
        "return 0",
        "suite",
        "侧车缺失 ⇒ fail-closed RC=2",
        "SAFETY 理由内容面: 入口恒绿 (三档退出码全失效)",
    ),
    _m(
        "builtin/dead_code_comment",
        "scripts/audit_dead_code_comment.py",
        "classify_attribute",
        "return None",
        "builtin",
        "[FAIL]",
        "死代码抑制: 属性分类退化为「一律不是抑制」",
        ("scripts/audit_dead_code_comment.py", "--self-test"),
    ),
    _m(
        "builtin/orphaned_init",
        "scripts/audit_orphaned_init.py",
        "find_no_mangle_entries",
        "return []",
        "builtin",
        "✗ 自检失败",
        "孤儿 init: 入口收集退化为恒空",
        ("scripts/audit_orphaned_init.py", "--self-test"),
    ),
    _m(
        "builtin/unwired_pub_fn",
        "scripts/audit_unwired_pub_fn.py",
        "parse_syscall_consts",
        "return []",
        "builtin",
        "[FAIL]",
        "未接线 syscall: 常量表解析退化为恒空",
        ("scripts/audit_unwired_pub_fn.py", "--selftest"),
    ),
    _m(
        "builtin/volatile_access",
        "scripts/audit_volatile_access.py",
        "scan_source",
        "return ([], [])",
        "builtin",
        "✗ 检测器自测失败",
        "volatile 访问: 源码扫描退化为恒空",
        ("scripts/audit_volatile_access.py",),
    ),
    _m(
        "builtin/obsolete_naming",
        "scripts/scan_obsolete_naming.py",
        "scan_text",
        "return []",
        "builtin",
        "自检失败",
        "废弃命名: 文本扫描退化为恒空 (自测读 git ls-files, 副本树须先建索引)",
        ("scripts/scan_obsolete_naming.py", "--self-test"),
        True,
    ),
]


def _link_tree(src: Path, dst: Path) -> None:
    """硬链接复制一棵只读树 (src/ host-tests/ ...).

    `os.link` 跨文件系统会 EXDEV, 故落在 `~/.cache/edgine-mutation-health` (与仓库
    同盘); 万一仍跨盘则退化为真拷贝 —— 慢一点, 但结论不受影响。
    """
    shutil.copytree(src, dst, copy_function=_link_or_copy, symlinks=True)


def _link_or_copy(src: str, dst: str) -> None:
    """优先硬链接, 跨设备时退化为拷贝."""
    try:
        os.link(src, dst)
    except OSError:
        shutil.copy2(src, dst)


def _work_root() -> Path:
    """体检工作区: 与仓库同盘, 且在 `~/.cache` 下 (不落进项目目录)."""
    root = Path.home() / ".cache" / "edgine-mutation-health"
    root.mkdir(parents=True, exist_ok=True)
    return root


def _prepare_tree(tmp: Path) -> None:
    """在 tmp 下重建一棵可跑自测的最小仓库树."""
    for name in HARDLINK_TREES:
        src = PROJECT_ROOT / name
        if src.is_dir():
            _link_tree(src, tmp / name)
    for name in COPY_TREES:
        src = PROJECT_ROOT / name
        if src.is_dir():
            shutil.copytree(src, tmp / name, symlinks=True)
    for name in ROOT_FILES:
        src = PROJECT_ROOT / name
        if src.is_file():
            os.link(src, tmp / name)


def _apply_mutation(path: Path, func: str, body: str) -> None:
    """把顶层函数 func 的函数体整体替换成 body, 写回 path.

    调用方保证 path 是临时树里的真拷贝; 这里再 unlink 一次, 即使调用方失误
    把硬链接传进来也不会改到真仓库。
    """
    text = path.read_text(encoding="utf-8")
    tree = ast.parse(text)
    hit = None
    for node in tree.body:
        if isinstance(node, ast.FunctionDef) and node.name == func:
            hit = node
            break
    if hit is None:
        raise LookupError(f"变异点不存在: {path.name}::{func}")
    hit.body = ast.parse(body).body
    mutated = ast.unparse(tree) + "\n"
    path.unlink()
    path.write_text(mutated, encoding="utf-8")


def _run(cmd: list[str], cwd: Path) -> tuple[int, str]:
    """跑自测, 返回 (退出码, 合并输出)."""
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=900,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return 124, "<超时>"
    return proc.returncode, proc.stdout.decode("utf-8", "replace")


def _verdict(entry: dict, rc: int, out: str) -> tuple[str, str]:
    """判定一条变异: (状态, 说明).

    状态取值: KILLED / SURVIVED / BROKEN
    """
    if entry["mode"] == "suite":
        if rc == 0:
            return "SURVIVED", f"自测 RC=0 (全绿), 变异未被看见: {entry['why']}"
        red = [ln.strip() for ln in out.splitlines() if ln.strip().startswith("❌")]
        if any(entry["expect"] in ln for ln in red):
            return "KILLED", f"RC={rc}, 期望断言转红: {entry['expect']}"
        return (
            "SURVIVED",
            f"RC={rc} 但期望断言未红 (自测可能崩在别处): 期望 {entry['expect']!r}, "
            f"实得 {len(red)} 条 ❌",
        )
    # 内置自测: 退出码非 0 且**期望的失败文案**确实出现 —— 只看退出码会把
    # 「自测自己崩了」(如副本树不是 git 仓库时 scan_obsolete_naming 的 fail-closed
    # RC=2) 误记成判别力. 该形态在 2026-12-14 首次全量跑时真出现过一次.
    if rc == 0:
        return "SURVIVED", f"内置自测 RC=0 (全绿), 变异未被看见: {entry['why']}"
    if entry["expect"] and entry["expect"] in out:
        return "KILLED", f"内置自测 RC={rc}, 失败文案命中: {entry['expect']}"
    return (
        "SURVIVED",
        f"RC={rc} 但失败文案 {entry['expect']!r} 未出现 (自测可能崩在环境面)",
    )


def _check_entry(entry: dict, verbose: bool) -> tuple[str, str]:
    """对一条变异项: 建树 → 变异 → 跑自测 → 判定."""
    tmp = Path(tempfile.mkdtemp(prefix="mut_", dir=_work_root()))
    try:
        _prepare_tree(tmp)
        target = tmp / entry["file"]
        try:
            _apply_mutation(target, entry["func"], entry["body"])
        except LookupError as exc:
            return "BROKEN", str(exc)
        except SyntaxError as exc:
            return "BROKEN", f"自测/变异体语法不可解析: {exc}"

        if entry.get("needs_git"):
            # 该检测器的自测从 git 索引取受检文件面, 副本树须能回应 git ls-files
            subprocess.run(["git", "init", "-q"], cwd=tmp, check=True)
            subprocess.run(["git", "add", "-A", "-f", "."], cwd=tmp, check=True)

        cmd = (
            ["python3", "scripts/tests/audit_selftest.py"]
            if entry["mode"] == "suite"
            else ["python3", *entry["cmd"]]
        )
        rc, out = _run(cmd, tmp)
        verdict, note = _verdict(entry, rc, out)
        if verbose or verdict != "KILLED":
            print(f"    命令: {' '.join(cmd)}  RC={rc}")
            tail = out.strip().splitlines()[-12:]
            for line in tail:
                print(f"      | {line}")
        return verdict, note
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _parse_inject(spec: str) -> dict:
    """解析 --inject 自证钩子: 文件::函数::变异体::标签."""
    parts = spec.split("::")
    if len(parts) != 4:
        raise SystemExit("--inject 需要 文件::函数::变异体::标签 四段")
    return _m(
        f"inject/{parts[3]}",
        parts[0],
        parts[1],
        parts[2],
        "suite",
        "",
        "注入自证: 该变异项按设计不可能被自测看见, 应判 SURVIVED",
    )


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description="审计检测器退化突变体检 (P-81 丙)")
    ap.add_argument("--list", action="store_true", help="只列变异项, 不跑")
    ap.add_argument("--only", default="", help="按 id 子串过滤")
    ap.add_argument("--inject", default="", help="自证钩子: 追加一条应存活的变异项")
    ap.add_argument("-v", "--verbose", action="store_true", help="打印每次自测的尾部输出")
    args = ap.parse_args(argv)

    entries = list(MUTANTS)
    if args.inject:
        entries.append(_parse_inject(args.inject))
    if args.only:
        entries = [e for e in entries if args.only in e["id"]]
    if not entries:
        print(f"error: 没有任何变异项匹配 --only {args.only!r}", file=sys.stderr)
        return 2

    if args.list:
        for e in entries:
            print(f"{e['id']:34s} {e['file']}::{e['func']}  ← {e['body']}")
        return 0

    print("=" * 66)
    print(f"P-81 丙 退化突变体检: {len(entries)} 条变异项")
    print("=" * 66)

    started = time.monotonic()
    killed = survived = broken = 0
    bad: list[dict] = []
    for i, entry in enumerate(entries, 1):
        print(f"\n[{i}/{len(entries)}] {entry['id']}  ({entry['why']})")
        verdict, note = _check_entry(entry, args.verbose)
        if verdict == "KILLED":
            killed += 1
            print(f"  ✅ KILLED  {note}")
        elif verdict == "SURVIVED":
            survived += 1
            bad.append(entry)
            print(f"  ❌ SURVIVED  {note}")
        else:
            broken += 1
            bad.append(entry)
            print(f"  ⚠️  BROKEN  {note}")

    elapsed = time.monotonic() - started
    print()
    print("=" * 66)
    print(f"结果: KILLED {killed} / SURVIVED {survived} / BROKEN {broken}"
          f"  (共 {len(entries)} 条, {elapsed:.1f}s)")
    print("=" * 66)
    if broken:
        print(f"❌ {broken} 条变异没打上去 (变异点不存在或语法不可解析), 结论不可用")
        return 2
    if survived:
        print(f"❌ {survived} 条变异存活 —— 对应检测器的自测没有判别力:")
        for e in bad:
            print(f"   - {e['id']}: {e['file']}::{e['func']}")
        return 1
    print("✅ 全部变异被自测杀死: 有自测的检测器都具备退化判别力")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))