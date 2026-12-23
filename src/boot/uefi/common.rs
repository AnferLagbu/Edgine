//! Edgine UEFI 原生引导 stub 的公共 UEFI ABI 与 PE/ELF 解析.
//!
//! 本文件同时被 x86_64 与 aarch64 目标编译, 是两架构共享的 UEFI 最小 ABI 层:
//! 不依赖外部 crate, 只声明实际用到的固件表与引导服务函数指针. 字段顺序严格
//! 对齐 UEFI 规范, 仅用到的成员参与调用, 其余成员以下划线保留占位.

use core::ffi::c_void;

/// UEFI 表头 (EFI_TABLE_HEADER).
#[repr(C)]
pub struct TableHeader {
    pub _sig: u64,
    pub _rev: u32,
    pub _hdr_size: u32,
    pub _crc: u32,
    pub _reserved: u32,
}

/// UEFI 文本输出协议 (EFI_SIMPLE_TEXT_OUTPUT_PROTOCOL) 的最小前缀.
#[repr(C)]
pub struct SimpleTextOutput {
    pub _reset: usize,
    pub output_string: usize,
}

/// UEFI 配置表项 (EFI_CONFIGURATION_TABLE).
#[repr(C)]
pub struct ConfigEntry {
    pub guid: Guid,
    pub table: *mut c_void,
}

/// UEFI GUID, 字段按规范拆成 a/b/c/d 四段.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub a: u32,
    pub b: u16,
    pub c: u16,
    pub d: [u8; 8],
}

/// UEFI 系统表 (EFI_SYSTEM_TABLE), 只保留 stub 实际使用的尾部字段.
#[repr(C)]
pub struct SystemTable {
    pub _hdr: TableHeader,
    pub _fv: *const u16,
    pub _fr: u32,
    pub _pad: u32,
    pub _cih: *mut c_void,
    pub _cin: *mut c_void,
    pub _coh: *mut c_void,
    pub con_out: *mut SimpleTextOutput,
    pub _seh: *mut c_void,
    pub _ser: *mut c_void,
    pub _rt: *mut c_void,
    pub bs: *mut c_void,
    pub ncfg: usize,
    pub cfg: *mut ConfigEntry,
}

/// UEFI 引导服务表 (EFI_BOOT_SERVICES), 字段顺序与规范一致.
#[repr(C)]
pub struct BootServices {
    pub _hdr: TableHeader,
    pub _raise: usize,
    pub _restore: usize,
    pub alloc_pages: usize,
    pub _free_pages: usize,
    pub get_map: usize,
    pub alloc_pool: usize,
    pub _free_pool: usize,
    pub _create_event: usize,
    pub _set_timer: usize,
    pub _wait_event: usize,
    pub _signal_event: usize,
    pub _close_event: usize,
    pub _check_event: usize,
    pub _install_proto: usize,
    pub _reinstall_proto: usize,
    pub _uninstall_proto: usize,
    pub handle_proto: usize,
    pub _reserved: usize,
    pub _reg_notify: usize,
    pub _locate_handle: usize,
    pub _locate_dev_path: usize,
    pub _install_cfg: usize,
    pub _load_image: usize,
    pub _start_image: usize,
    pub _exit: usize,
    pub _unload_image: usize,
    pub exit_boot: usize,
    pub _get_count: usize,
    pub _stall: usize,
    pub set_watchdog: usize,
}

/// UEFI 已加载映像协议 (EFI_LOADED_IMAGE_PROTOCOL), 只保留映像基址/尺寸字段.
#[repr(C)]
pub struct LoadedImage {
    pub _rev: u32,
    pub _pad: u32,
    pub _parent: *mut c_void,
    pub _system: *mut c_void,
    pub _device: *mut c_void,
    pub _file_path: *mut c_void,
    pub _reserved: *mut c_void,
    pub _opts_size: u32,
    pub _pad2: u32,
    pub _opts: *mut c_void,
    pub base: *mut u8,
    pub size: u64,
    pub _code_type: u32,
    pub _data_type: u32,
    pub _unload: usize,
}

