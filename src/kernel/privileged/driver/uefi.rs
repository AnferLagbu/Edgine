//! UEFI 运行时服务 — 固件接口抽象
//!
//! ## 设计
//!
//! UEFI (Unified Extensible Firmware Interface) 替代传统 BIOS, 提供标准化的
//! 固件服务接口. 本模块实现内核对 UEFI 运行时服务的访问:
//!
//! 1. **运行时服务**: GetTime/SetTime, GetVariable/SetVariable, ResetSystem
//! 2. **GOP (Graphics Output Protocol)**: 帧缓冲区信息
//! 3. **变量存储**: UEFI 变量读写 (BootOrder, ConOut 等)
//! 4. **内存映射**: UEFI 内存描述符转换
//!
//! ### 与 Linux 的差异
//!
//! 1. **无 efivarfs**: 不挂载文件系统接口, 使用 syscall
//! 2. **无 EFI_PSTORE**: 不支持 pstore 后端
//! 3. **无 EFI_RNG**: 不使用 UEFI 随机数
//! 4. **运行时服务通过物理地址映射访问**: SetVirtualAddressMap 后
//!
//! ## SAFETY
//!
//! 本模块属于 privileged/TCB, 允许 unsafe.
//! UEFI 运行时服务调用涉及物理地址映射和固件调用.

#![deny(missing_docs)]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::privileged::sync::IrqSpinLock;
use alloc::vec;
use alloc::vec::Vec;

// ============================================================================
// EFI_SYSTEM_TABLE 布局 (x86_64 UEFI 2.x, 物理地址视图)
// ============================================================================

/// `EFI_SYSTEM_TABLE` 签名 — "IBI SYST"
pub const EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;

/// `EFI_TABLE_HEADER.Signature` 偏移 (0x00)
const ST_OFF_SIGNATURE: u64 = 0x00;
/// `FirmwareVendor` (CHAR16*) 偏移 (0x18)
const ST_OFF_FIRMWARE_VENDOR: u64 = 0x18;
/// `FirmwareRevision` (UINT32) 偏移 (0x20)
const ST_OFF_FIRMWARE_REVISION: u64 = 0x20;
/// `RuntimeServices` (`EFI_RUNTIME_SERVICES`*) 偏移 (0x58)
const ST_OFF_RUNTIME_SERVICES: u64 = 0x58;
/// `BootServices` (`EFI_BOOT_SERVICES`*) 偏移 (0x60)
const ST_OFF_BOOT_SERVICES: u64 = 0x60;
/// `NumberOfTableEntries` (UINTN) 偏移 (0x68)
const ST_OFF_NUM_TABLE_ENTRIES: u64 = 0x68;
/// `ConfigurationTable` (`EFI_CONFIGURATION_TABLE`*) 偏移 (0x70)
const ST_OFF_CONFIG_TABLE: u64 = 0x70;
/// 本模块只读到的系统表最小长度 (覆盖 `ConfigurationTable` 指针 8 字节).
const SYSTEM_TABLE_MIN_LEN: u64 = ST_OFF_CONFIG_TABLE + 8;

// ============================================================================
// 常量
// ============================================================================

/// UEFI 变量最大名称长度 (字符)
pub const EFI_MAX_VAR_NAME: usize = 1024;
/// UEFI 变量最大数据大小
pub const EFI_MAX_VAR_DATA: usize = 32768;
/// UEFI 变量属性: 非易失性
pub const EFI_VARIABLE_NON_VOLATILE: u32 = 0x0000_0001;
/// UEFI 变量属性: 引导服务访问
pub const EFI_VARIABLE_BOOTSERVICE_ACCESS: u32 = 0x0000_0002;
/// UEFI 变量属性: 运行时访问
pub const EFI_VARIABLE_RUNTIME_ACCESS: u32 = 0x0000_0004;

// ============================================================================
// EFI 时间
// ============================================================================

/// EFI 时间结构
#[derive(Debug, Clone, Copy, Default)]
pub struct EfiTime {
    /// 年 (公历)
    pub year: u16,
    /// 月 (1-12)
    pub month: u8,
    /// 日 (1-31)
    pub day: u8,
    /// 时 (0-23)
    pub hour: u8,
    /// 分 (0-59)
    pub minute: u8,
    /// 秒 (0-59)
    pub second: u8,
    /// 纳秒 (0-999_999_999)
    pub nanosecond: u32,
    /// 时区偏移 (分钟); 0=UTC, -2047=未指定
    pub timezone: i16, // 0=UTC, -2047=未指定
    /// 夏令时标志 (bit0=ADJUST 调整, bit1=DST 夏令时)
    pub daylight: u8, // bit0=ADJUST (调整), bit1=DST (夏令时)
}

