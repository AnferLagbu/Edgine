//! D-2 前置②: 编译产物级别名审计（artifact-level alias audit，go/no-go 正式判据）
//!
//! 背景（详见 `docs/plan/decision-d-kview-retirement.md` 批次 2）：
//! 源码静态审计无法覆盖编译产物里的别名形态——D-1 批次 1 回归（RIP 相对寻址
//! 经低半区 LMA 别名取指）与高半区化施工期的 IDT 门目标三连故障（`stub_addrs`
//! 对已是高半区 VMA 的函数指针再叠 `KERNEL_BASE`，bit47 折叠出非规范门目标）
//! 都属此类。本测试在**链接产物**层面锁三条硬不变量：
//!
//! 1. **高半区布局**：引导残留区之外的一切 alloc 段（含 NOBITS）VMA 不得落回
//!    低半区；引导残留段必须整体位于低半区窗口内（`x86_64` 上界 `2MiB`，D-2
//!    前置③ 恒等窗真退役后该窗口纯为布局常量，与 `USER_CODE_BASE` 红线互锁）。
//! 2. **无烘焙 LMA 指针**：非可执行 alloc 段中不得出现 8 字节对齐、值等于任一
//!    符号 LMA 的字（静态指针必须已经是运行时 VMA）；multiboot 头段按规范
//!    必须携带物理装载地址，单独豁免。
//! 3. **IDT stub 地址源码形状锁**：`stub_addr!` / `stub_addrs` 不得再次出现
//!    `KERNEL_BASE` 叠加（三连故障 bug 的直接回归锁）。
//!
//! 判定口径：fail-closed——产物缺失、解析失败、命中违规一律 panic。

use std::collections::HashSet;
use std::fs;
use std::path::Path;

const KERNEL_X86: &str = "../other/build/x86_64/kernel.bin";
const KERNEL_A64: &str = "../other/build/aarch64/kernel.bin";
const IDT_MOD_RS: &str = "../src/kernel/privileged/idt/mod.rs";

/// x86_64 高半区别名基数（`x86_64.ld` `_kernel_base` / `mm::KERNEL_BASE`）。
const KB_X86: u64 = 0xFFFF_8000_0000_0000;
/// aarch64 高半区别名基数（`aarch64.ld` `_kernel_base`）。
const KB_A64: u64 = 0xFFFF_0000_0000_0000;

/// x86_64 引导残留段白名单与其低半区窗口 `[lo, hi)`。
/// 窗口上界 `2MiB` 为布局常量（D-2 前置③ 起 kview 恒等窗已真退役，本窗口不再
/// 与任何运行时恒等映射联动，只锁链接布局：上界距 `USER_CODE_BASE` 0x400000
/// 红线保留一倍余量）。
const BOOT_SECTIONS_X86: &[&str] = &[".multiboot1", ".multiboot2", ".boot.text", ".bootbss"];
const BOOT_WINDOW_X86: (u64, u64) = (0x10_0000, 0x20_0000);

/// aarch64 引导残留段白名单与其低半区窗口 `[lo, hi)`（镜像装载 16MiB 窗内）。
const BOOT_SECTIONS_A64: &[&str] = &[".image_header", ".text.boot", ".bootbss"];
const BOOT_WINDOW_A64: (u64, u64) = (0x4008_0000, 0x4010_0000);

/// 按镜像格式规范**必须**携带物理装载地址的头部段（扫描豁免）：
/// multiboot 头（GRUB 按物理地址装载）与 aarch64 Image 头（`text_offset` 等字段）。
const PHYS_HEADER_SECTIONS: &[&str] = &[".multiboot1", ".multiboot2", ".image_header"];

/// SHT_* / SHF_* 常量（ELF64 规范值）。
const SHT_PROGBITS: u32 = 1;
/// 绝对符号节索引（常量/尺寸等非装载地址, 不构成合法 LMA 指针目标）.
const SHN_ABS: u16 = 0xfff1;
const SHT_SYMTAB: u32 = 2;
const SHT_NOBITS: u32 = 8;
const SHF_ALLOC: u64 = 0x2;
const SHF_EXECINSTR: u64 = 0x4;

