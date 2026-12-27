//! SMP (对称多处理) 支持
//!
//! 多处理器初始化、IPI 与每 CPU 状态管理.

#![deny(missing_docs)]

use crate::privileged::klog::{LogCategory, LogLevel};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};

pub(crate) mod tlb_active;

/// 每 mm 活跃核位图的 64-bit 字数 (与 `MAX_CPUS` 对齐).
pub(crate) const CPU_MASK_WORDS: usize = crate::privileged::config::MAX_CPUS.div_ceil(64);

/// 跨核 TLB 失效目标核集合位图 (按逻辑 CPU 索引置位).
pub(crate) type CpuMask = [u64; CPU_MASK_WORDS];

static SMP_ENABLED: AtomicBool = AtomicBool::new(false);
static CPU_COUNT: AtomicU32 = AtomicU32::new(1);

/// 各逻辑 CPU 槽位登记的**硬件 id** (`MAX_CPUS` 槽; 未占用为哨兵 `0xFFFF`)。
///
/// - x86_64: Local APIC id;
/// - aarch64: 紧凑亲和 id `(Aff3<<24)|(Aff2<<16)|(Aff1<<8)|Aff0`。
///
/// 这是逻辑索引 ↔ 硬件 id 的**唯一**映射源: `CPU_HW_IDS[逻辑索引] == 硬件 id`。
/// 逻辑索引由 [`register_cpu`] 按上线次序稠密分配, 与 [`CPU_ONLINE`]/[`CPU_TLB_GEN`]
/// 等 per-CPU 数组下标一致; 由 [`current_cpu_index`] 线性扫描本表反查本核索引。
static CPU_HW_IDS: [AtomicU32; crate::privileged::config::MAX_CPUS] =
    [const { AtomicU32::new(0xFFFF) }; crate::privileged::config::MAX_CPUS];

static CPU_ONLINE: [AtomicBool; crate::privileged::config::MAX_CPUS] =
    [const { AtomicBool::new(false) }; crate::privileged::config::MAX_CPUS];

// 全局 TLB 失效代: 单调递增, 由页表修改批次在其末尾发布.
static TLB_GEN: AtomicU64 = AtomicU64::new(0);

// entry area 热插拔的**单槽**范围载荷.
//
// 发布顺序: 先 `TLB_GEN.fetch_add` 预留代 g, 再写 start/end, 最后以 Release 写
// `TLB_RANGE_GEN = g`, 之后才发 IPI. 接收端仅在 `g == 本核已追平代 + 1` 且
// `TLB_RANGE_GEN == g` 时按范围失效; 否则回退全量失效. 由此:
// - 范围载荷被更晚的发布覆盖 ⇒ 代号不匹配 ⇒ 全量失效, 不漏刷;
// - 中间夹了一次全量发布 ⇒ 代号跳变 ⇒ 全量失效;
// - 并发范围发布共用单槽时最多退化为全量, 不会漏刷.
// 单槽足够: 该路径只在 AP 入口区热插拔时使用, 不是高频 unmap 热路径.
static TLB_RANGE_GEN: AtomicU64 = AtomicU64::new(0);
static TLB_RANGE_START: AtomicU64 = AtomicU64::new(0);
static TLB_RANGE_END: AtomicU64 = AtomicU64::new(0);
// 单槽载荷的 seqlock 序号: 奇数 = 发布中, 偶数 = 稳定快照.
static TLB_RANGE_SEQ: AtomicU64 = AtomicU64::new(0);

// 每核"已追平代": 本核最后一次全量 TLB 失效时观察到的 TLB_GEN 值.
static CPU_TLB_GEN: [AtomicU64; crate::privileged::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::privileged::config::MAX_CPUS];

