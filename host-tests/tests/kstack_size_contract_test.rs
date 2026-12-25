// SPDX-License-Identifier: MPL-2.0
// R3-4 结构锁：锁定用户 TCB 内核栈容量契约，不替代 QEMU 行为验证。
//
// 背景：直根 EGFS 的 `open -> read_obj_at -> AHCI 块队列批量下发` 在 Rust
// 帧布局下实测超过旧 16 KiB 用户内核栈；由于栈下方紧邻页表帧且无 guard 页,
// 溢出会把栈页 PTE 写成栈上残留值, 表现为用户态 #PF 后 rip=0. 用户 TCB 栈
// 与内核线程栈现统一为 64 KiB (`KERNEL_STACK_SIZE`).

use std::fs;

const MEMORY: &str = "../src/kernel/privileged/config/memory.rs";

#[test]
fn user_kstack_matches_kernel_stack_size() {
    let user = edgine::kernel::privileged::config::memory::USER_KSTACK_SIZE;
    let kernel = edgine::kernel::privileged::config::memory::KERNEL_STACK_SIZE;
    assert_eq!(user, 65536, "用户 TCB 内核栈必须为 64 KiB");
    assert_eq!(kernel, 65536, "内核线程栈必须为 64 KiB");
    assert_eq!(user, kernel as u64, "两类任务内核栈容量契约必须一致");
}

#[test]
fn kstack_allocation_and_fork_copy_use_single_constant() {
    let src = fs::read_to_string(MEMORY).unwrap_or_else(|e| panic!("read {MEMORY}: {e}"));
    assert!(
        src.contains("pub const USER_KSTACK_SIZE: u64 = 65536;"),
        "USER_KSTACK_SIZE 定义不得回退到 16 KiB"
    );
    let process =
        fs::read_to_string("../src/kernel/privileged/proc/process.rs").expect("read process.rs");
    let user_proc = fs::read_to_string("../src/kernel/privileged/proc/user_proc.rs")
        .expect("read user_proc.rs");
    let proc_ops =
        fs::read_to_string("../src/kernel/privileged/proc/proc_ops.rs").expect("read proc_ops.rs");
    let clone = fs::read_to_string("../src/kernel/functions/proc/clone.rs").expect("read clone.rs");
    assert!(
        process.contains(
            "allocate_kernel_stack_sized(crate::privileged::glue::usize_from_u64(USER_KSTACK_SIZE))"
        ),
        "fork/clone 分配必须使用 USER_KSTACK_SIZE"
    );
    assert!(
        user_proc.contains("raw::alloc_phys_pages(USER_KSTACK_SIZE / PAGE_SIZE)"),
        "UserProcManager::create 分配必须使用 USER_KSTACK_SIZE"
    );
    assert!(
        proc_ops.contains("super::types::USER_KSTACK_SIZE"),
        "fork 拷贝内核栈长度必须使用 USER_KSTACK_SIZE"
    );
    assert!(
        clone.contains("usize_from_u64(USER_KSTACK_SIZE)"),
        "clone 拷贝内核栈长度必须使用 USER_KSTACK_SIZE"
    );
}
