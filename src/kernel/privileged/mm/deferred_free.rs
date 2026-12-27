//! 延迟释放 (deferred free) — 跨架构共用的定向 TLB shootdown 收尾机制
//!
//! 页表修改批次把"已逻辑死亡"的帧挂入**批次链** (`BATCH_HEAD`), 待本批目标核
//! 集合的已追平 TLB 代 (`smp::tlb_gen_min_for_mask`) 覆盖该批次的释放代后, 才真正
//! 归还 PMM; 未追平的批次整条挂入 **pending 链** (`PENDING_HEAD`), 由后续调用
//! 机会式排空. 目标核集合来自 per-mm (以页表根为身份) 活跃 CPU 位图, 见
//! [`crate::privileged::smp::tlb_active`]: 从未运行过该根的核不接收 IPI, 也不阻塞
//! 该批次释放.
//!
//! x86_64 与 aarch64 **共用本实现** (对齐项目「内核内部并行实现必须统一为单一规范
//! 实现」约束): 两架构只是"远程失效"的手段不同 —— x86_64 需靠定向 IPI 让对端重载
//! CR3, aarch64 的 `tlbi vaae1is` 虽已硬件广播, 但仍需对端执行上下文同步 (`dsb`)
//! 并声明追平代, 页表页方可安全回收.
//!
//! ## 锁序与调用约束
//!
//! - [`defer_free`] / [`take_batch`] / [`clear_shootdown_state`] /
//!   [`mark_remote_shootdown_for_root`] 必须在**持有 `VMM_LOCK`** 期间调用
//!   (`BATCH_HEAD` 的单写者前提).
//! - [`release_tail`] 必须在**释放 `VMM_LOCK` 且恢复中断之后**调用: 其内的
//!   `tlb_gen_publish_and_shoot_targets` 会向对端发 IPI, 持锁等待会与被本锁挡住的对端互等死锁.
//! - `frame_link_*` 复用帧首部 `LINK_NODE_BYTES` 字节为链节点 ⇒ **同一帧只能入链一次**.

use super::{PhysAddr, get_pmm};
use crate::privileged::smp::{self, CPU_MASK_WORDS, CpuMask};
use crate::privileged::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};

/// 本 `VMM_LOCK` 临界区是否产生过需要远程 TLB 失效的页表修改.
///
/// 持锁期间由本核在 [`mark_remote_shootdown_for_root`] 中置位 (锁内单写者), 释放锁前由
/// [`clear_shootdown_state`] 读取并清除, 出临界区后据其"发布新代 + 定向 IPI"——
/// 远程失效一律移出临界区, 且代计数下**不再有 ack 等待**.
static SHOOTDOWN_NEEDED: AtomicBool = AtomicBool::new(false);

/// 本 `VMM_LOCK` 临界区累积的远程 shootdown 目标核位图 (锁内单写者累积).
///
/// 同一临界区可能修改多个页表根 (例如 COW 迁移/多根扫描), 位图按位取并集; 根未注册
/// 时调用方按全在线核位图纳入, fail-closed 不遗漏可能缓存旧翻译的核.
static SHOOTDOWN_TARGET_MASK: [AtomicU64; CPU_MASK_WORDS] =
    [const { AtomicU64::new(0) }; CPU_MASK_WORDS];

/// 本临界区批次链头 (帧物理地址; 0 表尾).
///
/// **仅持 `VMM_LOCK` 期间读写** (锁内单写者): [`defer_free`] 头插, [`take_batch`]
/// 整条摘走. 链节点就是帧自身 (见 `frame_link_next`).
static BATCH_HEAD: AtomicU64 = AtomicU64::new(0);

/// 已发布代但尚未追平的帧链 (节点同 `BATCH_HEAD`).
///
/// 由 `IrqSpinLock` 守护 (持锁即关中断): 只有它保证排空路径在中断上下文下也不自死锁.
static PENDING_HEAD: IrqSpinLock<u64> = IrqSpinLock::new(0);

