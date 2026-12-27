//! TLB shootdown 延迟释放公共层 — 单一实现契约测试
//!
//! 追踪: DECISION-083 (ST-07)
//! SPDX-License-Identifier: MPL-2.0
//!
//! ## 背景
//!
//! 「代发布 + 批次链 + 页帧延迟回收」机制原为 `vmm_x86_64.rs` 私有。DECISION-083
//! 把它抽到架构无关公共层 `privileged/mm/deferred_free.rs`, x86_64 与 aarch64 共用
//! 同一实现 (项目硬约束「内核内部并行实现必须统一为单一规范实现」)。
//!
//! ## 为何用静态契约
//!
//! `deferred_free` 与两个 VMM 后端均为 `privileged` 内部实现, host-tests 无法直接
//! 调用 (需 PMM / SMP 运行期状态)。故本测试以**源码文本分析**固化契约 —— 与同类
//! 测试 `aarch64_smp_contract_test.rs` 同手法, 不引入内核逻辑的平行实现。
//!
//! ## 覆盖契约
//!
//! - 公共层暴露 6 个接口 (`defer_free` / `mark_remote_shootdown` /
//!   `clear_shootdown_flag` / `take_batch` / `release_tail` / `admitted`);
//! - x86_64 后端不再保留机制的本地副本 (静态量 / 链操作 / 结算函数);
//! - 两架构 `release_lock` 出口都接线到公共层收尾;
//! - `mm::release_frame_locked` 已去除架构分叉, 统一走 `defer_free`;
//! - `mm::release_table_frame_locked` 作为**页表帧释放的单一归零门**: 先过
//!   `frame_dec`, 仅归零那一次入链 (保证「同一表帧只入链一次」);
//! - 两架构全部表帧释放站点 (x86_64 unmap 递归 3 + destroy 4 / aarch64 漏斗 1 /
//!   cow 克隆回滚 1) 均走该门, 不得绕过直连 `defer_free`;
//! - 三个链遍历者 (`free_chain` / `settle_batch` / `drain_pending`) 均带
//!   `CHAIN_WALK_LIMIT` fail-closed 上界;
//! - aarch64 页表页/帧归还与映射变更点已接入公共层.

use std::fs;
use std::path::Path;

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap() // Edgine 工作区根目录
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let path = workspace_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("无法读取 {}: {}", path.display(), e))
}

/// 截取 `src` 中 `begin` 起点到其后首个 `end` 之间的片段.
fn slice_between<'a>(src: &'a str, begin: &str, end: &str) -> &'a str {
    let start = src
        .find(begin)
        .unwrap_or_else(|| panic!("未找到起点标记: {begin}"));
    let rest = &src[start..];
    let end_off = rest
        .find(end)
        .unwrap_or_else(|| panic!("未找到终点标记: {end}"));
    &rest[..end_off]
}

const DEFERRED_FREE_RS: &str = "src/kernel/privileged/mm/deferred_free.rs";
const VMM_X86_64_RS: &str = "src/kernel/privileged/mm/vmm_x86_64.rs";
const VMM_AARCH64_RS: &str = "src/kernel/privileged/mm/vmm_aarch64.rs";
const MM_MOD_RS: &str = "src/kernel/privileged/mm/mod.rs";
const COW_RS: &str = "src/kernel/privileged/mm/cow.rs";

/// 公共层对外暴露的 TM-3 接口 (签名逐字固化).
const PUBLIC_API: [&str; 8] = [
    "pub(crate) fn defer_free(frame: u64)",
    "pub(crate) fn mark_remote_shootdown_for_root(root: u64)",
    "pub(crate) fn clear_shootdown_state() -> (bool, CpuMask)",
    "pub(crate) fn take_batch() -> u64",
    "pub(crate) fn release_tail(",
    "shootdown_needed: bool,",
    "pub(crate) struct ReleaseEpoch",
    "pub(crate) fn admitted() -> u64",
];