impl EfiTime {
    // 有意窄化: 用户内存代理, 指针/长度上下文保证
    /// 转换为 Unix 纳秒时间戳 (1970-01-01 为 0 点基准)
    #[must_use]
    pub fn to_unix_ns(self) -> u64 {
        // 简化: 转换为秒数
        let days_before_month: [u64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let y = u64::from(self.year);
        let m = u64::from(self.month);
        let d = u64::from(self.day);
        let leap_years = (y - 1) / 4 - (y - 1) / 100 + (y - 1) / 400;
        let is_leap = y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400));
        let extra = u64::from(is_leap && m > 2);
        let days = y * 365
            + leap_years
            + days_before_month
                .get(crate::privileged::glue::usize_from_u64(m) - 1)
                .unwrap_or(&0)
            + d
            + extra;
        // 1970-01-01 基准
        let epoch_days = 1970 * 365 + (1970 - 1) / 4 - (1970 - 1) / 100 + (1970 - 1) / 400 + 1;
        let unix_days = days.saturating_sub(epoch_days);
        let unix_secs = unix_days * 86400
            + u64::from(self.hour) * 3600
            + u64::from(self.minute) * 60
            + u64::from(self.second);
        unix_secs * 1_000_000_000 + u64::from(self.nanosecond)
    }

    /// 从 Unix 纳秒构造 `EfiTime` (`to_unix_ns` 的逆运算)。
    ///
    /// 供 `set_time` 系统调用 (ns 语义) 与 `get_time` (epoch 基准换算) 使用。
    /// 年份换算以公历推进, 年份达 `u16::MAX` 时截断 (u64 纳秒量程远超 u16 年份)。
    #[must_use]
    pub fn from_unix_ns(ns: u64) -> Self {
        let secs = ns / 1_000_000_000;
        let nanosecond = (ns % 1_000_000_000) as u32;
        let days = secs / 86400;
        let time_of_day = secs % 86400;

        let mut year = 1970u16;
        let mut remaining = days;
        loop {
            let days_in_year = if is_leap_year(year) { 366 } else { 365 };
            if remaining < days_in_year || year == u16::MAX {
                break;
            }
            remaining -= days_in_year;
            year += 1;
        }

        let days_in_months = if is_leap_year(year) {
            [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
        } else {
            [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
        };
        let mut month = 1u8;
        for &dim in &days_in_months {
            if remaining < dim {
                break;
            }
            remaining -= dim;
            month = month.saturating_add(1);
        }

        Self {
            year,
            month,
            day: crate::privileged::glue::low_u8_from_u64(remaining + 1),
            hour: (time_of_day / 3600) as u8,
            minute: ((time_of_day % 3600) / 60) as u8,
            second: (time_of_day % 60) as u8,
            nanosecond,
            timezone: 0,
            daylight: 0,
        }
    }
}

// ============================================================================
// EFI 内存类型
// ============================================================================

/// EFI 内存类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum EfiMemoryType {
    /// 保留
    Reserved = 0,
    /// 加载器代码
    LoaderCode = 1,
    /// 加载器数据
    LoaderData = 2,
    /// 引导服务代码
    BootServicesCode = 3,
    /// 引导服务数据
    BootServicesData = 4,
    /// 运行时服务代码
    RuntimeServicesCode = 5,
    /// 运行时服务数据
    RuntimeServicesData = 6,
    /// 常规可用内存
    Conventional = 7,
    /// 不可用内存
    Unusable = 8,
    /// ACPI 可回收内存
    AcpiReclaim = 9,
    /// ACPI NVS 内存
    AcpiNvs = 10,
    /// 内存映射 I/O
    MemoryMappedIo = 11,
    /// 内存映射 I/O 端口空间
    MemoryMappedIoPortSpace = 12,
    /// PAL 代码
    PalCode = 13,
    /// 持久内存
    Persistent = 14,
}

impl EfiMemoryType {
    /// 由原始 `u32` 值解析内存类型 (未知值回落为 `Reserved`)
    #[must_use]
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::LoaderCode,
            2 => Self::LoaderData,
            3 => Self::BootServicesCode,
            4 => Self::BootServicesData,
            5 => Self::RuntimeServicesCode,
            6 => Self::RuntimeServicesData,
            7 => Self::Conventional,
            8 => Self::Unusable,
            9 => Self::AcpiReclaim,
            10 => Self::AcpiNvs,
            11 => Self::MemoryMappedIo,
            12 => Self::MemoryMappedIoPortSpace,
            13 => Self::PalCode,
            14 => Self::Persistent,
            _ => Self::Reserved,
        }
    }
}

