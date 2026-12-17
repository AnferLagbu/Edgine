//! PMM Buddy 分配器 host 集成测试 (H-04)
//!
//! H-04 (2026-09-09): 删除 `host-tests/src/buddy.rs` 平行实现 (436 行, 含 F9
//! `#![allow(dead_code)]`), 改引内核真实 `privileged::mm::pmm` 的 buddy 机制 —
//! 经 `MetaStore` 载体注入 `VecMetaStore` (Vec<u8> 堆后端), `init_bitmap` 与
//! 全部 buddy 算法仅一份代码, 无测试/生产分叉 (B08-12 路线 C 核心).
//!
//! 覆盖 (映射原 buddy.rs 单测语义到公共 API, 不测内部实现):
//! 1. 分配/释放往返: alloc 后 free, 再 alloc 成功 (页回到池)
//! 2. 内核保留区防护: 分配不得落入 [0, `KERNEL_END`) 内核保留区
//! 3. buddy 合并: order-9 块 free 后再分配同大小块成功 (验证合并正确)
//! 4. `reserve_after_kernel`: `init_bitmap` 预留区不可被分配
//! 5. 帧持有计数语义 (cr3 所有权, `docs/plan/archive/cr3-lifetime-ownership.md` §3.1/§5.6):
//!    alloc 置 1、inc/dec 配对、归零恰好一次、未归零不归还、
//!    `should_reuse` 判据边界 (§8.1)、pfn 越界 fail-closed (MMIO 地址)、
//!    连续多帧块**逐页**计数与块归还 fail-closed 判据 (§3.2 甲口径, #108 丙 根因)
//! 6. 连续范围查找/预留/回滚 (B03-LEGACY-002): `find_contig_range` 连续扫描、
//!    `reserve_range` 重叠与契约拒绝、`unreserve_range` 回滚语义 (swap init/deinit 依赖)

use edgine::kernel::privileged::mm::pmm::{PhysicalMemoryManager, VecMetaStore};
use edgine::kernel::privileged::mm::{PAGE_SIZE, PhysAddr};

/// 模拟物理内存 64MB (buddy 完整覆盖 order-0..9)
const MEM_SIZE: u64 = 64 * 1024 * 1024;
/// 模拟内核镜像末尾 16MB (`init_bitmap` 前的内核保留区)
const KERNEL_END: u64 = 16 * 1024 * 1024;
/// order-9 块 = 512 页 = 2MB (`MAX_BUDDY_ORDER` = 9)
const ORDER9_PAGES: usize = 1 << 9;

/// 构造已注入 `VecMetaStore` 且完成 init + `init_bitmap` 的 PMM 实例
fn setup_pmm(reserve_after_kernel: u64) -> PhysicalMemoryManager {
    let pmm = PhysicalMemoryManager::new();
    // H-04: 注入 Vec<u8> 载体 — init_bitmap 经同一份 MetaStore 接口建立三区
    pmm.inject_meta_store(VecMetaStore::new());
    pmm.init(MEM_SIZE, KERNEL_END);
    pmm.init_bitmap(reserve_after_kernel);
    pmm
}

#[test]
fn pmm_alloc_free_roundtrip() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("首次分配应成功");
    assert!(a.0 >= KERNEL_END, "分配不得落入内核保留区");
    pmm.free_page(a);
    // 释放后页回到池: 再次分配应成功
    let b = pmm.alloc_page().expect("释放后再分配应成功");
    pmm.free_page(b);
}

#[test]
fn pmm_alloc_never_returns_kernel_reserved() {
    let pmm = setup_pmm(0);
    let mut allocs = 0u64;
    for _ in 0..1024 {
        match pmm.alloc_page() {
            Some(addr) => {
                assert!(addr.0 >= KERNEL_END, "buddy 分配不得落入内核保留区");
                allocs += 1;
            }
            None => break,
        }
    }
    assert!(allocs > 0, "应至少能分配一些页");
}

