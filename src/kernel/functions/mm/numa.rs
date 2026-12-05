#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。纯 re-export。
//! NUMA (Non-Uniform Memory Access) — functions 侧 re-export 兼容层
//!
//! ## DECISION-J 归属反转记录 (2026-09-12)
//!
//! 原策略代码按统一判据"机制持有的数据结构/常量归 privileged"迁回
//! `privileged/mm/numa.rs` (`NumaMempolicy` 被 privileged proc/process 机制持有、
//! `numa_init` 被 privileged mm 机制调用, 依赖闭包全在 privileged 内)。
//! privileged/mm 的 numa 为公开子模块 (`pub mod numa`), 可直接 glob re-export,
//! 保持 functions 侧 API 兼容 (functions→privileged 合法方向)。

pub use crate::privileged::mm::numa::*;

use crate::privileged::syscall::Errno;

// ============================================================================
// mbind — 地址范围 NUMA 策略 (T1 G4 实装)
// ============================================================================

/// `mbind` — 设置地址范围的 NUMA 内存策略
///
/// Linux 签名: `mbind(addr, len, mode, nodemask, maxnode, flags)`.
///
/// ## 策略层职责
///
/// - 参数校验: 页对齐 / `mode` 合法性 (`MPOL_*` → `NumaPolicy` 映射) / `flags` 保留位 /
///   `nodemask` 非空 (Bind/Interleave) / 掩码只含在线节点
/// - 用户内存读取: `nodemask` 按 `min(maxnode, 64)` 位宽逐字节读取
///   (`privileged::mm::numa::read_nodemask_from_user`)
/// - 委托机制: `MmStruct::set_numa_policy_range` 写入 VMA 级策略 (策略落地, 见下 SIMPLIFIED)
///
/// ## 语义
///
/// - `MPOL_DEFAULT`: 清除范围策略, 回退进程级 (`NumaMempolicy`); 要求 `nodemask == NULL`
/// - 非 `MPOL_DEFAULT`: 要求 `nodemask != NULL` 且 `maxnode > 0`; Bind/Interleave 非空位掩码
/// - `MPOL_MF_MOVE` / `MPOL_MF_MOVE_ALL`: 页迁移未实装, 返 `ENOSYS` (N-0, DECISION-N03)
///
/// SIMPLIFIED: 策略写入 VMA 供查询, 分配路径目前只消费内核默认策略 (P-09.4
/// `select_numa_node` → `best_alloc_node`), 不消费本处 VMA 级策略.
/// 影响面: 已触达页不发生节点迁移 (MOVE 位显式报 ENOSYS).
/// 何时需扩展: PMM 引入 per-node 分区 + 页迁移 (N-4), 并让分配上下文拿到
/// 可无锁读取的进程/VMA 节点提示 (N-3) 后, 由分配路径消费策略.
#[must_use]
pub fn mbind_syscall(
    addr: u64,
    len: u64,
    mode: u32,
    nodemask_ptr: u64,
    maxnode: u64,
    flags: u32,
) -> i64 {
    /// `mbind` flags 合法位 (Linux `MPOL_MF_VALID` = STRICT | MOVE | `MOVE_ALL`)
    const MPOL_MF_VALID: u32 = 0x7;
    /// 迁移已触达页 (未实装)
    const MPOL_MF_MOVE: u32 = 0x2;
    /// 迁移全部页, 含其他进程共享页 (未实装)
    const MPOL_MF_MOVE_ALL: u32 = 0x4;

    let page_size = crate::privileged::mm::PAGE_SIZE;

    if len == 0 || !addr.is_multiple_of(page_size) {
        return Errno::Einval.as_ret();
    }
    if flags & !MPOL_MF_VALID != 0 {
        return Errno::Einval.as_ret();
    }
    if flags & (MPOL_MF_MOVE | MPOL_MF_MOVE_ALL) != 0 {
        return Errno::Enosys.as_ret();
    }

    let Some(policy_mode) = NumaPolicy::from_linux_mode(mode) else {
        return Errno::Einval.as_ret();
    };

    // 结束地址溢出 → ENOMEM (与 Linux 一致)
    let Some(end) = addr.checked_add(len) else {
        return Errno::Enomem.as_ret();
    };

    let policy = if policy_mode == NumaPolicy::Default {
        // Linux: MPOL_DEFAULT 要求 nodemask 为 NULL
        if nodemask_ptr != 0 {
            return Errno::Einval.as_ret();
        }
        None
    } else {
        if nodemask_ptr == 0 {
            return Errno::Efault.as_ret();
        }
        if maxnode == 0 {
            return Errno::Einval.as_ret();
        }
        let Some(raw) = read_nodemask_from_user(nodemask_ptr, maxnode) else {
            return Errno::Efault.as_ret();
        };
        // 按 maxnode 位宽读取后仍截断: 用户缓冲区末字节可能带出 maxnode 之外的高位
        let mask = if maxnode >= 64 {
            raw
        } else {
            raw & ((1u64 << maxnode) - 1)
        };
        if !nodemask_is_valid(mask) {
            return Errno::Einval.as_ret();
        }
        if mask == 0 && matches!(policy_mode, NumaPolicy::Bind | NumaPolicy::Interleave) {
            return Errno::Einval.as_ret();
        }
        Some(NumaRangePolicy {
            mode: policy_mode,
            nodemask: mask,
        })
    };

    let Some(mm) = crate::privileged::mm::vma_get_current_mm() else {
        return Errno::Efault.as_ret();
    };

    // 64 位目标下 u64 → usize 无损
    match mm.set_numa_policy_range(
        crate::functions::intcast::usize_from_u64(addr),
        crate::functions::intcast::usize_from_u64(end),
        policy,
    ) {
        Ok(_) => 0,
        Err(e) => e.as_ret(),
    }
}

