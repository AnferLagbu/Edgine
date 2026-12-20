//! EGFS 离线一致性检查与引用修复 CLI.
//!
//! 用法: `egfs-fsck <镜像文件> [--repair]`.
//! `--repair` 会先把整个镜像复制为 `<镜像>.fsck-backup`, 再修复元数据引用并复检.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::scrub::EgfsFsckReport;
use edgine_host_tests::egfs_raw_block::{is_block_device, open_data_device};

fn usage() -> ! {
    eprintln!("用法: egfs-fsck <镜像文件> [--repair]");
    std::process::exit(2);
}

fn print_report(report: &EgfsFsckReport) {
    println!(
        "uberblock: {}",
        if report.uberblock_ok { "ok" } else { "bad" }
    );
    println!(
        "metadata: {}",
        if report.metadata_ok { "ok" } else { "bad" }
    );
    println!(
        "references: {}",
        if report.checks.references_ok {
            "ok"
        } else {
            "bad"
        }
    );
    println!("zil: {}", if report.checks.zil_ok { "ok" } else { "bad" });
    println!(
        "scrub: verified={} corrupt={}",
        report.scrub.blocks_verified, report.scrub.blocks_corrupt
    );
    for err in &report.errors {
        println!("error: {err}");
    }
    println!(
        "result: {}",
        if report.is_clean() { "clean" } else { "dirty" }
    );
}

fn open_fs(path: &Path) -> Result<Egfs, String> {
    let device = open_data_device(path)?;
    Egfs::open(device).map_err(|err| format!("挂载镜像失败: {err:?}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let image = PathBuf::from(&args[1]);
    let mut repair = false;
    for arg in &args[2..] {
        match arg.as_str() {
            "--repair" => repair = true,
            "-h" | "--help" => usage(),
            other => {
                eprintln!("未知参数: {other}");
                usage();
            }
        }
    }
    if repair {
        if matches!(is_block_device(&image), Ok(true)) {
            eprintln!("--repair 不支持真实块设备; 请先备份整盘再手工处理");
            return ExitCode::from(2);
        }
        let backup = PathBuf::from(format!("{}.fsck-backup", image.display()));
        if let Err(err) = std::fs::copy(&image, &backup) {
            eprintln!("创建修复前备份失败 ({}): {err}", backup.display());
            return ExitCode::from(2);
        }
        println!("backup: {}", backup.display());
    }
    let fs = match open_fs(&image) {
        Ok(fs) => fs,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    let report = fs.fsck();
    println!("--- fsck ---");
    print_report(&report);
    if !repair {
        return if report.is_clean() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }
    if let Err(err) = fs.repair() {
        eprintln!("修复失败: {err:?}");
        return ExitCode::from(1);
    }
    drop(fs);
    let fs = match open_fs(&image) {
        Ok(fs) => fs,
        Err(err) => {
            eprintln!("修复后重新挂载失败: {err}");
            return ExitCode::from(1);
        }
    };
    let recheck = fs.fsck();
    println!("--- recheck ---");
    print_report(&recheck);
    if recheck.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