/// `tlb_gen_publish_and_shoot` 被调用的次数, 即真实的跨核 TLB 失效批次次数.
///
/// 仅用于可观测性/测试断言 (Makefile 依据打印行统计), 不参与任何控制逻辑.
static TLB_SHOOTDOWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// 初始化 SMP 子系统: 登记 BSP 为逻辑索引 0 并置为在线
pub fn init() {
    let bsp_hw_id = crate::arch!(cpu_id());
    CPU_HW_IDS[0].store(bsp_hw_id, Ordering::Release);
    CPU_ONLINE[0].store(true, Ordering::Release);
    CPU_COUNT.store(1, Ordering::Release);

    // SAFETY: `c"[SMP] BSP initialized"` 是 NUL 结尾的 `&'static CStr`,
    // 指针在程序生命周期内有效; `klog_info` 按 C 串读取.
    unsafe {
        crate::privileged::klog::klog_info(c"[SMP] BSP initialized".as_ptr().cast::<i8>());
    }
}

/// 查询 SMP 是否已启用 (至少有一个 AP 已上线)
pub fn is_enabled() -> bool {
    SMP_ENABLED.load(Ordering::Acquire)
}

/// 返回当前已登记的 CPU 数量 (逻辑索引上界)
pub fn get_cpu_count() -> u32 {
    CPU_COUNT.load(Ordering::Acquire)
}

/// 返回当前 CPU 的**逻辑索引** (`[0, get_cpu_count())`).
///
/// 快路径: 架构提供 GS/TLS 缓存时 (x86_64 `gs:[64]`, 启动期一次性写入) 单条读
/// 返回, **不触及 LAPIC MMIO**; 缓存未就绪 (BSP `gdt_init` 之前 / host-test) 或
/// 架构无缓存时回落下方慢路径。
///
/// 慢路径: 读取本核硬件 id (`arch::cpu_id()`) 后在 `CPU_HW_IDS` 的已登记前缀内
/// 线性扫描反查; 未命中 (例如极早期调用, 槽位尚未登记) 回退 BSP (0), 保证返回值
/// 恒为有效索引。核数上限 [`crate::privileged::config::MAX_CPUS`] 有界, 扫描
/// 成本可接受且为纯读, 可在中断上下文调用。
pub fn current_cpu_index() -> u32 {
    if let Some(idx) = crate::arch!(cached_cpu_index()) {
        return idx;
    }
    let hw_id = crate::arch!(cpu_id());
    let count = get_cpu_count();
    let mut i = 0u32;
    while i < count {
        if CPU_HW_IDS[i as usize].load(Ordering::Acquire) == hw_id {
            return i;
        }
        i += 1;
    }
    0
}

/// 返回当前 CPU 的逻辑索引 (等价于 [`current_cpu_index`])。
///
/// 语义修正 (RT-002): 本函数历史上直接返回硬件 id (x86: LAPIC id / aarch64:
/// MPIDR Aff0), 但全部内核调用点都把它当**稠密逻辑索引**用于 per-CPU 数组寻址
/// (调度器 / softirq / RCU / `CpuQueue` / TLB 代), 稀疏拓扑下二者不一致会导致
/// 索引错位。现统一返回逻辑索引。
#[must_use]
pub fn get_current_cpu() -> u32 {
    current_cpu_index()
}

/// 登记一个上线 CPU: 按当前计数器稠密分配逻辑索引, 并把其硬件 id 存入该槽。
///
/// 返回 `false` 表示槽位耗尽 (超过 `MAX_CPUS`), 计数器已回滚。
pub fn register_cpu(hw_id: u32) -> bool {
    let count = CPU_COUNT.fetch_add(1, Ordering::AcqRel);
    if count as usize >= crate::privileged::config::MAX_CPUS {
        CPU_COUNT.fetch_sub(1, Ordering::AcqRel);
        return false;
    }

    CPU_HW_IDS[count as usize].store(hw_id, Ordering::Release);
    CPU_TLB_GEN[count as usize].store(TLB_GEN.load(Ordering::Acquire), Ordering::Release);
    CPU_ONLINE[count as usize].store(true, Ordering::Release);
    SMP_ENABLED.store(true, Ordering::Release);
    true
}

