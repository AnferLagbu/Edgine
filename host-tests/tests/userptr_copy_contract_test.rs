//! D-2③: `UserReadPtr` / `UserWritePtr` / `UserRefMut` 拷贝型窗口形状锁
//!
//! 背景（详见 `docs/plan/decision-d-kview-retirement.md` 批次 6）：
//! D-2 的目标是让内核不再依赖 kview 的用户 VA 镜像。`userptr.rs` 因此从
//! 「用户 VA → 切片」改为「固定内核侧访问窗口」：
//!
//! 1. **单页直射**: `pin_user_page_in` 钉帧后切片借直射区别名（零拷贝）；
//! 2. **跨页暂存**: 读方向构造即 `copy_from_user` 快照，写方向 `commit` 时
//!    `copy_to_user` 一次写回；
//! 3. **单一写回点**: 写窗口的 `commit` 是唯一写回用户内存的入口，未提交的
//!    暂存内容不得落用户内存（防堆残余泄漏）；
//! 4. **验证入口唯一**: 不保留 `unsafe fn new` 旁路，全部走 `checked_new`
//!    （区间/回绕/映射/可写预检）。
//!
//! 判定口径: fail-closed —— 源文件缺失、形状不匹配一律 panic.

use edgine::kernel::privileged::userptr::{UserReadPtr, UserRefMut, UserWritePtr};
use std::fs;

const USERPTR_RS: &str = "../src/kernel/privileged/userptr.rs";

/// `UserWritePtr` / `UserRefMut` 的调用面文件（`checked_new` 与 `commit` 必须配对）.
const CONSUMERS: [&str; 6] = [
    "../src/kernel/functions/fs/handle.rs",
    "../src/kernel/functions/fs/vfs_path.rs",
    "../src/kernel/privileged/ipc/msgq.rs",
    "../src/kernel/privileged/ipc/shm.rs",
    "../src/kernel/privileged/proc/proc_ops.rs",
    "../src/kernel/privileged/syscall/dispatch.rs",
];

/// 读源码（fail-closed）.
fn read_src(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// 取函数定义起点的文本段（到下一个 `\n}` 为止）.
fn fn_body<'a>(src: &'a str, needle: &str) -> &'a str {
    let start = src
        .rfind(needle)
        .unwrap_or_else(|| panic!("{USERPTR_RS} 缺定义: {needle}"));
    let end = src[start..].find("\n}").map_or_else(
        || panic!("{USERPTR_RS} 定义体不完整: {needle}"),
        |o| start + o,
    );
    &src[start..end]
}

/// 不得把用户 VA 直接转成切片 —— 切片必须指向直射区别名或内核暂存.
#[test]
fn test_no_user_va_slice_in_userptr() {
    let src = read_src(USERPTR_RS);
    for banned in [
        "from_raw_parts(self.ptr",
        "from_raw_parts_mut(self.ptr",
        "from_raw_parts(raw",
    ] {
        assert!(
            !src.contains(banned),
            "userptr.rs 不得再把用户 VA 包成切片 (残留: {banned})"
        );
    }
    assert!(
        src.contains("pin_user_page_in"),
        "userptr.rs 必须经 pin_user_page_in 固定单页直射窗口"
    );
    assert!(
        src.contains("copy_from_user") && src.contains("copy_to_user"),
        "userptr.rs 跨页形态必须经 copy_*_user 拷入/拷出"
    );
}

/// 构造入口必须 fail-closed: NULL、回绕、超界、typed 未对齐都不得产出窗口.
#[test]
fn checked_windows_fail_closed_on_invalid_ranges() {
    assert!(UserReadPtr::checked_new(core::ptr::null(), 1).is_none());
    assert!(UserWritePtr::checked_new(core::ptr::null_mut(), 1).is_none());
    assert!(UserReadPtr::checked_new(0x1000 as *const u8, usize::MAX).is_none());
    assert!(UserWritePtr::checked_new(0x1000 as *mut u8, usize::MAX).is_none());
    assert!(UserRefMut::<u64>::checked_new(core::ptr::null_mut()).is_none());
    assert!(UserRefMut::<u64>::checked_new(0x1001 as *mut u64).is_none());

    // 零长度 window 只在非 NULL 时成立; commit(0) 必须成功且不触碰用户内存.
    let read = UserReadPtr::checked_new(0x1000 as *const u8, 0).expect("零长度合法指针");
    assert!(read.is_empty());
    assert_eq!(read.len(), 0);
    assert!(!read.is_null());
    let write = UserWritePtr::checked_new(0x1000 as *mut u8, 0).expect("零长度合法指针");
    assert!(write.commit(0));
}

