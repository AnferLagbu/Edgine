//! EGFS 真实 USB 整盘安全格式化 CLI.
//!
//! 只接受 `/dev/disk/by-id/usb-*` 整盘路径, 必须显式 `--force` 与 `--expect-serial`.

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match edgine_host_tests::egfs_raw_block::run_mkfs_cli(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}