/// 内核测试钩子: 推进指定逻辑 CPU 的已追平 TLB 代 (模拟对端处理完定向 IPI).
#[cfg(feature = "kernel_test")]
pub(crate) fn tlb_gen_set_cpu_for_test(cpu: u32, g: u64) -> bool {
    if cpu as usize >= crate::privileged::config::MAX_CPUS {
        return false;
    }
    CPU_TLB_GEN[cpu as usize].fetch_max(g, Ordering::AcqRel);
    true
}

/// 内核测试钩子: 注销测试期登记的最后一个逻辑 CPU, 恢复 `CPU_COUNT` 与 `SMP` 启用位.
#[cfg(feature = "kernel_test")]
pub(crate) fn unregister_cpu_for_test(cpu: u32) -> bool {
    let count = get_cpu_count();
    if cpu == 0 || cpu >= count || cpu as usize >= crate::privileged::config::MAX_CPUS {
        return false;
    }
    if !CPU_ONLINE[cpu as usize].load(Ordering::Acquire) {
        return false;
    }
    CPU_ONLINE[cpu as usize].store(false, Ordering::Release);
    CPU_HW_IDS[cpu as usize].store(0, Ordering::Release);
    CPU_TLB_GEN[cpu as usize].store(0, Ordering::Release);
    CPU_COUNT.store(count - 1, Ordering::Release);
    if count - 1 <= 1 {
        SMP_ENABLED.store(false, Ordering::Release);
    }
    true
}

/// 查询逻辑索引 `cpu_index` 的核是否在线; 越界返回 `false`
pub fn is_cpu_online(cpu_index: u32) -> bool {
    if cpu_index as usize >= crate::privileged::config::MAX_CPUS {
        return false;
    }
    CPU_ONLINE[cpu_index as usize].load(Ordering::Acquire)
}

/// 返回逻辑索引 `cpu_index` 对应槽位登记的硬件 id; 越界返哨兵 `0xFFFF`。
pub fn get_hw_id(cpu_index: u32) -> u32 {
    if cpu_index as usize >= crate::privileged::config::MAX_CPUS {
        return 0xFFFF;
    }
    CPU_HW_IDS[cpu_index as usize].load(Ordering::Acquire)
}

/// 向逻辑索引 `cpu_index` 的核发送 TLB 失效 IPI (vector `0xFD` / SGI 13)。
///
/// 以**逻辑索引**为键: 内部经 [`get_hw_id`] 解析目标硬件 id 后交由架构层寻址。
/// 目标未登记 (哨兵 `0xFFFF`) 时静默返回。
pub fn send_tlb_invalidate_ipi(cpu_index: u32) {
    let hw_id = get_hw_id(cpu_index);
    if hw_id == 0xFFFF {
        return;
    }
    crate::arch!(send_ipi(hw_id, 0xFD));
}

/// 向除本核外的所有核广播指定中断向量的 IPI
pub fn send_broadcast_ipi(vector: u8) {
    crate::arch!(broadcast_ipi(vector));
}

/// 向所有在线核广播 TLB 失效 IPI (vector 0xFD)
pub fn broadcast_tlb_invalidate() {
    if is_enabled() {
        send_broadcast_ipi(0xFD);
    }
}

/// 向逻辑索引 `cpu_index` 的核发送重新调度 IPI (vector `0xFE` / SGI 14)。
///
/// 以**逻辑索引**为键: 内部经 [`get_hw_id`] 解析目标硬件 id 后交由架构层寻址。
/// 目标未登记 (哨兵 `0xFFFF`) 时静默返回。
pub fn send_reschedule_ipi(cpu_index: u32) {
    let hw_id = get_hw_id(cpu_index);
    if hw_id == 0xFFFF {
        return;
    }
    crate::arch!(send_ipi(hw_id, 0xFE));
}