/// `PENDING_HEAD` 是否非空的廉价门控 (与 `PENDING_HEAD` **同锁更新**, 故无竞态).
///
/// 用途: 排空是热路径外机会式行为, 常态 pending 为空, 免去每次释放锁都取一次锁.
static PENDING_NONEMPTY: AtomicBool = AtomicBool::new(false);

/// 累计**已真正归还 PMM** 的延迟释放帧数 (计数粒度为帧, 非链).
///
/// 仅用于可观测性 / 测试断言, **不参与任何控制逻辑**: 若"代追平判据"出错导致帧永久
/// 滞留 pending 链, 本计数不再增长 —— 据此可直接断言"帧最终被归还".
static DEFERRED_FREE_RELEASED: AtomicU64 = AtomicU64::new(0);

/// 累计**已送入延迟释放链** (批次链 → pending 链) 的帧数, 粒度为帧.
///
/// 仅用于可观测性 / 埋点计算, **不参与任何控制逻辑**. 与归还计数
/// ([`DEFERRED_FREE_RELEASED`]) 配对使用, 构成"释放路径是否运行"的最小判别集:
/// - `admitted == 0` ⇒ 延迟释放路径**根本没被走到**;
/// - `admitted > 0 && released == 0 && pending` ⇒ 帧已入链但代未追平, 滞留 pending.
static DEFERRED_FREE_ADMITTED: AtomicU64 = AtomicU64::new(0);

/// 链遍历迭代上界 (fail-closed): 正常批次/pending 链长远小于此值;
/// 触顶即判定链损坏成环, 告警后停止遍历, 避免整核挂死 (防御性上界, 非正常路径)。
const CHAIN_WALK_LIMIT: u64 = 1 << 20;

/// 帧内目标核位图编码槽数: 每 8 字节槽只存 63 个 CPU 位 (左移 1 位),
/// 使页表残余遍历读到任一被覆盖的 8 字节槽时 bit0 恒为 0 (页表项"不存在").
const LINK_MASK_LANES: usize = crate::privileged::config::MAX_CPUS.div_ceil(63);

/// 帧内编码位图类型 (每个 8 字节槽 bit0 恒为 0).
type EncodedMask = [u64; LINK_MASK_LANES];

/// 把逻辑 CPU 位图压缩为 bit0 恒 0 的帧内编码.
fn encode_cpu_mask(mask: &CpuMask) -> EncodedMask {
    let mut out: EncodedMask = [0; LINK_MASK_LANES];
    for (wi, &word) in mask.iter().enumerate() {
        let mut bits = word;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let cpu = wi * 64 + bit;
            if cpu < crate::privileged::config::MAX_CPUS {
                out[cpu / 63] |= 1u64 << (cpu % 63 + 1);
            }
        }
    }
    out
}

/// 把帧内编码位图还原为逻辑 CPU 位图.
fn decode_cpu_mask(encoded: &EncodedMask) -> CpuMask {
    let mut out: CpuMask = [0; CPU_MASK_WORDS];
    for (lane, &word) in encoded.iter().enumerate() {
        let mut bits = word >> 1;
        while bits != 0 {
            let bit = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let cpu = lane * 63 + bit;
            if cpu < crate::privileged::config::MAX_CPUS {
                out[cpu / 64] |= 1u64 << (cpu % 64);
            }
        }
    }
    out
}

// 帧内链节点布局: `[0, 8)` = next (u64 物理地址, 0 表尾); `[8, 16)` = gen;
// `[16, LINK_NODE_BYTES)` = 目标核位图编码 (每个 8 字节槽 bit0=0).
//
// 取帧首部当节点: 进入延迟释放的帧已不再服务于任何用途 —— unmap 路径在
// `defer_free` 之前已把父表项清零; destroy 路径整表正在销毁, 其残留父表项由 mm
// 生命周期契约负责. 帧是 PMM 分配的页对齐 4KB 帧, 经 `to_virt()` 常量偏移直映射
// 可直接写.
//
// 残留窗口 (已登记): 被覆盖槽位对"已读过父表项"的并发硬件页表遍历可见. `gen`
// 左移 1 位、`next` 页对齐地址、编码位图左移 1 位写入, 使每个被覆盖 8 字节槽的
// bit0 恒为 0 (页表项"不存在"位) —— 故遍历读到被覆盖槽位只会得到"不存在" → 正常缺页.

