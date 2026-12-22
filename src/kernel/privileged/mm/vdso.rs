//! Linux vDSO 最小实现（机制层）.
//!
//! 内核在进程装载/替换地址空间时为每个用户页表映射同一张只读可执行的
//! vDSO 页，并通过 auxv 的 `AT_SYSINFO_EHDR` 暴露其基址。页内包含一个
//! 风格严格的 ELF64 动态对象与若干只转发系统调用的符号桩：
//! `__vdso_clock_gettime` / `__vdso_gettimeofday` / `__vdso_time` /
//! `__vdso_clock_getres` / `__vdso_getcpu`（同时导出去掉 `__vdso_` 前缀的别名）.
//!
//! 边界：
//! - 本模块属 privileged，仅负责 ELF 生成、共享页缓存与页表映射；
//! - 用户态只能读/执行该页，不能写入；共享页保持一个内核持有引用，
//!   每个映射页表另登记一个帧引用，进程销毁按既有 USER leaf 路径减计数.

use core::sync::atomic::{AtomicU64, Ordering};

use super::{MmStruct, PageFlags, PhysAddr, Vma, VmaType};
use crate::privileged::glue::{low_u32_from_usize, usize_from_u64};

/// vDSO 页在用户地址空间中的固定基址.
///
/// 位于 `USER_MMAP_BASE`（向下 ASLR 前的 mmap 基址）之下 16 MiB，避开
/// 栈自动扩展区、mmap 分配区与 PIE/堆区。
pub const VDSO_ADDR: u64 = 0x0000_7FFF_F600_0000;

/// vDSO 页大小（与架构页大小一致）.
const VDSO_SIZE: usize = 4096;

/// 全局共享 vDSO 物理页；0 = 未初始化，`u64::MAX` = 正在初始化或失败占位.
static VDSO_PHYS: AtomicU64 = AtomicU64::new(0);
const VDSO_INIT: u64 = u64::MAX;

// ELF / 动态段固定布局（全部在 4 KiB 内）.
const ELF_HEADER_OFF: usize = 0x000;
const PHDR_OFF: usize = 0x040;
const CODE_OFF: usize = 0x100;
const FUNC_STRIDE: usize = 16;
const DYN_OFF: usize = 0x160;
const HASH_OFF: usize = 0x200;
const SYMTAB_OFF: usize = 0x240;
const STRTAB_OFF: usize = 0x350;
const VERSYM_OFF: usize = 0x410;
const VERDEF_OFF: usize = 0x430;

const SYMBOL_COUNT: usize = SYMBOLS.len() + 1;
const DYNAMIC_ENTRY_COUNT: usize = 10;

const ELF_STR_BLOB: &[u8] = b"\0__vdso_clock_gettime\0__vdso_gettimeofday\0__vdso_time\0__vdso_clock_getres\0__vdso_getcpu\0clock_gettime\0gettimeofday\0time\0clock_getres\0getcpu\0linux-vdso.so.1\0LINUX_2.6\0";

/// 导出符号表：(名称, 函数桩序号).
#[cfg(target_arch = "x86_64")]
const SYMBOLS: [(&[u8], usize); 10] = [
    (b"__vdso_clock_gettime", 0),
    (b"clock_gettime", 0),
    (b"__vdso_gettimeofday", 1),
    (b"gettimeofday", 1),
    (b"__vdso_time", 2),
    (b"time", 2),
    (b"__vdso_clock_getres", 3),
    (b"clock_getres", 3),
    (b"__vdso_getcpu", 4),
    (b"getcpu", 4),
];

/// 导出符号表：(名称, 函数桩序号). aarch64 无独立 `time` 系统调用.
#[cfg(target_arch = "aarch64")]
const SYMBOLS: [(&[u8], usize); 8] = [
    (b"__vdso_clock_gettime", 0),
    (b"clock_gettime", 0),
    (b"__vdso_gettimeofday", 1),
    (b"gettimeofday", 1),
    (b"__vdso_clock_getres", 2),
    (b"clock_getres", 2),
    (b"__vdso_getcpu", 3),
    (b"getcpu", 3),
];

