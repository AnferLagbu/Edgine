#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""
M6.7 smoltcp vendored 纯度审计脚本

REVAL-W 工程要求 smoltcp 源**永不修改**, 可直接同步上游.
本脚本验证 vendored 源与上游 byte-level 一致.

判据分两层:

  A. 日常层 (零网络, 每次门禁都跑) —— 主判据
     (1) vendored 目录 / 锁文件 / 清单存在 (缺清单 ⇒ rc=2, fail-closed)
     (2) 锁文件不是 PENDING 占位值
     (3) 整体聚合 hash 与 SMOLTCP_LOCAL_SRC_HASH 一致 (快判)
     (4) 清单头 TAG/COMMIT_SHA 与锁文件一致
     (5) 清单 [localized] 集合与锁文件 SMOLTCP_LOCALIZED_FILES 一致
     (6) 文件集合 == [base] + [localized] (多一个 / 少一个都红)
     (7) [base] 逐文件 sha256 == 记录值 (上游原样, 定位到文件)
     (8) [localized] 逐文件 sha256 == local 值 (补丁后形态, 定位到文件)

  B. 发布层 (--require-upstream 或 AUDIT_RELEASE=1, 需网络) —— 时效性
     (9)  crates.io 的 .crate 可下载, sha256 == 清单 CRATE_CKSUM
     (10) 解包后 src/ 逐文件 == [base]、聚合 hash == SMOLTCP_UPSTREAM_SRC_HASH

为什么这样分层: 国内 GitHub 抖动使「联网浅克隆」既慢又不可靠, 且失败时只能
降级 —— 降级会让验证项从 3 条塌到 1 条而收尾仍报「未执行腿数: 0」, 属于读数
静默缩水. 日常层改读入库清单 (公开事实的离线缓存, 可用同名 tag 重新导出逐行
对照), 每次跑出的验证项数**恒定**, 不受网络影响; 上游是否被重新发布/撤回只在
发布层查, 那一层不可达就是红, 不降级.

清单由 `scripts/vendor_smoltcp.sh manifest <上游 src 目录> [crate cksum]` 生成;
本脚本只读, 永不自动改写 (避免「门禁自己把漂移洗成基线」).

退出码: 0 = 通过, 1 = 有违规, 2 = 锁文件/清单缺失或不可解析 (fail-closed)