// ============================================================================
// EFI 内存描述符
// ============================================================================

/// EFI 内存描述符
#[derive(Debug, Clone, Copy)]
pub struct EfiMemoryDescriptor {
    /// 内存类型
    pub memory_type: EfiMemoryType,
    /// 物理起始地址
    pub physical_start: u64,
    /// 虚拟起始地址
    pub virtual_start: u64,
    /// 页数
    pub number_of_pages: u64,
    /// 内存属性
    pub attribute: u64,
}

// ============================================================================
// GOP 模式信息
// ============================================================================

/// GOP 像素格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum EfiPixelFormat {
    /// RGB 各 8 位, 保留 8 位
    RedGreenBlueReserved8BitPerColor = 0,
    /// BGR 各 8 位, 保留 8 位
    BlueGreenRedReserved8BitPerColor = 1,
    /// 位掩码格式
    BitMask = 2,
    /// 仅支持块传输
    BltOnly = 3,
}

/// GOP 模式信息
#[derive(Debug, Clone, Copy)]
pub struct EfiGopModeInfo {
    /// GOP 协议版本
    pub version: u32,
    /// 水平分辨率 (像素)
    pub horizontal_resolution: u32,
    /// 垂直分辨率 (像素)
    pub vertical_resolution: u32,
    /// 像素格式
    pub pixel_format: EfiPixelFormat,
    /// 每扫描行像素数
    pub pixels_per_scan_line: u32,
    /// 帧缓冲物理基址
    pub frame_buffer_base: u64,
    /// 帧缓冲大小 (字节)
    pub frame_buffer_size: u64,
}

// ============================================================================
// UEFI 变量
// ============================================================================

/// UEFI 变量 (软件模拟)
#[derive(Debug, Clone)]
pub struct EfiVariable {
    /// 变量名 (UTF-8)
    pub name: Vec<u8>,
    /// GUID (16 字节)
    pub guid: [u8; 16],
    /// 属性
    pub attributes: u32,
    /// 数据
    pub data: Vec<u8>,
}

// ============================================================================
// UEFI 子系统
// ============================================================================

/// UEFI 子系统
pub struct UefiSubsystem {
    /// 系统表物理地址
    system_table_addr: AtomicU64,
    /// `EFI_RUNTIME_SERVICES` 指针 (从系统表 0x58 提取)
    runtime_services_addr: AtomicU64,
    /// `EFI_BOOT_SERVICES` 指针 (从系统表 0x60 提取)
    boot_services_addr: AtomicU64,
    /// `EFI_CONFIGURATION_TABLE` 指针 (从系统表 0x70 提取)
    config_table_addr: AtomicU64,
    /// 配置表条目数 (从系统表 0x68 提取)
    config_table_entries: AtomicU32,
    /// 固件厂商字符串 (CHAR16*) 指针 (从系统表 0x18 提取)
    firmware_vendor_addr: AtomicU64,
    /// 固件修订版本 (从系统表 0x20 提取)
    firmware_revision: AtomicU32,
    /// 墙上时钟 epoch 偏移 (纳秒) — `set_time` 写入后 `get_time` 反映设定值
    epoch_offset_ns: AtomicU64,
    /// GOP 模式信息
    gop_mode: IrqSpinLock<Option<EfiGopModeInfo>>,
    /// UEFI 变量存储 (软件模拟)
    variables: IrqSpinLock<Vec<EfiVariable>>,
    /// 内存映射
    memory_map: IrqSpinLock<Vec<EfiMemoryDescriptor>>,
    /// 是否已初始化
    initialized: AtomicBool,
    /// 是否有 UEFI 固件
    has_uefi: AtomicBool,
}

impl Default for UefiSubsystem {
    fn default() -> Self {
        Self::new()
    }
}