/// 读取帧内链节点的 next 字段 (u64 物理地址, 0 表尾).
///
/// # Safety
///
/// `frame` 必须是页对齐、已逻辑死亡且尚未归还 PMM 的有效物理帧; 该帧首部
/// `LINK_NODE_BYTES` 字节此刻不被任何活动映射引用.
unsafe fn frame_link_next(frame: u64) -> u64 {
    let p = PhysAddr(frame).to_virt().0 as *mut u64;
    // SAFETY: `frame` 为页对齐有效帧且已逻辑死亡, `to_virt` 的 HHDM 别名映射其整页, 偏移 0 的 8 字节可读.
    unsafe { p.read() }
}

/// 写入帧内链节点的 next 字段.
///
/// # Safety
///
/// 同 [`frame_link_next`] 的帧生命周期与首部未被引用不变式.
unsafe fn frame_link_set_next(frame: u64, next: u64) {
    let p = PhysAddr(frame).to_virt().0 as *mut u64;
    // SAFETY: `frame` 为页对齐有效帧且已逻辑死亡, HHDM 别名可写其偏移 0 的 8 字节.
    unsafe { p.write(next) };
}

/// 读取帧内链节点的 gen 字段 (写入时左移 1 位, 读回时右移还原).
///
/// # Safety
///
/// 同 [`frame_link_next`] 的帧生命周期与首部未被引用不变式.
unsafe fn frame_link_gen(frame: u64) -> u64 {
    let p = PhysAddr(frame).to_virt().0 as *mut u64;
    // SAFETY: `frame` 为页对齐有效帧且已逻辑死亡, HHDM 别名可读其偏移 8 的 8 字节.
    unsafe { p.add(1).read() >> 1 }
}

/// 写入帧内链节点的 gen 字段 (左移 1 位写入, 使页表帧 bit0 恒为 0).
///
/// # Safety
///
/// 同 [`frame_link_next`] 的帧生命周期与首部未被引用不变式.
unsafe fn frame_link_set_gen(frame: u64, generation: u64) {
    let p = PhysAddr(frame).to_virt().0 as *mut u64;
    // SAFETY: `frame` 为页对齐有效帧且已逻辑死亡, HHDM 别名可写其偏移 8 的 8 字节.
    unsafe { p.add(1).write(generation << 1) };
}

/// 写入帧内链节点的目标核位图编码.
///
/// # Safety
///
/// 同 [`frame_link_next`] 的帧生命周期与首部未被引用不变式.
unsafe fn frame_link_write_mask(frame: u64, encoded: &EncodedMask) {
    let p = PhysAddr(frame).to_virt().0 as *mut u64;
    for (i, &word) in encoded.iter().enumerate() {
        // SAFETY: `frame` 4KB 页首部前 LINK_NODE_BYTES (< 4KB) 可写; i 在编码槽范围内, `add(2+i)` 不越界.
        unsafe { p.add(2 + i).write(word) };
    }
}

/// 读取帧内链节点的目标核位图 (还原为逻辑 CPU 位图).
///
/// # Safety
///
/// 同 [`frame_link_next`] 的帧生命周期与首部未被引用不变式.
unsafe fn frame_link_read_mask(frame: u64) -> CpuMask {
    let p = PhysAddr(frame).to_virt().0 as *const u64;
    let mut encoded: EncodedMask = [0; LINK_MASK_LANES];
    for (i, slot) in encoded.iter_mut().enumerate() {
        // SAFETY: `frame` 4KB 页首部前 LINK_NODE_BYTES (< 4KB) 可读; i 在编码槽范围内, `add(2+i)` 不越界.
        *slot = unsafe { p.add(2 + i).read() };
    }
    decode_cpu_mask(&encoded)
}