/// 向所有在线核广播重新调度 IPI (vector 0xFE)
pub fn broadcast_reschedule() {
    if is_enabled() {
        send_broadcast_ipi(0xFE);
    }
}

/// 读取当前全局 TLB 失效代.
///
/// 供接收侧在 flush **之前**调用: 先读到当代, 待全量失效完成后再以
/// [`tlb_gen_set_self`] 声明已追平该代; 次序不可颠倒, 反序会"假追平".
pub fn tlb_gen_now() -> u64 {
    TLB_GEN.load(Ordering::Acquire)
}

/// 发布新代并返回新代值 (单调递增).
///
/// 页表修改批次在其末尾调用; 调用方随后须通知全部在线核失效.
pub fn tlb_gen_publish() -> u64 {
    TLB_GEN.fetch_add(1, Ordering::AcqRel) + 1
}

/// 声明本核已追平代 `g`.
///
/// 接收侧完成 TLB 失效后调用, `g` 须为 flush **之前**读到的代; 采用 `fetch_max`
/// 保证并发/迟到的 IPI 不会把"已追平代"写回旧值 (否则 `tlb_gen_min_online`
/// 会回退, 延迟释放被无谓挂住). 核索引越界时直接返回 (不得 panic), 越界核不参与
/// [`tlb_gen_min_online`] 统计.
pub fn tlb_gen_set_self(g: u64) {
    let cpu = get_current_cpu() as usize;
    if cpu >= crate::privileged::config::MAX_CPUS {
        return;
    }
    CPU_TLB_GEN[cpu].fetch_max(g, Ordering::AcqRel);
}

/// 返回全部**在线**核已追平代的最小值.
///
/// 仅统计 `CPU_ONLINE[i] == true` 的槽位: 离线槽位不得参与取 min, 否则最小值会
/// 永久卡在旧值. 若一个在线槽位都没有, 返回 `u64::MAX` (fail-closed: 宁可永不
/// 判定"可释放", 也绝不误判为可释放).
pub fn tlb_gen_min_online() -> u64 {
    let cpu_count = get_cpu_count();
    let mut min_gen = u64::MAX;
    for i in 0..cpu_count {
        if CPU_ONLINE[i as usize].load(Ordering::Acquire) {
            let g = CPU_TLB_GEN[i as usize].load(Ordering::Acquire);
            if g < min_gen {
                min_gen = g;
            }
        }
    }
    min_gen
}

/// 返回当前全部在线核的位图.
pub(crate) fn online_cpu_mask() -> CpuMask {
    let mut mask: CpuMask = [0; CPU_MASK_WORDS];
    let count = get_cpu_count().min(crate::privileged::glue::low_u32_from_usize(
        crate::privileged::config::MAX_CPUS,
    ));
    for i in 0..count {
        if CPU_ONLINE[i as usize].load(Ordering::Acquire) {
            mask[(i as usize) / 64] |= 1u64 << ((i as usize) % 64);
        }
    }
    mask
}

/// 返回 `mask` 内在线目标核已追平代的最小值.
///
/// 空集合返回 `u64::MAX` (没有需要等待的核, 可立即释放); 任一位指向离线或越界
/// CPU 时返回 0 (fail-closed: 绝不把未知状态误判为已追平).
pub(crate) fn tlb_gen_min_for_mask(mask: &CpuMask) -> u64 {
    let mut any = false;
    let mut min_gen = u64::MAX;
    for (wi, &word) in mask.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let cpu = wi * 64 + bit;
            if cpu >= crate::privileged::config::MAX_CPUS {
                return 0;
            }
            any = true;
            if !CPU_ONLINE[cpu].load(Ordering::Acquire) {
                return 0;
            }
            let g = CPU_TLB_GEN[cpu].load(Ordering::Acquire);
            if g < min_gen {
                min_gen = g;
            }
        }
    }
    if any { min_gen } else { u64::MAX }
}