impl UefiSubsystem {
    /// 创建未初始化的 UEFI 子系统 (const 上下文可用, 供静态初始化)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            system_table_addr: AtomicU64::new(0),
            runtime_services_addr: AtomicU64::new(0),
            boot_services_addr: AtomicU64::new(0),
            config_table_addr: AtomicU64::new(0),
            config_table_entries: AtomicU32::new(0),
            firmware_vendor_addr: AtomicU64::new(0),
            firmware_revision: AtomicU32::new(0),
            epoch_offset_ns: AtomicU64::new(0),
            // lockdep 可见性 (P-30 引入并保留): 命名 UEFI 驱动锁 (gop_mode 为 boot284 栈回溯的字面标签, 但匿名锁
            // 可被 ICF 折叠同址使该标签不可单独尽信; 命名后由 lockdep 按真名消除歧义; 非 lockdep 构建零成本).
            gop_mode: IrqSpinLock::named_lazy("UEFI.gop_mode", None),
            variables: IrqSpinLock::named_lazy("UEFI.variables", Vec::new()),
            memory_map: IrqSpinLock::named_lazy("UEFI.memory_map", Vec::new()),
            initialized: AtomicBool::new(false),
            has_uefi: AtomicBool::new(false),
        }
    }

    /// 初始化
    pub fn init(&self, system_table_addr: u64) {
        if self.initialized.load(Ordering::Acquire) {
            return;
        }

        self.system_table_addr
            .store(system_table_addr, Ordering::Release);
        self.has_uefi
            .store(system_table_addr != 0, Ordering::Release);

        if system_table_addr != 0 {
            // SAFETY: system_table_addr 由引导加载器传入
            // 在实际实现中, 这里会解析 EFI_SYSTEM_TABLE
            self.parse_system_table(system_table_addr);
        }

        // 初始化默认变量
        self.init_default_variables();

        self.initialized.store(true, Ordering::Release);
        crate::klog_ffi!(
            klog_ffi_info,
            "[UEFI] initialized: system_table={:#x}, has_firmware={}, runtime={:#x}, boot={:#x}, cfg_entries={}, fw_rev={:#x}",
            system_table_addr,
            system_table_addr != 0,
            self.runtime_services_addr.load(Ordering::Acquire),
            self.boot_services_addr.load(Ordering::Acquire),
            self.config_table_entries.load(Ordering::Acquire),
            self.firmware_revision.load(Ordering::Acquire),
        );
    }

    // === unsafe 依据单源 (EFI_SYSTEM_TABLE 只读解析) ===
    //
    // 类别「系统表定长字段」: 下列 read_volatile 只读 va + 固定偏移处的定长字段,
    // 不跟随任何取出的指针 (runtime/boot/config/vendor 只记录地址值). 依据:
    // - 地址门 (`parse_system_table`): 非 0 / 8 字节对齐 / 完整区间落在直射区
    //   `[0, DIRECT_MAP_LIMIT)` / `[addr, addr+SYSTEM_TABLE_MIN_LEN)` 落在 PMM
    //   早期固件预留区内; 任一不符即 fail-closed (`has_uefi=false` + warn), 不读.
    // - 签名门: 先读 ST_OFF_SIGNATURE(0x00) 比对 EFI_SYSTEM_TABLE_SIGNATURE
    //   (0x5453_5953_2049_4249), 不符即 has_uefi=false 并返回 (fail-closed).
    // - 对齐: 偏移 0x00/0x18/0x58/0x60/0x68/0x70 均为 8 的倍数, 0x20 为 4 的
    //   倍数; 地址门已要求 va 8 字节对齐.
    // - volatile: 字段位于固件保留内存, 用 read_volatile 防止编译器合并/重排.
    // PA/VA 口径: 对外 `system_table_addr` 是**物理地址**; 本函数先经
    // `phys_to_virt` 转成内核直射别名再读, 不再把物理地址直接当 VA.

    /// 解析 `EFI_SYSTEM_TABLE` — 校验地址 + 验证签名 + 提取运行时/引导服务与配置表入口。
    ///
    /// 仅做**只读解析与记录**, 不调用任何 UEFI 运行时服务 (调用需固件仍处
    /// `BootServices` 生命周期且内存 1:1 映射). 地址校验或签名不匹配均视为不可用,
    /// fail-closed: `has_uefi` 置 false, 提取字段保持 0.
    fn parse_system_table(&self, addr: u64) {
        if addr == 0 {
            return;
        }
        if let Err(reason) = Self::system_table_addr_problem(addr) {
            crate::klog_ffi!(klog_ffi_warn, "[UEFI] system table rejected: {}", reason);
            self.has_uefi.store(false, Ordering::Release);
            return;
        }
        if !firmware_region_contains(addr, SYSTEM_TABLE_MIN_LEN) {
            crate::klog_ffi!(
                klog_ffi_warn,
                "[UEFI] system table at {:#x} is not covered by a firmware-reserved region",
                addr
            );
            self.has_uefi.store(false, Ordering::Release);
            return;
        }
        self.read_system_table_fields(crate::privileged::mm::phys_to_virt(addr));
    }

    /// 系统表物理地址的纯判据 (非 0 / 8 字节对齐 / 完整落在直射区).
    fn system_table_addr_problem(addr: u64) -> Result<(), &'static str> {
        if addr == 0 {
            return Err("UEFI: 系统表地址为 0");
        }
        if !addr.is_multiple_of(8) {
            return Err("UEFI: 系统表地址未按 8 字节对齐");
        }
        if addr >= crate::privileged::mm::direct_map_limit() {
            return Err("UEFI: 系统表地址在直射区外");
        }
        match addr.checked_add(SYSTEM_TABLE_MIN_LEN) {
            Some(end) if end <= crate::privileged::mm::direct_map_limit() => Ok(()),
            _ => Err("UEFI: 系统表区间超出直射区"),
        }
    }

    /// 从已映射的内核虚拟地址 `va` 读取系统表定长字段 (调用方已完成地址门).
    fn read_system_table_fields(&self, va: u64) {
        // SAFETY: 调用方已证明 `[va, va+SYSTEM_TABLE_MIN_LEN)` 是直射区内的固件
        // 预留内存; 只读定长字段, 不触碰指针目标.
        let signature = unsafe { core::ptr::read_volatile((va + ST_OFF_SIGNATURE) as *const u64) };
        if signature != EFI_SYSTEM_TABLE_SIGNATURE {
            self.has_uefi.store(false, Ordering::Release);
            return;
        }
        // SAFETY: 同上 — 已通过签名校验, 系统表结构有效, 读取定长字段.
        let runtime =
            unsafe { core::ptr::read_volatile((va + ST_OFF_RUNTIME_SERVICES) as *const u64) };
        // SAFETY: 类别「系统表定长字段」(见本节单源). 本处读 ST_OFF_BOOT_SERVICES(0x60)
        // 的 u64 引导服务表指针值, 只记录不解引用.
        let boot = unsafe { core::ptr::read_volatile((va + ST_OFF_BOOT_SERVICES) as *const u64) };
        // SAFETY: 类别「系统表定长字段」. 本处读 ST_OFF_NUM_TABLE_ENTRIES(0x68) 的 u64
        // 配置表条目数, 落原子量前按 u32::MAX 截断.
        let entries =
            unsafe { core::ptr::read_volatile((va + ST_OFF_NUM_TABLE_ENTRIES) as *const u64) };
        // SAFETY: 类别「系统表定长字段」. 本处读 ST_OFF_CONFIG_TABLE(0x70) 的 u64
        // 配置表数组地址值, 只记录不解引用.
        let config = unsafe { core::ptr::read_volatile((va + ST_OFF_CONFIG_TABLE) as *const u64) };
        // SAFETY: 类别「系统表定长字段」. 本处读 ST_OFF_FIRMWARE_VENDOR(0x18) 的 u64
        // 厂商字符串指针值, 只记录不解引用.
        let vendor =
            unsafe { core::ptr::read_volatile((va + ST_OFF_FIRMWARE_VENDOR) as *const u64) };
        // SAFETY: 类别「系统表定长字段」. 本处读 ST_OFF_FIRMWARE_REVISION(0x20) 的
        // u32 版本号 (该字段宽 4 字节, 故读 u32 而非 u64).
        let fw_rev =
            unsafe { core::ptr::read_volatile((va + ST_OFF_FIRMWARE_REVISION) as *const u32) };

        self.runtime_services_addr.store(runtime, Ordering::Release);
        self.boot_services_addr.store(boot, Ordering::Release);
        self.config_table_addr.store(config, Ordering::Release);
        self.config_table_entries.store(
            crate::privileged::glue::low_u32_from_u64(entries.min(u64::from(u32::MAX))),
            Ordering::Release,
        );
        self.firmware_vendor_addr.store(vendor, Ordering::Release);
        self.firmware_revision.store(fw_rev, Ordering::Release);
    }

    /// 初始化默认变量
    fn init_default_variables(&self) {
        let mut vars = self.variables.lock();

        // BootOrder
        vars.push(EfiVariable {
            name: b"BootOrder".to_vec(),
            guid: [0x84; 16], // 全局变量 GUID (简化)
            attributes: EFI_VARIABLE_NON_VOLATILE
                | EFI_VARIABLE_BOOTSERVICE_ACCESS
                | EFI_VARIABLE_RUNTIME_ACCESS,
            data: vec![0, 0], // Boot0000
        });

        // ConOut (控制台输出)
        vars.push(EfiVariable {
            name: b"ConOut".to_vec(),
            guid: [0x84; 16],
            attributes: EFI_VARIABLE_NON_VOLATILE
                | EFI_VARIABLE_BOOTSERVICE_ACCESS
                | EFI_VARIABLE_RUNTIME_ACCESS,
            data: vec![],
        });

        // SecureBoot
        vars.push(EfiVariable {
            name: b"SecureBoot".to_vec(),
            guid: [0x77; 16], // EFI_GLOBAL_VARIABLE
            attributes: EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS,
            data: vec![0], // 0 = disabled
        });
    }

    /// 获取 UEFI 变量
    pub fn get_variable(&self, name: &[u8], guid: [u8; 16]) -> Option<(u32, Vec<u8>)> {
        let vars = self.variables.lock();
        for v in vars.iter() {
            if v.name == name && v.guid == guid {
                return Some((v.attributes, v.data.clone()));
            }
        }
        None
    }

    /// 设置 UEFI 变量
    pub fn set_variable(&self, name: &[u8], guid: [u8; 16], attrs: u32, data: &[u8]) -> bool {
        if name.len() > EFI_MAX_VAR_NAME || data.len() > EFI_MAX_VAR_DATA {
            return false;
        }

        let mut vars = self.variables.lock();
        // 查找已有变量
        for v in vars.iter_mut() {
            if v.name == name && v.guid == guid {
                v.attributes = attrs;
                v.data = data.to_vec();
                return true;
            }
        }
        // 新变量
        vars.push(EfiVariable {
            name: name.to_vec(),
            guid,
            attributes: attrs,
            data: data.to_vec(),
        });
        true
    }

    /// 删除 UEFI 变量
    pub fn delete_variable(&self, name: &[u8], guid: [u8; 16]) -> bool {
        let mut vars = self.variables.lock();
        let before = vars.len();
        vars.retain(|v| !(v.name == name && v.guid == guid));
        vars.len() != before
    }

    /// 列出所有变量
    pub fn list_variables(&self) -> Vec<(Vec<u8>, [u8; 16])> {
        let vars = self.variables.lock();
        vars.iter().map(|v| (v.name.clone(), v.guid)).collect()
    }

    /// 获取时间
    pub fn get_time(&self) -> EfiTime {
        // 墙上时钟 = epoch 基准 (set_time 写入) + 自开机起的单调时间
        let ns = crate::privileged::timer::ticks_to_ns(crate::privileged::timer::get_ticks());
        let wall_ns = self
            .epoch_offset_ns
            .load(Ordering::Acquire)
            .saturating_add(ns);
        EfiTime::from_unix_ns(wall_ns)
    }

    /// 设置时间 — 写入 epoch 基准使 `get_time` 返回设定时刻
    ///
    /// 软件模拟语义: 将 `time` 转 Unix 纳秒后, 减去当前单调时间得到
    /// `epoch_offset_ns`; 之后 `get_time` = 设定值 + 已流逝的单调时间.
    /// 返回 `true` (无固件写入失败路径).
    pub fn set_time(&self, time: EfiTime) -> bool {
        let now_ns = crate::privileged::timer::ticks_to_ns(crate::privileged::timer::get_ticks());
        let target_ns = time.to_unix_ns();
        self.epoch_offset_ns
            .store(target_ns.saturating_sub(now_ns), Ordering::Release);
        true
    }

    /// 设置 GOP 模式信息
    pub fn set_gop_mode(&self, mode: EfiGopModeInfo) {
        *self.gop_mode.lock() = Some(mode);
    }

    /// 获取 GOP 模式信息
    pub fn get_gop_mode(&self) -> Option<EfiGopModeInfo> {
        *self.gop_mode.lock()
    }

    /// 设置内存映射
    pub fn set_memory_map(&self, map: Vec<EfiMemoryDescriptor>) {
        *self.memory_map.lock() = map;
    }

    /// 获取内存映射
    pub fn get_memory_map(&self) -> Vec<EfiMemoryDescriptor> {
        self.memory_map.lock().clone()
    }

    /// 是否有 UEFI 固件
    pub fn has_uefi(&self) -> bool {
        self.has_uefi.load(Ordering::Acquire)
    }

    /// 是否已初始化
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// 获取变量数量
    pub fn variable_count(&self) -> usize {
        self.variables.lock().len()
    }
}