/// 返回向用户暴露的 vDSO 基址（无论映射是否已发生；调用方仅在装载成功后
/// 才把该值写入 auxv）.
#[must_use]
pub const fn vdso_address() -> u64 {
    VDSO_ADDR
}

/// 确保全局 vDSO 物理页存在并返回其物理地址.
fn ensure_vdso_page() -> Option<u64> {
    loop {
        let current = VDSO_PHYS.load(Ordering::Acquire);
        if current != 0 && current != VDSO_INIT {
            return Some(current);
        }
        if current == 0
            && VDSO_PHYS
                .compare_exchange(0, VDSO_INIT, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let Some(pa) = super::api::pmm_alloc_page_phys() else {
                VDSO_PHYS.store(0, Ordering::Release);
                return None;
            };
            let phys = pa.as_u64();
            // SAFETY: pa 来自 PMM 单页分配，to_virt 返回内核直接映射地址，
            // 该页在本函数独占写入期间不会被其他对象引用。
            let dst = pa.to_virt().as_u64() as *mut u8;
            if dst.is_null() {
                super::api::pmm_free_page_phys(pa);
                VDSO_PHYS.store(0, Ordering::Release);
                return None;
            }
            // SAFETY: PMM 页至少 VDSO_SIZE 字节且按页对齐；unique owner.
            let page = unsafe { core::slice::from_raw_parts_mut(dst, VDSO_SIZE) };
            page.fill(0);
            if !build_image(page) {
                super::api::pmm_free_page_phys(pa);
                VDSO_PHYS.store(0, Ordering::Release);
                return None;
            }
            VDSO_PHYS.store(phys, Ordering::Release);
            return Some(phys);
        }
        while VDSO_PHYS.load(Ordering::Acquire) == VDSO_INIT {
            core::hint::spin_loop();
        }
    }
}

/// 把一个只读可执行的 vDSO VMA 与页表映射装入刚创建的地址空间.
///
/// 失败时返回 `false`，调用方应让新进程装载整体回滚；不会留下半映射状态
/// （若 VMA 已插入但页表登记失败，调用方销毁临时 mm 时统一回收）.
#[must_use]
pub fn map_into(cr3: u64, mm: &MmStruct) -> bool {
    let Some(phys) = ensure_vdso_page() else {
        return false;
    };
    let flags = PageFlags::PRESENT | PageFlags::USER;
    let start = usize_from_u64(VDSO_ADDR);
    let end = start + VDSO_SIZE;
    if mm
        .insert_vma(Vma::new(start, end, flags, VmaType::Vdso))
        .is_err()
    {
        return false;
    }
    if !super::api::frame_inc(PhysAddr(phys)) {
        mm.remove_range(start, end, cr3);
        return false;
    }
    super::api::vmm_map_page_in_table(cr3, VDSO_ADDR, phys, flags.bits());
    true
}

/// 向 `page` 中生成 vDSO ELF64 映像.
fn build_image(page: &mut [u8]) -> bool {
    if page.len() < VDSO_SIZE {
        return false;
    }
    page.fill(0);
    if !write_elf_header(page) || !write_phdrs(page) || !write_code(page) {
        return false;
    }
    if STRTAB_OFF + ELF_STR_BLOB.len() > VERSYM_OFF {
        return false;
    }
    let mut w = Writer { buf: page };
    if !w.put(STRTAB_OFF, ELF_STR_BLOB) {
        return false;
    }
    if !write_hash(page) || !write_symtab(page) {
        return false;
    }
    if !write_versions(page) {
        return false;
    }
    write_dynamic(page)
}

