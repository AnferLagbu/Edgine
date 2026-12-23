//! x86_64 UEFI stub: 把 UKI section 转成 Edgine 既有的 Multiboot2 入口契约.
//!
//! 入口仍为 32 位 `_start` (magic 在 EAX, MB2 信息块指针在 EBX): 本 stub 在
//! 退出 Boot Services 前按 UEFI 内存图构造标准 MB2 信息块, 再经低地址 32 位
//! 跳板 `cli`+降环跳转到内核 ELF 的 `e_entry`. 不修改内核入口, 不新增私有协议.

use core::arch::global_asm;
use core::ffi::c_void;

use crate::common::{
    self, BootServices, MemDesc, SystemTable, alloc_pages, alloc_pool, cmdline_from_section,
    elf_copy_loads, elf_header, elf_load_extent, fail, find_section, loaded_image, print,
    print_hex, read_rsdp,
};

// 32 位跳板: 清中断, 装载 GDT/降环到 compat32, 清 CR0/CR4 高位与 EFER LME,
// 然后按 EAX=Multiboot2 magic、EBX=info 进入内核入口. 入口立即数由 stub 从
// ELF `e_entry` 动态回填 (标签 `efi_drop_entry_imm`), 不硬编码 0x101000.
global_asm!(
    r#"
.section .text
.global efi_drop_start
.global efi_drop_end
.global efi_drop_entry_imm
efi_drop_start:
    mov dword ptr [0x80100], 0x36d76289
    mov dword ptr [0x80104], 0x00081000
    cli
    lgdt [0x80200]
    push 0x08
    lea rax, [rip + compat32]
    push rax
    .byte 0x48, 0xcb
compat32:
    .byte 0x66, 0xb8, 0x10, 0x00
    .byte 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0, 0x8e, 0xe0, 0x8e, 0xe8
    .byte 0x0f, 0x20, 0xc0
    .byte 0x25, 0xff, 0xff, 0xff, 0x7f
    .byte 0x0f, 0x22, 0xc0
    .byte 0x0f, 0x20, 0xe0
    .byte 0x25, 0xdf, 0xff, 0xff, 0xff
    .byte 0x0f, 0x22, 0xe0
    .byte 0xb9, 0x80, 0x00, 0x00, 0xc0
    .byte 0x0f, 0x32
    .byte 0x25, 0xff, 0xfe, 0xff, 0xff
    .byte 0x0f, 0x30
    .byte 0x66, 0xb8, 0x10, 0x00
    .byte 0x8e, 0xd8, 0x8e, 0xc0, 0x8e, 0xd0, 0x8e, 0xe0, 0x8e, 0xe8
    .byte 0xa1, 0x00, 0x01, 0x08, 0x00
    .byte 0x8b, 0x1d, 0x04, 0x01, 0x08, 0x00
    .byte 0xba
efi_drop_entry_imm:
    .long 0x00101000
    .byte 0xff, 0xe2
efi_drop_end:
"#
);

unsafe extern "C" {
    static efi_drop_start: u8;
    static efi_drop_end: u8;
    static efi_drop_entry_imm: u8;
}

/// 跳板低地址布局: 4 页 scratch (0x80000-0x84000 内), 见 global_asm.
const LOW_SCRATCH: u64 = 0x80000;
const LOW_SCRATCH_PAGES: usize = 4;
const DROP_ADDR: u64 = 0x80000;
const MB2_ADDR: usize = 0x81000;
const MB2_MAX: usize = 0x4000;
/// 内核链接物理基址 (src/kernel/privileged/link/x86_64.ld).
const KERNEL_MIN: u64 = 0x100000;
/// 4 GiB 以下限制: MB2 tag 3 的 mod_start/mod_end 为 u32, 且内核直射区覆盖 4 GiB.
const LOW_4G_LIMIT: u64 = 0x1_0000_0000;
/// 合并后的 MB2 内存图上限 = 内核 `UsableRegions`/`MAX_FIRMWARE_REGIONS` 预算内.
const MAX_MMAP_ENTRIES: usize = 256;

