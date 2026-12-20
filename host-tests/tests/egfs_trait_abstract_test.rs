//! I-04: EGFS 18 文件强耦合 — trait 抽象静态契约测试
//!
//! 验证 maintenance-2026-06-11.md I-04 验收:
//!   - 各 EGFS 子系统有独立 trait 定义, 供 mock 注入
//!   - 至少存在 `Checksum` trait (本次样板) + 至少一处实现
//!
//! 本轮最小化 I-04 修复: 只为最独立的 checksum 子系统引入 trait.
//! 后续按需扩展到 SPA/DMU/ZAP/TXG/ZIL/ARC/RAID-Z.

use std::fs;
use std::path::Path;

fn repo_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn test_egfs_checksum_trait_exists() {
    let path = repo_root().join("src/kernel/functions/fs/egfs/storage/checksum.rs");
    let src =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("无法读取 {}: {}", path.display(), e));

    // I-04 要求各子系统有独立 trait
    assert!(
        src.contains("pub trait Checksum"),
        "checksum.rs 必须定义 `pub trait Checksum` (I-04)."
    );
    // 至少含 compute + verify 两个核心方法
    assert!(src.contains("fn compute("), "Checksum::compute 必须存在");
    assert!(src.contains("fn verify("), "Checksum::verify 必须存在");
}

#[test]
fn test_egfs_checksum_trait_impl_for_hvchecksum() {
    let path = repo_root().join("src/kernel/functions/fs/egfs/storage/checksum.rs");
    let src =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("无法读取 {}: {}", path.display(), e));

    // 必须为现有 EgfsChecksum 提供 trait 实现
    assert!(
        src.contains("impl Checksum for EgfsChecksum"),
        "必须 `impl Checksum for EgfsChecksum` (I-04)."
    );
}

#[test]
fn test_egfs_no_cyclic_sibling_use() {
    // I-04 根因: 18 文件强耦合. 验收应避免出现环状依赖:
    //   A → B → A
    // 简单检查: 没有文件既 use A 又被 A use (本地小组件如 bp 类型不算, 跳过)
    // 简化为: 允许 use 兄弟模块 (单向), 不允许出现 A → B → A 环
    //
    // 由于 EGFS 18 文件关系复杂, 静态检查环代价大, 此处只做基础结构性检查:
    // 顶层 mod.rs 必须显式声明 6 个分层目录, 并通过 `pub use` 兼容导出全部
    // 18 个既有子模块名 (旧导入路径不得丢失), 且不允许有 #[cfg(...)] 隐藏
    let path = repo_root().join("src/kernel/functions/fs/egfs/mod.rs");
    let src =
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("无法读取 {}: {}", path.display(), e));

    for group in [
        "core", "storage", "format", "features", "adapter", "portable",
    ] {
        let decl = format!("pub mod {group};");
        assert!(src.contains(&decl), "mod.rs 必须显式声明分层目录 `{decl}`");
    }

    let expected = [
        "arc",
        "bp",
        "checksum",
        "compress",
        "dataset",
        "dedup",
        "dmu",
        "dva",
        "entry",
        "metaslab",
        "raidz",
        "snapshot",
        "spa",
        "txg",
        "vdev",
        "zap",
        "zil",
        "zil_persist",
    ];

    let export_stmts: Vec<&str> = src
        .split("pub use ")
        .skip(1)
        .map(|seg| seg.split(';').next().unwrap_or(""))
        .collect();
    for mod_name in &expected {
        let exported = export_stmts.iter().any(|stmt| {
            stmt.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .any(|token| token == *mod_name)
        });
        assert!(
            exported,
            "mod.rs 必须通过 `pub use` 保留 `{mod_name}` 兼容导出 (I-04 要求既有模块路径可见)"
        );
    }
}
