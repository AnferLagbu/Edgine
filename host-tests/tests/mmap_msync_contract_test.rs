// SPDX-License-Identifier: MPL-2.0
// mmap 匿名共享 fail-closed 与 msync 写回闭环的源码契约锁.
//
// 这些行为需要真实 PMM/VFS 才能端到端跑; host 侧锁的是"接线没有断":
// 1. 匿名分支在构造 `Vma::new` 之前拒绝 MAP_SHARED, 且 errno 是 ENOTSUP;
// 2. msync 的 Linux 编号 / 标志位与 dispatch 路由一致;
// 3. msync 策略体确实消费 Page Cache 脏位并经 VFS 按 inode 写回.
//
// 判别力: 把拒绝分支移到 `Vma::new` 之后, 或删掉 `pcache_is_dirty` /
// `vfs_writeback_inode` 调用, 本文件对应断言即变红.

use std::fs;

const MMAP: &str = "../src/kernel/functions/mm/mmap.rs";
const DISPATCH: &str = "../src/kernel/functions/syscall/dispatch.rs";
const TYPES: &str = "../src/kernel/privileged/syscall/types.rs";
const HANDLE: &str = "../src/kernel/functions/fs/handle.rs";
const PCACHE: &str = "../src/kernel/privileged/mm/pcache.rs";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// 去掉整行注释, 避免说明文字被当作代码判据.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn anonymous_map_shared_fails_closed_before_vma_creation() {
    let src = code_only(&read(MMAP));
    let branch = src.find("if map_anonymous {").expect("匿名分支必须存在");
    let reject = src[branch..]
        .find("return Err(Errno::Enotsup)")
        .map(|i| branch + i)
        .expect("匿名分支必须显式返回 ENOTSUP");
    let vma_new = src[branch..]
        .find("Vma::new(")
        .map(|i| branch + i)
        .expect("匿名分支仍应有私有 VMA 构造");
    assert!(
        reject < vma_new,
        "MAP_SHARED 拒绝必须发生在 Vma::new 之前, 否则会先留下 shared=false 的私有 VMA"
    );
}

#[test]
fn msync_number_flags_and_dispatch_are_aligned() {
    let types = code_only(&read(TYPES));
    assert!(
        types.contains("pub const SYS_MSYNC: u64 = 26;"),
        "SYS_MSYNC 必须是 Linux 编号 26"
    );

    let mmap = code_only(&read(MMAP));
    for expected in [
        "pub const MS_ASYNC: i32 = 0x01;",
        "pub const MS_INVALIDATE: i32 = 0x02;",
        "pub const MS_SYNC: i32 = 0x04;",
    ] {
        assert!(mmap.contains(expected), "msync 标志位缺失: {expected}");
    }

    let dispatch = code_only(&read(DISPATCH));
    assert!(
        dispatch
            .contains("SYS_MSYNC => crate::functions::mm::mmap::msync_syscall_entry(a0, a1, a2)"),
        "msync 必须接入 functions 分发"
    );
}

#[test]
fn msync_writes_dirty_pcache_via_inode_aware_vfs() {
    let mmap = code_only(&read(MMAP));
    let body = mmap
        .split("pub fn msync_syscall(")
        .nth(1)
        .expect("msync_syscall 必须存在");
    let body = &body[..body.find("\n}").expect("msync_syscall 函数体结束")];
    for expected in [
        "pcache_is_dirty",
        "pcache_read_to_slice",
        "vfs_writeback_inode",
    ] {
        assert!(
            body.contains(expected),
            "msync 策略体缺写回链路环节: {expected}"
        );
    }

    let handle = code_only(&read(HANDLE));
    let wb = handle
        .split("pub fn vfs_writeback_inode(")
        .nth(1)
        .expect("vfs_writeback_inode 必须存在");
    let wb = &wb[..wb.find("\n}").expect("vfs_writeback_inode 函数体结束")];
    assert!(
        wb.contains("fs_resolve_inode"),
        "写回必须按 inode_id + mount_idx 解析具体文件系统"
    );
    assert!(wb.contains("stat(pwm)"), "写回必须读取文件大小并截断末页");

    let pcache = code_only(&read(PCACHE));
    assert!(
        pcache.contains("pub fn pcache_is_dirty"),
        "msync 需要 Page Cache 脏位查询入口"
    );
}
