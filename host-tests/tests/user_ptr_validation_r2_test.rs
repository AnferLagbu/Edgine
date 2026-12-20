//! I4 用户指针校验面收口回归锁 (安全缺口 ㉚ ㉜ ㊾)
//!
//! 锁定的契约:
//! - `validate_user_buf` 是完整判据: NULL / 上界 / `checked_add` 回绕 / 已映射;
//! - `validate_user_aligned::<T>` 额外要求 `align_of::<T>()` 对齐;
//! - `net::syscall` 六个入口 (accept / recvfrom / sendmsg / recvmsg /
//!   getsockname / getpeername) 在进入 sm 裸搬运前以 `EFAULT` 拒绝内核地址;
//! - `raw` 读写助手自带判据, 越界/未对齐指针不产生用户内存访问.
//!
//! 真用户内存搬运需 ring-0 页表环境 (逐页 pin + 直射区别名), 归 privileged 单测
//! 与 QEMU/e2e 腿; host 腿只锁判据、拒绝路径与 `copy_*_user` 接线.

mod common;

use edgine::kernel::privileged::net::syscall::{
    accept_syscall, getpeername_syscall, getsockname_syscall, recvfrom_syscall, recvmsg_syscall,
    sendmsg_syscall,
};
use edgine::kernel::privileged::syscall::Errno;
use edgine::kernel::privileged::syscall::api::{read_u64_from_user, write_u64_to_user};
use edgine::kernel::privileged::syscall::raw as syscall_raw;
use edgine::kernel::privileged::userptr::{validate_user_aligned, validate_user_buf};

/// 取源码中某函数从声明起到配对右花括号的切片.
///
/// 用于 ㉜ 的接线锁: 用户内存搬运只在 ring-0 页表环境下可执行,
/// host 腿无法执行该路径, 故以源码契约锁定每个用户访问助手都经 `copy_*_user`.
fn fn_body<'a>(src: &'a str, marker: &str) -> &'a str {
    let start = src
        .find(marker)
        .unwrap_or_else(|| panic!("源码中未找到 {marker}"));
    let open = start + src[start..].find('{').expect("函数缺少函数体");
    let mut depth = 0usize;
    for (i, b) in src[open..].bytes().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[start..=open + i];
                }
            }
            _ => {}
        }
    }
    panic!("函数体未闭合: {marker}")
}

/// 内核高半区地址: `validate_user_buf` 与所有入口都必须拒绝.
const KERNEL_PTR: u64 = 0xFFFF_8000_0000_0000;

#[test]
fn validate_user_buf_rejects_wrapping_range() {
    // 合法基址 + 巨长 len → `ptr + len` 回绕到小值, 未检查加法会同时绕过上界判据.
    assert!(!validate_user_buf(0x1000, u64::MAX));
    assert!(!validate_user_buf(0x1000, u64::MAX - 0x1000));
    // 恰好越过上界也必须拒绝.
    assert!(!validate_user_buf(0x0000_7FFF_FFFF_F000 - 1, 2));
    // 正常区间在 host 腿 (映射面跳过) 仍为真, 保证判据没有被写成恒假.
    assert!(validate_user_buf(0x1000, 8));
}

#[test]
fn validate_user_aligned_requires_alignment() {
    assert!(!validate_user_aligned::<u64>(0x1001));
    assert!(validate_user_aligned::<u64>(0x1000));
    assert!(!validate_user_aligned::<u32>(0x1002));
    assert!(validate_user_aligned::<u32>(0x1004));
}

#[test]
fn raw_u64_helpers_reject_invalid_pointers() {
    // 内核地址: 未映射/越界, 不得读取.
    assert!(syscall_raw::read_u64(KERNEL_PTR).is_none());
    assert!(!syscall_raw::write_u64(KERNEL_PTR, 1));
    // 未对齐: `read_volatile` 的前置条件不成立, 必须以判据拒绝而非执行.
    assert!(syscall_raw::read_u64(0x1001).is_none());
    assert!(!syscall_raw::write_u64(0x1001, 1));
}

#[test]
fn api_u64_helpers_reject_kernel_pointer() {
    assert!(read_u64_from_user(KERNEL_PTR).is_none());
    assert!(!write_u64_to_user(KERNEL_PTR, 1));
}

