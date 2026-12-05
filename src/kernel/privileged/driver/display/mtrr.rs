//! x86-64 MTRR 内存类型 — 为线性帧缓冲打开 Write-Combining.
//!
//! 真机帧缓冲通常落在固件声明的 UC 区间里 (MMIO hole). UC 下每次存储都是
//! 独立且强序的总线事务, 整屏重绘会被拖到百毫秒级; WC 允许写合并缓冲把连续
//! 存储并成整 cache line 突发, 是控制台流畅度的关键.
//!
//! ## 为什么不只改 PAT
//!
//! PAT 与 MTRR 的生效类型取二者中**更严格**的一个. 固件若把帧缓冲所在的
//! MMIO hole 整体标成 UC, 单改 PAT 到 WC 不会生效 (UC 压过 WC). 因此必须
//! 动 MTRR.
//!
//! ## 安全策略 (fail-closed)
//!
//! 不拆分区间的通用做法: 把与帧缓冲重叠的 UC 变量区间整段失效, 再把
//! `IA32_MTRR_DEF_TYPE` 的默认类型改成 UC —— 这些区间里其余 MMIO 仍按
//! 默认 UC 生效, 不会变成 WB. 前提是**所有 RAM 都已由 WB/WT 变量区间覆盖**,
//! 否则默认类型改 UC 会让漏网 RAM 变成不可缓存, 性能灾难. 本模块在任何
//! 一条 RAM 区间未被覆盖时拒绝执行, 只记录原因.
//!
//! 帧缓冲的 WC 覆盖区间取包含它的 2 的幂对齐区间 (如 3.5 MiB → 4 MiB);
//! 若该区间与任何可用 RAM 相交, 同样拒绝执行.

#![cfg(target_arch = "x86_64")]

use crate::privileged::boot::try_boot_info;
use core::arch::asm;

/// `IA32_MTRRCAP`.
const MSR_MTRRCAP: u32 = 0x00FE;
/// `IA32_MTRR_DEF_TYPE`.
const MSR_MTRR_DEF_TYPE: u32 = 0x02FF;
/// 第一个变量区间的 PHYSBASE MSR.
const MSR_MTRR_PHYSBASE0: u32 = 0x0200;

/// 区间有效位 (PHYSMASK bit 11).
const MTRR_ENABLE: u64 = 1 << 11;
/// `IA32_MTRR_DEF_TYPE` 的 MTRR 总开关 (bit 11).
const DEF_TYPE_ENABLE: u64 = 1 << 11;
/// `IA32_MTRR_DEF_TYPE` 的固定区间开关 (bit 10).
const DEF_TYPE_FIXED: u64 = 1 << 10;
/// 物理地址位宽掩码 (bits 51:12).
const PHYS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// 内存类型: 不可缓存.
pub const MEMTYPE_UC: u8 = 0;
/// 内存类型: 写合并.
pub const MEMTYPE_WC: u8 = 1;
/// 内存类型: 写穿透.
pub const MEMTYPE_WT: u8 = 4;
/// 内存类型: 写保护.
pub const MEMTYPE_WP: u8 = 5;
/// 内存类型: 写回.
pub const MEMTYPE_WB: u8 = 6;
/// 内存类型: UC-.
pub const MEMTYPE_UC_MINUS: u8 = 7;

/// 支持的最大变量区间数 (AMD 常见 8, Intel 常见 10; 留 16 个槽).
pub const MAX_VARIABLE_RANGES: usize = 16;

/// 需要保持可缓存的 RAM 区间上限: 32 条可用区间 + 内核映像 + initrd.
const MAX_REQUIRED_RANGES: usize = 34;

/// 一个 MTRR 变量区间.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VariableRange {
    /// 区间起址 (4 KiB 对齐).
    pub base: u64,
    /// 区间长度 (2 的幂, 4 KiB 对齐).
    pub size: u64,
    /// 内存类型 (`MEMTYPE_*`).
    pub mem_type: u8,
}

impl VariableRange {
    /// 区间末址 (不含).
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.base.saturating_add(self.size)
    }
}