/// 写入 ELF64 头.
fn write_elf_header(page: &mut [u8]) -> bool {
    let mut w = Writer { buf: page };
    let mut ident = [0u8; 16];
    ident[0] = 0x7F;
    ident[1] = b'E';
    ident[2] = b'L';
    ident[3] = b'F';
    ident[4] = 2; // ELFCLASS64
    ident[5] = 1; // ELFDATA2LSB
    ident[6] = 1; // EV_CURRENT
    let machine: u16 = if cfg!(target_arch = "aarch64") {
        183
    } else {
        62
    };
    w.put(ELF_HEADER_OFF, &ident)
        && w.u16(16, 3) // ET_DYN
        && w.u16(18, machine)
        && w.u32(20, 1)
        && w.u64(24, 0)
        && w.u64(32, PHDR_OFF as u64)
        && w.u64(40, 0)
        && w.u32(48, 0)
        && w.u16(52, 64)
        && w.u16(54, 56)
        && w.u16(56, 2)
        && w.u16(58, 0)
        && w.u16(60, 0)
        && w.u16(62, 0)
}

/// 写入 `PT_LOAD` 与 `PT_DYNAMIC` 程序头.
fn write_phdrs(page: &mut [u8]) -> bool {
    let mut w = Writer { buf: page };
    // PT_LOAD: R|X 覆盖整页，p_vaddr = 0.
    let load = [(PHDR_OFF, 1u32), (PHDR_OFF + 4, 5u32)];
    let mut ok = true;
    for (off, value) in load {
        ok &= w.u32(off, value);
    }
    ok &= w.u64(PHDR_OFF + 8, 0);
    ok &= w.u64(PHDR_OFF + 16, 0);
    ok &= w.u64(PHDR_OFF + 24, 0);
    ok &= w.u64(PHDR_OFF + 32, VDSO_SIZE as u64);
    ok &= w.u64(PHDR_OFF + 40, VDSO_SIZE as u64);
    ok &= w.u64(PHDR_OFF + 48, VDSO_SIZE as u64);

    let dyn_ph = PHDR_OFF + 56;
    ok &= w.u32(dyn_ph, 2); // PT_DYNAMIC
    ok &= w.u32(dyn_ph + 4, 4); // R
    ok &= w.u64(dyn_ph + 8, DYN_OFF as u64);
    ok &= w.u64(dyn_ph + 16, DYN_OFF as u64);
    ok &= w.u64(dyn_ph + 24, DYN_OFF as u64);
    ok &= w.u64(dyn_ph + 32, (DYNAMIC_ENTRY_COUNT * 16) as u64);
    ok &= w.u64(dyn_ph + 40, (DYNAMIC_ENTRY_COUNT * 16) as u64);
    ok &= w.u64(dyn_ph + 48, 8);
    ok
}

/// 写入各 syscall 转发桩.
fn write_code(page: &mut [u8]) -> bool {
    #[cfg(target_arch = "x86_64")]
    let numbers: [u64; 5] = [
        edgine_abi::linux_syscall::SYS_CLOCK_GETTIME,
        edgine_abi::linux_syscall::SYS_GETTIMEOFDAY,
        edgine_abi::linux_syscall::SYS_TIME,
        edgine_abi::linux_syscall::SYS_CLOCK_GETRES,
        edgine_abi::linux_syscall::SYS_GETCPU,
    ];
    #[cfg(target_arch = "aarch64")]
    let numbers: [u64; 4] = [
        edgine_abi::linux_syscall::SYS_CLOCK_GETTIME,
        edgine_abi::linux_syscall::SYS_GETTIMEOFDAY,
        edgine_abi::linux_syscall::SYS_CLOCK_GETRES,
        edgine_abi::linux_syscall::SYS_GETCPU,
    ];
    for (index, number) in numbers.iter().enumerate() {
        let off = CODE_OFF + index * FUNC_STRIDE;
        if !write_stub(page, off, *number) {
            return false;
        }
    }
    true
}

#[cfg(target_arch = "x86_64")]
fn write_stub(page: &mut [u8], off: usize, number: u64) -> bool {
    let mut w = Writer { buf: page };
    let nr = low_u32_from_usize(usize_from_u64(number));
    w.put(off, &[0xB8]) && w.u32(off + 1, nr) && w.put(off + 5, &[0x0F, 0x05, 0xC3])
}

