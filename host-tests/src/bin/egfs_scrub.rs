//! EGFS 离线 scrub CLI: 遍历已分配块树校验校验和并报告坏块.
//!
//! 用法: `egfs-scrub <镜像文件>`.

use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;

fn usage() -> ! {
    eprintln!("用法: egfs-scrub <镜像文件>");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 2 || matches!(args[1].as_str(), "-h" | "--help") {
        usage();
    }
    let path = Path::new(&args[1]);
    let device = match FileBlockDevice::open(path) {
        Ok(device) => device,
        Err(err) => {
            eprintln!("打开镜像失败: {err}");
            return ExitCode::from(2);
        }
    };
    let fs = match Egfs::open(Arc::new(device)) {
        Ok(fs) => fs,
        Err(err) => {
            eprintln!("挂载镜像失败: {err:?}");
            return ExitCode::from(1);
        }
    };
    let report = fs.scrub();
    println!("blocks_verified: {}", report.blocks_verified);
    println!("blocks_corrupt: {}", report.blocks_corrupt);
    println!(
        "metadata: {}",
        if report.metadata_ok { "ok" } else { "bad" }
    );
    if !report.corrupt_offsets.is_empty() {
        let offsets: Vec<String> = report
            .corrupt_offsets
            .iter()
            .map(ToString::to_string)
            .collect();
        println!("corrupt_offsets: {}", offsets.join(","));
    }
    println!(
        "result: {}",
        if report.is_clean() { "clean" } else { "dirty" }
    );
    if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