/// UEFI 内存描述符 (EFI_MEMORY_DESCRIPTOR).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MemDesc {
    pub ty: u32,
    pub _pad: u32,
    pub phys: u64,
    pub virt: u64,
    pub pages: u64,
    pub attr: u64,
}

/// ELF64 文件头 (只声明校验与加载所需字段).
#[repr(C)]
pub struct Elf64Ehdr {
    pub ident: [u8; 16],
    pub e_type: u16,
    pub e_machine: u16,
    pub e_version: u32,
    pub e_entry: u64,
    pub e_phoff: u64,
    pub e_shoff: u64,
    pub e_flags: u32,
    pub e_ehsize: u16,
    pub e_phentsize: u16,
    pub e_phnum: u16,
    pub e_shentsize: u16,
    pub e_shnum: u16,
    pub e_shstrndx: u16,
}

/// ELF64 程序头 (PT_LOAD 装载用).
#[repr(C)]
pub struct Elf64Phdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}

/// 已加载映像协议 GUID (EFI_LOADED_IMAGE_PROTOCOL_GUID).
pub const LOADED_IMAGE_GUID: Guid = Guid {
    a: 0x5b1b31a1,
    b: 0x9562,
    c: 0x11d2,
    d: [0x8e, 0x3f, 0x00, 0xa0, 0xc9, 0x69, 0x72, 0x3b],
};

/// ACPI 2.0 RSDP 配置表 GUID.
#[cfg(target_arch = "x86_64")]
pub const ACPI2_GUID: Guid = Guid {
    a: 0x8868e871,
    b: 0xe4f1,
    c: 0x11d3,
    d: [0xbc, 0x22, 0x00, 0x80, 0xc7, 0x3c, 0x88, 0x81],
};

/// ACPI 1.0 RSDP 配置表 GUID.
#[cfg(target_arch = "x86_64")]
pub const ACPI1_GUID: Guid = Guid {
    a: 0xeb9d2d30,
    b: 0x2d88,
    c: 0x11d3,
    d: [0x9a, 0x16, 0x00, 0x90, 0x27, 0x3f, 0xc1, 0x4d],
};

/// EFI 状态码: 缓冲区不足 (EFI_BUFFER_TOO_SMALL).
pub const EFI_BUFFER_TOO_SMALL: usize = 0x8000_0000_0000_0005;

/// EFI 状态码: 无效参数 (EFI_INVALID_PARAMETER).
pub const EFI_INVALID_PARAMETER: usize = 0x8000_0000_0000_0002;

/// 输出一行 ASCII 文本到 UEFI 控制台 (仅 ExitBootServices 之前可用).
pub fn print(st: &SystemTable, s: &str) {
    let mut buf = [0u16; 256];
    let mut i = 0usize;
    for c in s.bytes() {
        if i >= buf.len() - 1 {
            break;
        }
        buf[i] = u16::from(c);
        i += 1;
    }
    buf[i] = 0;
    // SAFETY: `st.con_out` 是 UEFI 固件在系统表里提供的协议指针, `output_string`
    // 槽位在 SimpleTextOutput 前两个成员内; `buf` 是 NUL 结尾的 UTF-16 缓冲,
    // 长度不超过声明容量. 调用发生在 ExitBootServices 之前 (之后不再调用 print).
    unsafe {
        let f: extern "efiapi" fn(*mut SimpleTextOutput, *const u16) -> usize =
            core::mem::transmute((*st.con_out).output_string);
        let _ = f(st.con_out, buf.as_ptr());
    }
}

/// 输出带十六进制读数的单行日志.
pub fn print_hex(st: &SystemTable, label: &str, value: u64) {
    print(st, label);
    let digits = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    for i in 0..16 {
        buf[15 - i] = digits[((value >> (i * 4)) & 0xf) as usize];
    }
    if let Ok(text) = core::str::from_utf8(&buf) {
        print(st, text);
    }
    print(st, "\r\n");
}

/// 输出错误并返回失败码.
pub fn fail(st: &SystemTable, message: &str) -> usize {
    print(st, "[UEFI] FAIL: ");
    print(st, message);
    print(st, "\r\n");
    1
}