#[test]
fn pmm_buddy_merge_after_free() {
    let pmm = setup_pmm(0);
    // 分配 order-9 块 (2MB)
    let a = pmm.alloc_pages(ORDER9_PAGES).expect("order-9 分配应成功");
    pmm.free_pages(a, ORDER9_PAGES);
    // 再次分配同大小块: 若 free 后 buddy 未正确合并则失败
    let b = pmm
        .alloc_pages(ORDER9_PAGES)
        .expect("free 后合并应可再次分配同阶块");
    pmm.free_pages(b, ORDER9_PAGES);
}

/// 超过 buddy 最大块 (2MB) 的连续分配必须 fail-closed, 不得截断成 2MB 交差.
///
/// 判别力: 旧实现经策略 `count_to_order` 把 513+ 页截断为 order-9, 返回仅 512 页
/// 的块却让调用方按请求大小使用 —— LC-2-c 盘上安装 6.8MB Python ELF 时
/// `GlobalAlloc` 拿到 2MB 块按 6.8MB 清零, 写穿相邻物理页覆盖 `SOCKET_STORAGE`,
/// 触发 DHCP 掉配置与 `socket_egress` #GP.
#[test]
fn pmm_alloc_pages_over_max_order_fails_closed() {
    let pmm = setup_pmm(0);
    let free_before = pmm.get_free_pages();
    assert!(
        pmm.alloc_pages(ORDER9_PAGES + 1).is_none(),
        "超过 buddy 最大块的请求必须返回 None"
    );
    assert_eq!(
        pmm.get_free_pages(),
        free_before,
        "拒绝超限分配不得改变空闲页数"
    );
    // 拒绝后池状态未损坏: 最大块仍可分配并正常归还
    let blk = pmm
        .alloc_pages(ORDER9_PAGES)
        .expect("超限拒绝后仍应能分配 order-9 块");
    pmm.free_pages(blk, ORDER9_PAGES);
    assert_eq!(pmm.get_free_pages(), free_before);

    // 超限归还不做部分释放 (避免只归还 2MB 把剩余页漏在已分配态)
    let blk = pmm.alloc_pages(ORDER9_PAGES).expect("再次分配 order-9");
    let after_alloc = pmm.get_free_pages();
    pmm.free_pages(blk, ORDER9_PAGES + 1);
    assert_eq!(
        pmm.get_free_pages(),
        after_alloc,
        "超限 free_pages 必须整体拒绝, 不得释放 2MB 子块"
    );
    pmm.free_pages(blk, ORDER9_PAGES);
    assert_eq!(pmm.get_free_pages(), free_before);
}

#[test]
fn pmm_reserve_after_kernel_respected() {
    // init_bitmap 预留 4MB: 分配不得落入 [KERNEL_END, KERNEL_END+4MB)
    let reserve = 4 * 1024 * 1024;
    let pmm = setup_pmm(reserve);
    let mut allocs = 0u64;
    for _ in 0..1024 {
        match pmm.alloc_page() {
            Some(addr) => {
                assert!(
                    addr.0 >= KERNEL_END + reserve,
                    "分配不得落入 reserved_after_kernel 区"
                );
                allocs += 1;
            }
            None => break,
        }
    }
    assert!(allocs > 0, "预留区之外应仍可分配");
}

// ---- 帧持有计数语义 (docs/plan/archive/cr3-lifetime-ownership.md §3.1) ----
// 计数面: 0 = 未计数帧, n >= 1 = n 个持有者. 唯一销毁/归还判据是"计数归零".

#[test]
fn pmm_frame_count_alloc_starts_at_one() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    assert_eq!(pmm.frame_ref_count(a), 1, "alloc_page 后分配者即唯一持有者");
    pmm.free_page(a);
    assert_eq!(pmm.frame_ref_count(a), 0, "归还后计数归零");
}

#[test]
fn pmm_frame_inc_dec_paired() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    // 共享方登记: 计数 1 -> 2
    assert!(pmm.frame_inc(a), "计数态帧应可登记持有者");
    assert_eq!(pmm.frame_ref_count(a), 2);
    // 注销一个持有者: 仍有持有者时不报告归零
    assert!(!pmm.frame_dec(a), "仍有持有者时不得报告归零");
    assert_eq!(pmm.frame_ref_count(a), 1);
    // 注销最后一个持有者: 报告归零
    assert!(pmm.frame_dec(a), "最后一个持有者注销应报告归零");
    assert_eq!(pmm.frame_ref_count(a), 0);
    pmm.free_page(a);
}