关联: docs/plan/archive/smoltcp-framekernel-wrapper.md §CI 防污染机制
"""

import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

# ============================================================================
# 常量
# ============================================================================
BASE = Path("src/kernel")
# W3.1 (2026-06-24): smoltcp 从 privileged/ 迁到 functions/ (决策 3-B)
# 原因: smoltcp 100% safe Rust, 应在 functions 层 (FK 合规)
VENDORED_SMOLTCP = BASE / "functions" / "net" / "smoltcp"
LOCK_FILE = BASE / "functions" / "net" / "smoltcp.versions"
MANIFEST_FILE = BASE / "functions" / "net" / "smoltcp.manifest"
MANIFEST_HEADER_KEYS = ("TAG", "COMMIT_SHA", "CRATE_CKSUM")
# 发布层下载源: 默认走国内镜像, 失败再试 crates.io 官方 CDN.
# 可用环境变量 SMOLTCP_CRATE_URL 覆盖 (支持 http(s) 或本地 .crate 路径).
CRATE_MIRRORS = (
    "https://rsproxy.cn/api/v1/crates/{name}/{ver}/download",
    "https://static.crates.io/crates/{name}/{name}-{ver}.crate",
)


# ============================================================================
# 工具函数
# ============================================================================

def log(level: str, msg: str) -> None:
    """彩色日志输出, 适配 CI (无 TTY 时禁用颜色)."""
    colors = {
        "INFO":  "\033[0;34m",
        "OK":    "\033[0;32m",
        "WARN":  "\033[0;33m",
        "ERROR": "\033[0;31m",
    }
    nc = "\033[0m" if sys.stdout.isatty() else ""
    c = colors.get(level, "")
    prefix = f"{c}[{level}]{nc}"
    stream = sys.stderr if level in ("WARN", "ERROR") else sys.stdout
    print(f"{prefix} {msg}", file=stream)


def parse_lock_file() -> dict:
    """解析 smoltcp.versions 锁文件 (key=value 格式)."""
    if not LOCK_FILE.exists():
        return {}

    config = {}
    with open(LOCK_FILE, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            m = re.match(r"^([A-Z_][A-Z_0-9]*)\s*=\s*(.+?)\s*$", line)
            if m:
                value = m.group(2)
                # 锁文件里多值字段带引号 (SMOLTCP_LOCALIZED_FILES="a b c"),
                # 剥掉成对引号, 避免集合比对时把引号当路径的一部分
                if len(value) >= 2 and value[0] == value[-1] == '"':
                    value = value[1:-1]
                config[m.group(1)] = value
    return config


def parse_manifest() -> tuple:
    """解析 smoltcp.manifest.

    返回 (header, base, localized):
      header    : {"TAG": ..., "COMMIT_SHA": ..., "CRATE_CKSUM": ...}
      base      : {"src/...": "<sha256>"}
      localized : {"src/...": ("<补丁前>", "<补丁后>")}

    解析失败抛 ValueError (调用方按 fail-closed 处理, 不猜).
    """
    header, base, localized = {}, {}, {}
    section = None
    with open(MANIFEST_FILE, "r", encoding="utf-8") as f:
        for lineno, raw in enumerate(f, 1):
            line = raw.strip()
            if not line or line.startswith("#"):
                continue
            if line.startswith("[base]"):
                section = "base"
                continue
            if line.startswith("[localized]"):
                section = "localized"
                continue
            if section is None:
                if "=" not in line:
                    raise ValueError(f"第 {lineno} 行: 头部应为 `KEY = value`: {line}")
                key, value = line.split("=", 1)
                header[key.strip()] = value.strip()
                continue
            fields = line.split()
            if section == "base":
                if len(fields) != 2:
                    raise ValueError(f"第 {lineno} 行: [base] 应为 `<hash>  <path>`: {line}")
                base[fields[1]] = fields[0]
            else:
                if len(fields) != 3:
                    raise ValueError(f"第 {lineno} 行: [localized] 应为 `<上游> <本地> <path>`: {line}")

                localized[fields[2]] = (fields[0], fields[1])

    if not base:
        raise ValueError("缺 [base] 段或段内无条目")
    if not localized:
        raise ValueError("缺 [localized] 段或段内无条目")
    for key in MANIFEST_HEADER_KEYS:
        if not header.get(key):
            raise ValueError(f"头部缺 {key}")
    return header, base, localized


def tree_hashes(src_dir: Path, prefix: str = "src") -> dict:
    """返回 {相对路径: sha256}, 路径形如 `src/xxx.rs` (排序稳定)."""
    result = {}
    for path in sorted(src_dir.rglob("*.rs")):
        rel = f"{prefix}/{path.relative_to(src_dir).as_posix()}"
        result[rel] = hashlib.sha256(path.read_bytes()).hexdigest()
    return result


def compute_vendored_hash() -> str:
    """计算 vendored smoltcp src/ 目录所有 .rs 文件的合并 SHA256.

    算法: 与 scripts/vendor_smoltcp.sh 保持一致, 即
          sha256(sha256sum(file1) || sha256sum(file2) || ...).
          优先委托给 shell `find -print0 | sort -z | xargs -0 sha256sum`
          以保证 byte-level 一致 (locale-dependent sort 难以在 Python 复现).

    关键: 文件按 find + sort -z 排序, 每行格式为 `<hash>  <filename>`,
    且 filename 保留 `find <vendored>/src` 输出的路径形态 (锁文件按此形态锁定).
    """
    if not VENDORED_SMOLTCP.exists():
        return ""
    src_dir = VENDORED_SMOLTCP / "src"
    if not src_dir.exists():
        return ""

    if shutil.which("find") and shutil.which("sort") and shutil.which("xargs") and shutil.which("sha256sum"):
        try:
            # 与 shell 脚本完全一致: find -print0 | sort -z | xargs -0 sha256sum
            # LC_ALL=C 确保字节序可重现 (避免 locale 差异)
            env = {"LC_ALL": "C", "PATH": "/usr/bin:/bin:/usr/local/bin"}
            result = subprocess.run(
                f"find {VENDORED_SMOLTCP}/src -type f -name '*.rs' -print0"
                " | LC_ALL=C sort -z"
                " | xargs -0 sha256sum",
                shell=True, capture_output=True, text=True, check=True, env=env,
            )
            return hashlib.sha256(result.stdout.encode("utf-8")).hexdigest()
        except (subprocess.CalledProcessError, FileNotFoundError):
            pass

    # Python 回退路径 (排序可能与 shell 不一致, 仅作占位)
    lines = [f"{h}  {VENDORED_SMOLTCP / rel}" for rel, h in sorted(tree_hashes(src_dir).items())]
    combined = "\n".join(lines) + "\n"
    return hashlib.sha256(combined.encode("utf-8")).hexdigest()


def compute_src_hash_in(root: Path) -> str:
    """在 root 下用 `find src ...` 计算聚合 hash (复现上游侧算法).

    路径形态必须是 `src/...` —— 与锁文件 SMOLTCP_UPSTREAM_SRC_HASH 的产生方式
    (在上游仓库根 `cd` 后跑 find src) 一致, 否则聚合值不可比.
    """
    env = {"LC_ALL": "C", "PATH": "/usr/bin:/bin:/usr/local/bin"}
    result = subprocess.run(
        "find src -type f -name '*.rs' -print0 | LC_ALL=C sort -z | xargs -0 sha256sum",
        shell=True, capture_output=True, text=True, check=True, env=env, cwd=str(root),
    )
    return hashlib.sha256(result.stdout.encode("utf-8")).hexdigest()


def crate_urls(name: str, version: str) -> list:
    """发布层 .crate 候选下载地址 (环境变量可整体覆盖)."""
    override = os.environ.get("SMOLTCP_CRATE_URL", "").strip()
    if override:
        return [override]
    return [tpl.format(name=name, ver=version) for tpl in CRATE_MIRRORS]


def download_crate(url: str, dest: Path) -> None:
    """下载 .crate; 本地路径直接复制. 失败抛异常."""
    if "://" not in url:
        shutil.copyfile(url, dest)
        return
    import urllib.request

    req = urllib.request.Request(url, headers={"User-Agent": "edgine-audit/1.0"})
    with urllib.request.urlopen(req, timeout=60) as resp, open(dest, "wb") as out:
        shutil.copyfileobj(resp, out)


# ============================================================================
# 主审计逻辑
# ============================================================================

def main() -> int:
    require_upstream = ("--require-upstream" in sys.argv[1:]
                        or os.environ.get("SMOLTCP_REQUIRE_UPSTREAM") == "1")

    log("INFO", "=" * 70)
    log("INFO", "M6.7 smoltcp vendored 纯度审计")
    log("INFO", "=" * 70)
    log("INFO", f"vendored 路径: {VENDORED_SMOLTCP}")
    log("INFO", f"锁文件路径:   {LOCK_FILE}")
    log("INFO", f"清单路径:     {MANIFEST_FILE}")
    log("INFO", f"档位:         {'发布模式 (查上游时效性)' if require_upstream else '日常 (零网络)'}")
    log("INFO", "")

    issues = []
    checks = 0   # 实际执行的验证项数; 用于让读数可被断言 (不随网络浮动)

    # ---- 检查 1: vendored 目录存在 ----
    if not VENDORED_SMOLTCP.exists():
        log("ERROR", f"vendored 目录不存在: {VENDORED_SMOLTCP}")
        return 1

    # ---- 检查 2: 锁文件存在 (fail-closed) ----
    if not LOCK_FILE.exists():
        log("ERROR", f"锁文件不存在: {LOCK_FILE}")
        log("ERROR", "建议运行: scripts/vendor_smoltcp.sh lock v0.13.0")
        return 2

    config = parse_lock_file()
    log("INFO", "锁文件内容:")
    for key in ("SMOLTCP_TAG", "SMOLTCP_SHA", "SMOLTCP_UPSTREAM_SRC_HASH", "SMOLTCP_LOCAL_SRC_HASH", "SMOLTCP_LOCK_MODE"):
        if key in config:
            log("INFO", f"  {key} = {config[key]}")
    log("INFO", "")

    sha = config.get("SMOLTCP_SHA", "")
    tag = config.get("SMOLTCP_TAG", "")
    lock_mode = config.get("SMOLTCP_LOCK_MODE", "")
    upstream_src_hash = config.get("SMOLTCP_UPSTREAM_SRC_HASH", "")
    local_src_hash = config.get("SMOLTCP_LOCAL_SRC_HASH", "")

    # ---- 检查 3: 不许 PENDING ----
    # 清单化之后, 三个字段都能离线落地, 因此不再有「离线可降级」的例外:
    # 占位即未锁定, 一律硬违规 (旧版对 SHA/UPSTREAM 在离线时降级为 INFO,
    # 那会让「没锁」和「锁了」在日常档不可区分).
    for key, value in (
        ("SMOLTCP_TAG", tag),
        ("SMOLTCP_SHA", sha),
        ("SMOLTCP_UPSTREAM_SRC_HASH", upstream_src_hash),
        ("SMOLTCP_LOCAL_SRC_HASH", local_src_hash),
    ):
        if not value:
            log("ERROR", f"✗ 锁文件缺字段 {key}")
            issues.append(f"{key} 缺失")
        elif "PENDING" in value:
            log("ERROR", f"✗ {key} 是占位值: {value}")
            issues.append(f"{key} 占位")
    if issues:
        log("ERROR", "锁文件未锁定, 后续判据无从比对; 先跑 scripts/vendor_smoltcp.sh lock <tag>")
        for i, issue in enumerate(issues, 1):
            log("ERROR", f"  {i}. {issue}")
        return 1

    # ---- 检查 4: 整体聚合 hash (快判) ----
    actual_local_hash = compute_vendored_hash()
    if not actual_local_hash:
        log("ERROR", "无法计算 vendored src/ hash")
        return 1
    checks += 1
    log("INFO", f"本地 vendored src/ SHA256:  {actual_local_hash}")
    log("INFO", f"锁文件 SMOLTCP_LOCAL_SRC_HASH:  {local_src_hash}")
    if actual_local_hash != local_src_hash:
        log("ERROR", "✗ 本地 vendored 源 hash 与锁文件不一致")
        log("ERROR", f"  本地:    {actual_local_hash}")
        log("ERROR", f"  锁文件:  {local_src_hash}")
        log("ERROR", "逐文件定位见下方清单比对结果")
        issues.append("本地 vendored 聚合 hash 失配")
    else:
        log("OK", "✓ 本地 vendored 聚合 hash 与锁文件一致")

    # ---- 检查 5: 清单存在且可解析 (fail-closed) ----
    try:
        header, base_map, loc_map = parse_manifest()
    except FileNotFoundError:
        log("ERROR", f"✗ 清单不存在: {MANIFEST_FILE} (fail-closed)")
        log("ERROR", "  生成: scripts/vendor_smoltcp.sh manifest <上游 src 目录> [crate cksum]")
        return 2
    except (ValueError, OSError) as exc:
        log("ERROR", f"✗ 清单不可解析: {MANIFEST_FILE} (fail-closed)")
        log("ERROR", f"  原因: {exc}")
        return 2
    checks += 1
    log("OK", f"✓ 清单可解析: [base] {len(base_map)} 条, [localized] {len(loc_map)} 条")

    # ---- 检查 6: 清单头与锁文件同源 ----
    checks += 1
    if header["TAG"] != tag or header["COMMIT_SHA"] != sha:
        log("ERROR", "✗ 清单头与锁文件不同源 (清单过期或锁文件被改)")
        log("ERROR", f"  清单:   TAG={header['TAG']} SHA={header['COMMIT_SHA']}")
        log("ERROR", f"  锁文件: TAG={tag} SHA={sha}")
        issues.append("清单头与锁文件不同源")
    else:
        log("OK", f"✓ 清单头与锁文件同源: {tag} @ {sha[:12]}")

    # ---- 检查 7: 本地化集合两处一致 ----
    # 锁文件的 SMOLTCP_LOCALIZED_FILES 是 vendor 侧的人读清单, 清单的 [localized]
    # 是机器判据; 两处不一致意味着「改了补丁集却没重导清单」或反之.
    checks += 1
    lock_localized = set(config.get("SMOLTCP_LOCALIZED_FILES", "").split())
    if lock_localized != set(loc_map):
        log("ERROR", "✗ 本地化集合不一致")
        only_lock = sorted(lock_localized - set(loc_map))
        only_manifest = sorted(set(loc_map) - lock_localized)
        for name in only_lock:
            log("ERROR", f"  只在锁文件: {name}")
        for name in only_manifest:
            log("ERROR", f"  只在清单:   {name}")
        issues.append("本地化集合不一致")
    else:
        log("OK", f"✓ 本地化集合两处一致: {len(loc_map)} 个文件")

    # ---- 检查 8: 文件集合完全一致 ----
    actual = tree_hashes(VENDORED_SMOLTCP / "src")
    expected = set(base_map) | set(loc_map)
    checks += 1
    extra = sorted(set(actual) - expected)
    missing = sorted(expected - set(actual))
    if extra or missing:
        log("ERROR", "✗ 文件集合与清单不一致")
        for name in extra:
            log("ERROR", f"  多出: {name}")
        for name in missing:
            log("ERROR", f"  缺失: {name}")
        issues.append(f"文件集合不一致 (+{len(extra)} / -{len(missing)})")
    else:
        log("OK", f"✓ 文件集合与清单一致: {len(expected)} 个 .rs")

    # ---- 检查 9: [base] 逐文件 (上游原样, 一字节不许动) ----
    checked, base_bad = 0, []
    for rel, expected_hash in sorted(base_map.items()):
        if rel not in actual:
            continue  # 已在检查 8 报缺失
        checked += 1
        if actual[rel] != expected_hash:
            base_bad.append(rel)
    checks += 1
    if base_bad:
        log("ERROR", f"✗ [base] 段有 {len(base_bad)} 个文件被改动")
        for name in base_bad:
            log("ERROR", f"  改动: {name}")
        log("ERROR", "  上游原样文件不得修改; 确需本地化请走 scripts/smoltcp-localization/ 并重导清单")
        issues.append(f"[base] 被改动 {len(base_bad)} 个")
    else:
        log("OK", f"✓ [base] {checked} 个文件逐字节等于上游")

    # ---- 检查 10: [localized] 逐文件 (补丁后形态被钉死) ----
    checked, loc_bad = 0, []
    for rel, (_upstream_hash, local_hash) in sorted(loc_map.items()):
        if rel not in actual:
            continue
        checked += 1
        if actual[rel] != local_hash:
            loc_bad.append(rel)
    checks += 1
    if loc_bad:
        log("ERROR", f"✗ [localized] 段有 {len(loc_bad)} 个文件与「补丁后形态」不符")
        for name in loc_bad:
            log("ERROR", f"  不符: {name}")
        issues.append(f"[localized] 被改动 {len(loc_bad)} 个")
    else:
        log("OK", f"✓ [localized] {checked} 个文件等于记录的补丁后形态")

    # ---- 检查 11: 上游时效性 (仅发布模式) ----
    if require_upstream:
        checks += 1
        name = "smoltcp"
        version = tag.lstrip("v")
        crate_ck = header["CRATE_CKSUM"]
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            crate = tmp_path / f"{name}-{version}.crate"
            last_err = None
            for url in crate_urls(name, version):
                try:
                    download_crate(url, crate)
                    last_err = None
                    break
                except Exception as exc:  # noqa: BLE001 — 逐个镜像降级, 最终失败才红
                    last_err = exc
                    log("WARN", f"crate 下载失败: {url} ({exc})")
            if last_err is not None:
                log("ERROR", "✗ 发布模式: 所有 .crate 源都不可用")
                log("ERROR", f"  最后错误: {last_err}")
                log("ERROR", "  发布模式不降级; 可用 SMOLTCP_CRATE_URL 指定镜像或本地 .crate")
                issues.append("发布模式: .crate 不可得")
            else:
                actual_ck = hashlib.sha256(crate.read_bytes()).hexdigest()
                if actual_ck != crate_ck:
                    log("ERROR", "✗ .crate sha256 与清单 CRATE_CKSUM 不一致")
                    log("ERROR", f"  实际: {actual_ck}")
                    log("ERROR", f"  清单: {crate_ck}")
                    issues.append("crate cksum 失配")
                else:
                    log("OK", f"✓ .crate sha256 == 清单 CRATE_CKSUM ({len(crate.read_bytes())} 字节)")
                    import tarfile

                    with tarfile.open(crate, "r:gz") as tar:
                        tar.extractall(tmp_path, filter="data")
                    crate_root = tmp_path / f"{name}-{version}"
                    if not (crate_root / "src").is_dir():
                        log("ERROR", f"✗ 解包后无 src/: {crate_root}")
                        issues.append("crate 解包异常")
                    else:
                        up_hashes = tree_hashes(crate_root / "src")
                        up_agg = compute_src_hash_in(crate_root)
                        if up_agg != upstream_src_hash:
                            log("ERROR", "✗ 解包 src/ 聚合 hash 与 SMOLTCP_UPSTREAM_SRC_HASH 不一致")
                            log("ERROR", f"  实际: {up_agg}")
                            log("ERROR", f"  锁文件: {upstream_src_hash}")
                            issues.append("上游聚合 hash 失配")
                        else:
                            log("OK", "✓ 解包 src/ 聚合 hash == SMOLTCP_UPSTREAM_SRC_HASH")
                        up_bad = [rel for rel, h in base_map.items() if up_hashes.get(rel) != h]
                        if up_bad:
                            log("ERROR", f"✗ [base] 有 {len(up_bad)} 个文件与上游 .crate 不同")
                            for rel in up_bad:
                                log("ERROR", f"  不同: {rel}")
                            issues.append(f"上游逐文件失配 {len(up_bad)} 个")
                        else:
                            log("OK", f"✓ [base] {len(base_map)} 个文件与上游 .crate 逐字节一致")
    else:
        log("INFO", "")
        log("INFO", "上游时效性: 未查 (日常档 — 判据全离线, 覆盖 95/95 文件)")
        log("INFO", "  该 tag 今天是否仍指向同样内容, 只在 AUDIT_RELEASE=1 / --require-upstream 查")

    # ---- 检查 12: LOCALIZED_VENDORED 模式播报 ----
    if lock_mode == "LOCALIZED_VENDORED":
        if not lock_localized:
            log("WARN", "LOCALIZED_VENDORED 模式但缺 SMOLTCP_LOCALIZED_FILES 清单")
    else:
        log("WARN", f"锁文件 lock_mode={lock_mode or '(缺)'} (期望 LOCALIZED_VENDORED)")

    # ---- 总结 ----
    log("INFO", "")
    log("INFO", f"验证项数: {checks} (日常档恒定; 不含集合/逐文件明细行)")
    log("INFO", "=" * 70)
    if issues:
        log("ERROR", f"✗ 审计未通过 ({len(issues)} 项问题)")
        for i, issue in enumerate(issues, 1):
            log("ERROR", f"  {i}. {issue}")
        return 1
    if not config:
        log("WARN", "⚠ 锁文件为空, 建议生成")
        return 2
    log("OK", "✓ M6.7 通过: smoltcp vendored 纯度审计")
    return 0


if __name__ == "__main__":
    sys.exit(main())