/// 归还一整条帧链给 PMM.
///
/// **禁止持任何锁调用**: `free_page` 内部取 PMM 锁, 持 `PENDING_HEAD` 调用会造成
/// 锁嵌套. 每节点必须**先读 next 再释放** —— `free_page` 之后帧内容可能被他方改写.
fn free_chain(chain: u64) {
    if chain == 0 {
        return; // 空链不取 PMM: host-test 下 get_pmm 会 panic
    }
    let pmm = get_pmm();
    let mut node = chain;
    // fail-closed 遍历上界 —— 链损坏成环时避免整核挂死于此 (正常链长远小于上界).
    // 触顶即判定链损坏, 告警后停止遍历; 未遍历的节点留在链上不归还 (泄漏优于挂死 /
    // 持续 free_page 破坏 PMM).
    let mut walked: u64 = 0;
    while node != 0 {
        walked = walked.saturating_add(1);
        if walked > CHAIN_WALK_LIMIT {
            crate::klog_warn!(
                Memory,
                "[VMM] free_chain walk limit hit at frame={:#X} (链成环?)",
                node
            );
            break;
        }
        // SAFETY: 链上节点均为已逻辑死亡的帧, 首部节点区未被活动映射引用.
        let next = unsafe { frame_link_next(node) };
        pmm.free_page(PhysAddr(node));
        DEFERRED_FREE_RELEASED.fetch_add(1, Ordering::Relaxed);
        node = next;
    }
}

/// 结算本临界区批次链 (`batch`, 非 0): 该批全部帧共享同一释放代 `g` 与目标核位图.
///
/// 目标核集合都追平 (`tlb_gen_min_for_mask >= g`) ⇒ 立即归还; 否则把 `g`、编码位图
/// 写入每帧节点后**整条**挂入 `PENDING_HEAD` (不丢帧, 下次排空再按各自位图判定).
fn settle_batch(batch: u64, g: u64, targets: &CpuMask) {
    if smp::tlb_gen_min_for_mask(targets) >= g {
        free_chain(batch);
        return;
    }
    let encoded = encode_cpu_mask(targets);
    // 锁外先写 gen/位图并记录链尾: 取 PENDING_HEAD 锁期间只做 O(1) 指针搬运.
    //
    // fail-closed 遍历上界 —— 链损坏成环时避免整核挂死于此;
    // 正常链长远小于上界, 触顶即视为异常并告警停止。
    let mut tail = batch;
    let mut walked: u64 = 0;
    loop {
        walked = walked.saturating_add(1);
        if walked > CHAIN_WALK_LIMIT {
            crate::klog_warn!(
                Memory,
                "[VMM] settle_batch walk limit hit at frame={:#X} (链成环?)",
                tail
            );
            break;
        }
        // SAFETY: 链上节点为已逻辑死亡、尚未归还 PMM 的帧, 首部节点区可读写.
        let next = unsafe { frame_link_next(tail) };
        // SAFETY: 节点帧已逻辑死亡且未归还 PMM, 首部 gen 槽可写.
        unsafe { frame_link_set_gen(tail, g) };
        // SAFETY: 节点帧已逻辑死亡且未归还 PMM, 首部编码位图区可写.
        unsafe { frame_link_write_mask(tail, &encoded) };
        if next == 0 {
            break;
        }
        tail = next;
    }
    let mut head = PENDING_HEAD.lock();
    // SAFETY: tail 是本链末节点且 next 已在循环中写成 0; tail 帧未归还 PMM, 首部 next 槽可写.
    unsafe { frame_link_set_next(tail, *head) };
    *head = batch;
    PENDING_NONEMPTY.store(true, Ordering::Relaxed);
}