struct Section {
    name: String,
    typ: u32,
    flags: u64,
    addr: u64,
    off: u64,
    size: u64,
}

struct Elf {
    raw: Vec<u8>,
    sections: Vec<Section>,
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    let mut t = [0u8; 8];
    t.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(t)
}

/// 解析 ELF64 节头表（含节名串表），供布局与指针扫描使用。
fn load_elf(path: &str) -> Elf {
    let raw = fs::read(path).unwrap_or_else(|e| panic!("read {path} failed: {e}"));
    assert!(raw.len() >= 64, "{path}: truncated ELF header");
    assert_eq!(&raw[0..4], b"\x7fELF", "{path}: not ELF");
    assert_eq!(raw[4], 2, "{path}: not ELF64");
    let shoff = usize::try_from(rd_u64(&raw, 0x28)).expect("shoff fits usize");
    let shentsize = rd_u16(&raw, 0x3A) as usize;
    let shnum = rd_u16(&raw, 0x3C) as usize;
    let shstrndx = rd_u16(&raw, 0x3E) as usize;
    assert!(shentsize >= 64 && shnum > 0, "{path}: bad section table");

    let shstr_off = usize::try_from(rd_u64(&raw, shoff + shstrndx * shentsize + 24))
        .expect("shstr off fits usize");
    let shstr_size = usize::try_from(rd_u64(&raw, shoff + shstrndx * shentsize + 32))
        .expect("shstr size fits usize");
    let strtab = &raw[shstr_off..shstr_off + shstr_size];

    let mut sections = Vec::with_capacity(shnum);
    for i in 0..shnum {
        let o = shoff + i * shentsize;
        let name_off = rd_u32(&raw, o) as usize;
        let end = strtab[name_off..]
            .iter()
            .position(|&c| c == 0)
            .unwrap_or_else(|| panic!("{path}: section {i} name not terminated"));
        sections.push(Section {
            name: String::from_utf8_lossy(&strtab[name_off..name_off + end]).into_owned(),
            typ: rd_u32(&raw, o + 4),
            flags: rd_u64(&raw, o + 8),
            addr: rd_u64(&raw, o + 16),
            off: rd_u64(&raw, o + 24),
            size: rd_u64(&raw, o + 32),
        });
    }
    Elf { raw, sections }
}

/// 收集全部已定义符号的 LMA 集合（高半区符号换算 `value - kb`，低半区物理
/// 符号即自身）。烘焙指针若指向符号而未换算 VMA，必命中此集合。
fn symbol_lmas(elf: &Elf, kb: u64) -> HashSet<u64> {
    let mut out = HashSet::new();
    for s in &elf.sections {
        if s.typ != SHT_SYMTAB {
            continue;
        }
        // 符号表项 24 字节/个: name(u32) info(u8) other(u8) shndx(u16) value(u64) size(u64)
        let n = (s.size / 24) as usize;
        for k in 0..n {
            let o = usize::try_from(s.off).expect("section offset fits usize") + k * 24;
            let shndx = rd_u16(&elf.raw, o + 6);
            // 未定义与绝对符号（如 `_image_size`）不是装载地址, 跳过;
            // 否则与位图元数据里的普通常量碰巧同值时会误报烘焙 LMA 指针.
            if shndx == 0 || shndx == SHN_ABS {
                continue;
            }
            let val = rd_u64(&elf.raw, o + 8);
            let lma = if val >= kb { val.wrapping_sub(kb) } else { val };
            if lma >= BOOT_WINDOW_X86.0 {
                out.insert(lma);
            }
        }
    }
    out
}

/// 不变量 1：引导残留区之外的一切 alloc 段 VMA 必须在高半区；引导残留段
/// 必须整体落在低半区窗口内。
fn assert_high_half_layout(elf: &Elf, kb: u64, boot_names: &[&str], window: (u64, u64)) {
    for s in &elf.sections {
        let is_alloc_progbits =
            (s.typ == SHT_PROGBITS || s.typ == SHT_NOBITS) && s.flags & SHF_ALLOC != 0;
        if !is_alloc_progbits || s.size == 0 {
            continue;
        }
        if boot_names.contains(&s.name.as_str()) {
            assert!(
                s.addr >= window.0 && s.addr + s.size <= window.1,
                "引导残留段 {} 越出低半区窗口 [{:#x}, {:#x}): {:#x}+{:#x}",
                s.name,
                window.0,
                window.1,
                s.addr,
                s.size
            );
        } else {
            assert!(
                s.addr >= kb,
                "非引导段 {} VMA 回落低半区 {:#x}（高半区化破坏）",
                s.name,
                s.addr
            );
        }
    }
}

