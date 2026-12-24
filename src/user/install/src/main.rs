//! Edgine 安装器入口。
//!
//! 安装器作为独立 UEFI 安装介质 initramfs 的 `/init` 运行，完成预检、目标盘
//! 初始化、目标根部署与引导安装；所有失败路径返回非零退出码。

#![no_std]
#![no_main]

use userlib::sys::proc_exit;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    userlib::print("[install] PANIC: ");
    if let Some(loc) = info.location() {
        userlib::print("at ");
        userlib::print(loc.file());
        userlib::print(":");
        userlib::print_dec(i64::from(loc.line()));
    }
    userlib::print("\n");
    proc_exit(1);
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let code = install::flow::run();
    proc_exit(code);
}