// ============================================================================
// 单元测试 (N-0 ABI 对齐)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::mm::PAGE_SIZE;

    /// `mbind` 的 MOVE 位在页迁移实装前必须显式 ENOSYS (不得静默接受)
    #[test]
    fn mbind_move_flags_fail_closed() {
        let addr = PAGE_SIZE;
        assert_eq!(
            mbind_syscall(addr, PAGE_SIZE, MPOL_BIND, 0, 0, 0x2),
            Errno::Enosys.as_ret(),
            "MPOL_MF_MOVE 必须 ENOSYS"
        );
        assert_eq!(
            mbind_syscall(addr, PAGE_SIZE, MPOL_BIND, 0, 0, 0x4),
            Errno::Enosys.as_ret(),
            "MPOL_MF_MOVE_ALL 必须 ENOSYS"
        );
        // 0x8 是 Linux 内部位, 用户态传入必须 EINVAL (旧 MPOL_MF_VALID = 0xF 会放过)
        assert_eq!(
            mbind_syscall(addr, PAGE_SIZE, MPOL_BIND, 0, 0, 0x8),
            Errno::Einval.as_ret(),
            "内部位必须 EINVAL"
        );
    }

    /// 参数面: 零长度 / 未对齐 / 越界模式在进入 mm 之前就被拒绝
    #[test]
    fn mbind_rejects_bad_arguments() {
        assert_eq!(
            mbind_syscall(PAGE_SIZE, 0, MPOL_BIND, 0, 0, 0),
            Errno::Einval.as_ret(),
            "len == 0 必须 EINVAL"
        );
        assert_eq!(
            mbind_syscall(PAGE_SIZE + 1, PAGE_SIZE, MPOL_BIND, 0, 0, 0),
            Errno::Einval.as_ret(),
            "未页对齐必须 EINVAL"
        );
        assert_eq!(
            mbind_syscall(PAGE_SIZE, PAGE_SIZE, 99, 0, 0, 0),
            Errno::Einval.as_ret(),
            "越界 mode 必须 EINVAL"
        );
    }
}