/// 机会式排空: 按每个节点自己的目标核位图判定是否已追平, 归还已满足的帧.
///
/// 持 `PENDING_HEAD` 的时间仅为两次 O(1) 指针搬运 —— 遍历与 `free_page` 一律在锁外.
/// 摘链后本核独占该链, 他核此后插入的是另一条新链, 二者不交叉.
fn drain_pending() {
    let chain = {
        let mut head = PENDING_HEAD.lock();
        let chain = core::mem::replace(&mut *head, 0u64);
        PENDING_NONEMPTY.store(false, Ordering::Relaxed);
        chain
    };
    if chain == 0 {
        return;
    }

    // 锁外遍历: 各自目标集合已追上的进 free 链, 其余进 hold 链 (记录 hold 链尾供回挂).
    let mut free_head = 0u64;
    let mut hold_head = 0u64;
    let mut hold_tail = 0u64;
    let mut node = chain;
    // fail-closed 遍历上界 —— 同 free_chain; 链损坏成环时停止遍历, 未处理的节点
    // (含本节点及其后继) 不再回挂 pending, 选择泄漏而非挂死.
    let mut walked: u64 = 0;
    while node != 0 {
        walked = walked.saturating_add(1);
        if walked > CHAIN_WALK_LIMIT {
            crate::klog_warn!(
                Memory,
                "[VMM] drain_pending walk limit hit at frame={:#X} (链成环?)",
                node
            );
            break;
        }
        // SAFETY: 链上节点均为已逻辑死亡且未归还 PMM 的帧, 首部节点区可读.
        let next = unsafe { frame_link_next(node) };
        // SAFETY: 节点帧已逻辑死亡且未归还 PMM, 首部 gen 槽可读.
        let frame_gen = unsafe { frame_link_gen(node) };
        // SAFETY: 节点帧已逻辑死亡且未归还 PMM, 首部编码位图区可读.
        let targets = unsafe { frame_link_read_mask(node) };
        if smp::tlb_gen_min_for_mask(&targets) >= frame_gen {
            // SAFETY: 节点帧未归还 PMM, 首部 next 槽可写以重链入 free 链.
            unsafe { frame_link_set_next(node, free_head) };
            free_head = node;
        } else {
            // SAFETY: 节点帧未归还 PMM, 首部 next 槽可写以重链入 hold 链.
            unsafe { frame_link_set_next(node, hold_head) };
            if hold_head == 0 {
                hold_tail = node;
            }
            hold_head = node;
        }
        node = next;
    }

    if hold_head != 0 {
        let mut head = PENDING_HEAD.lock();
        // SAFETY: hold_tail 是本链末节点 (其 next 已在上一步写成 0), 且该帧未归还 PMM.
        unsafe { frame_link_set_next(hold_tail, *head) };
        *head = hold_head;
        PENDING_NONEMPTY.store(true, Ordering::Relaxed);
    }
    free_chain(free_head);
}

/// 把一个"已逻辑死亡"的帧挂入本临界区批次链 (头插).
///
/// **调用方须持有 `VMM_LOCK`** (见模块级锁序约束). 帧首部 `LINK_NODE_BYTES` 字节
/// 被复用为链节点, 故同一帧只能入链一次.
///
/// SIMPLIFIED: 排空点唯一 (各架构 `release_lock` 出口的 [`release_tail`]), 不引入
/// tick / 返回用户态前的额外排空点; 影响面为未追平帧可能滞留到下一次任一核的
/// `release_lock` (不丢帧, 只推迟归还, 无目标核时立即释放); 何时需扩展: 出现
/// 长时间无 VMM 操作却需及时回收的负载时, 再补排空点.
#[track_caller]
pub(crate) fn defer_free(frame: u64) {
    // 头插: 新帧的 next 指向当前批次链头, 再更新链头.
    // SAFETY: 持 VMM_LOCK (本核是批次链唯一写者); frame 刚被解除映射/已从页表
    // 拆链, 首部 LINK_NODE_BYTES 字节不再被任何活动映射引用, 可复用为链节点.
    //
    // 不变式自检 (fail-closed): 模块契约要求「同一帧只能入链一次」(见文件头)。若本帧
    // 已是批次链头, 再次入链会令 frame->next 指向自身形成自环, 使 release_tail 的链
    // 遍历永不终止。检测到即拒绝入链并告警, 避免挂死。
    unsafe {
        let head = BATCH_HEAD.load(Ordering::Acquire);
        if head == frame {
            let loc = core::panic::Location::caller();
            crate::klog_warn!(
                Memory,
                "[VMM] defer_free self-enqueue frame={:#X} from {}:{} (同帧二次入链, 已拒绝)",
                frame,
                loc.file(),
                loc.line()
            );
            return;
        }
        frame_link_set_next(frame, head);
        frame_link_set_gen(frame, 0); // 出锁前不会被读, 0 为占位
    }
    BATCH_HEAD.store(frame, Ordering::Release);
    // 退役点归因 (纯观测): 本帧从此不再属于任何映射, 唯一能记下“是谁让它退役”的
    // 时刻就是入链这一行. `Location::caller()` 经 `#[track_caller]` 一路上溯到
    // `release_frame_locked` / `release_table_frame_locked` 的调用者 (真 VMM 站点).
    // 入口本身不 panic (PMM 单例未建立时静默跳过), 不影响本函数控制流.
    let site = core::ptr::from_ref(core::panic::Location::caller()).cast::<u8>() as u64;
    super::pmm::note_frame_retired(frame, site);
    DEFERRED_FREE_ADMITTED.fetch_add(1, Ordering::Relaxed);
}