/// 解码一条 PHYSBASE/PHYSMASK 对; 有效位未置或长度非法时返回 `None`.
#[must_use]
pub fn decode_range(base_msr: u64, mask_msr: u64) -> Option<VariableRange> {
    if mask_msr & MTRR_ENABLE == 0 {
        return None;
    }
    let mask = mask_msr & PHYS_MASK;
    if mask == 0 {
        return None;
    }
    let shift = mask.trailing_zeros();
    if shift < 12 {
        return None;
    }
    let size = 1u64.checked_shl(shift)?;
    let base = base_msr & PHYS_MASK;
    if !base.is_multiple_of(size) {
        return None;
    }
    Some(VariableRange {
        base,
        size,
        mem_type: (base_msr & 0xFF) as u8,
    })
}

/// 编码一条变量区间; 调用方必须保证 `base` 按 `size` 对齐且 `size` 为 2 的幂.
#[must_use]
pub fn encode_range(range: &VariableRange) -> (u64, u64) {
    let base = range.base & PHYS_MASK;
    let mask = (!(range.size.saturating_sub(1))) & PHYS_MASK | MTRR_ENABLE;
    (base | u64::from(range.mem_type), mask)
}

/// 返回包含 `[start, start + size)` 的最小 2 的幂对齐区间.
///
/// 帧缓冲尺寸通常不是 2 的幂 (1280×720×4 = 3.5 MiB), MTRR 变量区间必须
/// 是 2 的幂且自然对齐, 因此向外取整到 4 MiB. 调用方必须确认多出来的部分
/// 不落在 RAM 上.
#[must_use]
pub fn power_of_two_cover(start: u64, size: u64) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let end = start.checked_add(size)?;
    let mut cover = 1u64;
    while cover < size {
        cover = cover.checked_shl(1)?;
    }
    if cover > (1 << 51) {
        return None;
    }
    let base = start & !(cover - 1);
    if base.checked_add(cover)? < end {
        return None;
    }
    Some((base, cover))
}

fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn is_cacheable(mem_type: u8) -> bool {
    mem_type == MEMTYPE_WB || mem_type == MEMTYPE_WT
}

/// 检查 `[start, end)` 是否被 `cacheable` 为真的区间完整覆盖.
///
/// 贪心推进: 每步在所有覆盖当前字节的区间里取最远末端, 出现空洞即失败.
#[must_use]
pub fn covered_by(start: u64, end: u64, ranges: &[VariableRange]) -> bool {
    let mut cur = start;
    while cur < end {
        let mut next = cur;
        for range in ranges {
            if !is_cacheable(range.mem_type) {
                continue;
            }
            if range.base <= cur && cur < range.end() {
                next = next.max(range.end().min(end));
            }
        }
        if next == cur {
            return false;
        }
        cur = next;
    }
    true
}

/// WC 规划结果.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WcPlan {
    /// 帧缓冲已被一条 WC 区间完整覆盖, 无需改动.
    AlreadyWc,
    /// 帧缓冲已被可缓存区间 (WB/WT) 覆盖, 保持现状.
    AlreadyCacheable,
    /// 无法安全应用, 附带原因.
    Unsupported(&'static str),
    /// 可以应用: 需要失效的区间下标, 以及是否要把默认类型改成 UC.
    Apply {
        /// 与 `ranges` 等长的失效位图.
        disable: [bool; MAX_VARIABLE_RANGES],
        /// 是否把 `IA32_MTRR_DEF_TYPE` 默认类型改成 UC.
        set_default_uc: bool,
    },
}