#[test]
fn pmm_frame_zero_reported_exactly_once() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    assert!(pmm.frame_dec(a), "首个 dec 应归零");
    // fail-closed: 已归零 (等价未计数态) 的帧不得再次报告归零
    assert!(!pmm.frame_dec(a), "计数 0 上不得报告归零");
    assert!(!pmm.frame_dec(a), "重复 dec 仍不得报告归零");
    assert_eq!(pmm.frame_ref_count(a), 0);
    pmm.free_page(a);
}

#[test]
fn pmm_frame_release_only_when_zero() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    assert!(pmm.frame_inc(a), "登记第二个持有者");
    // 丢弃一个持有者: 计数 2 -> 1, 仍有持有者 ⇒ 不得归还 PMM
    pmm.free_page(a);
    assert_eq!(pmm.frame_ref_count(a), 1);
    let mut held: Vec<PhysAddr> = Vec::new();
    for _ in 0..256 {
        let p = pmm.alloc_page().expect("仍可分配其他页");
        assert_ne!(p.0, a.0, "仍有持有者的帧不得被重新分配");
        held.push(p);
    }
    assert_eq!(held.len(), 256, "持续分配应成功");
    // 丢弃最后一个持有者: 计数 1 -> 0, 页归还
    pmm.free_page(a);
    assert_eq!(pmm.frame_ref_count(a), 0);
}

#[test]
fn pmm_frame_transfer_keeps_single_owner() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    // 转移语义 = 不计数只移动 (§3.1 `cr3_transfer`): 计数保持 1, 不得翻倍
    // (翻倍即成为永不归还的泄漏).
    let moved = a;
    assert_eq!(
        pmm.frame_ref_count(moved),
        1,
        "转移不得改变持有计数 (否则永不归还)"
    );
    // 新持有者释放: 恰好一次归零
    pmm.free_page(moved);
    assert_eq!(pmm.frame_ref_count(moved), 0, "单所有者释放应归零");
}

/// `should_reuse` 判据边界 (§8.1): 计数 = 持有者数, `<= 1` 就地可写, `>= 2` 必须复制.
///
/// 判别力: 旧 `COW_REFS` 用"额外注册数"表达, 单次 fork 后计数仍为 1 ⇒ 误判唯一引用.
/// 本用例断言持有者语义下的判据取值, 与 [cow.rs] `cow_handle_fault` 的判据同源.
#[test]
fn pmm_should_reuse_predicate_boundary() {
    let pmm = setup_pmm(0);
    let a = pmm.alloc_page().expect("分配应成功");
    // 单一映射: 计数 1 ⇒ 判据成立 (就地恢复可写, 计数不变)
    assert!(
        pmm.frame_ref_count(a) <= 1,
        "单一映射应落在 should_reuse 分支"
    );
    // fork 的 COW 共享 (每 leaf 一次): 计数 1 -> 2 ⇒ 判据不成立 (必须复制)
    assert!(pmm.frame_inc(a), "登记共享持有者");
    assert!(pmm.frame_ref_count(a) > 1, "共享后计数 > 1 ⇒ 不得就地可写");
    // 复制分支对旧帧的净效果: 递减 1 (仍被原持有者引用, 不报告归零)
    assert!(!pmm.frame_dec(a), "复制后旧帧仍被原持有者引用");
    assert_eq!(pmm.frame_ref_count(a), 1, "旧帧计数应递减 1");
    assert!(pmm.frame_dec(a), "最后持有者注销归零");
    pmm.free_page(a);
}

