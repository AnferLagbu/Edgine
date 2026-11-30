OUTPUT_FORMAT("elf64-x86-64")
OUTPUT_ARCH(i386:x86-64)
ENTRY(_start)

PHDRS
{
    boot PT_LOAD FLAGS(7);
    kernel PT_LOAD FLAGS(7);
}

SECTIONS
{
    . = 0x100000;
    
    _kernel_start = .;
    
    .stage1_entry : {
        *(.stage1_entry)
    } :boot
    
    .multiboot1 : {
        KEEP( *(.multiboot1) )
    } :boot
    
    .multiboot2 : {
        KEEP( *(.multiboot2) )
    } :boot
    
    /* 按文件名的输入段选取必须与 Makefile 的 ARCH_BUILD_DIR 逐字一致 (P-10 产物
       按架构分目录): 模式不命中时 ld 不报错也不警告, 对应 .text 会静默落进下方
       `*(.text)` 通配区 —— boot.o 的 `_start` 因此离开 `.boot.text`, isr.o 因此
       离开 `_kpti_trampoline_end` 之前的 KPTI 映射区段. 回归锁:
       host-tests/tests/kpti_x86_user_table_test.rs (文本契约) + QEMU 启动门禁. */
    . = ALIGN(4096);
    .boot.text : {
        KEEP(other/build/x86_64/boot.o(.text))
        __boot_text_end = .;
    } :boot
    
    . = ALIGN(4096);
    .bootbss (NOLOAD) : {
        KEEP( *(.bootbss) )
    } :boot
    
    . = ALIGN(4096);
    _boot_end = .;

    /* ── 高半区内核区 (D-2 前置: 内核映像高半区化, 与 link/aarch64.ld 同构) ──
     * VMA = _kernel_base + LMA, `_kernel_base = 0xFFFF800000000000` 与
     * mm/mod.rs `KERNEL_BASE` 同源. 内核代码/数据链接于高半区, 运行期符号恒为
     * 高半区地址 —— 低半区 LMA 别名上的取指/绝对寻址面结构归零 (该面的杀伤力
     * 已由 QEMU x86 回归实证, 见 docs/plan/decision-d-kview-retirement.md 裁定 E).
     * LMA 决定物理装载位置 (GRUB multiboot2 按 p_paddr 装载), 二者差值恒为
     * `_kernel_base`; `.boot` 区 (VMA == LMA == PA) 仍供 32-bit 早启用路径使用. */
    _kernel_base = 0xFFFF800000000000;
    _kernel_text_lma = .;
    _kernel_text_vma = _kernel_base + .;
    . = _kernel_text_vma;

    .text : AT(_kernel_text_lma) {
        _kernel_text_start = .;
        KEEP( *(.kpti_trampoline) )
        KEEP(other/build/x86_64/isr.o(.text .text.*))
        . = ALIGN(16);
        _kpti_trampoline_end = .;
        *(.text)
        *(.text.*)
        KEEP( *(.trampoline) )
        _kernel_text_end = .;
    } :kernel

    . = ALIGN(4096);
    .rodata : AT(ADDR(.rodata) - _kernel_base) {
        *(.rodata)
        *(.rodata.*)
    } :kernel

    . = ALIGN(4096);
    .data : AT(ADDR(.data) - _kernel_base) {
        *(.data)
        *(.data.*)
        
        . = ALIGN(8);
        _GLOBAL_OFFSET_TABLE_ = .;
        *(.got)
        *(.got.plt)
    } :kernel

    . = ALIGN(4096);
    __bss_start = .;
    .bss (NOLOAD) : AT(ADDR(.bss) - _kernel_base) {
        *(.bss)
        *(.bss.*)
        *(COMMON)
    } :kernel

    . = ALIGN(4096);
    .lbss (NOLOAD) : AT(ADDR(.lbss) - _kernel_base) {
        *(.lbss)
        *(.lbss.*)
        *(LARGE_COMMON)
    } :kernel

    __bss_end = .;

    .rela.dyn : AT(ADDR(.rela.dyn) - _kernel_base) {
        *(.rela.init)
        *(.rela.text .rela.text.*)
        *(.rela.rodata .rela.rodata.*)
        *(.rela.data .rela.data.*)
        *(.rela.got)
        *(.rela.bss .rela.bss.*)
        *(.rela.ifunc)
    } :kernel

    .dynsym : AT(ADDR(.dynsym) - _kernel_base) {
        *(.dynsym)
    } :kernel

    .dynstr : AT(ADDR(.dynstr) - _kernel_base) {
        *(.dynstr)
    } :kernel
    
    /DISCARD/ : {
        *(.comment)
        *(.eh_frame*)
    }
    
    . = ALIGN(4096);
    _kernel_end = .;
    /* P2.B + F-13 (DECISION-051): 为汇编端 extern 强制定义 GDT 选择子常量符号.
     * 同时定义 DPL=3 编码的 USER 选择子 (RPL=3), 汇编 `push` 直接引用,
     * 避免 `+3` 表达式被 Rust inline asm 解析器误报 (DECISION-051).
     * 单一来源: gdt.rs pub const SELECTOR_USER_DATA/CODE 值必须与此同步;
     * 未来若 GDT 重排, 需同时修改此处 + gdt.rs. */
    SELECTOR_USER_DATA      = ABSOLUTE(0x18);
    SELECTOR_USER_CODE      = ABSOLUTE(0x20);
    SELECTOR_USER_DATA_RPL3 = ABSOLUTE(0x18 | 3);
    SELECTOR_USER_CODE_RPL3 = ABSOLUTE(0x20 | 3);
    SELECTOR_KERNEL_CODE    = ABSOLUTE(0x08);
    SELECTOR_KERNEL_DATA    = ABSOLUTE(0x10);
    SELECTOR_TSS            = ABSOLUTE(0x28);
    /* P1.D + F-03: Distinguish VMA vs LMA semantics.
     * D-2 前置 (高半区化) 后 VMA-LMA 差值 = `_kernel_base` (0xFFFF800000000000),
     * 与 aarch64 的 `_kernel_base` 偏移同构. `_kernel_size` aliases `_kernel_size_lma`
     * so callers using loader semantics get the LMA value (matches what bootloader copies). */
    _kernel_size_vma = _kernel_end - _kernel_text_vma;
    _kernel_size_lma = (_kernel_end - _kernel_base) - _kernel_text_lma;
    _kernel_size = _kernel_size_lma;
    _kernel_end_phys = _kernel_text_lma + _kernel_size_lma;
    /* boot.asm 32-bit 期 BSS 清零的物理边界常量 (高半区符号取值不适配 32 位立即数). */
    __bss_start_phys = __bss_start - _kernel_base;
}
