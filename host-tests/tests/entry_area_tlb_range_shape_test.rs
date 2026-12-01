//! entry area 热插拔范围 TLB 失效 — 源码形状契约测试
//!
//! 背景：AP 入口区在 SIPI 前补映射进内核根与所有现存用户根；同一 VA 可能被
//! 不同 PCID 缓存，必须按 entry area VA 范围做跨核失效，不能只依赖本核
//! invlpg，也不能退化为“无失效”。
//!
//! host-tests 无法直接跑 `privileged` 的 SMP/IPI 路径，故沿用本仓同类契约测试
//! 的源码文本分析手法，锁定以下形状：
//!
//! 1. `alloc_ap_gdt` 在补映射后发布 entry area 范围 shootdown；
//! 2. 范围发布用 seqlock 包住 payload：预留代 → 奇序号 → `start/end/range_gen` → 偶序号 → 发 IPI；
//! 3. 接收端只在“恰好差一代 + 范围代匹配 + 范围非空”时按范围失效，否则全量；
//! 4. x86 `tlb_flush_range` 在 PCIDE 下走 INVPCID type 1（全部 PCID），
//!    不只刷当前 PCID。

use std::fs;
use std::path::Path;

fn workspace_root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn read(rel: &str) -> String {
    let path = workspace_root().join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("无法读取 {}: {}", path.display(), e))
}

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

const GDT_RS: &str = "src/kernel/privileged/arch/x86_64/gdt.rs";
const SMP_RS: &str = "src/kernel/privileged/smp/mod.rs";
const VMM_RS: &str = "src/kernel/privileged/mm/vmm_x86_64.rs";
const KPTI_RS: &str = "src/kernel/privileged/mm/kpti.rs";
const ARCH_X86_RS: &str = "src/kernel/privileged/arch/x86_64/mod.rs";

#[test]
fn alloc_ap_gdt_publishes_entry_area_range_shootdown_after_mapping() {
    let gdt = read(GDT_RS);
    let body = slice_between(&gdt, "pub fn alloc_ap_gdt", "\n}");
    let map_pos = body
        .find("map_entry_area_in_all_user_roots(cpu_index)")
        .expect("alloc_ap_gdt 必须先补映射现存用户根");
    let shoot_pos = body
        .find("tlb_gen_publish_range_and_shoot(start, end)")
        .expect("alloc_ap_gdt 补映射后必须发布 entry area 范围 shootdown");
    assert!(
        shoot_pos > map_pos,
        "范围 shootdown 必须在补映射之后，不能先发 IPI 再改页表"
    );
    assert!(
        body.contains("entry_area_va(cpu_index)") && body.contains("ENTRY_AREA_STRIDE"),
        "范围必须取 entry_area_va(cpu) 到 +ENTRY_AREA_STRIDE，覆盖该 CPU 全部入口页"
    );
    assert!(
        !body.contains("smp::is_enabled()"),
        "首个 AP 也必须执行本核范围追平，不能以 SMP 未启用为由跳过"
    );
}

#[test]
fn range_publish_writes_payload_before_raising_generation_and_ipi() {
    let smp = read(SMP_RS);
    let body = slice_between(
        &smp,
        "pub fn tlb_gen_publish_range_and_shoot",
        "\n}\n\n// ── 运行期跨核 TLB",
    );
    let gen_pos = body.find("let g = tlb_gen_publish()").expect("先预留代");
    let start_pos = body
        .find("TLB_RANGE_START.store(start")
        .expect("写范围起点");
    let end_pos = body.find("TLB_RANGE_END.store(end").expect("写范围终点");
    let range_gen_pos = body
        .find("TLB_RANGE_GEN.store(g, Ordering::Release)")
        .expect("以 Release 发布范围代");
    let ipi_pos = body
        .find("send_tlb_shootdown_to_online()")
        .expect("最后发 IPI");
    let seq_odd_pos = body
        .find("TLB_RANGE_SEQ.fetch_add(1, Ordering::Relaxed)")
        .expect("写 payload 前先置奇序号");
    let seq_even_pos = body
        .rfind("TLB_RANGE_SEQ.fetch_add(1, Ordering::Relaxed)")
        .expect("写 payload 后置偶序号");
    assert!(gen_pos < start_pos, "代必须先预留，接收端才可能看到一致代");
    assert!(
        seq_odd_pos < start_pos && range_gen_pos < seq_even_pos,
        "seqlock 必须包住整个 payload 写入: 奇序号 → start/end/range_gen → 偶序号"
    );
    assert!(start_pos < end_pos, "范围字段按 start → end 写入");
    assert!(
        end_pos < range_gen_pos,
        "start/end 必须先于 range_gen 发布，否则接收端可能读到半写载荷"
    );
    assert!(
        range_gen_pos < ipi_pos,
        "范围载荷必须先于 IPI 可见；反序会让接收端回退全量（正确但失去定向意义）"
    );
    assert!(
        body.contains("tlb_catch_up_local()"),
        "发送侧必须走接收端同一追平路径（含更早代则全量），不能只刷当前范围就自报已追平"
    );
}