/// pfn 越界 fail-closed (§8.1 规则 4): 设备/MMIO 物理地址不参与帧计数.
///
/// MMIO 物理地址的 pfn 远超 `total_pages`, 若不加校验会越界读写计数区.
#[test]
fn pmm_frame_out_of_range_pfn_rejected() {
    let pmm = setup_pmm(0);
    // 0xFE00_0000 (framebuffer 典型地址) 远超模拟的 64MB 物理内存
    let mmio = PhysAddr(0xFE00_0000);
    assert_eq!(pmm.frame_ref_count(mmio), 0, "越界物理地址无计数");
    assert!(!pmm.frame_inc(mmio), "越界物理地址不得被登记持有者");
    assert!(!pmm.frame_dec(mmio), "越界物理地址不得报告归零 (防误释放)");
}

/// 最大 order 块 (order-9) 的块头页同样处于计数态 (§3.2 甲口径).
#[test]
fn pmm_frame_block_page_is_counted() {
    let pmm = setup_pmm(0);
    let blk = pmm.alloc_pages(ORDER9_PAGES).expect("order-9 分配应成功");
    // §3.2 甲口径 (2026-11-07 裁定): 块内每一页与单页帧同法计数 ⇒ 块头页计数 1,
    // 可正常登记/注销共享持有者. 判别力: 改造前 `alloc_pages(order > 0)` 不登记任何
    // 计数, 此处 `frame_inc` 返回 false ⇒ fork 的用户栈页共享登记被静默拒绝,
    // COW 破页判据 (`frame_ref_count <= 1`) 误判唯一持有者 ⇒ 不复制即共享写.
    assert_eq!(
        pmm.frame_ref_count(blk),
        1,
        "order > 0 的块内页同样处于计数态"
    );
    assert!(pmm.frame_inc(blk), "块内页应可登记共享持有者");
    assert_eq!(pmm.frame_ref_count(blk), 2);
    assert!(!pmm.frame_dec(blk), "仍有持有者时不得报告归零");
    assert!(pmm.frame_dec(blk), "最后持有者注销应报告归零");
    pmm.free_pages(blk, ORDER9_PAGES);
}

/// 连续多帧块**逐页**计数 (§3.2 甲口径): 块内每一页 (不只块头) 各自持有计数 1.
///
/// 判别力: 只在块头页计数的形态下, 非头页的 `frame_inc` 被 fail-closed 拒绝,
/// 而用户栈正是 `alloc_pages` 发放的多页块 ⇒ fork 的栈页共享登记丢失 (本轮真缺陷).
#[test]
fn pmm_frame_block_counts_every_page() {
    let pmm = setup_pmm(0);
    let blk = pmm.alloc_pages(4).expect("order-2 分配应成功");
    for i in 0..4usize {
        let page = PhysAddr(blk.0 + (i as u64 * PAGE_SIZE));
        assert_eq!(
            pmm.frame_ref_count(page),
            1,
            "块内第 {i} 页应由分配者持有计数 1"
        );
        assert!(pmm.frame_inc(page), "块内第 {i} 页应可登记共享持有者");
        assert_eq!(pmm.frame_ref_count(page), 2);
    }
    // 逐页注销共享方 (仍剩分配者), 再整块归还
    for i in 0..4usize {
        let page = PhysAddr(blk.0 + (i as u64 * PAGE_SIZE));
        assert!(!pmm.frame_dec(page), "仍有分配者持有时不得报告归零");
        assert_eq!(pmm.frame_ref_count(page), 1);
    }
    pmm.free_pages(blk, 4);
    for i in 0..4usize {
        assert_eq!(
            pmm.frame_ref_count(PhysAddr(blk.0 + (i as u64 * PAGE_SIZE))),
            0,
            "整块归还后块内页计数应归零"
        );
    }
}

