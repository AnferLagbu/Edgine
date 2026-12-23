//! Edgine Init — 生产 PID 1 入口.
//!
//! 只做五件事: 按需切根、挂 `/dev`、挂 `/proc`、装标准流、阻塞回收. 不含任何
//! 自测符号; 测试载荷由内核按 `rdinit=/opt/edgine-test/bin/init-test` 直接选中, 不经过本程序.

#![no_std]
#![no_main]

use init_common::{dev_mount, idle_reap, install_stdio, proc_mount, switch_root_probe};
use userlib::print_char;
use userlib::sys::proc_exit;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    proc_exit(1);
}

/// 生产 PID 1: 按需切根后走最短生产启动.
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    print_char(b'X');
    print_char(b'\n');
    switch_root_probe();
    dev_mount();
    proc_mount();
    install_stdio();
    idle_reap();
}