/// 纯规划: 给定当前 MTRR 状态与必须保持可缓存的 RAM 区间, 决定如何开 WC.
///
/// `ranges` 只含有效区间; `def_type` 为 `IA32_MTRR_DEF_TYPE` 的低 8 位.
#[must_use]
pub fn plan_wc(
    cover: (u64, u64),
    ranges: &[VariableRange],
    def_type: u8,
    required_cacheable: &[(u64, u64)],
) -> WcPlan {
    let (cover_start, cover_size) = cover;
    let cover_end = cover_start.saturating_add(cover_size);

    // WC 覆盖区间绝不能压到 RAM.
    for &(start, end) in required_cacheable {
        if overlaps(cover_start, cover_end, start, end) {
            return WcPlan::Unsupported("WC cover overlaps RAM");
        }
    }

    let mut disable = [false; MAX_VARIABLE_RANGES];
    let mut uc_overlap = false;
    let mut full_wc = false;
    let mut full_cacheable = false;
    let mut partial_cacheable = false;

    for (index, range) in ranges.iter().enumerate() {
        if !overlaps(cover_start, cover_end, range.base, range.end()) {
            continue;
        }
        let covers_all = range.base <= cover_start && range.end() >= cover_end;
        match range.mem_type {
            MEMTYPE_WC => {
                if covers_all {
                    full_wc = true;
                } else {
                    partial_cacheable = true;
                }
            }
            MEMTYPE_UC | MEMTYPE_UC_MINUS => {
                uc_overlap = true;
                if index < MAX_VARIABLE_RANGES {
                    disable[index] = true;
                }
            }
            MEMTYPE_WB | MEMTYPE_WT => {
                if covers_all {
                    full_cacheable = true;
                } else {
                    partial_cacheable = true;
                }
            }
            MEMTYPE_WP => return WcPlan::Unsupported("write-protected MTRR over framebuffer"),
            _ => return WcPlan::Unsupported("unsupported MTRR type over framebuffer"),
        }
    }

    if full_wc {
        return WcPlan::AlreadyWc;
    }
    if full_cacheable {
        if uc_overlap {
            return WcPlan::Unsupported("conflicting MTRR types over framebuffer");
        }
        return WcPlan::AlreadyCacheable;
    }
    if partial_cacheable {
        // 部分覆盖的 WB/WC 区间无法与新 WC 区间共存 (重叠类型未定义), fail-closed.
        return WcPlan::Unsupported("partial cacheable MTRR over framebuffer");
    }

    if !uc_overlap {
        // 没有区间覆盖帧缓冲时, 生效类型就是默认类型.
        if def_type == MEMTYPE_WC {
            return WcPlan::AlreadyWc;
        }
        if def_type == MEMTYPE_UC || def_type == MEMTYPE_UC_MINUS {
            // 默认已 UC, 直接加一条 WC 变量区间即可, 默认类型无需改.
            let free = ranges.len() < MAX_VARIABLE_RANGES;
            if !free {
                return WcPlan::Unsupported("no free MTRR slot");
            }
            return WcPlan::Apply {
                disable,
                set_default_uc: false,
            };
        }
        if def_type == MEMTYPE_WB || def_type == MEMTYPE_WT {
            return WcPlan::AlreadyCacheable;
        }
        return WcPlan::Unsupported("unsupported default MTRR type");
    }

    let set_default_uc = def_type != MEMTYPE_UC && def_type != MEMTYPE_UC_MINUS;
    if set_default_uc {
        // 默认类型改 UC 后, 所有 RAM 必须已有 WB/WT 变量区间兜底.
        for &(start, end) in required_cacheable {
            if !covered_by(start, end, ranges) {
                return WcPlan::Unsupported("RAM not fully WB-covered, refuse default UC");
            }
        }
    }

    let free = ranges.len() < MAX_VARIABLE_RANGES
        || ranges
            .iter()
            .enumerate()
            .any(|(index, _)| index < MAX_VARIABLE_RANGES && disable[index]);
    if !free {
        return WcPlan::Unsupported("no free MTRR slot");
    }

    WcPlan::Apply {
        disable,
        set_default_uc,
    }
}

/// 打印当前 MTRR 布局 (真机诊断用).
///
/// 真机固件布局未知, 这段输出是判断 `enable_wc_for_framebuffer` 能否安全
/// 落地的唯一依据, 因此无论最终是否应用 WC 都要先调用一次.
pub fn log_state() {
    let cap = rdmsr(MSR_MTRRCAP);
    let vcnt = (cap & 0xFF) as usize;
    let def = rdmsr(MSR_MTRR_DEF_TYPE);
    crate::klog_info!(
        Boot,
        "[MTRR] cap=0x{:X} vcnt={} def=0x{:X} (enable={} fixed={} type={})",
        cap,
        vcnt,
        def,
        u8::from(def & DEF_TYPE_ENABLE != 0),
        u8::from(def & DEF_TYPE_FIXED != 0),
        def & 0x7
    );
    for index in 0..vcnt.min(MAX_VARIABLE_RANGES) {
        let (base_reg, mask_reg) = range_msr(index);
        let base_msr = rdmsr(base_reg);
        let mask_msr = rdmsr(mask_reg);
        if let Some(range) = decode_range(base_msr, mask_msr) {
            crate::klog_info!(
                Boot,
                "[MTRR] var{}: base=0x{:X} end=0x{:X} type={} (base_msr=0x{:X} mask_msr=0x{:X})",
                index,
                range.base,
                range.end(),
                range.mem_type,
                base_msr,
                mask_msr
            );
        }
    }
}