#[cfg(target_arch = "aarch64")]
fn write_stub(page: &mut [u8], off: usize, number: u64) -> bool {
    let mut w = Writer { buf: page };
    // MOVZ X8, #imm16; SVC #0; RET
    let nr = low_u32_from_usize(usize_from_u64(number));
    let movz = 0xD280_0000u32 | ((nr & 0xFFFF) << 5) | 8;
    w.u32(off, movz) && w.u32(off + 4, 0xD400_0001) && w.u32(off + 8, 0xD65F_03C0)
}

/// 写入 `SysV` 风格单桶 hash 表：所有符号串在 bucket 0 链上.
fn write_hash(page: &mut [u8]) -> bool {
    let mut w = Writer { buf: page };
    let mut ok = w.u32(HASH_OFF, 1) && w.u32(HASH_OFF + 4, low_u32_from_usize(SYMBOL_COUNT));
    ok &= w.u32(HASH_OFF + 8, 1);
    for i in 0..SYMBOL_COUNT {
        let next = if i == 0 || i + 1 == SYMBOL_COUNT {
            0
        } else {
            i + 1
        };
        ok &= w.u32(HASH_OFF + 12 + i * 4, low_u32_from_usize(next));
    }
    ok
}

/// 写入符号表.
fn write_symtab(page: &mut [u8]) -> bool {
    let mut w = Writer { buf: page };
    let mut ok = true;
    for (i, (name, func)) in SYMBOLS.iter().enumerate() {
        let Some(name_off) = find_str(name) else {
            return false;
        };
        let Some(name_off) = u32::try_from(name_off).ok() else {
            return false;
        };
        let sym_off = SYMTAB_OFF + (i + 1) * 24;
        let value = (CODE_OFF + func * FUNC_STRIDE) as u64;
        ok &= w.u32(sym_off, name_off);
        ok &= w.u8(sym_off + 4, 0x12); // GLOBAL FUNC
        ok &= w.u8(sym_off + 5, 0);
        ok &= w.u16(sym_off + 6, 1);
        ok &= w.u64(sym_off + 8, value);
        ok &= w.u64(sym_off + 16, FUNC_STRIDE as u64);
    }
    ok
}

/// 写入版本定义、versym 表.
fn write_versions(page: &mut [u8]) -> bool {
    let Some(ver_name_off) = find_str(b"LINUX_2.6") else {
        return false;
    };
    let Some(ver_name_off) = u32::try_from(ver_name_off).ok() else {
        return false;
    };
    let version_hash = elf_hash(b"LINUX_2.6");
    let mut w = Writer { buf: page };
    let mut ok = w.u16(VERSYM_OFF, 0);
    for i in 1..SYMBOL_COUNT {
        ok &= w.u16(VERSYM_OFF + i * 2, 1);
    }
    ok &= w.u16(VERDEF_OFF, 1); // vd_version
    ok &= w.u16(VERDEF_OFF + 2, 0); // vd_flags
    ok &= w.u16(VERDEF_OFF + 4, 1); // vd_ndx
    ok &= w.u16(VERDEF_OFF + 6, 1); // vd_cnt
    ok &= w.u32(VERDEF_OFF + 8, version_hash);
    ok &= w.u32(VERDEF_OFF + 12, 20); // vd_aux
    ok &= w.u32(VERDEF_OFF + 16, 0); // vd_next
    ok &= w.u32(VERDEF_OFF + 20, ver_name_off);
    ok &= w.u32(VERDEF_OFF + 24, 0);
    ok
}

