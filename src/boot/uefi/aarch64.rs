//! aarch64 UEFI stub: 把 UKI section 转成 Edgine 的 DTB 入口契约.
//!
//! 内核链接在固定物理基址 0x40080000, 入口读 ELF `e_entry`, 并按 arm64
//! boot 约定从 `x0` 接收 DTB 物理地址. 本 stub 复制内核 PT_LOAD 段到固定
//! 地址, 复制 initrd, 复制构建期生成的 DTB 模板并按 `.dtbmeta` 给出的偏移
//! 回填 initrd 物理区间; 退出 Boot Services 后清 cache (UEFI 仍开着 MMU/
//! cache), 清 `SCTLR_EL1` 的 M/C/I 位再跳转.

use core::ffi::c_void;

use crate::common::{
    self, BootServices, MemDesc, SystemTable, alloc_pages, cmdline_from_section, elf_copy_loads,
    elf_header, elf_load_extent, fail, find_section, loaded_image, print, print_hex,
    read_u32_le, section_slice,
};

/// 内核链接物理基址 (src/kernel/privileged/link/aarch64.ld).
const KERNEL_MIN: u64 = 0x4008_0000;
/// 内核可接受的 DRAM 窗口 (docs/explain/guide-hardware-boot.md).
const RAM_BASE: u64 = 0x4000_0000;
const RAM_END: u64 = 0x8000_0000;

/// 按 64 字节 cache 行清理 range 到 PoC.
///
/// # Safety
/// `start..end` 必须是当前 UEFI 页表已映射且可读的有效地址范围.
unsafe fn clean_range(start: u64, end: u64) {
    if start >= end {
        return;
    }
    // SAFETY: 调用方保证地址范围有效; `dc civac` 按 cache 行写到 PoC,
    // 不会改变内存内容; asm 末尾计数器的写回值丢弃.
    unsafe {
        core::arch::asm!(
            "1: dc civac, {p}",
            "add {p}, {p}, #64",
            "cmp {p}, {e}",
            "b.lo 1b",
            p = inout(reg) start => _,
            e = in(reg) end,
            options(nostack)
        );
    }
}

/// 清理已写入的 kernel / initrd / DTB 及 stub 自身映像的 cache.
///
/// # Safety
/// 各区间必须是由 UEFI AllocatePages 分配的、当前映射有效的内存.
unsafe fn clean_written(
    image_start: u64,
    image_end: u64,
    kmin: u64,
    kmax: u64,
    initrd: Option<(u64, u64)>,
    dtb: Option<(u64, u64)>,
) {
    // SAFETY: 调用方保证所有 range 有效.
    unsafe { core::arch::asm!("dsb sy", options(nostack)) };
    // SAFETY: 同上.
    unsafe { clean_range(image_start, image_end) };
    // SAFETY: 同上.
    unsafe { clean_range(kmin, kmax) };
    if let Some((s, e)) = initrd {
        // SAFETY: 同上.
        unsafe { clean_range(s, e) };
    }
    if let Some((s, e)) = dtb {
        // SAFETY: 同上.
        unsafe { clean_range(s, e) };
    }
    // SAFETY: 数据 cache 清理完成后做指令同步屏障.
    unsafe { core::arch::asm!("dsb sy", "isb", options(nostack)) };
}

/// 在指定窗口内分配页; 越界返回 None.
fn alloc_in_ram(
    bs: &BootServices,
    pages: usize,
    size: u64,
    what: &str,
    st: &SystemTable,
) -> Option<u64> {
    let mut addr = 0u64;
    if alloc_pages(bs, 0, pages, &mut addr) != 0 || addr == 0 {
        let _ = fail(st, what);
        return None;
    }
    let Some(end) = addr.checked_add(size) else {
        let _ = fail(st, "allocation address overflow");
        return None;
    };
    if addr < RAM_BASE || end > RAM_END {
        let _ = fail(st, "allocation outside DRAM window");
        return None;
    }
    Some(addr)
}