/// 单页快路径必须先行: 页内判据 + pin 先于暂存分配 (`try_reserve_exact`).
#[test]
fn test_single_page_pin_precedes_bounce() {
    let src = read_src(USERPTR_RS);
    let body = fn_body(&src, "fn stage(ptr: *mut u8");
    let pin = body
        .find("pin_user_page_in")
        .unwrap_or_else(|| panic!("{USERPTR_RS} stage 缺 pin 快路径"));
    let bounce = body
        .find("try_reserve_exact")
        .unwrap_or_else(|| panic!("{USERPTR_RS} stage 缺暂存退化路径"));
    assert!(pin < bounce, "单页 pin 快路径必须先于暂存分配");
}

/// 验证入口唯一: 不得保留 `unsafe fn new` 旁路.
#[test]
fn test_no_unchecked_constructor() {
    let src = read_src(USERPTR_RS);
    assert!(
        !src.contains("pub unsafe fn new("),
        "userptr.rs 不得保留 unsafe 构造旁路 (必须全走 checked_new)"
    );
}

/// `commit` 是唯一写回点: 内部 `len.min(self.len)` 截断 + `copy_to_user`.
#[test]
fn test_commit_is_single_writeback() {
    let src = read_src(USERPTR_RS);
    let body = fn_body(&src, "pub fn commit(mut self, len: usize) -> bool");
    assert!(
        body.contains("len.min(self.len)"),
        "commit 必须按窗口容量截断已写前缀"
    );
    let slice_commit = fn_body(&src, "fn commit(self, ptr: *mut u8, len: usize) -> bool");
    assert!(
        slice_commit.contains("copy_to_user"),
        "暂存形态 commit 必须经 copy_to_user 写回"
    );
}

/// 析构必须退钉 (读/写/typed 三型都有), 且两个 struct 助手已无用户 VA 直访.
#[test]
fn test_drop_unpins_and_struct_residual_locked() {
    let src = read_src(USERPTR_RS);
    let unpin = src.matches("pinned.unpin()").count();
    assert!(
        unpin >= 4,
        "userptr.rs 的 commit/drop 路径必须退钉 (实际 {unpin} 处)"
    );
    let code = |needle: &str| {
        src.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains(needle))
            .count()
    };
    assert_eq!(
        code("write_unaligned"),
        0,
        "批次 8 后 write_struct_to_user 已改走 copy_to_user, 不得再有 VA 直访"
    );
    assert_eq!(
        code("read_unaligned"),
        0,
        "批次 8 后 read_struct_from_user 已改走 copy_from_user, 不得再有 VA 直访"
    );
    for f in [
        "pub fn write_struct_to_user<T: Copy>",
        "pub fn read_struct_from_user<T: Copy>",
    ] {
        let body = fn_body(&src, f);
        assert!(
            body.contains("copy_to_user") || body.contains("copy_from_user"),
            "{f} 必须经 copy_*_user 访问用户内存"
        );
    }
}

/// 调用面: 每个写窗口 `checked_new` 都必须有配对的写回 (`commit`), 否则写入丢失.
#[test]
fn test_consumers_pair_checked_new_with_commit() {
    for path in CONSUMERS {
        let src = read_src(path);
        // 只数代码行 (注释里的示例不算), 且只数写方向窗口.
        let write_windows = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .filter(|l| l.contains("checked_new("))
            .filter(|l| l.contains("UserWritePtr") || l.contains("UserRefMut"))
            .count();
        let checked = write_windows;
        let commits = src.matches(".commit(").count() + src.matches("::commit").count();
        assert!(checked > 0, "{path} 未使用窗口型 API (盘点结果过期?)");
        assert!(
            commits >= checked,
            "{path}: 写窗口 {checked} 处, commit 仅 {commits} 处 —— 缺提交的写入会丢失"
        );
    }
}

/// 两个 privileged FFI 入口不得再用 unsafe 构造旁路.
#[test]
fn test_ipc_entrypoints_have_no_unsafe_ctor() {
    for path in [
        "../src/kernel/privileged/ipc/msgq.rs",
        "../src/kernel/privileged/ipc/shm.rs",
    ] {
        let src = read_src(path);
        for banned in [
            "unsafe { UserReadPtr::new",
            "unsafe { UserWritePtr::new",
            "unsafe { UserRefMut",
        ] {
            assert!(
                !src.contains(banned),
                "{path} 不得再用 unsafe 构造旁路 (残留: {banned})"
            );
        }
    }
}