/// WC 应用结果.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WcOutcome {
    /// 是否已把帧缓冲置为 WC.
    pub applied: bool,
    /// 结果说明 (日志用).
    pub reason: &'static str,
    /// 实际覆盖的 2 的幂区间 `(base, size)`.
    pub cover: (u64, u64),
}

fn rdmsr(msr: u32) -> u64 {
    let (high, low): (u32, u32);
    // SAFETY: `rdmsr` 只读 MSR, ecx 为 MSR 号, 不访存; `nomem`/`nostack`
    // 与指令语义一致.
    unsafe {
        asm!("rdmsr", out("eax") low, out("edx") high, in("ecx") msr, options(nomem, nostack));
    }
    (u64::from(high) << 32) | u64::from(low)
}

fn wrmsr(msr: u32, value: u64) {
    // SAFETY: `wrmsr` 只写 MSR, ecx 为 MSR 号, eax/edx 为值, 不访存.
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") crate::privileged::glue::low_u32_from_u64(value),
            in("edx") (value >> 32) as u32,
            options(nomem, nostack)
        );
    }
}

fn wbinvd() {
    // SAFETY: `wbinvd` 只清写回 CPU 缓存, 无操作数, 不访存.
    unsafe {
        asm!("wbinvd", options(nomem, nostack));
    }
}

fn flush_tlb() {
    let cr3: u64;
    // SAFETY: 读 CR3 只是读控制寄存器; 写回同值触发 TLB 重载, 不改变页表.
    unsafe {
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack));
        asm!("mov cr3, {}", in(reg) cr3, options(nomem, nostack));
    }
}

/// 收集必须保持可缓存的 RAM 区间 (可用 RAM + 内核映像 + initrd).
///
/// 固定 MTRR 开启时忽略 1 MiB 以下的区间 —— 固件固定区间已声明其类型,
/// 改默认类型不影响它们.
fn required_cacheable_ranges(fixed_enabled: bool) -> ([(u64, u64); MAX_REQUIRED_RANGES], usize) {
    let mut out = [(0u64, 0u64); MAX_REQUIRED_RANGES];
    let mut count = 0usize;
    let Some(boot_info) = try_boot_info() else {
        return (out, 0);
    };
    for range in boot_info.usable_ranges() {
        if count >= MAX_REQUIRED_RANGES {
            break;
        }
        out[count] = (range.base, range.end());
        count += 1;
    }
    if boot_info.kernel_end > 0x10_0000 && count < MAX_REQUIRED_RANGES {
        out[count] = (0x10_0000, boot_info.kernel_end);
        count += 1;
    }
    if boot_info.initrd_size > 0 && count < MAX_REQUIRED_RANGES {
        out[count] = (
            boot_info.initrd_base,
            boot_info.initrd_base.saturating_add(boot_info.initrd_size),
        );
        count += 1;
    }
    for item in out.iter_mut().take(count) {
        if fixed_enabled && item.0 < 0x10_0000 {
            item.0 = 0x10_0000;
        }
        if item.0 >= item.1 {
            item.1 = item.0;
        }
    }
    (out, count)
}

/// 返回变量区间 `index` 的 `(PHYSBASE, PHYSMASK)` MSR 号.
fn range_msr(index: usize) -> (u32, u32) {
    // 下标来自 `0..vcnt` 且 `vcnt <= MAX_VARIABLE_RANGES` (16), 不会截断.
    let index = u32::try_from(index).expect("MTRR 变量区间下标 < 16");
    let base = MSR_MTRR_PHYSBASE0 + index * 2;
    (base, base + 1)
}

/// 当前 MTRR 变量区间快照.
struct Snapshot {
    ranges: [VariableRange; MAX_VARIABLE_RANGES],
    /// 各有效区间的原始 PHYSMASK, 回滚用.
    masks: [u64; MAX_VARIABLE_RANGES],
    slots: [usize; MAX_VARIABLE_RANGES],
    count: usize,
    vcnt: usize,
    def: u64,
}

