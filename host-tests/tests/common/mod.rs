//! 集成测试共享 helper (Rust 官方测试组织标准 §tests/common/mod.rs)
//!
//! ## 设计目标
//! 集中放置被多个 `tests/*.rs` 共享的桩对象 / 测试装置, 避免在每个集成
//! 测试文件重复定义, 同时避免污染 `src/lib.rs` 的公共 API.
//!
//! ## 当前内容
//! `read_source_tree`: 读取单个源码文件; 若路径是目录则按字典序拼接该目录
//! 下全部 `.rs` 文件。源码接线锁据此跨子模块扫描被拆分的模块目录。

use std::fs;
use std::path::{Path, PathBuf};

/// 读取单文件源码; 若 `path` 是目录, 递归拼接其下全部 `.rs` 文件.
///
/// 目录按路径排序, 以保证扫描结果稳定; 仅用于测试中的源码字符串断言.
pub fn read_source_tree(path: &Path) -> String {
    fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
        let entries =
            fs::read_dir(dir).unwrap_or_else(|e| panic!("读取目录 {} 失败: {e}", dir.display()));
        for entry in entries {
            let entry = entry.unwrap_or_else(|e| panic!("遍历目录 {} 失败: {e}", dir.display()));
            let path = entry.path();
            if path.is_dir() {
                collect(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    if path.is_dir() {
        let mut files = Vec::new();
        collect(path, &mut files);
        files.sort();
        files
            .iter()
            .map(|file| {
                fs::read_to_string(file)
                    .unwrap_or_else(|e| panic!("读取 {} 失败: {e}", file.display()))
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        fs::read_to_string(path).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()))
    }
}