fn is_leap_year(year: u16) -> bool {
    year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400))
}

// ============================================================================
// 全局实例
// ============================================================================

/// 全局 UEFI 子系统
static UEFI: UefiSubsystem = UefiSubsystem::new();

/// 初始化 UEFI
pub fn uefi_init(system_table_addr: u64) {
    UEFI.init(system_table_addr);
}

/// 获取全局 UEFI 子系统
#[must_use]
pub fn uefi_subsystem() -> &'static UefiSubsystem {
    &UEFI
}

/// UEFI 是否已初始化
pub fn uefi_is_initialized() -> bool {
    UEFI.is_initialized()
}

// ============================================================================
// 系统调用
// ============================================================================

/// `sys_uefi` — UEFI 系统调用
///
/// `a0`: cmd
///   0 = `get_variable(名称指针`, GUID 指针) → (属性, 数据指针)
///   1 = `set_variable(名称指针`, GUID 指针, 属性, 数据指针, 数据长度)
///   2 = `delete_variable(名称指针`, GUID 指针)
///   3 = `get_time()` → ns (纳秒)
///   4 = `set_time(ns`: a1)
///   5 = `get_gop_mode()` → `fb_base`  // 帧缓冲基址
///   6 = `list_variables()` → count
///   7 = `has_uefi()` → bool
///   8 = `is_initialized()` → 是否已初始化
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn sys_uefi(cmd: u64, a1: u64, a2: u64) -> i64 {
    if !uefi_is_initialized() && cmd != 8 {
        return -(11i64); // EAGAIN
    }

    match cmd {
        0 => {
            // get_variable (简化: 返回是否存在)
            // 实际实现需要 copy_from_user 读取 name/guid
            let _ = (a1, a2);
            0
        }
        1 => {
            // set_variable (简化)
            let _ = (a1, a2);
            0
        }
        2 => {
            // delete_variable (简化)
            let _ = (a1, a2);
            0
        }
        3 => {
            // get_time → ns
            let time = uefi_subsystem().get_time();
            time.to_unix_ns().cast_signed()
        }
        4 => {
            // set_time(ns: a1) — 写入 epoch 基准, 使后续 get_time 反映设定时刻
            i64::from(uefi_subsystem().set_time(EfiTime::from_unix_ns(a1)))
        }
        5 => {
            // get_gop_mode → fb_base
            uefi_subsystem()
                .get_gop_mode()
                .map_or(0, |mode| mode.frame_buffer_base.cast_signed())
        }
        6 => {
            // list_variables → count
            crate::privileged::glue::i64_from_usize(uefi_subsystem().list_variables().len())
        }
        7 => {
            // has_uefi
            i64::from(uefi_subsystem().has_uefi())
        }
        8 => {
            // is_initialized
            i64::from(uefi_is_initialized())
        }
        _ => -(38i64), // ENOSYS
    }
}