#[test]
fn net_entrypoints_reject_kernel_pointer() {
    // sendmsg/recvmsg 用越界槽位: 判据在槽位分发之前, 校验缺失时只会落到
    // `-EBADF` (干净断言失败), 不会进入 sm 层碰真实状态.
    const INVALID_SLOT: i32 = 100_000;
    let e = Errno::Efault.as_ret();
    assert_eq!(accept_syscall(0, KERNEL_PTR, 0, false), e);
    assert_eq!(accept_syscall(0, 0, KERNEL_PTR, false), e);
    assert_eq!(recvfrom_syscall(0, 0x1000, 16, 0, KERNEL_PTR, 0, false), e);
    assert_eq!(recvfrom_syscall(0, 0x1000, 16, 0, 0, KERNEL_PTR, false), e);
    assert_eq!(sendmsg_syscall(INVALID_SLOT, KERNEL_PTR, 0, false), e);
    assert_eq!(recvmsg_syscall(INVALID_SLOT, KERNEL_PTR, 0, false), e);
    assert_eq!(getsockname_syscall(0, KERNEL_PTR, 0), e);
    assert_eq!(getsockname_syscall(0, 0, KERNEL_PTR), e);
    assert_eq!(getpeername_syscall(0, KERNEL_PTR, 0), e);
    assert_eq!(getpeername_syscall(0, 0, KERNEL_PTR), e);
}

#[test]
fn bpf_syscall_user_pointers_go_through_copy_paths() {
    // 追加发现（批次 8）：`debug/ebpf.rs` 的影子 bpf syscall 面原先把 attr /
    // key_ptr / value_ptr / insns_ptr 当裸指针直读直写, 且无 smap 标记, 是
    // `smap` 清单之外的漏网用户 VA 直访; 批次 8 一并迁到 copy_*_user.
    let src = std::fs::read_to_string("../src/kernel/privileged/debug/ebpf.rs").unwrap();
    for f in [
        "fn bpf_cmd_map_create(",
        "fn bpf_cmd_map_lookup_elem(",
        "fn bpf_cmd_map_update_elem(",
        "fn bpf_cmd_map_delete_elem(",
        "fn bpf_cmd_prog_load(",
    ] {
        let body = fn_body(&src, f);
        assert!(
            body.contains("bpf_read_attr"),
            "{f} 必须经 bpf_read_attr 拷入 attr"
        );
        assert!(
            !body.contains("attr as *const"),
            "{f} 不得再把用户 attr 当裸指针解引用"
        );
    }
    for (f, needle) in [
        ("fn bpf_cmd_map_lookup_elem(", "bpf_copy_out"),
        ("fn bpf_cmd_map_update_elem(", "bpf_copy_in"),
        ("fn bpf_cmd_map_delete_elem(", "bpf_copy_in"),
        ("fn bpf_cmd_prog_load(", "bpf_copy_in"),
    ] {
        let body = fn_body(&src, f);
        assert!(
            body.contains(needle),
            "{f} 必须经 {needle} 访问 key/value/insns"
        );
    }
    assert!(
        fn_body(&src, "fn bpf_copy_in(").contains("copy_from_user"),
        "bpf_copy_in 必须经 copy_from_user"
    );
    assert!(
        fn_body(&src, "fn bpf_copy_out(").contains("copy_to_user"),
        "bpf_copy_out 必须经 copy_to_user"
    );
}