/// 块归还的 fail-closed 判据 (§3.2 甲口径): **块内任一页计数 > 1 ⇒ 整块不归还**.
///
/// 判别力: 改造前 `free_pages(order > 0)` 无条件 `do_free` ⇒ 仍有共享持有者的块
/// 直接回 buddy 池, 下一手分配者会把别人在用的页当空闲页发放 (跨进程覆写).
#[test]
fn pmm_frame_block_release_fail_closed_when_shared() {
    let pmm = setup_pmm(0);
    let free_before = pmm.get_free_pages();
    let blk = pmm.alloc_pages(4).expect("order-2 分配应成功");
    assert_eq!(pmm.get_free_pages(), free_before - 4, "分配应取走 4 页");
    // 块内**中间一页**被共享 (计数 1 -> 2): 真实形态 = fork 共享用户栈的一页
    let shared_page = PhysAddr(blk.0 + 2 * PAGE_SIZE);
    assert!(pmm.frame_inc(shared_page), "共享登记应成功");

    // 持有者之一归还整块: 该页仍有两个持有者 ⇒ 判据必须拒绝归还
    pmm.free_pages(blk, 4);
    assert_eq!(
        pmm.get_free_pages(),
        free_before - 4,
        "块内仍有共享持有者时整块不得归还"
    );
    assert_eq!(
        pmm.frame_ref_count(shared_page),
        1,
        "拒绝归还的这次释放应已丢弃一个持有者"
    );

    // 最后一个持有者注销后再归还: 页数守恒, 块回池
    assert!(pmm.frame_dec(shared_page), "最后持有者注销报告归零");
    pmm.free_pages(blk, 4);
    assert_eq!(
        pmm.get_free_pages(),
        free_before,
        "块内每页持有者均归零后应整块归还"
    );
}

/// 计数 0 的多页块维持既有"整块直接归还"语义 (§3.2 甲口径的豁免面).
///
/// 判别力: 把 fail-closed 判据写成"计数 0 也算持有者"即误伤启动预留帧与早期分配块
/// 的合法归还 (该收紧曾被明确否掉, 见 docs/plan/net-e2e-tcp-echo-flakiness.md 台账).
#[test]
fn pmm_frame_block_release_with_zero_counts_still_frees() {
    let pmm = setup_pmm(0);
    let free_before = pmm.get_free_pages();
    let blk = pmm.alloc_pages(4).expect("order-2 分配应成功");
    // 逐页注销到计数 0 (块内页全为未计数态), 再归还
    for i in 0..4usize {
        let page = PhysAddr(blk.0 + (i as u64 * PAGE_SIZE));
        assert!(pmm.frame_dec(page), "唯一持有者注销应报告归零");
    }
    assert_eq!(pmm.frame_ref_count(blk), 0);
    pmm.free_pages(blk, 4);
    assert_eq!(
        pmm.get_free_pages(),
        free_before,
        "块内页计数均为 0 时应照常整块归还"
    );
}

// ---- 连续范围查找/预留/回滚 (B03-LEGACY-002) ----
// swap.rs::init 走 find_contig_range + reserve_range, deinit 走 unreserve_range 回滚.
// 三者在 host 侧独立验证 (不依赖 get_pmm 全局实例与恒等映射).