/// 调用 UEFI AllocatePages. `alloc_type`: 0=AnyPages, 2=Address.
pub fn alloc_pages(
    bs: &BootServices,
    alloc_type: u32,
    pages: usize,
    addr: &mut u64,
) -> usize {
    // SAFETY: `bs.alloc_pages` 来自固件引导服务表, 函数签名按 UEFI 规范
    // (AllocateType, MemoryType, Pages, *mut PhysicalAddress). 我们在
    // ExitBootServices 之前调用, `addr` 指向可写的栈变量.
    unsafe {
        let f: extern "efiapi" fn(u32, u32, usize, *mut u64) -> usize =
            core::mem::transmute(bs.alloc_pages);
        f(alloc_type, 2, pages, addr)
    }
}

/// 调用 UEFI AllocatePool, 返回池内存指针 (失败为 null).
pub fn alloc_pool(bs: &BootServices, size: usize) -> *mut u8 {
    let mut ptr: *mut c_void = core::ptr::null_mut();
    // SAFETY: `bs.alloc_pool` 来自固件引导服务表, 签名按 UEFI 规范
    // (PoolType, Size, *mut *mut c_void); PoolType=2 为 EfiLoaderData.
    // 在 ExitBootServices 之前调用.
    unsafe {
        let f: extern "efiapi" fn(u32, usize, *mut *mut c_void) -> usize =
            core::mem::transmute(bs.alloc_pool);
        if f(2, size, &mut ptr) != 0 {
            return core::ptr::null_mut();
        }
    }
    ptr.cast::<u8>()
}

/// 通过 HandleProtocol 获取已加载映像协议并返回 (基址, 尺寸).
pub fn loaded_image(
    bs: &BootServices,
    handle: *mut c_void,
) -> Option<(*mut u8, usize)> {
    let mut li: *mut c_void = core::ptr::null_mut();
    // SAFETY: `bs.handle_proto` 为固件引导服务; `LOADED_IMAGE_GUID` 是规范
    // 固定 GUID; `li` 是栈上可写指针槽.
    let rc = unsafe {
        let f: extern "efiapi" fn(*mut c_void, *const Guid, *mut *mut c_void) -> usize =
            core::mem::transmute(bs.handle_proto);
        f(handle, &LOADED_IMAGE_GUID, &mut li)
    };
    if rc != 0 || li.is_null() {
        return None;
    }
    // SAFETY: `rc == 0` 且 `li != null`, 按 UEFI 协议指向 EFI_LOADED_IMAGE_PROTOCOL.
    let loaded = unsafe { &*(li.cast::<LoadedImage>()) };
    let size = usize::try_from(loaded.size).ok()?;
    Some((loaded.base, size))
}

/// 在 PE32+ 映像中查找指定名字的 section, 返回 (VA, 有效长度).
///
/// `image` 是映像在内存中的完整范围, 所有头部与 section 越界都由本函数拒绝,
/// 不信任 section header 中的任意偏移.
pub fn find_section(image: &[u8], want: &[u8]) -> Option<(usize, usize)> {
    if image.len() < 0x40 || &image[0..2] != b"MZ" {
        return None;
    }
    let pe_off = usize::try_from(read_u32_le(image, 0x3c)?).ok()?;
    if pe_off.checked_add(24)? > image.len() || &image[pe_off..pe_off + 4] != b"PE\0\0" {
        return None;
    }
    let coff = pe_off + 4;
    let num = usize::from(read_u16_le(image, coff + 2)?);
    let opt_size = usize::from(read_u16_le(image, coff + 16)?);
    let opt = coff + 20;
    if opt.checked_add(opt_size)? > image.len() || read_u16_le(image, opt)? != 0x20b {
        return None;
    }
    let section_table = opt + opt_size;
    let image_base = usize::try_from(image.as_ptr() as u64).ok()?;
    for i in 0..num {
        let hdr = section_table.checked_add(i.checked_mul(40)?)?;
        if hdr.checked_add(40)? > image.len() {
            return None;
        }
        let raw_name = &image[hdr..hdr + 8];
        let name_len = raw_name.iter().position(|&c| c == 0).unwrap_or(8);
        if &raw_name[..name_len] != want {
            continue;
        }
        let vsize = usize::try_from(read_u32_le(image, hdr + 8)?).ok()?;
        let rva = usize::try_from(read_u32_le(image, hdr + 12)?).ok()?;
        let raw_size = usize::try_from(read_u32_le(image, hdr + 16)?).ok()?;
        let len = if vsize != 0 { vsize } else { raw_size };
        let end = rva.checked_add(len)?;
        if end > image.len() {
            return None;
        }
        let va = image_base.checked_add(rva)?;
        return Some((va, len));
    }
    None
}