/// 读取 MTRR 能力位、默认类型与全部有效变量区间.
fn read_snapshot() -> Result<Snapshot, &'static str> {
    let cap = rdmsr(MSR_MTRRCAP);
    let vcnt = (cap & 0xFF) as usize;
    if vcnt == 0 {
        return Err("no variable MTRR");
    }
    if vcnt > MAX_VARIABLE_RANGES {
        return Err("too many variable MTRRs");
    }
    let def = rdmsr(MSR_MTRR_DEF_TYPE);
    if def & DEF_TYPE_ENABLE == 0 {
        return Err("MTRR disabled");
    }

    let mut snapshot = Snapshot {
        ranges: [VariableRange {
            base: 0,
            size: 0,
            mem_type: 0,
        }; MAX_VARIABLE_RANGES],
        masks: [0u64; MAX_VARIABLE_RANGES],
        slots: [0usize; MAX_VARIABLE_RANGES],
        count: 0,
        vcnt,
        def,
    };
    for index in 0..vcnt {
        let (base_reg, mask_reg) = range_msr(index);
        let base_msr = rdmsr(base_reg);
        let mask_msr = rdmsr(mask_reg);
        if let Some(range) = decode_range(base_msr, mask_msr) {
            snapshot.ranges[snapshot.count] = range;
            snapshot.masks[snapshot.count] = mask_msr;
            snapshot.slots[snapshot.count] = index;
            snapshot.count += 1;
        }
    }
    Ok(snapshot)
}

/// 按规划结果改写 MSR: 失效压在帧缓冲上的 UC 区间, 必要时改默认类型, 再写 WC 区间.
fn apply_wc(
    snapshot: &Snapshot,
    cover: (u64, u64),
    disable: [bool; MAX_VARIABLE_RANGES],
    set_default_uc: bool,
) -> WcOutcome {
    let count = snapshot.count;
    // 先选定槽位再改任何 MSR —— 没有空槽时必须保持原状返回.
    let mut slot = None;
    for index in 0..count {
        if disable[index] {
            slot = Some(snapshot.slots[index]);
            break;
        }
    }
    if slot.is_none() {
        for candidate in 0..snapshot.vcnt {
            if !snapshot.slots[..count].contains(&candidate) {
                slot = Some(candidate);
                break;
            }
        }
    }
    let Some(slot) = slot else {
        return WcOutcome {
            applied: false,
            reason: "no free MTRR slot",
            cover,
        };
    };

    if set_default_uc {
        let new_def = (snapshot.def & !0xFF) | u64::from(MEMTYPE_UC);
        wrmsr(MSR_MTRR_DEF_TYPE, new_def);
        // 某些固件会锁 MTRR; 写不进去时必须原样退出, 否则下面失效 UC 区间会让
        // 整个 MMIO hole 落到 WB, 那是内存类型事故.
        if rdmsr(MSR_MTRR_DEF_TYPE) & 0xFF != u64::from(MEMTYPE_UC) {
            return WcOutcome {
                applied: false,
                reason: "default MTRR type write ignored",
                cover,
            };
        }
    }

    for index in 0..count {
        if !disable[index] {
            continue;
        }
        let (_, mask_reg) = range_msr(snapshot.slots[index]);
        wrmsr(mask_reg, 0);
        if rdmsr(mask_reg) & MTRR_ENABLE != 0 {
            // 回滚: 恢复默认类型与已经失效的区间, 保持改前状态.
            if set_default_uc {
                wrmsr(MSR_MTRR_DEF_TYPE, snapshot.def);
            }
            for rollback in 0..=index {
                if disable[rollback] {
                    let (_, rollback_mask) = range_msr(snapshot.slots[rollback]);
                    wrmsr(rollback_mask, snapshot.masks[rollback]);
                }
            }
            return WcOutcome {
                applied: false,
                reason: "MTRR range disable ignored",
                cover,
            };
        }
    }

    let (base_msr, mask_msr) = encode_range(&VariableRange {
        base: cover.0,
        size: cover.1,
        mem_type: MEMTYPE_WC,
    });
    let (base_reg, mask_reg) = range_msr(slot);
    wrmsr(base_reg, base_msr);
    wrmsr(mask_reg, mask_msr);
    if rdmsr(mask_reg) & MTRR_ENABLE == 0 || rdmsr(base_reg) & 0xFF != u64::from(MEMTYPE_WC) {
        // WC 没写进去: 默认类型已是 UC, 帧缓冲仍是 UC, 只是没有加速; 不误报成功.
        return WcOutcome {
            applied: false,
            reason: "WC range write ignored",
            cover,
        };
    }
    wbinvd();
    flush_tlb();
    WcOutcome {
        applied: true,
        reason: "WC applied",
        cover,
    }
}