#[test]
fn pmm_find_contig_range_scan_and_reject() {
    let pmm = setup_pmm(0);
    // 单页请求: 命中内核保留区之上的空闲页, 基址页对齐
    let base = pmm
        .find_contig_range(usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄"))
        .expect("应存在空闲页");
    assert!(base.0 >= KERNEL_END, "不得返回内核保留区内的地址");
    assert_eq!(base.0 % PAGE_SIZE, 0, "返回基址必须页对齐");
    // 大块连续请求 (2MB): 空闲区远大于此, 应成功
    assert!(
        pmm.find_contig_range(2 * 1024 * 1024).is_some(),
        "连续空闲区应支持 2MB 请求"
    );
    // size==0 / 非页对齐: 契约直接拒绝
    assert!(pmm.find_contig_range(0).is_none(), "size==0 不得返回范围");
    assert!(
        pmm.find_contig_range(usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄") + 1)
            .is_none(),
        "非页对齐 size 不得返回范围"
    );
    // 超出总空闲 (请求整个物理内存): 内核区 + 元数据区已占用, 必无解
    assert!(
        pmm.find_contig_range(usize::try_from(MEM_SIZE).expect("测试值必须能无损收窄"))
            .is_none(),
        "请求超过总空闲内存应返回 None"
    );
}

#[test]
fn pmm_find_contig_range_top_prefers_high_address() {
    let pmm = setup_pmm(0);
    let size = 2 * 1024 * 1024;
    let low = pmm.find_contig_range(size).expect("低地址应有 2MB 连续区");
    let high = pmm
        .find_contig_range_top(size)
        .expect("高地址应有 2MB 连续区");
    assert!(
        high.0 > low.0,
        "top-down 应优先返回高地址: high=0x{:X} low=0x{:X}",
        high.0,
        low.0
    );
    assert!(
        high.0 + u64::try_from(size).expect("测试值必须能无损收窄") <= MEM_SIZE,
        "top-down 结果不得越过物理内存上界"
    );
}

#[test]
fn pmm_reserve_range_rejects_overlap_and_misuse() {
    let pmm = setup_pmm(0);
    let size = 2 * 1024 * 1024;
    // 合法预留: 取一段空闲连续区并声明独占
    let base = pmm.find_contig_range(size).expect("应存在 2MB 连续区");
    assert!(pmm.reserve_range(base, size).is_ok(), "空闲范围应可预留");
    // 重叠拒绝: 同范围重复预留
    assert!(
        pmm.reserve_range(base, size).is_err(),
        "重复预留同一范围应被拒绝"
    );
    // 重叠拒绝: 预留已分配页
    let a = pmm.alloc_page().expect("应可分配一页");
    assert!(
        pmm.reserve_range(a, usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄"))
            .is_err(),
        "预留已分配页应被拒绝"
    );
    // 重叠拒绝: 预留内核保留区
    assert!(
        pmm.reserve_range(
            PhysAddr(0),
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄")
        )
        .is_err(),
        "预留内核保留区应被拒绝"
    );
    // 契约校验: size==0 / base 未页对齐 / size 非页对齐 / 越界
    assert!(pmm.reserve_range(base, 0).is_err(), "size==0 应被拒绝");
    assert!(
        pmm.reserve_range(
            PhysAddr(base.0 + 1),
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄")
        )
        .is_err(),
        "base 未页对齐应被拒绝"
    );
    assert!(
        pmm.reserve_range(
            base,
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄") + 1
        )
        .is_err(),
        "size 非页对齐应被拒绝"
    );
    assert!(
        pmm.reserve_range(
            PhysAddr(MEM_SIZE),
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄")
        )
        .is_err(),
        "越界范围应被拒绝"
    );
    // 收尾: 释放分配页并回滚预留
    pmm.free_page(a);
    assert!(pmm.unreserve_range(base, size).is_ok(), "回滚预留应成功");
}

#[test]
fn pmm_unreserve_range_rolls_back() {
    let pmm = setup_pmm(0);
    let size = 2 * 1024 * 1024;
    let base = pmm.find_contig_range(size).expect("应存在 2MB 连续区");
    // 预留 → 回滚: 该范围应重新回到空闲池 (deinit 依赖的语义)
    assert!(pmm.reserve_range(base, size).is_ok(), "预留应成功");
    assert!(pmm.unreserve_range(base, size).is_ok(), "回滚预留应成功");
    // 回滚后再查: 同一基址应重新被 find_contig_range 命中
    assert_eq!(
        pmm.find_contig_range(size),
        Some(base),
        "回滚后范围应重新回到空闲池 (基址一致)"
    );
    // 重复回滚拒绝: 范围已非 reserved
    assert!(
        pmm.unreserve_range(base, size).is_err(),
        "对非预留范围回滚应被拒绝"
    );
    // 对从未预留的空闲范围回滚: 同样拒绝
    let free_base = pmm
        .find_contig_range(usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄"))
        .expect("应存在空闲页");
    assert!(
        pmm.unreserve_range(
            free_base,
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄")
        )
        .is_err(),
        "对空闲页回滚应被拒绝"
    );
    // 契约校验: 越界
    assert!(
        pmm.unreserve_range(
            PhysAddr(MEM_SIZE),
            usize::try_from(PAGE_SIZE).expect("测试值必须能无损收窄")
        )
        .is_err(),
        "越界回滚应被拒绝"
    );
}