/// 写入动态段.
fn write_dynamic(page: &mut [u8]) -> bool {
    let Some(strsz) = u32::try_from(ELF_STR_BLOB.len()).ok() else {
        return false;
    };
    let Some(soname) = find_str(b"linux-vdso.so.1").and_then(|v| u32::try_from(v).ok()) else {
        return false;
    };
    let entries: [(i64, u64); DYNAMIC_ENTRY_COUNT] = [
        (4, HASH_OFF as u64),
        (5, STRTAB_OFF as u64),
        (6, SYMTAB_OFF as u64),
        (10, u64::from(strsz)),
        (11, 24),
        (0x6FFF_FFF0, VERSYM_OFF as u64),
        (0x6FFF_FFFC, VERDEF_OFF as u64),
        (0x6FFF_FFFD, 1),
        (14, u64::from(soname)),
        (0, 0),
    ];
    let mut w = Writer { buf: page };
    let mut ok = true;
    for (i, (tag, val)) in entries.iter().enumerate() {
        ok &= w.u64(DYN_OFF + i * 16, tag.cast_unsigned());
        ok &= w.u64(DYN_OFF + i * 16 + 8, *val);
    }
    ok
}

/// ELF `SysV` hash (`DT_HASH` / `vd_hash` 共用).
fn elf_hash(name: &[u8]) -> u32 {
    let mut h = 0u32;
    for &byte in name {
        h = (h << 4).wrapping_add(u32::from(byte));
        let g = h & 0xF000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// 在静态字符串表中查找以 NUL 终止的名称起始偏移.
fn find_str(name: &[u8]) -> Option<usize> {
    if name.is_empty() || name.len() + 1 > ELF_STR_BLOB.len() {
        return None;
    }
    let mut pos = 0usize;
    while pos < ELF_STR_BLOB.len() {
        let rest = ELF_STR_BLOB.get(pos..)?;
        let end = rest.iter().position(|&b| b == 0)?;
        let candidate = rest.get(..end)?;
        if candidate == name {
            return Some(pos);
        }
        pos = pos.checked_add(end + 1)?;
    }
    None
}

/// 写入辅助：每次写前检查越界，失败返回 `false`.
struct Writer<'a> {
    buf: &'a mut [u8],
}

impl Writer<'_> {
    fn put(&mut self, off: usize, data: &[u8]) -> bool {
        let Some(end) = off.checked_add(data.len()) else {
            return false;
        };
        let Some(dst) = self.buf.get_mut(off..end) else {
            return false;
        };
        dst.copy_from_slice(data);
        true
    }

    fn u8(&mut self, off: usize, value: u8) -> bool {
        self.put(off, &[value])
    }

    fn u16(&mut self, off: usize, value: u16) -> bool {
        self.put(off, &value.to_le_bytes())
    }

    fn u32(&mut self, off: usize, value: u32) -> bool {
        self.put(off, &value.to_le_bytes())
    }

    fn u64(&mut self, off: usize, value: u64) -> bool {
        self.put(off, &value.to_le_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_is_valid_elf64_dyn() {
        let mut page = [0u8; VDSO_SIZE];
        assert!(build_image(&mut page));
        assert_eq!(&page[..4], b"\x7fELF");
        assert_eq!(page[4], 2);
        let e_phoff = u64::from_le_bytes(page[32..40].try_into().unwrap_or([0; 8]));
        assert_eq!(e_phoff, PHDR_OFF as u64);
        assert_eq!(u16::from_le_bytes([page[56], page[57]]), 2);
        assert_eq!(find_str(b"__vdso_clock_gettime"), Some(1));
        assert!(find_str(b"LINUX_2.6").is_some());
    }

    #[test]
    fn hash_table_has_expected_shape() {
        let mut page = [0u8; VDSO_SIZE];
        assert!(build_image(&mut page));
        assert_eq!(
            u32::from_le_bytes(page[HASH_OFF..HASH_OFF + 4].try_into().unwrap_or([0; 4])),
            1
        );
        assert_eq!(
            u32::from_le_bytes(
                page[HASH_OFF + 4..HASH_OFF + 8]
                    .try_into()
                    .unwrap_or([0; 4])
            ),
            SYMBOL_COUNT as u32
        );
    }
}