/// 默认类型改 UC 被拒时, 打印前几条没有被 WB/WT 区间覆盖的 RAM.
///
/// 真机若出现这条日志, 说明需要拆分/补齐 WB 范围, 这些区间就是缺口.
fn log_uncovered_ram(required: &[(u64, u64)], ranges: &[VariableRange]) {
    let mut shown = 0usize;
    for &(start, end) in required {
        if start >= end || shown >= 4 {
            continue;
        }
        if !covered_by(start, end, ranges) {
            crate::klog_info!(
                Boot,
                "[MTRR] uncovered RAM: 0x{:X}-0x{:X} ({} MiB)",
                start,
                end,
                (end - start) / (1 << 20)
            );
            shown += 1;
        }
    }
}

/// 尝试把 `[phys, phys + size)` 所在的 2 的幂区间置为 WC.
///
/// 仅在能证明其余 RAM 仍可缓存时执行; 否则只返回原因, 不改任何 MSR.
#[must_use]
pub fn enable_wc_for_framebuffer(phys: u64, size: u64) -> WcOutcome {
    let snapshot = match read_snapshot() {
        Ok(snapshot) => snapshot,
        Err(reason) => {
            return WcOutcome {
                applied: false,
                reason,
                cover: (0, 0),
            };
        }
    };

    let Some(cover) = power_of_two_cover(phys, size) else {
        return WcOutcome {
            applied: false,
            reason: "invalid framebuffer range",
            cover: (0, 0),
        };
    };

    let (required, required_count) = required_cacheable_ranges(snapshot.def & DEF_TYPE_FIXED != 0);
    if required_count == 0 {
        return WcOutcome {
            applied: false,
            reason: "no memory map",
            cover,
        };
    }

    match plan_wc(
        cover,
        &snapshot.ranges[..snapshot.count],
        (snapshot.def & 0xFF) as u8,
        &required[..required_count],
    ) {
        WcPlan::AlreadyWc => WcOutcome {
            applied: true,
            reason: "already WC",
            cover,
        },
        WcPlan::AlreadyCacheable => WcOutcome {
            applied: false,
            reason: "already cacheable",
            cover,
        },
        WcPlan::Unsupported(reason) => {
            if reason.starts_with("RAM not fully") {
                log_uncovered_ram(
                    &required[..required_count],
                    &snapshot.ranges[..snapshot.count],
                );
            }
            WcOutcome {
                applied: false,
                reason,
                cover,
            }
        }
        WcPlan::Apply {
            disable,
            set_default_uc,
        } => apply_wc(&snapshot, cover, disable, set_default_uc),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MEMTYPE_UC, MEMTYPE_WB, MEMTYPE_WC, VariableRange, WcPlan, covered_by, decode_range,
        encode_range, plan_wc, power_of_two_cover,
    };

    fn range(base: u64, size: u64, mem_type: u8) -> VariableRange {
        VariableRange {
            base,
            size,
            mem_type,
        }
    }

    #[test]
    fn decode_encode_roundtrip() {
        let original = range(0xFD00_0000, 0x40_0000, MEMTYPE_WC);
        let (base, mask) = encode_range(&original);
        assert_eq!(decode_range(base, mask), Some(original));
    }

    #[test]
    fn decode_rejects_invalid_or_zero_mask() {
        assert_eq!(decode_range(0, 0), None);
        assert_eq!(decode_range(0, 1 << 11), None);
    }

    #[test]
    fn cover_rounds_framebuffer_to_power_of_two() {
        // 1280x720x4 = 3.5 MiB -> 4 MiB @ 0xFD000000.
        let cover = power_of_two_cover(0xFD00_0000, 3_686_400);
        assert_eq!(cover, Some((0xFD00_0000, 0x40_0000)));
    }

    #[test]
    fn cover_handles_aligned_power_of_two() {
        let cover = power_of_two_cover(0xFD20_0000, 0x20_0000);
        assert_eq!(cover, Some((0xFD20_0000, 0x20_0000)));
    }

    #[test]
    fn covered_by_detects_gap() {
        let ranges = [
            range(0, 0x10_0000, MEMTYPE_WB),
            range(0x20_0000, 0x10_0000, MEMTYPE_WB),
        ];
        assert!(covered_by(0, 0x10_0000, &ranges));
        assert!(!covered_by(0, 0x30_0000, &ranges));
        assert!(!covered_by(0x0F_0000, 0x21_0000, &ranges));
    }

    #[test]
    fn plan_disables_uc_and_sets_default_uc() {
        let ranges = [
            range(0, 0x8000_0000, MEMTYPE_WB),
            range(0xC000_0000, 0x4000_0000, MEMTYPE_UC),
        ];
        let ram = [(0u64, 0x8000_0000u64)];
        let plan = plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_WB, &ram);
        match plan {
            WcPlan::Apply {
                disable,
                set_default_uc,
            } => {
                assert!(!disable[0]);
                assert!(disable[1]);
                assert!(set_default_uc);
            }
            other => panic!("unexpected plan: {other:?}"),
        }
    }

    #[test]
    fn plan_refuses_when_ram_not_covered() {
        let ranges = [range(0xC000_0000, 0x4000_0000, MEMTYPE_UC)];
        let ram = [(0u64, 0x8000_0000u64)];
        assert_eq!(
            plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_WB, &ram),
            WcPlan::Unsupported("RAM not fully WB-covered, refuse default UC")
        );
    }

    #[test]
    fn plan_keeps_default_uc_when_already_uc() {
        let ranges = [
            range(0, 0x8000_0000, MEMTYPE_WB),
            range(0xC000_0000, 0x4000_0000, MEMTYPE_UC),
        ];
        let ram = [(0u64, 0x8000_0000u64)];
        match plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_UC, &ram) {
            WcPlan::Apply { set_default_uc, .. } => assert!(!set_default_uc),
            other => panic!("unexpected plan: {other:?}"),
        }
    }

    #[test]
    fn plan_refuses_overlap_with_ram() {
        let ranges = [range(0, 0x1_0000_0000, MEMTYPE_WB)];
        let ram = [(0xFC00_0000u64, 0x1_0000_0000u64)];
        assert_eq!(
            plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_WB, &ram),
            WcPlan::Unsupported("WC cover overlaps RAM")
        );
    }

    #[test]
    fn plan_reports_already_wc() {
        let ranges = [range(0xFD00_0000, 0x40_0000, MEMTYPE_WC)];
        assert_eq!(
            plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_UC, &[]),
            WcPlan::AlreadyWc
        );
    }

    #[test]
    fn plan_adds_wc_when_default_is_uc_and_uncovered() {
        let ram = [(0u64, 0x8000_0000u64)];
        match plan_wc((0xFD00_0000, 0x40_0000), &[], MEMTYPE_UC, &ram) {
            WcPlan::Apply {
                disable,
                set_default_uc,
            } => {
                assert!(disable.iter().all(|disabled| !disabled));
                assert!(!set_default_uc);
            }
            other => panic!("unexpected plan: {other:?}"),
        }
    }

    #[test]
    fn plan_reports_cacheable_for_full_wb_range() {
        let ranges = [range(0xFD00_0000, 0x40_0000, MEMTYPE_WB)];
        assert_eq!(
            plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_WB, &[]),
            WcPlan::AlreadyCacheable
        );
    }

    #[test]
    fn plan_refuses_partial_cacheable_range() {
        // WB 只盖住帧缓冲前半段, 其余仍是默认 WB; 加 WC 会与部分 WB 重叠.
        let ranges = [range(0xFD00_0000, 0x20_0000, MEMTYPE_WB)];
        assert_eq!(
            plan_wc((0xFD00_0000, 0x40_0000), &ranges, MEMTYPE_UC, &[]),
            WcPlan::Unsupported("partial cacheable MTRR over framebuffer")
        );
    }
}