/// 发布新代并仅向 `targets` 位图内的在线核发送 `0xFD`/SGI13 定向 IPI.
///
/// 调用方须保证目标集合不含本核 (本核页表修改后已在临界区内完成本地失效),
/// 或接受对本核发一次冗余 IPI. 发布先于 IPI; 不等待 ack.
pub(crate) fn tlb_gen_publish_and_shoot_targets(targets: &CpuMask) -> u64 {
    let g = tlb_gen_publish();
    let mut sent = 0u64;
    for (wi, &word) in targets.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let cpu = wi * 64 + bit;
            if cpu >= crate::privileged::config::MAX_CPUS {
                continue;
            }
            if CPU_ONLINE[cpu].load(Ordering::Acquire) {
                send_tlb_invalidate_ipi(crate::privileged::glue::low_u32_from_usize(cpu));
                sent += 1;
            }
        }
    }
    let count = TLB_SHOOTDOWN_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_shootdown(count, g, sent, None);
    g
}

/// 供内核测试读取累计 shootdown 次数.
#[cfg(feature = "kernel_test")]
pub(crate) fn tlb_shootdown_count_test() -> u64 {
    TLB_SHOOTDOWN_COUNT.load(Ordering::Relaxed)
}

/// 判断当前代是否可安全套用单槽范围载荷.
///
/// 只有"本核恰好差一代"且范围代与该代一致、范围非空时才成立；任何跳代
/// (并发范围内发布/全量发布) 都必须回退全量，否则会漏刷中间代。
#[cfg(target_arch = "x86_64")]
#[inline]
fn range_payload_matches(g: u64, last: u64, range_gen: u64, start: u64, end: u64) -> bool {
    g == last.saturating_add(1) && range_gen == g && end > start
}