#[test]
fn receiver_uses_range_only_for_exactly_next_generation() {
    let smp = read(SMP_RS);
    let helper = slice_between(&smp, "fn range_payload_matches", "\n}\n\n/// 收尾一次跨核");
    assert!(
        helper.contains("g == last.saturating_add(1)")
            && helper.contains("range_gen == g")
            && helper.contains("end > start"),
        "范围载荷必须同时要求：恰好差一代、范围代匹配、范围非空"
    );

    let receiver = slice_between(&smp, "pub fn tlb_catch_up_local", "\n}\n\n/// 向全部在线核");
    assert!(
        receiver.contains("range_payload_matches(g, last, range_gen, start, end)"),
        "接收端必须复用同一判定，不得内联出第二套条件"
    );
    assert!(
        receiver.contains("seq_before & 1 == 0")
            && receiver.contains("TLB_RANGE_SEQ.load(Ordering::Relaxed) == seq_before"),
        "接收端必须用 seqlock 复核快照，禁止读撕裂的 start/end + range_gen"
    );
    assert!(
        receiver.contains("tlb_flush_range(start, end)") && receiver.contains("tlb_flush_all()"),
        "匹配时按范围失效，任何跳代/载荷不匹配都必须回退全量"
    );
}

#[test]
fn x86_range_flush_covers_all_pcids_when_pcide_enabled() {
    let arch = read(ARCH_X86_RS);
    let body = slice_between(&arch, "fn tlb_flush_range(start: u64, end: u64)", "\n    }");
    assert!(
        body.contains("pcid_is_enabled()") && body.contains("has_invpcid()"),
        "PCIDE 判定必须同时看 CR4.PCIDE 与 INVPCID 支持"
    );
    assert!(
        body.contains("invpcid_flush_single_all_pcid(va)"),
        "PCIDE 开启时必须走 INVPCID type 1（全部 PCID），不能只 invlpg 当前 PCID"
    );
    assert!(
        body.contains("usize::try_from(va)") && body.contains("tlb_flush_page(vaddr)"),
        "PCIDE 未开启时回退 invlpg，覆盖无 INVPCID 的 CPU"
    );

    let kpti = read(KPTI_RS);
    assert!(
        kpti.contains("INVPCID_TYPE_SINGLE_ALL_PCID: u64 = 1"),
        "INVPCID type 1 常量必须为 1"
    );
    assert!(
        kpti.contains("pub unsafe fn invpcid_flush_single_all_pcid"),
        "必须暴露按地址全 PCID 失效的封装"
    );
}

#[test]
fn user_root_mapping_contract_points_to_caller_shootdown() {
    let vmm = read(VMM_RS);
    let body = slice_between(
        &vmm,
        "/// 把指定 CPU 的 entry area 入口页补映射进所有现存用户根",
        "\n    }\n\n    /// 销毁指定用户页表",
    );
    assert!(
        body.contains("不负责 TLB 失效") && body.contains("gdt::alloc_ap_gdt"),
        "补映射函数必须在文档中明确 TLB 失效由 alloc_ap_gdt 承担，避免后续调用方漏刷"
    );
    assert!(
        !body.contains("不需要远程 TLB 失效"),
        "不得再保留“新增 present 叶无需远程失效”的旧论证"
    );
}