/// 从 `image` 中取出 section 包装为切片 (越界返回 None).
///
/// # Safety
/// 调用方保证 `image` 指向当前映像在内存中的有效字节区, 且在返回切片生命周期内
/// 不被释放或改写; 本函数仅校验 section 范围不越过 `image.len()`.
pub unsafe fn section_slice<'a>(
    image: &'a [u8],
    want: &[u8],
) -> Option<&'a [u8]> {
    let (va, len) = find_section(image, want)?;
    let start = va.checked_sub(image.as_ptr() as usize)?;
    let end = start.checked_add(len)?;
    image.get(start..end)
}

/// 校验 ELF64 头并返回 (入口, 程序头偏移, 程序头数量, 程序头大小).
pub fn elf_header(
    data: &[u8],
    expected_machine: u16,
) -> Option<(u64, usize, usize, usize)> {
    if data.len() < 64 || &data[0..4] != b"\x7fELF" || data[4] != 2 || data[5] != 1 {
        return None;
    }
    // SAFETY: `data.len() >= 64` 已校验; `Elf64Ehdr` 是 repr(C) 按字节布局,
    // 使用 read_unaligned 读取不对齐的 section 起点.
    let eh = unsafe { core::ptr::read_unaligned(data.as_ptr().cast::<Elf64Ehdr>()) };
    if eh.e_type != 2
        || eh.e_machine != expected_machine
        || eh.e_phnum == 0
        || usize::from(eh.e_phentsize) != core::mem::size_of::<Elf64Phdr>()
    {
        return None;
    }
    let phoff = usize::try_from(eh.e_phoff).ok()?;
    let phnum = usize::from(eh.e_phnum);
    let phentsize = usize::from(eh.e_phentsize);
    let ph_end = phoff.checked_add(phnum.checked_mul(phentsize)?)?;
    if ph_end > data.len() {
        return None;
    }
    Some((eh.e_entry, phoff, phnum, phentsize))
}

/// 计算 ELF PT_LOAD 的物理地址范围并校验所有段都在 `data` 内.
///
/// 返回 `(kmin, kmax)`; 无 PT_LOAD 或任何段越界返回 None.
pub fn elf_load_extent(
    data: &[u8],
    phoff: usize,
    phnum: usize,
    phentsize: usize,
) -> Option<(u64, u64)> {
    let mut kmin = u64::MAX;
    let mut kmax = 0u64;
    for i in 0..phnum {
        let off = phoff.checked_add(i.checked_mul(phentsize)?)?;
        if off.checked_add(core::mem::size_of::<Elf64Phdr>())? > data.len() {
            return None;
        }
        // SAFETY: 上面已校验该程序头完整落在 `data` 内; read_unaligned 允许
        // 任意对齐.
        let ph = unsafe { core::ptr::read_unaligned(data.as_ptr().add(off).cast::<Elf64Phdr>()) };
        if ph.p_type != 1 || ph.p_memsz == 0 {
            continue;
        }
        if ph.p_filesz > ph.p_memsz {
            return None;
        }
        let file_end = usize::try_from(ph.p_offset)
            .ok()?
            .checked_add(usize::try_from(ph.p_filesz).ok()?)?;
        if file_end > data.len() {
            return None;
        }
        let end = ph.p_paddr.checked_add(ph.p_memsz)?;
        if ph.p_paddr < kmin {
            kmin = ph.p_paddr;
        }
        if end > kmax {
            kmax = end;
        }
    }
    if kmin == u64::MAX || kmax <= kmin {
        return None;
    }
    Some((kmin, kmax))
}

