//! EGFS 离线 v1 → v2 升级工具.
//!
//! 用法: `egfs-upgrade <源 v1 镜像> <目标 v2 镜像>`.
//! 工具只写新建的目标镜像, 源镜像保持原样作为 v1 备份; 不做原地自动升级.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("用法: {} <源 v1 镜像> <目标 v2 镜像>", args[0]);
        return ExitCode::from(2);
    }
    match upgrade(Path::new(&args[1]), Path::new(&args[2])) {
        Ok(()) => {
            println!(
                "升级完成: {} -> {} (源 v1 镜像保留为备份)",
                args[1], args[2]
            );
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("升级失败: {message}");
            ExitCode::from(1)
        }
    }
}

fn upgrade(src: &Path, dst: &Path) -> Result<(), String> {
    validate_paths(src, dst)?;
    verify_v1_source(src)?;

    let tmp = temp_destination(dst);
    let cleanup = TempGuard(tmp.clone());
    std::fs::copy(src, &tmp).map_err(|err| format!("复制源镜像到临时目标失败: {err}"))?;
    upgrade_copy(&tmp)?;
    verify_v2_result(&tmp)?;
    std::fs::rename(&tmp, dst).map_err(|err| format!("提交目标镜像失败: {err}"))?;
    cleanup.disarm();
    Ok(())
}

fn validate_paths(src: &Path, dst: &Path) -> Result<(), String> {
    if !src.is_file() {
        return Err(format!("源镜像不存在或不是普通文件: {}", src.display()));
    }
    if dst.exists() {
        return Err(format!(
            "目标镜像已存在, 拒绝覆盖 (源镜像会保留为备份): {}",
            dst.display()
        ));
    }
    let canonical_src = std::fs::canonicalize(src)
        .map_err(|err| format!("无法解析源路径 {}: {err}", src.display()))?;
    let parent = dst.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = parent.unwrap_or_else(|| Path::new("."));
    let canonical_parent = std::fs::canonicalize(parent)
        .map_err(|err| format!("无法解析目标目录 {}: {err}", parent.display()))?;
    let file_name = dst
        .file_name()
        .ok_or_else(|| format!("目标路径缺少文件名: {}", dst.display()))?;
    if canonical_parent.join(file_name) == canonical_src {
        return Err("源镜像与目标镜像不能是同一路径".to_string());
    }
    Ok(())
}

/// 升级前校验: 挂载解析完成即执行了元数据头/对象表/目录表的结构校验.
///
/// 这里只接受 v1 且必须是只读挂载语义, 不做任何写操作.
fn verify_v1_source(src: &Path) -> Result<(), String> {
    let dev = Arc::new(FileBlockDevice::open(src).map_err(|err| format!("打开源镜像失败: {err}"))?);
    let fs = Egfs::open(dev).map_err(|err| format!("源镜像结构校验失败: {err:?}"))?;
    if !fs.is_legacy_v1() || fs.format_version() != 1 {
        return Err(format!(
            "源镜像不是 v1 格式 (format_version={})",
            fs.format_version()
        ));
    }
    if !fs.is_read_only() {
        return Err("v1 镜像必须以只读语义挂载后才能升级".to_string());
    }
    Ok(())
}

fn upgrade_copy(path: &Path) -> Result<(), String> {
    let dev =
        Arc::new(FileBlockDevice::open(path).map_err(|err| format!("打开临时目标失败: {err}"))?);
    let fs = Egfs::open(dev).map_err(|err| format!("临时目标结构校验失败: {err:?}"))?;
    fs.upgrade_v1_to_v2()
        .map_err(|err| format!("写入 v2 元数据失败: {err:?}"))
}

fn verify_v2_result(path: &Path) -> Result<(), String> {
    let dev = Arc::new(
        FileBlockDevice::open(path).map_err(|err| format!("重新打开目标镜像失败: {err}"))?,
    );
    let fs = Egfs::open(dev).map_err(|err| format!("目标镜像 v2 重挂校验失败: {err:?}"))?;
    if fs.format_version() != 2 || fs.is_read_only() || fs.is_legacy_v1() {
        return Err("目标镜像升级后未处于可写 v2 状态".to_string());
    }
    Ok(())
}

fn temp_destination(dst: &Path) -> PathBuf {
    let name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("egfs-upgrade");
    dst.with_file_name(format!(".{name}.tmp.{}", std::process::id()))
}

struct TempGuard(PathBuf);

impl TempGuard {
    fn disarm(mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}