/// 机制内部的本地副本符号 —— 只应存在于公共层, 不得在 VMM 后端重复定义.
const FORBIDDEN_LOCAL_COPIES: [&str; 8] = [
    "static SHOOTDOWN_NEEDED",
    "static BATCH_HEAD",
    "static PENDING_HEAD",
    "fn frame_link_next",
    "fn free_chain",
    "fn settle_batch",
    "fn drain_pending",
    "fn frame_link_gen",
];

#[test]
fn deferred_free_public_api_frozen() {
    let src = read(DEFERRED_FREE_RS);
    for sig in PUBLIC_API {
        assert!(
            src.contains(sig),
            "公共层缺少接口 `{sig}` (x86_64/aarch64 共用契约)"
        );
    }
    for retired in [
        "pub(crate) fn mark_remote_shootdown()",
        "pub(crate) fn clear_shootdown_flag() -> bool",
        "pub(crate) fn release_tail(shootdown_needed: bool, batch: u64)",
    ] {
        assert!(
            !src.contains(retired),
            "公共层仍保留旧全局目标接口 `{retired}` —— 已退役, 必须按活跃核位图定向"
        );
    }
    assert!(
        src.contains("pub(crate) generation: u64") && src.contains("pub(crate) targets: CpuMask"),
        "ReleaseEpoch 必须携带批代与目标核位图"
    );
}

#[test]
fn x86_64_has_no_local_mechanism_copy() {
    let src = read(VMM_X86_64_RS);
    for sym in FORBIDDEN_LOCAL_COPIES {
        assert!(
            !src.contains(sym),
            "vmm_x86_64.rs 仍保留机制的本地副本 `{sym}` —— 违反「禁平行实现」"
        );
    }
}

#[test]
fn both_backends_release_lock_wire_to_common_tail() {
    for (name, path) in [("x86_64", VMM_X86_64_RS), ("aarch64", VMM_AARCH64_RS)] {
        let src = read(path);
        let wrapper = slice_between(&src, "pub fn release_lock", "\n    }");
        assert!(
            wrapper.contains("Self::release_lock_with_epoch(flags)"),
            "{name} release_lock 必须委托 release_lock_with_epoch 返回释放代凭证"
        );
        let release = slice_between(&src, "fn release_lock_with_epoch", "\n    }");
        assert!(
            release.contains("super::deferred_free::clear_shootdown_state()"),
            "{name} release_lock_with_epoch 必须在持锁期间读-清需远程失效标志与目标位图"
        );
        assert!(
            release.contains("super::deferred_free::take_batch()"),
            "{name} release_lock_with_epoch 必须在持锁期间整条摘走批次链"
        );
        assert!(
            release
                .contains("super::deferred_free::release_tail(shootdown_needed, targets, batch)"),
            "{name} release_lock_with_epoch 必须在释放锁后走公共层定向收尾"
        );
    }
}

#[test]
fn release_frame_locked_has_no_arch_fork() {
    let src = read(MM_MOD_RS);
    let body = slice_between(&src, "pub(crate) fn release_frame_locked", "\n}");
    assert!(
        body.contains("deferred_free::defer_free(phys.0)"),
        "release_frame_locked 必须统一走公共层 defer_free"
    );
    assert!(
        !body.contains("#[cfg(target_arch"),
        "release_frame_locked 不得再保留 x86_64/aarch64 架构分叉"
    );
    assert!(
        !body.contains("free_page"),
        "release_frame_locked 不得直接立即归还 (须经延迟释放)"
    );
}

#[test]
fn aarch64_wires_deferred_free_and_shootdown() {
    let src = read(VMM_AARCH64_RS);
    // 页表页延迟归还变体必须接入公共层门控 (frame_dec 归零后才入链).
    let free_locked = slice_between(&src, "fn free_table_locked", "\n    }");
    assert!(
        free_locked.contains("super::release_table_frame_locked(PhysAddr(paddr))"),
        "aarch64 free_table_locked 必须走 release_table_frame_locked 门控"
    );
    // 页表修改点必须登记远程失效 (映射变更 / 拆除).
    assert!(
        src.matches("super::deferred_free::mark_remote_shootdown_for_root(")
            .count()
            >= 3,
        "aarch64 至少 unmap / destroy / map-替换 三处须按根登记远程失效"
    );
}

