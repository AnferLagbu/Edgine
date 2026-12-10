//! Edgine Init — 生产 PID 1 入口.
//!
//! 只做四件事: 按需切根、挂 `/dev`、装标准流、阻塞回收. 全部用户态探针都在
//! 独立的 `init-test` crate 里, 不链接进本镜像; 测试载荷通过 `/bin/selftest`
//! 标记触发一次 `execve` 交棒, PID 1 身份由内核 exec 原样保留.

#![no_std]
#![no_main]

use init_common::{dev_mount, file_present, idle_reap, install_stdio, switch_root_probe};
use userlib::sys::{proc_exec, proc_exit};
use userlib::{print_char, println};

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    proc_exit(1);
}

/// 生产 PID 1: 测试载荷在场时先交棒, 否则走最短生产启动.
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    print_char(b'X');
    print_char(b'\n');
    // 测试载荷 handoff: 标记与 init-test 同由 `SELFTEST_PAYLOAD=1` 打包注入.
    // 交棒发生在任何启动原语之前 —— init-test 自己会按原顺序跑 switch_root /
    // dev_mount / stdio 与全部探针, 不会与本进程的启动步骤重复.
    if file_present(b"/bin/selftest\0") {
        let _ = proc_exec(b"/bin/init-test\0", &[], &[]);
        // 交棒失败不升级成停机: 退回生产启动, 由启动门禁从探针行缺席判红.
        println("[INIT] FAIL: exec /bin/init-test");
    }
    switch_root_probe();
    dev_mount();
    install_stdio();
    idle_reap();
}