/// 登记"本临界区需对 `root` 对应页表的活跃核远程失效". **调用方须持有 `VMM_LOCK`**.
///
/// 仅在**替换/覆盖既有翻译**与**权限变更**时调用: 纯新建映射的 VA 此前无翻译,
/// 远程核不可能缓存条目 (若一律登记, 每次新建映射都会广播一轮 IPI —— 过度失效).
/// `root` 未在活跃表登记 (内核根/临时根等) 时 fail-closed 取全部在线核.
pub(crate) fn mark_remote_shootdown_for_root(root: u64) {
    // 与切换侧 `mark_current_cpu_active` 的 SeqCst fetch_or 配成配对屏障:
    // 要么本次快照看到该核, 要么该核装载页表前已发生本次 PTE 写入.
    fence(Ordering::SeqCst);
    let mut mask: CpuMask = [0; CPU_MASK_WORDS];
    if !smp::tlb_active::lookup_root_mask(root, &mut mask) {
        mask = smp::online_cpu_mask();
    }
    for (i, &word) in mask.iter().enumerate() {
        if word != 0 {
            SHOOTDOWN_TARGET_MASK[i].fetch_or(word, Ordering::Release);
        }
    }
    SHOOTDOWN_NEEDED.store(true, Ordering::Relaxed);
}

/// 读取并清除"本临界区需远程失效"标志与累积目标位图. **调用方须持有 `VMM_LOCK`**.
///
/// 锁内单写者, 故读-清不会漏掉本临界区自身的置位.
pub(crate) fn clear_shootdown_state() -> (bool, CpuMask) {
    let needed = SHOOTDOWN_NEEDED.swap(false, Ordering::Relaxed);
    let mut mask: CpuMask = [0; CPU_MASK_WORDS];
    for (i, slot) in mask.iter_mut().enumerate() {
        *slot = SHOOTDOWN_TARGET_MASK[i].swap(0, Ordering::AcqRel);
    }
    (needed, mask)
}

/// 整条摘走本临界区批次链 (链头置 0) 并返回. **调用方须持有 `VMM_LOCK`**.
///
/// 摘走必须在同一临界区内完成: 先释放锁再摘会漏摘他核进入临界区后新增的帧.
pub(crate) fn take_batch() -> u64 {
    BATCH_HEAD.swap(0, Ordering::AcqRel)
}

/// 本临界区释放产生的"释放代 + 目标核集合"凭证, 供 COW 延迟清标沿用同一判据.
#[derive(Clone, Copy)]
pub(crate) struct ReleaseEpoch {
    /// 本批帧/COW 标记需要等待的 TLB 代 (未发布远程失效时为当前代).
    pub(crate) generation: u64,
    /// 需要追平该代的目标 CPU 位图 (已剔除本核; 空表示无远程核).
    pub(crate) targets: CpuMask,
}