#[test]
fn table_frame_release_is_gated_by_frame_dec() {
    // 页表帧释放必须经单一归零门: 先 frame_dec, 仅归零那一次 defer_free.
    let src = read(MM_MOD_RS);
    let body = slice_between(&src, "pub(crate) fn release_table_frame_locked", "\n}");
    assert!(
        body.contains("get_pmm().frame_dec(phys)"),
        "release_table_frame_locked 必须先过 frame_dec 单一归零门"
    );
    assert!(
        body.contains("deferred_free::defer_free(phys.0)"),
        "release_table_frame_locked 归零后才送入延迟释放链"
    );
}

#[test]
fn x86_64_table_frames_release_through_gate() {
    // 表帧释放站点: unmap 批量路径 3 处经 RangeReleaseBatch 暂存, 统一由
    // 公共层 `release_after_flush` 走 release_table_frame_locked 门控;
    // VMM 文件内直接门控只剩 destroy 4 处 (K-1c 起 kview 3 处已删除).
    let src = read(VMM_X86_64_RS);
    assert_eq!(
        src.matches("super::release_table_frame_locked(PhysAddr(")
            .count(),
        4,
        "x86_64 文件内直接表帧释放入口应只剩 destroy 4 处"
    );
    let locked = slice_between(&src, "fn unmap_page_in_table_locked", "\n    }\n");
    assert_eq!(
        locked.matches("batch.push_table(").count(),
        3,
        "x86_64 unmap 递归 (pt/pd/pdpt) 3 处必须暂存 RangeReleaseBatch"
    );
    let mod_src = read(MM_MOD_RS);
    let batch = slice_between(&mod_src, "pub(crate) fn release_after_flush", "\n    }");
    assert!(
        batch.contains("release_table_frame_locked(PhysAddr(*frame))"),
        "RangeReleaseBatch 结算必须经 release_table_frame_locked 单一归零门"
    );
}

#[test]
fn cow_child_table_frame_release_goes_through_gate() {
    let src = read(COW_RS);
    let body = slice_between(&src, "fn release_child_table_frame", "\n}");
    assert!(
        body.contains("super::release_table_frame_locked(PhysAddr(frame))"),
        "cow 子表帧归还必须走 release_table_frame_locked 门控"
    );
}

#[test]
fn all_chain_traversers_have_failclosed_walk_limit() {
    // 三个链遍历者都必须带 CHAIN_WALK_LIMIT 上界 —— 链损坏成环时告警停止而非挂死.
    let src = read(DEFERRED_FREE_RS);
    for fname in ["fn free_chain", "fn settle_batch", "fn drain_pending"] {
        let body = slice_between(&src, fname, "\n}\n");
        assert!(
            body.contains("CHAIN_WALK_LIMIT"),
            "{fname} 必须有 fail-closed 遍历上界 CHAIN_WALK_LIMIT"
        );
        assert!(
            body.contains("crate::klog_warn!"),
            "{fname} 触顶必须告警 (便于诊断链损坏)"
        );
    }
}

#[test]
fn aarch64_destroy_takes_vmm_lock() {
    // aarch64 destroy_page_table 调用 release_frame_locked / free_table_locked,
    // 二者均要求持 VMM_LOCK —— 故必须在表拆除前 acquire.
    let src = read(VMM_AARCH64_RS);
    let body = slice_between(&src, "pub fn destroy_page_table", "\n    }");
    assert!(
        body.contains("Self::acquire_lock()"),
        "aarch64 destroy_page_table 必须持 VMM_LOCK (帧入批次链的单写者前提)"
    );
    assert!(
        body.contains("Self::release_lock(guard)"),
        "aarch64 destroy_page_table 必须在收尾释放 VMM_LOCK"
    );
}