pub fn run(handle: *mut c_void, st: &SystemTable) -> usize {
    let bs = {
        // SAFETY: `st.bs` 由 UEFI 系统表给出, 指向 EFI_BOOT_SERVICES; 在
        // ExitBootServices 前有效.
        unsafe { &*(st.bs as *const BootServices) }
    };
    print(st, "[UEFI] Edgine UKI stub aarch64\r\n");
    // SAFETY: `bs.set_watchdog` 是固件引导服务, (0,0,NULL) 关闭看门狗.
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
    // SAFETY: 已加载映像由固件映射, `base..base+size` 在本函数内有效.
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
    let _cmdline = cmdline_from_section(image);
    // SAFETY: `image` 是已加载映像的完整内存范围; section_slice 会校验越界.
    let Some(dtb_src) = (unsafe { section_slice(image, b".dtb") }) else {
        return fail(st, "missing .dtb section");
    };
    // SAFETY: 同上.
    let Some(dtb_meta) = (unsafe { section_slice(image, b".dtbmeta") }) else {
        return fail(st, "missing .dtbmeta section");
    };
    if dtb_src.len() < 40 || dtb_src[0..4] != [0xd0, 0x0d, 0xfe, 0xed] {
        return fail(st, "bad .dtb magic");
    }
    // FDT 头字段为大端: totalsize 位于字节 4..8, 不能按小端读.
    let Some(dtb_total) = dtb_src
        .get(4..8)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
    else {
        return fail(st, "bad .dtb header");
    };
    if dtb_total < 40 || dtb_total > dtb_src.len() {
        return fail(st, "invalid .dtb totalsize");
    }
    let Some((initrd_va, initrd_len)) = find_section(image, b".initrd") else {
        let _ = fail(st, "missing .initrd section");
        return fail(st, "aarch64 UKI requires initrd");
    };
    let initrd_off = match initrd_va.checked_sub(image.as_ptr() as usize) {
        Some(v) => v,
        None => return fail(st, "bad .initrd address"),
    };
    if initrd_off
        .checked_add(initrd_len)
        .map_or(true, |end| end > image.len())
    {
        return fail(st, "invalid .initrd range");
    }

    let Some((entry, phoff, phnum, phentsize)) = elf_header(linux, 183) else {
        return fail(st, "bad .linux ELF header");
    };
    let Some((kmin, kmax)) = elf_load_extent(linux, phoff, phnum, phentsize) else {
        return fail(st, "bad .linux program headers");
    };
    if kmin != KERNEL_MIN {
        return fail(st, "kernel physical base mismatch (expect 0x40080000)");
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
    // SAFETY: 固定地址页已分配, 清零后复制 PT_LOAD; 其余 BSS 保持零.
    unsafe { core::ptr::write_bytes(kmin as usize as *mut u8, 0, kpages * 4096) };
    if !elf_copy_loads(linux, phoff, phnum, phentsize) {
        return fail(st, "copy kernel loads failed");
    }

    // initrd.
    let initrd_pages = (initrd_len + 4095) / 4096;
    let Some(initrd_addr) = alloc_in_ram(bs, initrd_pages, initrd_len as u64, "allocate initrd failed", st) else {
        return 1;
    };
    // SAFETY: 目标页刚由固件分配且可写; 源在映像范围内.
    unsafe {
        core::ptr::copy_nonoverlapping(base.add(initrd_off), initrd_addr as usize as *mut u8, initrd_len);
    }
    let initrd_end = initrd_addr + initrd_len as u64;

    // DTB 副本 + 按构建期元数据回填 linux,initrd-start/end.
    let dtb_pages = (dtb_total + 4095) / 4096;
    let Some(dtb_addr) = alloc_in_ram(bs, dtb_pages, dtb_total as u64, "allocate dtb failed", st) else {
        return 1;
    };
    // SAFETY: 目标页已分配; 源为映像内 dtb 切片.
    unsafe {
        core::ptr::copy_nonoverlapping(dtb_src.as_ptr(), dtb_addr as usize as *mut u8, dtb_total);
    }
    if dtb_meta.len() < 8 {
        return fail(st, "short .dtbmeta");
    }
    let Some(start_off) = read_u32_le(dtb_meta, 0).map(|v| v as usize) else {
        return fail(st, "bad .dtbmeta start offset");
    };
    let Some(end_off) = read_u32_le(dtb_meta, 4).map(|v| v as usize) else {
        return fail(st, "bad .dtbmeta end offset");
    };
    // 属性值是 8 字节大端 u64; 偏移须落在 DTB 内且不越界.
    if start_off.checked_add(8).map_or(true, |v| v > dtb_total)
        || end_off.checked_add(8).map_or(true, |v| v > dtb_total)
    {
        return fail(st, "dtbmeta offset out of range");
    }
    // SAFETY: 上面已校验两个偏移 +8 落在已分配 DTB 副本内; 按大端写 u64.
    unsafe {
        let p = dtb_addr as usize as *mut u8;
        core::ptr::copy_nonoverlapping(initrd_addr.to_be_bytes().as_ptr(), p.add(start_off), 8);
        core::ptr::copy_nonoverlapping(initrd_end.to_be_bytes().as_ptr(), p.add(end_off), 8);
    }

    print_hex(st, "[UEFI] entry=", entry);
    print_hex(st, "[UEFI] initrd=", initrd_addr);
    print_hex(st, "[UEFI] dtb=", dtb_addr);

    // 内存图缓冲 (ExitBootServices 需要最新 MapKey).
    let mut key = 0usize;
    let mut desc_size = 0usize;
    let mut need = 0usize;
    let mut ver = 0u32;
    // SAFETY: `bs.get_map` 为固件引导服务; 空缓冲探测所需大小.
    let rc = unsafe {
        let f: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> usize =
            core::mem::transmute(bs.get_map);
        f(&mut need, core::ptr::null_mut(), &mut key, &mut desc_size, &mut ver)
    };
    if rc != common::EFI_BUFFER_TOO_SMALL && rc != 0 {
        return fail(st, "get memory map size failed");
    }
    if need == 0 || need > 1 << 20 || desc_size < core::mem::size_of::<MemDesc>() {
        return fail(st, "unreasonable memory map size");
    }
    let map_cap = need + desc_size * 2;
    let map_buf = crate::common::alloc_pool(bs, map_cap);
    if map_buf.is_null() {
        return fail(st, "allocate memory map buffer failed");
    }
    // SAFETY: `bs.exit_boot`/`bs.get_map` 为固件引导服务; `map_buf` 已分配
    // `map_cap` 字节.
    let (exit_boot, get_map) = unsafe {
        let exit_boot: extern "efiapi" fn(*mut c_void, usize) -> usize =
            core::mem::transmute(bs.exit_boot);
        let get_map: extern "efiapi" fn(*mut usize, *mut u8, *mut usize, *mut usize, *mut u32) -> usize =
            core::mem::transmute(bs.get_map);
        (exit_boot, get_map)
    };
    // SAFETY: 关中断避免固件事件改 MapKey; 此后不再依赖固件中断.
    unsafe { core::arch::asm!("msr daifset, #0xf") };
    loop {
        let mut size = map_cap;
        if get_map(&mut size, map_buf, &mut key, &mut desc_size, &mut ver) != 0 || size > map_cap {
            return fail(st, "get memory map failed");
        }
        let rc = exit_boot(handle, key);
        if rc == 0 {
            break;
        }
        if rc != common::EFI_INVALID_PARAMETER {
            return fail(st, "ExitBootServices failed");
        }
    }
    // 注意: ExitBootServices 之后固件串口服务已失效, 不再调用 print.
    // SAFETY: 所有区间均由 UEFI 分配且有效; 清理后内核才能看到最新写入.
    unsafe {
        clean_written(
            base as usize as u64,
            base as usize as u64 + size as u64,
            kmin,
            kmax,
            Some((initrd_addr, initrd_end)),
            Some((dtb_addr, dtb_addr + dtb_total as u64)),
        );
        core::arch::asm!("ic iallu", "dsb ish", "isb", options(nostack));
        core::arch::asm!(
            "mrs {tmp}, sctlr_el1",
            "bic {tmp}, {tmp}, #1",
            "bic {tmp}, {tmp}, #4",
            "bic {tmp}, {tmp}, #(1 << 12)",
            "msr sctlr_el1, {tmp}",
            "dsb sy",
            "isb",
            "br {entry}",
            tmp = out(reg) _,
            entry = in(reg) entry,
            in("x0") dtb_addr,
        );
        core::hint::unreachable_unchecked();
    }
}