/// MB2 内存图条目 (24 字节, 布局按规范).
#[derive(Clone, Copy)]
struct MmapEntry {
    base: u64,
    len: u64,
    ty: u32,
}

fn align8(x: usize) -> usize {
    (x + 7) & !7
}

struct Writer {
    base: usize,
    pos: usize,
}

impl Writer {
    fn u32(&mut self, v: u32) {
        // SAFETY: 调用方保证 `base + pos` 落在已分配的 MB2 暂存页内 (write 前
        // 由 build_mb2 做容量检查); 此处只是按字节写入, 允许非对齐.
        unsafe { core::ptr::write_unaligned((self.base + self.pos) as *mut u32, v) };
        self.pos += 4;
    }

    fn u64(&mut self, v: u64) {
        // SAFETY: 同上, 写入 MB2 暂存区内的 8 字节槽.
        unsafe { core::ptr::write_unaligned((self.base + self.pos) as *mut u64, v) };
        self.pos += 8;
    }

    fn bytes(&mut self, b: &[u8]) {
        // SAFETY: 同上, `pos + b.len()` 已由调用方容量检查覆盖.
        unsafe {
            core::ptr::copy_nonoverlapping(b.as_ptr(), (self.base + self.pos) as *mut u8, b.len());
        }
        self.pos += b.len();
    }

    fn zero(&mut self, len: usize) {
        // SAFETY: 同上, 清零 MB2 暂存区内填充字节.
        unsafe {
            core::ptr::write_bytes((self.base + self.pos) as *mut u8, 0, len);
        }
        self.pos += len;
    }
}

/// 构造 MB2 信息块并返回总字节数; 超过 `MB2_MAX` 返回 None.
fn build_mb2(
    memmap: &[u8],
    desc_size: usize,
    cmdline: &[u8],
    initrd: Option<(u64, u64)>,
    rsdp: Option<&[u8]>,
) -> Option<usize> {
    if memmap.len() < core::mem::size_of::<MemDesc>() || desc_size < core::mem::size_of::<MemDesc>() {
        return None;
    }
    let mut entries = [MmapEntry {
        base: 0,
        len: 0,
        ty: 0,
    }; MAX_MMAP_ENTRIES];
    let mut valid = 0usize;
    let mut off = 0usize;
    while off + core::mem::size_of::<MemDesc>() <= memmap.len() {
        // SAFETY: 上面保证 off..off+40 在 memmap 内; read_unaligned 允许任意对齐.
        let d = unsafe { core::ptr::read_unaligned(memmap.as_ptr().add(off).cast::<MemDesc>()) };
        if d.pages != 0 {
            let ty = match d.ty {
                1 | 2 | 3 | 4 | 7 => 1u32,
                9 => 3,
                10 => 4,
                8 | 13 | 14 => 5,
                _ => 2,
            };
            let base = d.phys;
            let Some(len) = d.pages.checked_mul(4096) else {
                return None;
            };
            if base.checked_add(len).is_none() {
                return None;
            }
            if valid > 0 && entries[valid - 1].ty == ty && entries[valid - 1].base + entries[valid - 1].len == base {
                entries[valid - 1].len = entries[valid - 1].len.checked_add(len)?;
            } else {
                if valid >= MAX_MMAP_ENTRIES {
                    return None;
                }
                entries[valid] = MmapEntry { base, len, ty };
                valid += 1;
            }
        }
        off += desc_size;
    }
    if valid == 0 {
        return None;
    }

    // 先量尺寸, 再写入, 防止暂存页溢出.
    let cmd_tag_size = align8(8 + cmdline.len() + 1);
    let mod_tag_size = if initrd.is_some() {
        align8(16 + b"initramfs\0".len())
    } else {
        0
    };
    let mmap_tag_size = 16 + valid * 24;
    let acpi_tag_size = rsdp.map_or(0, |r| align8(8 + if r.len() >= 36 { 36 } else { 20 }));
    let total = align8(8 + cmd_tag_size + mod_tag_size + mmap_tag_size + acpi_tag_size + 8);
    if total > MB2_MAX {
        return None;
    }

    let mut w = Writer {
        base: MB2_ADDR,
        pos: 8,
    };
    // tag 1: cmdline
    {
        let tag_start = w.pos;
        w.u32(1);
        w.u32(cmd_tag_size as u32);
        w.bytes(cmdline);
        w.bytes(&[0]);
        let written = w.pos - tag_start;
        if cmd_tag_size > written {
            w.zero(cmd_tag_size - written);
        }
    }
    // tag 3: module (initramfs)
    if let Some((start, end)) = initrd {
        if start > u64::from(u32::MAX) || end > u64::from(u32::MAX) {
            return None;
        }
        let tag_start = w.pos;
        w.u32(3);
        w.u32(mod_tag_size as u32);
        w.u32(start as u32);
        w.u32(end as u32);
        w.bytes(b"initramfs\0");
        let written = w.pos - tag_start;
        if mod_tag_size > written {
            w.zero(mod_tag_size - written);
        }
    }
    // tag 6: memory map
    {
        let tag_start = w.pos;
        w.u32(6);
        w.u32(mmap_tag_size as u32);
        w.u32(24);
        w.u32(0);
        for e in &entries[..valid] {
            w.u64(e.base);
            w.u64(e.len);
            w.u32(e.ty);
            w.u32(0);
        }
        let written = w.pos - tag_start;
        if mmap_tag_size > written {
            w.zero(mmap_tag_size - written);
        }
    }
    // tag 14/15: ACPI RSDP 内联副本
    if let Some(r) = rsdp {
        let len = if r.len() >= 36 { 36 } else { 20 };
        let tag_start = w.pos;
        let tag_size = align8(8 + len);
        w.u32(if len >= 36 { 15 } else { 14 });
        w.u32(tag_size as u32);
        w.bytes(&r[..len]);
        let written = w.pos - tag_start;
        if tag_size > written {
            w.zero(tag_size - written);
        }
    }
    // tag 0: end
    w.u32(0);
    w.u32(8);
    if total > w.pos {
        w.zero(total - w.pos);
    }
    // 信息块 total_size 位于首 4 字节.
    // SAFETY: MB2_ADDR 由固定地址 AllocatePages 预留且可写.
    unsafe { core::ptr::write_unaligned(MB2_ADDR as *mut u32, total as u32) };
    Some(total)
}

