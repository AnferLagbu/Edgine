//! D-2①: uaccess 页 pin 的 PA 生命周期契约形状锁 (`mm::pin`)
//!
//! 背景（详见 `docs/plan/decision-d-kview-retirement.md` 批次 4）：
//! `copy_*_user` 的直射区改造（D-2②）以「翻译—pin—访问—unpin」窗口钉住用户帧,
//! 防止 walk 后并发 unmap/COW/释放造成悬垂 PA (UAF/串帧)。pin 协议本身
//! (`mm::pin::pin_user_page_in`) 是唯一原子化入口, 其实现形状由本测试锁死
//! (顺序判据一律作用于**真实实现体** `#[cfg(not(feature = "host-test"))]` 变体,
//! 不看文档注释里的词面):
//!
//! 1. **USER 位判据先行**: `is_user_leaf` 必须先于 `frame_inc` —— 低半区存在
//!    supervisor 显式映射 (boot 栈窗口页/GDT 头区), 缺判据即用户指针可打穿
//!    用户/内核边界 (KPTI-09 隔离破坏);
//! 2. **pin-then-verify**: `frame_inc` 之后必须有第二次 `translate_in_pml4`
//!    稳定性复验, 且复验失败走退钉 —— 缺复验则 walk→inc 窗口的 ABA
//!    (unmap+remap 换帧) 会钉住新主人的帧;
//! 3. **unpin 单一归零门**: 退钉必须经 `frame_dec` 归零门 + `release_frame`
//!    统一延迟释放; 不得直呼 `free_page` (双计数递减), 不得实现 `Drop`
//!    自动退钉 (析构点可能持 `VMM_LOCK`, 递归加锁);
//! 4. **直射区上限**: `DIRECT_MAP_LIMIT` 上界判据必须在 pin 之前.
//!
//! 判定口径: fail-closed —— 源文件缺失、形状不匹配一律 panic.

use std::fs;

const PIN_RS: &str = "../src/kernel/privileged/mm/pin.rs";

/// 读取 `mm::pin` 源码 (fail-closed: 读不到即 panic).
fn pin_src() -> String {
    fs::read_to_string(PIN_RS).unwrap_or_else(|e| panic!("read {PIN_RS}: {e}"))
}

/// 取真实实现体 (`#[cfg(not(feature = "host-test"))]` 的 `pin_user_page_in`) 的
/// 函数文本: host 桩在前、真实现最后, 以**最后一次**定义为准.
fn real_pin_fn_body(src: &str) -> &str {
    let start = src.rfind("pub fn pin_user_page_in").unwrap_or_else(|| {
        panic!("{PIN_RS} 缺 pin_user_page_in 定义");
    });
    let end = src[start..].find("\n}").map_or_else(
        || panic!("{PIN_RS} pin_user_page_in 体不完整"),
        |o| start + o,
    );
    &src[start..end]
}

/// USER 位判据 (`is_user_leaf`) 必须先于钉帧 (`frame_inc`).
#[test]
fn test_user_leaf_gate_precedes_frame_inc() {
    let src = pin_src();
    let body = real_pin_fn_body(&src);
    let gate = body
        .find("is_user_leaf")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 is_user_leaf 判据 (supervisor 页打穿防线)"));
    let inc = body
        .find("frame_inc")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 frame_inc (pin 未登记持有者)"));
    assert!(gate < inc, "is_user_leaf 必须先于 frame_inc");
}

/// pin-then-verify: walk 先于 `frame_inc`, 且 `frame_inc` 后有稳定性复验
/// (`translate_in_pml4` 二次出现) 与退钉路径 (`unpin_frame`).
#[test]
fn test_pin_then_verify_shape() {
    let src = pin_src();
    let body = real_pin_fn_body(&src);
    let inc = body
        .find("frame_inc")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 frame_inc"));
    let first_walk = body
        .find("translate_in_pml4")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 translate_in_pml4"));
    assert!(first_walk < inc, "walk 必须先于 frame_inc");
    let reverify = body[inc..].find("translate_in_pml4").map_or_else(
        || panic!("{PIN_RS} 缺 frame_inc 后的稳定性复验"),
        |o| inc + o,
    );
    let rollback = body[inc..]
        .find("unpin_frame")
        .map_or_else(|| panic!("{PIN_RS} 缺复验失败的退钉路径"), |o| inc + o);
    assert!(
        reverify < rollback,
        "顺序必须为 walk -> frame_inc -> 复验 -> 失败退钉"
    );
}

/// unpin 单一归零门: `frame_dec` 归零 + `release_frame` 统一延迟释放;
/// 全文件不得直呼 `free_page`, 不得实现 `Drop` 自动退钉.
#[test]
fn test_unpin_zero_gate_and_no_drop() {
    let src = pin_src();
    let start = src
        .find("fn unpin_frame")
        .unwrap_or_else(|| panic!("{PIN_RS} 缺 unpin_frame"));
    let end = src[start..]
        .find("\n}")
        .map_or_else(|| panic!("{PIN_RS} unpin_frame 块不完整"), |o| start + o);
    let body = &src[start..end];
    assert!(body.contains("frame_dec"), "unpin 必须经 frame_dec 归零门");
    assert!(
        body.contains("release_frame"),
        "归零后必须走 release_frame 统一延迟释放"
    );
    assert!(
        !body.contains("free_page"),
        "不得直呼 free_page (与 frame_dec 双重递减)"
    );
    assert!(
        !src.contains("impl Drop"),
        "必须显式 unpin, 不得 Drop 自动退钉"
    );
}

/// D-2② 形状锁: `copy_user.rs` 不得再次直接解引用用户虚拟地址 ——
/// 一切用户内存访问必须经 `walk_user_pages` (pin + 直射别名), 不留旁路.
#[test]
fn test_copy_user_has_no_direct_user_deref() {
    let src = std::fs::read_to_string("../src/kernel/privileged/mm/copy_user.rs")
        .unwrap_or_else(|e| panic!("read copy_user.rs: {e}"));
    for banned in [
        "user_src as *const",
        "user_dst as *mut",
        "user_ptr as *mut",
        "user_str as *const",
        "addr as *const",
    ] {
        assert!(
            !src.contains(banned),
            "copy_user.rs 不得直接解引用用户 VA (残留: {banned})"
        );
    }
    assert!(
        src.contains("walk_user_pages"),
        "copy_user.rs 必须经 walk_user_pages 逐页 pin 访问"
    );
}

/// 直射区上限判据 (`direct_map_limit()`) 必须先于 pin.
#[test]
fn test_direct_map_limit_precedes_pin() {
    let src = pin_src();
    let body = real_pin_fn_body(&src);
    let limit = body
        .find("direct_map_limit()")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 direct_map_limit() 上界判据"));
    let inc = body
        .find("frame_inc")
        .unwrap_or_else(|| panic!("{PIN_RS} 实现体缺 frame_inc"));
    assert!(limit < inc, "direct_map_limit() 判据必须先于 frame_inc");
}