#[test]
fn user_access_helpers_go_through_copy_paths() {
    // 批次 8: privileged 层不再解引用用户 VA, 用户内存一律经 copy_*_user
    // (逐页翻译 + 直射区别名) 或 `read_struct_from_user` 等薄包装访问.
    let net = std::fs::read_to_string("../src/kernel/privileged/net/syscall.rs").unwrap();
    for (f, needle) in [
        ("fn raw_read_u32", "copy_from_user"),
        ("fn raw_write_u32", "copy_to_user"),
        ("fn raw_read_sun_family", "copy_from_user"),
    ] {
        let body = fn_body(&net, f);
        assert!(
            body.contains(needle),
            "批次 8: {f} 必须经 {needle} 访问用户内存"
        );
    }
    let syscall = std::fs::read_to_string("../src/kernel/privileged/syscall/mod.rs").unwrap();
    for (f, needle) in [
        ("pub fn read_u64(", "read_user_bytes"),
        ("pub fn write_u64(", "write_user_bytes"),
        ("pub fn write_u64_pair(", "write_user_bytes"),
        ("pub fn write_struct<", "write_user_bytes"),
        ("pub fn read_u64_from_user(", "read_user_bytes"),
        ("pub fn read_struct_from_user<", "read_user_bytes"),
    ] {
        let body = fn_body(&syscall, f);
        assert!(
            body.contains(needle),
            "批次 8: {f} 必须经 {needle} 访问用户内存"
        );
    }
    for (f, needle) in [
        ("fn read_user_bytes(", "copy_from_user"),
        ("fn write_user_bytes(", "copy_to_user"),
    ] {
        let body = fn_body(&syscall, f);
        assert!(body.contains(needle), "批次 8: {f} 缺少 {needle} 转译");
    }
    let sm = common::read_source_tree(std::path::Path::new(
        "../src/kernel/privileged/net/init/sm_fi",
    ));
    for (f, needle) in [
        ("pub(crate) unsafe fn write_sockaddr(", "copy_to_user"),
        ("pub unsafe extern \"C\" fn sm_sendmsg(", "copy_from_user"),
        ("pub unsafe extern \"C\" fn sm_recvmsg(", "copy_to_user"),
    ] {
        let body = fn_body(&sm, f);
        assert!(
            body.contains(needle),
            "批次 8: {f} 必须经 {needle} 访问用户内存"
        );
    }
    // F9: SMAP 临时解除机制已整体退役, 四个文件零命中.
    let mut all = String::new();
    for path in [
        "../src/kernel/privileged/net/syscall.rs",
        "../src/kernel/privileged/syscall/mod.rs",
        "../src/kernel/privileged/net/init/sm_fi",
        "../src/kernel/privileged/mm/copy_user.rs",
    ] {
        all.push_str(&common::read_source_tree(std::path::Path::new(path)));
    }
    assert!(
        !all.contains("smap_begin") && !all.contains("smap_end"),
        "SMAP 包裹机制应已删除 (F9: 死代码零容忍)"
    );
}

/// 批次 9 形状锁: functions 层 syscall 边界的用户路径/名称必须先复制为内核
/// C 串, 再交给 VFS; 不得再把 `u64` 用户地址直接 cast 成 `*const u8` 让
/// privileged 在 ring0 扫描 (该路径依赖 kview 用户镜像, SMAP 下必 #PF).
#[test]
fn fs_syscall_paths_are_copied_before_vfs() {
    for path in [
        "../src/kernel/functions/fs/open.rs",
        "../src/kernel/functions/fs/access.rs",
        "../src/kernel/functions/fs/mode.rs",
        "../src/kernel/functions/fs/link.rs",
        "../src/kernel/functions/fs/misc.rs",
        "../src/kernel/functions/fs/mount.rs",
        "../src/kernel/functions/fs/stat.rs",
        "../src/kernel/functions/fs/path.rs",
        "../src/kernel/functions/fs/xattr.rs",
        "../src/kernel/functions/fs/file_ops.rs",
        "../src/kernel/functions/fs/file_handle.rs",
        "../src/kernel/functions/proc/exec.rs",
    ] {
        let src = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        assert!(
            src.contains("copy_user_cstr"),
            "批次 9: {path} 的用户路径必须在 syscall 边界复制"
        );
        assert!(
            !src.contains("path_ptr as *const u8")
                && !src.contains("path as *const u8")
                && !src.contains("oldpath_ptr as *const u8")
                && !src.contains("newpath_ptr as *const u8")
                && !src.contains("target_ptr as *const u8")
                && !src.contains("linkpath_ptr as *const u8"),
            "批次 9: {path} 不得再把用户 path u64 直接 cast 给 VFS"
        );
    }

    // privileged 侧的用户串入口只应看到 functions 复制后的内核指针; 认证 API
    // 的 as_kstr 本身保留 (其它内核调用方也传内核串), 但 functions 边界必须
    // 先复制.
    let auth = std::fs::read_to_string("../src/kernel/functions/sgeg/auth.rs").unwrap();
    assert!(
        auth.contains("fn user_cstr"),
        "认证串必须在 functions 边界复制"
    );
}