/// 释放锁后的收尾: 发布代并定向通知目标核失效, 再机会式归还已追平的帧.
///
/// **必须在释放 `VMM_LOCK` 且恢复中断之后调用** (见模块级锁序约束). `shootdown_needed`,
/// `targets` 与 `batch` 由 [`clear_shootdown_state`] / [`take_batch`] 在**持锁期间**取得.
pub(crate) fn release_tail(
    shootdown_needed: bool,
    mut targets: CpuMask,
    batch: u64,
) -> ReleaseEpoch {
    // 本核页表修改路径已做本地失效; 从目标集合剔除本核, 避免自投 IPI.
    let me = smp::get_current_cpu() as usize;
    if me < crate::privileged::config::MAX_CPUS {
        targets[me / 64] &= !(1u64 << (me % 64));
    }
    let mask_empty = targets.iter().all(|&w| w == 0);
    let smp_active = smp::is_enabled() && smp::get_cpu_count() > 1;

    // 远程失效 = 发布新代 + 定向 IPI (仅目标核), **不等待** —— 代计数下无需 ack.
    // 单核 / SMP 未启用 / 目标集合为空时不发布、不发 IPI, 批次可立即释放.
    let applied = shootdown_needed && smp_active && !mask_empty;
    let g = if applied {
        smp::tlb_gen_publish_and_shoot_targets(&targets)
    } else {
        smp::tlb_gen_now()
    };
    let effective_targets: CpuMask = if applied {
        targets
    } else {
        [0; CPU_MASK_WORDS]
    };
    let min = smp::tlb_gen_min_for_mask(&effective_targets);

    // 计数基线: 仅用于判断"本次是否发生了归还".
    let before = DEFERRED_FREE_RELEASED.load(Ordering::Relaxed);

    // 先排空历史 pending (其代更老, 更可能已追平), 再结算本批 —— 反序会让刚挂入的
    // 整条批次链被立即摘下又挂回 (两次 O(n) 无效往返).
    if PENDING_NONEMPTY.load(Ordering::Relaxed) {
        drain_pending();
    }
    if batch != 0 {
        settle_batch(batch, g, &effective_targets);
    }

    // COW 延迟清标: 每个环项按自己的目标集合/代际判定; 空集合立即满足.
    super::pmm::drain_cow_pending();

    // SIMPLIFIED: 只统计"释放帧总数"这一聚合量, 不区分批次/来源; 影响面为排查时无法
    // 从日志区分是哪条路径释放的; 何时需扩展: 需要定位滞留来源时, 改为分路径计数.
    //
    // 埋点 (见 docs/plan/archive/tlb-shootdown-epoch.md S-10): 本临界区**入链了帧**时也必须打印 ——
    // "入链了却一帧未归还" 与 "从未入链" 是两个完全不同的诊断, 只打归还数会把前者静默
    // 掩盖 (故用 `batch != 0` 判"本临界区有帧入链"). `pending` / `gen_g` / `min` 三者共同
    // 给出"是否因代未追平而滞留".
    let after = DEFERRED_FREE_RELEASED.load(Ordering::Relaxed);
    if after != before || batch != 0 {
        crate::klog_info!(
            Memory,
            "[VMM] deferred-free admitted_total={} released_total={} pending={} gen_g={} min={}",
            DEFERRED_FREE_ADMITTED.load(Ordering::Relaxed),
            after,
            PENDING_NONEMPTY.load(Ordering::Relaxed),
            g,
            min
        );
    }
    ReleaseEpoch {
        generation: g,
        targets: effective_targets,
    }
}

/// 内核测试钩子: 返回 `(admitted, released, pending_nonempty)`.
#[cfg(feature = "kernel_test")]
pub(crate) fn test_stats() -> (u64, u64, bool) {
    (
        DEFERRED_FREE_ADMITTED.load(Ordering::Relaxed),
        DEFERRED_FREE_RELEASED.load(Ordering::Relaxed),
        PENDING_NONEMPTY.load(Ordering::Relaxed),
    )
}

/// 累计已送入延迟释放链的帧数 (仅观测).
///
/// 供销毁路径埋点计算"本次调用送入链的帧数". 归还数与 pending 状态由
/// [`release_tail`] 的日志行承载, 不再单独开访问器 (避免无调用点死代码).
pub(crate) fn admitted() -> u64 {
    DEFERRED_FREE_ADMITTED.load(Ordering::Relaxed)
}