/// 将 ELF PT_LOAD 段复制到各自物理地址; 调用前目标页必须可写.
pub fn elf_copy_loads(
    data: &[u8],
    phoff: usize,
    phnum: usize,
    phentsize: usize,
) -> bool {
    for i in 0..phnum {
        let Some(off) = phoff.checked_add(i * phentsize) else {
            return false;
        };
        if off + core::mem::size_of::<Elf64Phdr>() > data.len() {
            return false;
        }
        // SAFETY: 同上, 程序头已确认落在 `data` 内.
        let ph = unsafe { core::ptr::read_unaligned(data.as_ptr().add(off).cast::<Elf64Phdr>()) };
        if ph.p_type != 1 || ph.p_memsz == 0 {
            continue;
        }
        if ph.p_filesz > ph.p_memsz {
            return false;
        }
        let src_start = match usize::try_from(ph.p_offset) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let filesz = match usize::try_from(ph.p_filesz) {
            Ok(v) => v,
            Err(_) => return false,
        };
        let Some(src_end) = src_start.checked_add(filesz) else {
            return false;
        };
        if src_end > data.len() || ph.p_paddr > usize::MAX as u64 {
            return false;
        }
        // SAFETY: 源范围已在 `data` 内, 目标 `p_paddr..p_paddr+p_memsz` 由调用方
        // 通过固定地址 AllocatePages 预留并清零; 只复制 filesz 字节, 其余保持零.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr().add(src_start),
                ph.p_paddr as usize as *mut u8,
                filesz,
            );
        }
    }
    true
}

/// 读取小端 u16.
pub fn read_u16_le(data: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let bytes = data.get(off..end)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// 读取小端 u32.
pub fn read_u32_le(data: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let bytes = data.get(off..end)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// 取 `.cmdline` section, 去掉尾部 NUL/CR/LF 后返回.
pub fn cmdline_from_section<'a>(image: &'a [u8]) -> &'a [u8] {
    // SAFETY: `image` 是已加载映像的内存范围; 返回切片同样只借用该范围.
    let Some(raw) = (unsafe { section_slice(image, b".cmdline") }) else {
        return b"";
    };
    let mut len = raw.len();
    while len > 0 && matches!(raw[len - 1], 0 | b'\r' | b'\n') {
        len -= 1;
    }
    &raw[..len]
}

/// 读取 ACPI RSDP 到本地缓冲, 返回 (缓冲区, 有效长度).
#[cfg(target_arch = "x86_64")]
///
/// 优先 ACPI 2.0 (36 字节), 否则 ACPI 1.0 (20 字节). 返回的缓冲按 36 字节数组
/// 交给调用方拷贝/编码.
pub fn read_rsdp(st: &SystemTable) -> Option<([u8; 36], usize)> {
    if st.cfg.is_null() {
        return None;
    }
    let mut v1: Option<*const u8> = None;
    for i in 0..st.ncfg {
        // SAFETY: 同 config_table; 配置表数组有效.
        let entry = unsafe { &*st.cfg.add(i) };
        if entry.table.is_null() {
            continue;
        }
        if entry.guid == ACPI2_GUID {
            let mut buf = [0u8; 36];
            // SAFETY: ACPI 2.0 RSDP 规范固定 36 字节; 固件表指针有效.
            unsafe {
                core::ptr::copy_nonoverlapping(entry.table.cast::<u8>(), buf.as_mut_ptr(), 36);
            }
            return Some((buf, 36));
        }
        if entry.guid == ACPI1_GUID {
            v1 = Some(entry.table.cast::<u8>());
        }
    }
    let ptr = v1?;
    let mut buf = [0u8; 36];
    // SAFETY: ACPI 1.0 RSDP 规范固定 20 字节; 固件表指针有效.
    unsafe {
        core::ptr::copy_nonoverlapping(ptr, buf.as_mut_ptr(), 20);
    }
    Some((buf, 20))
}