/// 不变量 2：非可执行 alloc PROGBITS 段中不得有 8 字节对齐的"符号 LMA 字"。
/// multiboot 头按规范携带物理装载地址，豁免。
fn assert_no_baked_lma_pointers(elf: &Elf, kb: u64) -> HashSet<(String, u64, u64)> {
    let lmas = symbol_lmas(elf, kb);
    let mut hits = HashSet::new();
    for s in &elf.sections {
        let scannable = s.typ == SHT_PROGBITS
            && s.flags & SHF_ALLOC != 0
            && s.flags & SHF_EXECINSTR == 0
            && s.size > 0
            && !PHYS_HEADER_SECTIONS.contains(&s.name.as_str());
        if !scannable {
            continue;
        }
        let off = usize::try_from(s.off).expect("section offset fits usize");
        let end = usize::try_from(s.off + s.size).expect("section end fits usize");
        let blob = &elf.raw[off..end];
        for j in (0..blob.len().saturating_sub(7)).step_by(8) {
            let v = rd_u64(blob, j);
            if v.is_multiple_of(8) && lmas.contains(&v) {
                hits.insert((s.name.clone(), s.addr + j as u64, v));
            }
        }
    }
    hits
}

fn run_artifact_audit(path: &str, kb: u64, boot_names: &[&str], window: (u64, u64)) {
    assert!(
        Path::new(path).exists(),
        "{path} 不存在——先跑对应架构的内核构建（本审计 fail-closed）"
    );
    let elf = load_elf(path);
    assert_high_half_layout(&elf, kb, boot_names, window);
    let hits = assert_no_baked_lma_pointers(&elf, kb);
    assert!(
        hits.is_empty(),
        "{path} 存在烘焙 LMA 指针（未换算 VMA 的静态指针）: {hits:?}"
    );
}

/// 按大括号配平截取以 `marker` 起始的定义块（macro/fn 级别）。
fn extract_block<'a>(src: &'a str, marker: &str) -> &'a str {
    let start = src
        .find(marker)
        .unwrap_or_else(|| panic!("未找到定义块: {marker}"));
    let mut depth = 0usize;
    let mut seen = false;
    for (i, c) in src[start..].char_indices() {
        match c {
            '{' => {
                depth += 1;
                seen = true;
            }
            '}' => {
                depth -= 1;
                if seen && depth == 0 {
                    return &src[start..=(start + i)];
                }
            }
            _ => {}
        }
    }
    panic!("定义块大括号不配平: {marker}");
}

#[test]
fn x86_64_artifact_alias_audit() {
    run_artifact_audit(KERNEL_X86, KB_X86, BOOT_SECTIONS_X86, BOOT_WINDOW_X86);
}

#[test]
fn aarch64_artifact_alias_audit() {
    run_artifact_audit(KERNEL_A64, KB_A64, BOOT_SECTIONS_A64, BOOT_WINDOW_A64);
}

/// 不变量 3（源码形状锁）：`stub_addr!` / `stub_addrs` 不得再叠加 `KERNEL_BASE`。
/// 高半区化后 stub 符号即高半区 VMA，叠加即折叠 bit47（三连故障实证）。
#[test]
fn idt_stub_addr_helpers_have_no_double_alias() {
    let src =
        fs::read_to_string(IDT_MOD_RS).unwrap_or_else(|e| panic!("read {IDT_MOD_RS} failed: {e}"));
    for marker in ["macro_rules! stub_addr", "fn stub_addrs"] {
        let block = extract_block(&src, marker);
        assert!(
            !block.contains("KERNEL_BASE"),
            "{marker} 内出现 KERNEL_BASE 叠加（IDT 门目标别名折叠回归）:\n{block}"
        );
    }
}
