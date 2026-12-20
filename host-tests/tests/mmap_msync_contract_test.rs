// SPDX-License-Identifier: MPL-2.0
// mmap 匿名共享语义与 msync 写回闭环的契约锁.
//
// 这些行为需要真实 PMM/VFS 才能端到端跑; host 侧锁的是"接线没有断":
// 1. 匿名 MAP_SHARED 成功并绑定 AnonShared 对象，私有匿名不绑定；
// 2. msync 的 Linux 编号 / 标志位与 dispatch 路由一致；
// 3. msync 策略体确实消费 Page Cache 脏位并经 VFS 按 inode 写回.
//
// 判别力: 把匿名共享分支退回 ENOTSUP，或删掉 `pcache_is_dirty` /
// `vfs_writeback_inode` 调用, 本文件对应断言即变红.

use edgine::kernel::functions::mm::mmap::{
    MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, MS_SYNC, MmapRequest, mmap_syscall, msync_syscall,
};
use edgine::kernel::privileged::mm::{MmStruct, PAGE_SIZE};
use edgine::kernel::privileged::syscall::Errno;

const MMAP: &str = "../src/kernel/functions/mm/mmap.rs";
const DISPATCH: &str = "../src/kernel/functions/syscall/dispatch";
const TYPES: &str = "../src/kernel/privileged/syscall/types.rs";
const HANDLE: &str = "../src/kernel/functions/fs/handle.rs";
const PCACHE: &str = "../src/kernel/privileged/mm/pcache.rs";

fn read(path: &str) -> String {
    common::read_source_tree(std::path::Path::new(path))
}

/// 去掉整行注释, 避免说明文字被当作代码判据.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn page_size_usize() -> usize {
    usize::try_from(PAGE_SIZE).expect("PAGE_SIZE 必须可放入 usize")
}

#[test]
fn anonymous_map_shared_binds_a_shared_object() {
    let mm = MmStruct::new();
    let shared = MmapRequest {
        addr_hint: 0,
        length: PAGE_SIZE,
        prot: 0x1 | 0x2,
        flags: MAP_SHARED | MAP_ANONYMOUS,
        fd: -1,
        offset: 0,
        pwm: 0,
    };
    let addr = mmap_syscall(&mm, shared).expect("匿名 MAP_SHARED 必须成功");
    let vma = mm.find_vma(addr).expect("共享映射必须插入 VMA");
    assert!(vma.shared, "匿名 MAP_SHARED 的 VMA.shared 必须为 true");
    let object = vma.anon_shared.as_ref().expect("必须绑定 AnonShared 对象");
    assert_eq!(object.len(), page_size_usize());
    assert!(!object.is_empty());
    assert!(
        object.get_or_alloc(page_size_usize()).is_none(),
        "对象范围外的偏移必须拒绝，不得分配错误页"
    );
    assert!(object.get_or_alloc(1).is_none(), "未页对齐的偏移必须拒绝");
    assert_eq!(
        msync_syscall(&mm, addr as u64, PAGE_SIZE, MS_SYNC),
        Ok(()),
        "匿名共享映射的 msync 必须是合法 no-op"
    );
    assert_eq!(
        mm.mremap(addr, page_size_usize(), page_size_usize() * 2, 1, 0),
        Err(Errno::Enotsup),
        "匿名共享对象的扩容必须显式 ENOTSUP，不得静默扩 VMA"
    );

    let private = MmapRequest {
        flags: MAP_PRIVATE | MAP_ANONYMOUS,
        ..shared
    };
    let private_addr = mmap_syscall(&mm, private).expect("匿名 MAP_PRIVATE 必须成功");
    let private_vma = mm.find_vma(private_addr).expect("私有映射必须插入 VMA");
    assert!(!private_vma.shared);
    assert!(
        private_vma.anon_shared.is_none(),
        "私有匿名映射不得绑定共享对象"
    );
}

#[test]
fn msync_number_flags_and_dispatch_are_aligned() {
    let types = code_only(&read(TYPES));
    assert!(
        types.contains("pub const SYS_MSYNC: u64 = edgine_abi::linux_syscall::SYS_MSYNC;"),
        "SYS_MSYNC 必须取自目标架构原生编号表"
    );
    assert_eq!(edgine_abi::linux_syscall::x86_64::SYS_MSYNC, 26);
    assert_eq!(edgine_abi::linux_syscall::aarch64::SYS_MSYNC, 227);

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

mod common;