/// 收尾一次跨核 TLB 失效接收序列: 读代 → 按范围/全量失效本核 TLB → 声明本核已追平.
///
/// x86_64 (`0xFD`) 与 aarch64 (SGI 13) 接收侧共用的**唯一**实现 (消除平行实现).
/// 三段次序不可颠倒: 先 flush 后读代会读到 flush 之后新发布的代, 把本次 flush
/// 未覆盖的批次误判为已追平 (假追平). 该次序由
/// `scripts/audit_tlb_receive_order.py` 静态 fail-closed 强制.
pub fn tlb_catch_up_local() {
    let g = tlb_gen_now();
    let me = get_current_cpu() as usize;
    let last = if me < crate::privileged::config::MAX_CPUS {
        CPU_TLB_GEN[me].load(Ordering::Acquire)
    } else {
        0
    };
    if g <= last {
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        // 仅当"恰好差一代"且范围载荷属于这一代时才走范围失效; 任何跳代
        // (并发范围内发布/全量发布) 都回退全量, 保证不漏刷.
        // seqlock 读: 奇序号 = 发布中; 读 payload 后必须复核序号, 防止读到
        // "新一代 start/end + 旧一代 range_gen" 的撕裂快照 (单槽被覆盖时).
        let seq_before = TLB_RANGE_SEQ.load(Ordering::Acquire);
        let mut range_gen = 0;
        let mut start = 0;
        let mut end = 0;
        let mut consistent = false;
        if seq_before & 1 == 0 {
            range_gen = TLB_RANGE_GEN.load(Ordering::Relaxed);
            start = TLB_RANGE_START.load(Ordering::Relaxed);
            end = TLB_RANGE_END.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            consistent = TLB_RANGE_SEQ.load(Ordering::Relaxed) == seq_before;
        }
        if consistent && range_payload_matches(g, last, range_gen, start, end) {
            crate::privileged::mm::arch::tlb_flush_range(start, end);
        } else {
            crate::privileged::mm::arch::tlb_flush_all();
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        crate::privileged::mm::arch::tlb_flush_all();
    }
    tlb_gen_set_self(g);
}

/// 向全部在线核 (含本核) 发送一轮 `0xFD` 定向 IPI, 返回目标核数.
fn send_tlb_shootdown_to_online() -> u64 {
    let cpu_count = get_cpu_count();
    let mut targets = 0u64;
    for i in 0..cpu_count {
        if CPU_ONLINE[i as usize].load(Ordering::Acquire) {
            send_tlb_invalidate_ipi(i);
            targets += 1;
        }
    }
    targets
}

/// 发布新代并向全部在线核 (含本核) 发送 `0xFD` 定向 IPI, 返回新代值.
///
/// 发布必须先于发 IPI: 对端收到 IPI 即会读代, 反序会读到旧代. IPI 集合含本核,
/// 使发送侧与接收侧走完全相同的"读代 → 全量 flush → 声明"路径. 本函数**不等待**:
/// 不引入任何自旋或 ack, 并发发布各自得到不同代, 无需互斥.
pub fn tlb_gen_publish_and_shoot() -> u64 {
    let g = tlb_gen_publish();
    let targets = send_tlb_shootdown_to_online();
    let count = TLB_SHOOTDOWN_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_shootdown(count, g, targets, None);
    g
}

/// 输出一行 shootdown 日志; `range` 为 `Some` 时走范围失效形态.
///
/// 逐条全打, 不做采样: 开发期 shootdown 的代序与目标核集合是排障主证据.
/// 曾因慢速控制台 (每行整屏滚动) 把 QEMU 端到端拖到 44 s 而临时采样; 控制台
/// 改为整页上翻后逐条输出不再构成瓶颈 (见 docs/plan/basic-display-handoff.md).
fn log_shootdown(count: u64, g: u64, targets: u64, range: Option<(u64, u64)>) {
    match range {
        Some((start, end)) => crate::privileged::klog::log_filtered(
            LogLevel::Info,
            LogCategory::Kernel,
            format_args!(
                "[SMP] TLB shootdown #{count} gen={g} targets={targets} mode=range {start:#x}-{end:#x}"
            ),
        ),
        None => crate::privileged::klog::log_filtered(
            LogLevel::Info,
            LogCategory::Kernel,
            format_args!("[SMP] TLB shootdown #{count} gen={g} targets={targets} mode=full"),
        ),
    }
}

/// 发布新代 + entry area 地址范围, 并向全部在线核发送 `0xFD` 定向 IPI.
///
/// 载荷顺序: 预留代 → 写范围 → 发布范围代 → 发 IPI. 接收端仅在代号连续且范围代
/// 匹配时按范围失效, 否则回退全量 (见 [`tlb_catch_up_local`]). 本函数不等待 ack.
///
/// 调用方须在页表修改**完成后**、且允许发送 IPI 的上下文调用 (不得持 `VMM_LOCK`,
/// 不得关中断等待对端).
pub fn tlb_gen_publish_range_and_shoot(start: u64, end: u64) -> u64 {
    let g = tlb_gen_publish();
    // seqlock 写: 奇序号先对读者可见, 再写 payload, 最后偶序号收尾.
    TLB_RANGE_SEQ.fetch_add(1, Ordering::Relaxed);
    fence(Ordering::Release);
    TLB_RANGE_START.store(start, Ordering::Relaxed);
    TLB_RANGE_END.store(end, Ordering::Relaxed);
    TLB_RANGE_GEN.store(g, Ordering::Release);
    fence(Ordering::Release);
    TLB_RANGE_SEQ.fetch_add(1, Ordering::Relaxed);

    // 发送侧必须先按**接收端同一路径**追平本核，再发 IPI：
    // - 本核可能处于关中断上下文，自投 IPI 未必在调用方继续执行前送达；
    // - 若本核还有更早代挂起，只刷当前范围就声明本代会复现 P2 的"假追平"
    //   （更早代地址未被覆盖）。交给 `tlb_catch_up_local` 统一判定：恰好差
    //   一代才走范围，否则全量。
    tlb_catch_up_local();

    let targets = send_tlb_shootdown_to_online();
    let count = TLB_SHOOTDOWN_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    log_shootdown(count, g, targets, Some((start, end)));
    g
}

// ── 运行期跨核 TLB 失效探针 (S-13) ───────────────────────────────────────
//
// 判别力来源: 探针**不比对 shootdown 计数**, 而是要求每个远程核在 0xFD/SGI13
// 接收路径内部读一个专用探测页并按 (代, 观测字节) 报告. 因此:
// - 令 `flush_tlb_remote` 不置位 (不发 IPI) ⇒ 远程核永不报告 ⇒ 超时判 FAIL;
// - 令定向 IPI 未送达 ⇒ 同上;
// - 令 `tlb_flush_all` 退化为空操作 ⇒ 远程核报告陈旧字节 (帧 A 内容) ⇒ 判 FAIL.
// 见 docs/plan/archive/tlb-shootdown-epoch.md §5 注入 3.

/// 探针当前代: 0 = 未装备 (接收侧此时不触碰探测页).
static TLB_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// 每核最近一次探针观测到的**代**: 0 = 尚无观测.
static TLB_PROBE_OBS_SEQ: [AtomicU64; crate::privileged::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::privileged::config::MAX_CPUS];

/// 每核最近一次探针观测到的**字节**.
///
/// 写者次序: 先写本槽, 后写 [`TLB_PROBE_OBS_SEQ`] (Release); 读者据代判定字节有效.
static TLB_PROBE_OBS_VAL: [AtomicU32; crate::privileged::config::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::privileged::config::MAX_CPUS];

/// 装备探针 (驱动侧调用): 清空全部在线核观测槽后发布新代 `seq`.
///
/// 必须**逐个代串行**使用: 驱动方须等上一代全部远程核报告完毕, 再装备下一代,
/// 否则迟到的旧代报告会覆盖新代观测槽 (接收侧登记的是"装备时读到的代").
pub fn tlb_probe_arm(seq: u64) {
    let cpu_count = get_cpu_count();
    for i in 0..(cpu_count as usize).min(crate::privileged::config::MAX_CPUS) {
        TLB_PROBE_OBS_SEQ[i].store(0, Ordering::Relaxed);
        TLB_PROBE_OBS_VAL[i].store(0, Ordering::Relaxed);
    }
    TLB_PROBE_SEQ.store(seq, Ordering::Release);
}

/// 收起探针: 接收侧此后不再触碰探测页 (拆除映射前必须先收起).
pub fn tlb_probe_disarm() {
    TLB_PROBE_SEQ.store(0, Ordering::Release);
}

/// 登记探针观测 (由接收侧在 [`tlb_catch_up_local`] **之后**调用).
///
/// 仅登记, 不 panic, 不做任何失效判定 (判定在驱动侧
/// [`tlb_probe_wait_remotes`]); 目的只是把"本核确实执行了 flush 之后所读到的
/// 字节"暴露给驱动侧.
pub fn tlb_probe_report() {
    let seq = TLB_PROBE_SEQ.load(Ordering::Acquire);
    if seq == 0 {
        return;
    }
    let cpu = get_current_cpu() as usize;
    if cpu >= crate::privileged::config::MAX_CPUS {
        return;
    }
    // SAFETY: `tlb_probe_arm` 之后探测页在内核页表中恒为 present (驱动方保证
    // "先建映射, 后装备"), 且全部在线核共用同一内核页表; 读取页对齐首字节不越界.
    let v = unsafe { core::ptr::read_volatile(crate::privileged::mm::TLB_PROBE_VA as *const u8) };
    TLB_PROBE_OBS_VAL[cpu].store(u32::from(v), Ordering::Relaxed);
    TLB_PROBE_OBS_SEQ[cpu].store(seq, Ordering::Release);
}

/// 统计 [0, `cpu_count`) 内**远程在线核**尚未报告 `(seq, expect)` 的个数.
fn tlb_probe_missing(seq: u64, expect: u8, me: u32, cpu_count: u32) -> u32 {
    let mut missing = 0u32;
    for i in 0..cpu_count {
        if i == me || !CPU_ONLINE[i as usize].load(Ordering::Acquire) {
            continue;
        }
        if TLB_PROBE_OBS_SEQ[i as usize].load(Ordering::Acquire) != seq
            || TLB_PROBE_OBS_VAL[i as usize].load(Ordering::Acquire) != u32::from(expect)
        {
            missing += 1;
        }
    }
    missing
}

/// 有界自旋等待全部**远程在线核**报告 `(seq, expect)`, 返回仍未达成的核数.
///
/// 不含本核: 驱动侧在重映射前已自行失效本核 TLB, 且引导期 BSP 中断可能关闭,
/// 自身 IPI 未必即时投递 —— 本核不构成"跨核传播"的证据.
/// fail-closed: 超时后把未达成核数原样返回 (非 0 即失败), 不以"待定"放行.
#[must_use]
pub fn tlb_probe_wait_remotes(seq: u64, expect: u8) -> u32 {
    // 有界自旋: AP 处于 `sti; hlt` 空闲态, IPI 投递为微秒级; 该上界远超所需,
    // 仅在 IPI 真正未送达 (探针要判定的故障) 时耗尽.
    const TIMEOUT_SPINS: u32 = 50_000_000;
    let me = get_current_cpu();
    let cpu_count = get_cpu_count();
    let mut spins = 0u32;
    while spins < TIMEOUT_SPINS {
        if tlb_probe_missing(seq, expect, me, cpu_count) == 0 {
            return 0;
        }
        core::hint::spin_loop();
        spins += 1;
    }
    tlb_probe_missing(seq, expect, me, cpu_count)
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// SMP 初始化 C ABI 入口 (转调 init)
#[unsafe(no_mangle)]
pub extern "C" fn smp_init() {
    init();
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 查询 SMP 是否已启用 (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_is_enabled() -> bool {
    is_enabled()
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 取已注册 CPU 数 (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_get_cpu_count() -> u32 {
    get_cpu_count()
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 取当前 CPU 逻辑索引 (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_get_current_cpu() -> u32 {
    get_current_cpu()
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 注册一个 CPU 的硬件 id (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_register_cpu(hw_id: u32) -> bool {
    register_cpu(hw_id)
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 向目标 CPU 发送 TLB 失效 IPI (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_send_tlb_invalidate_ipi(cpu_index: u32) {
    send_tlb_invalidate_ipi(cpu_index);
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 广播 TLB 失效 (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_broadcast_tlb_invalidate() {
    broadcast_tlb_invalidate();
}
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 向目标 CPU 发送重调度 IPI (C ABI)
#[unsafe(no_mangle)]
pub extern "C" fn smp_send_reschedule_ipi(cpu_index: u32) {
    send_reschedule_ipi(cpu_index);
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::range_payload_matches;

    #[test]
    fn range_payload_accepts_exactly_next_generation() {
        assert!(range_payload_matches(7, 6, 7, 0x1000, 0x2000));
    }

    #[test]
    fn range_payload_rejects_generation_gap() {
        // 5 -> 7 说明中间还有一次发布（范围或全量），必须回退全量。
        assert!(!range_payload_matches(7, 5, 7, 0x1000, 0x2000));
    }

    #[test]
    fn range_payload_rejects_stale_mailbox() {
        assert!(!range_payload_matches(7, 6, 6, 0x1000, 0x2000));
    }

    #[test]
    fn range_payload_rejects_empty_or_reversed_range() {
        assert!(!range_payload_matches(7, 6, 7, 0x2000, 0x2000));
        assert!(!range_payload_matches(7, 6, 7, 0x3000, 0x2000));
    }
}