/// 取 UEFI 内存图所需容量 (调用空缓冲触发 EFI_BUFFER_TOO_SMALL).
fn get_map_required(bs: &BootServices, key: &mut usize, desc_size: &mut usize) -> Option<usize> {
    let mut size = 0usize;
    let mut ver = 0u32;
    // SAFETY: 同上; Buffer=NULL/Size=0 是规范允许的探测调用.
    let rc = unsafe {
        let f: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> usize =
            core::mem::transmute(bs.get_map);
        f(&mut size, core::ptr::null_mut(), key, desc_size, &mut ver)
    };
    if rc != common::EFI_BUFFER_TOO_SMALL && rc != 0 {
        return None;
    }
    Some(size)
}

pub fn run(handle: *mut c_void, st: &SystemTable) -> usize {
    let bs = {
        // SAFETY: `st.bs` 由 UEFI 系统表给出, 指向 EFI_BOOT_SERVICES; 在
        // ExitBootServices 前有效.
        unsafe { &*(st.bs as *const BootServices) }
    };
    print(st, "[UEFI] Edgine UKI stub x86_64\r\n");

    // 关闭 UEFI 看门狗, 避免长启动被固件复位.
    // SAFETY: `bs.set_watchdog` 是固件引导服务, 参数 (0,0,NULL) 为关闭看门狗.
    unsafe {
        let f: extern "efiapi" fn(usize, u64, usize, *mut c_void) -> usize =
            core::mem::transmute(bs.set_watchdog);
        let _ = f(0, 0, 0, core::ptr::null_mut());
    }

    let Some((base, size)) = loaded_image(bs, handle) else {
        return fail(st, "no loaded image protocol");
    };
    if base.is_null() || size < 0x40 {
        return fail(st, "invalid image base/size");
    }
    // SAFETY: 已加载映像由固件映射为只读数据区, `base..base+size` 在本函数内有效.
    let image = unsafe { core::slice::from_raw_parts(base, size) };
    let Some((linux_va, linux_len)) = find_section(image, b".linux") else {
        return fail(st, "missing .linux section");
    };
    let linux_off = match linux_va.checked_sub(image.as_ptr() as usize) {
        Some(v) => v,
        None => return fail(st, "bad .linux address"),
    };
    let Some(linux) = image.get(linux_off..linux_off.saturating_add(linux_len)) else {
        return fail(st, "invalid .linux range");
    };
    let cmdline = cmdline_from_section(image);
    let initrd_section = find_section(image, b".initrd").map(|(va, len)| {
        let off = va.saturating_sub(image.as_ptr() as usize);
        (off, len)
    });
    if let Some((off, len)) = initrd_section {
        if off.checked_add(len).map_or(true, |end| end > image.len()) {
            return fail(st, "invalid .initrd range");
        }
    }

    let Some((entry, phoff, phnum, phentsize)) = elf_header(linux, 62) else {
        return fail(st, "bad .linux ELF header");
    };
    if entry > u64::from(u32::MAX) {
        return fail(st, "kernel entry above 4 GiB");
    }
    let Some((kmin, kmax)) = elf_load_extent(linux, phoff, phnum, phentsize) else {
        return fail(st, "bad .linux program headers");
    };
    if kmin != KERNEL_MIN {
        return fail(st, "kernel physical base mismatch (expect 0x100000)");
    }
    let Some(kpages_u64) = kmax.checked_sub(kmin).map(|v| (v + 4095) / 4096) else {
        return fail(st, "kernel extent overflow");
    };
    let Ok(kpages) = usize::try_from(kpages_u64) else {
        return fail(st, "kernel size overflow");
    };
    let mut kaddr = kmin;
    if alloc_pages(bs, 2, kpages, &mut kaddr) != 0 || kaddr != kmin {
        return fail(st, "allocate kernel pages failed");
    }
    // SAFETY: `kmin..kmax` 已由 AllocatePages 固定分配, 可写.
    unsafe { core::ptr::write_bytes(kmin as usize as *mut u8, 0, kpages * 4096) };
    if !elf_copy_loads(linux, phoff, phnum, phentsize) {
        return fail(st, "copy kernel loads failed");
    }

    // initrd 复制到 UEFI 选的任意页, 但须留在 4 GiB 以下 (MB2 模块字段 u32).
    let mut initrd_phys: Option<(u64, u64)> = None;
    if let Some((off, len)) = initrd_section {
        if len != 0 {
            let pages = (len + 4095) / 4096;
            let mut addr = 0u64;
            if alloc_pages(bs, 0, pages, &mut addr) != 0 || addr == 0 {
                return fail(st, "allocate initrd pages failed");
            }
            let Some(end) = addr.checked_add(len as u64) else {
                return fail(st, "initrd address overflow");
            };
            if end > LOW_4G_LIMIT {
                return fail(st, "initrd above 4 GiB");
            }
            // SAFETY: `addr..addr+pages*4096` 刚由固件分配, 可写; 源在映像内.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    base.add(off),
                    addr as usize as *mut u8,
                    len,
                );
            }
            initrd_phys = Some((addr, end));
        }
    }

    // 低地址跳板页必须按固定地址分配 (内核入口契约要求跳板与 GDT 在低 1 MiB).
    let mut low = LOW_SCRATCH;
    if alloc_pages(bs, 2, LOW_SCRATCH_PAGES, &mut low) != 0 || low != LOW_SCRATCH {
        return fail(st, "allocate low scratch failed");
    }
    // SAFETY: 低 scratch 4 页已固定分配, 清零后写入跳板代码与临时数据.
    unsafe { core::ptr::write_bytes(LOW_SCRATCH as usize as *mut u8, 0, LOW_SCRATCH_PAGES * 4096) };
    let drop_len = (&raw const efi_drop_end as usize) - (&raw const efi_drop_start as usize);
    if drop_len == 0 || drop_len > 0x100 {
        return fail(st, "invalid drop code length");
    }
    let entry_imm_off =
        (&raw const efi_drop_entry_imm as usize) - (&raw const efi_drop_start as usize);
    if entry_imm_off + 4 > drop_len {
        return fail(st, "invalid drop entry patch offset");
    }
    // SAFETY: 目标为已分配的低 scratch; 源为 .text 中的跳板字节; 长度已校验.
    unsafe {
        core::ptr::copy_nonoverlapping(
            &raw const efi_drop_start as *const u8,
            DROP_ADDR as usize as *mut u8,
            drop_len,
        );
        core::ptr::write_unaligned(
            (DROP_ADDR as usize + entry_imm_off) as *mut u32,
            entry as u32,
        );
    }
    // GDT (flat code/data) 与 GDTR, 位于 0x80300 / 0x80200.
    // SAFETY: 该区在低 scratch 已分配范围内; 写入布局由 global_asm 的 lgdt 固定引用.
    unsafe {
        let gdt = 0x80300usize as *mut u64;
        *gdt.add(1) = 0x00CF_9A00_0000_FFFF;
        *gdt.add(2) = 0x00CF_9200_0000_FFFF;
        *(0x80200usize as *mut u16) = 23;
        core::ptr::write_unaligned(0x80202usize as *mut u64, 0x80300);
    }

    let rsdp = read_rsdp(st);
    if let Some((base, _)) = initrd_phys {
        print_hex(st, "[UEFI] initrd=", base);
    }
    print_hex(st, "[UEFI] entry=", entry);

    // 内存图缓冲通过 AllocatePool 分配, 避免把 64KB+ 数组压在固件栈上.
    let mut key = 0usize;
    let mut desc_size = 0usize;
    let Some(need) = get_map_required(bs, &mut key, &mut desc_size) else {
        return fail(st, "get memory map size failed");
    };
    if need == 0 || need > 1 << 20 || desc_size < core::mem::size_of::<MemDesc>() {
        return fail(st, "unreasonable memory map size");
    }
    let map_cap = need + desc_size * 2;
    let map_buf = alloc_pool(bs, map_cap);
    if map_buf.is_null() {
        return fail(st, "allocate memory map buffer failed");
    }

    // SAFETY: `bs.exit_boot` 与 `bs.get_map` 为固件引导服务; `map_buf` 已分配
    // `map_cap` 字节, 调用后按返回的 `size` 构造只读切片.
    let (exit_boot, get_map) = unsafe {
        let exit_boot: extern "efiapi" fn(*mut c_void, usize) -> usize =
            core::mem::transmute(bs.exit_boot);
        let get_map: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> usize =
            core::mem::transmute(bs.get_map);
        (exit_boot, get_map)
    };
    // 清中断, 避免固件时钟事件在 GetMemoryMap 与 ExitBootServices 之间改 MapKey.
    // SAFETY: 关中断是 UEFI 退出阶段常规做法; 此后不再依赖固件中断.
    unsafe { core::arch::asm!("cli") };

    loop {
        let mut size = map_cap;
        let mut ver = 0u32;
        if get_map(&mut size, map_buf, &mut key, &mut desc_size, &mut ver) != 0
            || size > map_cap
        {
            return fail(st, "get memory map failed");
        }
        // SAFETY: `get_map` 已向 `map_buf` 写入 `size` 字节; 只在本轮使用.
        let map = unsafe { core::slice::from_raw_parts(map_buf, size) };
        let rsdp_slice = rsdp.as_ref().map(|(buf, len)| &buf[..*len]);
        if build_mb2(map, desc_size, cmdline, initrd_phys, rsdp_slice).is_none() {
            return fail(st, "build MB2 info failed");
        }
        let rc = exit_boot(handle, key);
        if rc == 0 {
            break;
        }
        if rc != common::EFI_INVALID_PARAMETER {
            return fail(st, "ExitBootServices failed");
        }
        // MapKey 变化: 重新取图, 重建 MB2 后再试.
    }
    // 注意: print 在 ExitBootServices 后不可用, 此前已完成全部控制台输出.
    // SAFETY: 跳板已复制到低地址并回填入口; 跳转后不会返回本栈/映像.
    unsafe {
        let jump: extern "C" fn() -> ! = core::mem::transmute(DROP_ADDR as usize);
        jump();
    }
}