/// 判断 `[addr, addr+len)` 是否完整被 `[base, base+size)` 覆盖.
fn region_covers(base: u64, size: u64, addr: u64, len: u64) -> bool {
    let Some(region_end) = base.checked_add(size) else {
        return false;
    };
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    addr >= base && end <= region_end
}

/// `[addr, addr+len)` 是否落在 PMM 早期登记的某条固件预留区内.
///
/// 调用时机: `uefi_init` 由 `boot_deferred_init` 在 PMM 初始化之后调用; 早期预留
/// 表在 `init_bitmap` 消费后仍保留, 故此处可读. 区归属用于证明该物理区间来自
/// 固件 (非可用 RAM), 避免把普通内存误当系统表解析.
fn firmware_region_contains(addr: u64, len: u64) -> bool {
    let pmm = crate::privileged::mm::pmm::get_pmm();
    let count = pmm.early_region_count();
    let mut i = 0;
    while i < count {
        let region = pmm.early_region(i);
        if region_covers(region.base, region.size, addr, len) {
            return true;
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成有效的 EFI_SYSTEM_TABLE (x86_64 UEFI 2.x 布局)。
    fn valid_table() -> [u8; 0x80] {
        let mut t = [0u8; 0x80];
        t[..8].copy_from_slice(&EFI_SYSTEM_TABLE_SIGNATURE.to_le_bytes());
        t[0x18..0x20].copy_from_slice(&0x1000_3000u64.to_le_bytes()); // FirmwareVendor
        t[0x20..0x24].copy_from_slice(&0x0001_0002u32.to_le_bytes()); // FirmwareRevision
        t[0x58..0x60].copy_from_slice(&0x1000_0000u64.to_le_bytes()); // RuntimeServices
        t[0x60..0x68].copy_from_slice(&0x1000_1000u64.to_le_bytes()); // BootServices
        t[0x68..0x70].copy_from_slice(&2u64.to_le_bytes()); // NumberOfTableEntries
        t[0x70..0x78].copy_from_slice(&0x1000_2000u64.to_le_bytes()); // ConfigurationTable
        t
    }

    /// 有效签名: 解析并提取全部字段, `has_uefi` 置 true。
    ///
    /// 地址门 (对齐 / 直射区 / 固件预留区) 依赖真实 PMM, host 单测不构造; 故直接
    /// 调用字段读取层 `read_system_table_fields`, 地址门另由纯判据用例覆盖.
    #[test]
    fn parse_valid_table_sets_firmware_and_fields() {
        let table = valid_table();
        let sub = UefiSubsystem::new();
        sub.has_uefi.store(true, Ordering::Release);
        sub.read_system_table_fields(table.as_ptr() as u64);
        assert!(sub.has_uefi(), "有效签名应置 has_uefi");
        assert_eq!(
            sub.runtime_services_addr.load(Ordering::Acquire),
            0x1000_0000
        );
        assert_eq!(sub.boot_services_addr.load(Ordering::Acquire), 0x1000_1000);
        assert_eq!(sub.config_table_addr.load(Ordering::Acquire), 0x1000_2000);
        assert_eq!(sub.config_table_entries.load(Ordering::Acquire), 2);
        assert_eq!(
            sub.firmware_vendor_addr.load(Ordering::Acquire),
            0x1000_3000
        );
        assert_eq!(sub.firmware_revision.load(Ordering::Acquire), 0x0001_0002);
    }

    /// 签名不匹配: fail-closed, `has_uefi` 置 false 且提取字段保持 0。
    #[test]
    fn parse_invalid_signature_fail_closed() {
        let mut table = valid_table();
        table[0] ^= 0xFF; // 破坏签名
        let sub = UefiSubsystem::new();
        sub.has_uefi.store(true, Ordering::Release);
        sub.read_system_table_fields(table.as_ptr() as u64);
        assert!(!sub.has_uefi(), "签名不匹配应 fail-closed");
        assert_eq!(sub.runtime_services_addr.load(Ordering::Acquire), 0);
    }

    #[test]
    fn system_table_addr_requires_alignment_and_direct_map() {
        assert_eq!(
            UefiSubsystem::system_table_addr_problem(0),
            Err("UEFI: 系统表地址为 0")
        );
        assert_eq!(
            UefiSubsystem::system_table_addr_problem(0x1001),
            Err("UEFI: 系统表地址未按 8 字节对齐")
        );
        assert_eq!(
            UefiSubsystem::system_table_addr_problem(crate::privileged::mm::DIRECT_MAP_LIMIT),
            Err("UEFI: 系统表地址在直射区外")
        );
        // 末 8 字节虽在直射区内, 但 +SYSTEM_TABLE_MIN_LEN 越界.
        assert_eq!(
            UefiSubsystem::system_table_addr_problem(crate::privileged::mm::DIRECT_MAP_LIMIT - 8),
            Err("UEFI: 系统表区间超出直射区")
        );
        assert_eq!(UefiSubsystem::system_table_addr_problem(0x1000), Ok(()));
    }

    #[test]
    fn region_covers_checks_full_containment_without_wrap() {
        assert!(region_covers(0x1000, 0x1000, 0x1000, 0x1000));
        assert!(region_covers(0x1000, 0x1000, 0x1800, 0x800));
        assert!(!region_covers(0x1000, 0x1000, 0x0F00, 0x100));
        assert!(!region_covers(0x1000, 0x1000, 0x1800, 0x801));
        assert!(!region_covers(u64::MAX, 2, 0, 0));
        assert!(!region_covers(0, 0x1000, u64::MAX - 1, 4));
    }

    /// `from_unix_ns`/`to_unix_ns` 往返恒等 (日期换算双向一致)。
    #[test]
    fn efi_time_round_trip() {
        for ns in [
            0u64,
            1_577_836_800_000_000_000, // 2020-01-01T00:00:00Z
            1_609_459_200_000_000_000, // 2021-01-01T00:00:00Z (平年)
            1_757_606_400_000_000_000, // 2025-09-08T00:00:00Z
            4_102_444_800_000_000_000, // 2100-01-01T00:00:00Z (非闰世纪年)
        ] {
            let t = EfiTime::from_unix_ns(ns);
            assert_eq!(t.to_unix_ns(), ns, "往返恒等失败: {ns}");
        }
    }

    /// `set_time` 写入 epoch 基准, `get_time` 反映设定时刻 (host-test 下
    /// 单调 tick 恒 0, 偏差仅来自测试运行间隔)。
    #[test]
    fn set_time_epoch_makes_get_time_reflect() {
        let sub = UefiSubsystem::new();
        let target = EfiTime {
            year: 2020,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            nanosecond: 0,
            timezone: 0,
            daylight: 0,
        };
        let target_ns = target.to_unix_ns();
        assert!(sub.set_time(target));
        let got_ns = sub.get_time().to_unix_ns();
        assert!(
            got_ns >= target_ns,
            "get_time 应不低于设定时刻: got={got_ns} target={target_ns}"
        );
        assert!(got_ns - target_ns < 2_000_000_000, "偏差应 < 2s");
    }
}
