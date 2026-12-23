//! 扁平设备树 (Flattened Device Tree, FDT/DTB) 最小解析器
//!
//! 为 aarch64 真机/SoC 移植提供运行时硬件探测能力: 从引导程序
//! (QEMU `-kernel` / U-Boot) 传入的 DTB 中提取内存 (memory)、串口 (UART)、
//! 中断控制器 (GICv3) 与引导器交接的线性帧缓冲 (`/chosen/simple-framebuffer`)
//! 的物理基址, 使内核无需硬编码 QEMU virt 内存映射即可在兼容的 aarch64 SoC
//! 上启动.
//!
//! 布局遵循 Devicetree Specification v0.4 (FDT 版本 17): 固定 40 字节头部 +
//! 结构块 (structure block) + 字符串块 (strings block). 结构块由大端 u32
//! token 与 4 字节对齐的负载组成.
//!
//! 本模块只解析内核启动所需的最小字段集, 不做设备树全量建模.
//!
//! SIMPLIFIED: 仅提取 memory / uart / gicv3 / simple-framebuffer 等启动资源,
//!   未实现 phandle 解引用 / interrupt-map / 按 device_type 批量枚举; 影响面:
//!   仅满足启动阶段硬件探测, 无法支撑通用驱动树枚举; 何时需扩展: 引入多 SoC
//!   驱动发现或需解析时钟/电源等依赖关系时.

use crate::privileged::boot::InitPath;
use crate::privileged::boot::cmdline::BootCmdline;
use crate::privileged::sync::OnceLock;

/// FDT 头部幻数 ("d00dfeed", 大端)
const FDT_MAGIC: u32 = 0xd00d_feed;

/// 结构块 token: 节点开始
const FDT_BEGIN_NODE: u32 = 1;
/// 结构块 token: 节点结束
const FDT_END_NODE: u32 = 2;
/// 结构块 token: 属性
const FDT_PROP: u32 = 3;
/// 结构块 token: 空操作 (可忽略)
const FDT_NOP: u32 = 4;
/// 结构块 token: 解析结束
const FDT_END: u32 = 9;

/// FDT 头部固定长度 (版本 17, 10 个 u32)
const FDT_HEADER_SIZE: usize = 40;

/// 头部字段偏移: 整棵树的字节数
const HDR_TOTALSIZE: usize = 4;
/// 头部字段偏移: 结构块起始
const HDR_OFF_STRUCT: usize = 8;
/// 头部字段偏移: 字符串块起始
const HDR_OFF_STRINGS: usize = 12;
/// 头部字段偏移: 字符串块长度
const HDR_SIZE_STRINGS: usize = 32;
/// 头部字段偏移: 结构块长度
const HDR_SIZE_STRUCT: usize = 36;

/// 设备树体积上限 (1 MiB, 防御恶意/畸形的 `totalsize` 触发超大切片)
const FDT_MAX_SIZE: usize = 1 << 20;

/// 解析节点深度上限 (防御畸形设备树造成的栈溢出)
const MAX_DEPTH: usize = 16;

/// 单元格数量上限 (address-cells / size-cells 的合理性上限)
const CELLS_MAX: u32 = 4;

/// 根节点深度 (根节点属性在 depth==1 时被读取)
const ROOT_DEPTH: usize = 1;

/// `GICv3` `reg` 属性中重分发器 (GICR) 所在条目序号 (条目 0 为分发器 GICD)
const GIC_REDIST_INDEX: usize = 1;

/// `/cpus` 下可枚举的 CPU 上限 (防御畸形设备树造成的越界写)
pub const CPU_MPIDR_MAX: usize = 8;

/// CPU 拓扑 (自 `/cpus/cpu@N/reg` 首条目提取的 MPIDR 列表)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTopology {
    /// 已枚举的 CPU 数量 (不超过 [`CPU_MPIDR_MAX`])
    pub count: u32,
    /// 各 CPU 的 MPIDR (仅前 `count` 项有效)
    pub mpidrs: [u64; CPU_MPIDR_MAX],
}

/// PSCI 调用通道 (conduit), 源自设备树 `/psci` 节点的 `method` 属性
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsciMethod {
    /// 经 `hvc` 指令调用 (QEMU virt 默认; PSCI 固件实现于 EL2)
    Hvc,
    /// 经 `smc` 指令调用 (多数真机; PSCI 固件实现于 EL3)
    Smc,
}

/// `/chosen/simple-framebuffer` 的像素格式 (设备树 format 属性)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimpleFbFormat {
    /// 16 位 5-6-5
    R5G6B5,
    /// 32 位值 A8B8G8R8 (小端内存 R-G-B-A)
    A8B8G8R8,
    /// 32 位值 X8R8G8B8 (小端内存 B-G-R-X)
    X8R8G8B8,
    /// 32 位值 A8R8G8B8 (小端内存 B-G-R-A)
    A8R8G8B8,
    /// 24 位 R-G-B
    R8G8B8,
    /// 24 位 B-G-R
    B8G8R8,
}

impl SimpleFbFormat {
    /// 每像素字节数
    #[must_use]
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::R5G6B5 => 2,
            Self::A8B8G8R8 | Self::X8R8G8B8 | Self::A8R8G8B8 => 4,
            Self::R8G8B8 | Self::B8G8R8 => 3,
        }
    }
}

/// 引导器已设置好的线性帧缓冲 (`/chosen/simple-framebuffer`)
///
/// 内核只消费该描述并绘制, 不初始化显示控制器; 这与 Linux
/// `simple-framebuffer` / U-Boot 的交接模型一致.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimpleFramebuffer {
    /// 显存物理起始地址
    pub addr: u64,
    /// 设备树 `reg` 声明的区域大小 (可能大于实际扫描区)
    pub reg_size: u64,
    /// 水平像素数
    pub width: u32,
    /// 垂直像素数
    pub height: u32,
    /// 每行字节数
    pub stride: u32,
    /// 像素格式
    pub format: SimpleFbFormat,
}

impl SimpleFramebuffer {
    /// 实际扫描区字节数 (`stride * height`)
    #[must_use]
    pub const fn size(self) -> u64 {
        self.stride as u64 * self.height as u64
    }
}

/// 启动阶段从设备树提取的硬件资源物理基址
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DtbInfo {
    /// 物理内存 (DRAM) 起始地址
    pub memory_base: u64,
    /// 物理内存 (DRAM) 字节大小
    pub memory_size: u64,
    /// UART 寄存器基址
    pub uart_base: Option<u64>,
    /// `GICv3` 分发器 (GICD) 基址
    pub gic_dist_base: Option<u64>,
    /// `GICv3` 重分发器 (GICR) 基址
    pub gic_redist_base: Option<u64>,
    /// PL031 RTC 寄存器基址 (兼容 `arm,pl031`)
    pub rtc_base: Option<u64>,
    /// 引导器给出的墙钟 epoch 提示 (`edgine,rtc-epoch` 或
    /// `bootargs` 中的 `edgine.rtc_epoch=SECONDS`); 用于 RTC 未初始化平台
    pub rtc_epoch_hint: Option<u64>,
    /// 引导器 `bootargs` 中的 `rdinit=` PID 1 路径; 无该键时为 `None`
    pub init_path: Option<InitPath>,
    /// 引导器 `/chosen/bootargs` 原始字节; 无该属性时为 `None`
    ///
    /// 与 `init_path` 来自同一次 `bootargs` 读取: 原文供 `/proc/cmdline` 使用,
    /// 不再从解析结果反推 (PF-11)。
    pub cmdline: Option<BootCmdline>,
    /// CPU 拓扑 (`/cpus` 节点); 无该节点或解析失败时为 `None`
    pub cpus: Option<CpuTopology>,
    /// PSCI conduit (`/psci` 节点 `method` 属性); 无该节点或无法识别时为 `None`
    pub psci_method: Option<PsciMethod>,
    /// `/chosen` 节点 `linux,initrd-start` (大端单元格解码); 无该属性时 `None`
    pub initrd_start: Option<u64>,
    /// `/chosen` 节点 `linux,initrd-end`; 无该属性时 `None`
    pub initrd_end: Option<u64>,
    /// `/chosen/simple-framebuffer` 描述; 无该节点或属性不完整时 `None`
    pub framebuffer: Option<SimpleFramebuffer>,
}

/// 引导阶段解析出的帧缓冲描述 (供 `display_init` 在 PMM 初始化后消费)
static FRAMEBUFFER: OnceLock<SimpleFramebuffer> = OnceLock::new();

/// 发布引导器交接的帧缓冲描述; 仅首次写入生效
pub fn set_framebuffer(fb: SimpleFramebuffer) {
    let _ = FRAMEBUFFER.set(fb);
}

/// 获取引导器交接的帧缓冲描述; 未发布时返回 `None`
#[must_use]
pub fn framebuffer() -> Option<SimpleFramebuffer> {
    FRAMEBUFFER.get().copied()
}

/// 解析 DTB 二进制块, 失败时返回 `None`
///
/// 仅当幻数、头部长度与各块边界全部合法时返回结果; 任何越界或截断
/// 都被视为无效设备树. 返回的 `DtbInfo` 中未发现的资源保持 `None`.
#[must_use]
pub fn parse(blob: &[u8]) -> Option<DtbInfo> {
    let mut parser = Parser::new(blob)?;
    parser.run()
}

/// 从 FDT 头部前缀解出整棵树的字节数
///
/// 调用方往往只能先拿到一个短切片 (头部), 需据此得知完整 blob 长度后再构造
/// 完整切片. 校验幻数与 `totalsize` 合理性 (不小于头部, 不超过 `FDT_MAX_SIZE`).
#[must_use]
pub fn decode_header_prefix(header: &[u8]) -> Option<usize> {
    if read_be32(header, 0)? != FDT_MAGIC {
        return None;
    }
    let totalsize = read_be32(header, HDR_TOTALSIZE)? as usize;
    if !(FDT_HEADER_SIZE..=FDT_MAX_SIZE).contains(&totalsize) {
        return None;
    }
    Some(totalsize)
}

/// 启动阶段探测到的 CPU 拓扑 (由引导路径在 DTB 解析后写入, 供 SMP 次核启动消费)
static CPU_TOPOLOGY: OnceLock<CpuTopology> = OnceLock::new();

/// 保存启动阶段探测到的 CPU 拓扑 (仅引导阶段调用一次, 重复写入被忽略)
pub fn set_cpu_topology(topology: CpuTopology) {
    let _ = CPU_TOPOLOGY.set(topology);
}

/// 读取启动阶段探测到的 CPU 拓扑; 未探测到时返回 `None`
pub fn cpu_topology() -> Option<CpuTopology> {
    CPU_TOPOLOGY.get().copied()
}

/// 启动阶段探测到的 PSCI conduit (由引导路径在 DTB 解析后写入, 供 PSCI 调用分派)
static PSCI_METHOD: OnceLock<PsciMethod> = OnceLock::new();

/// 保存启动阶段探测到的 PSCI conduit (仅引导阶段调用一次, 重复写入被忽略)
pub fn set_psci_method(method: PsciMethod) {
    let _ = PSCI_METHOD.set(method);
}

/// 读取启动阶段探测到的 PSCI conduit; 未探测到时返回 `None` (调用方自行回退)
pub fn psci_method() -> Option<PsciMethod> {
    PSCI_METHOD.get().copied()
}

/// 启动阶段探测到的 PL031 RTC 物理基址
static RTC_BASE: OnceLock<u64> = OnceLock::new();

/// 保存启动阶段探测到的 PL031 RTC 基址 (仅引导阶段写入一次, 重复写入被忽略)
pub fn set_rtc_base(base: u64) {
    let _ = RTC_BASE.set(base);
}

/// 读取启动阶段探测到的 PL031 RTC 基址; 未探测到时返回 `None`
#[must_use]
pub fn rtc_base() -> Option<u64> {
    RTC_BASE.get().copied()
}

/// 引导器给出的墙钟 epoch 提示 (仅供 RTC 未初始化的平台回退)
static RTC_EPOCH_HINT: OnceLock<u64> = OnceLock::new();

/// 保存引导器给出的墙钟 epoch 提示
pub fn set_rtc_epoch_hint(epoch: u64) {
    let _ = RTC_EPOCH_HINT.set(epoch);
}

/// 读取引导器给出的墙钟 epoch 提示; 未提供时返回 `None`
#[must_use]
pub fn rtc_epoch_hint() -> Option<u64> {
    RTC_EPOCH_HINT.get().copied()
}

/// 引导器 `bootargs` 中的 `rdinit=` 路径 (启动期写一次)
static INIT_PATH: OnceLock<InitPath> = OnceLock::new();

/// 持久化 `bootargs` 解析出的 `rdinit=` 路径; 未提供时保持空
pub fn set_init_path(path: Option<InitPath>) {
    if let Some(path) = path {
        // 忽略理由：启动期一次性写入；重复写入保留首个引导器值。
        let _ = INIT_PATH.set(path);
    }
}

/// 读取 `rdinit=` 路径; 未提供时返回 `None`
#[must_use]
pub fn init_path() -> Option<InitPath> {
    INIT_PATH.get().copied()
}

/// 从 `bootargs` 中解析 `edgine.rtc_epoch=SECONDS`
///
/// 只接受十进制数字并以空格/NUL 结束; 非法值返回 `None`.
#[must_use]
fn parse_epoch_hint(bootargs: &[u8]) -> Option<u64> {
    const KEY: &[u8] = b"edgine.rtc_epoch=";
    let mut idx = 0;
    while idx + KEY.len() <= bootargs.len() {
        let window = bootargs.get(idx..idx + KEY.len())?;
        if window == KEY {
            let mut value = 0u64;
            let mut digits = 0;
            for byte in bootargs.get(idx + KEY.len()..)? {
                if byte.is_ascii_digit() {
                    value = value
                        .checked_mul(10)?
                        .checked_add(u64::from(*byte - b'0'))?;
                    digits += 1;
                    continue;
                }
                let terminated = matches!(byte, b' ' | b'\t' | b'\0');
                return (digits > 0 && terminated).then_some(value);
            }
            return (digits > 0).then_some(value);
        }
        idx += 1;
    }
    None
}

/// 启动阶段从 `/chosen` 解析到的 initrd 物理区 (base, size); 供引导路径转交内核
static INITRD_REGION: OnceLock<(u64, u64)> = OnceLock::new();

/// 保存启动阶段探测到的 initrd 物理区 (仅引导阶段写入一次, 重复写入被忽略)
pub fn set_initrd_region(base: u64, size: u64) {
    // 忽略理由：启动期一次性写入；重复调用保留首个引导协议值。
    let _ = INITRD_REGION.set((base, size));
}

/// 读取启动阶段探测到的 initrd 物理区; 未探测到时返回 `None`
#[must_use]
pub fn initrd_region() -> Option<(u64, u64)> {
    INITRD_REGION.get().copied()
}

/// 设备树 `/memory` 节点报告的主 DRAM 物理区 (base, size); 供 BootInfo/PMM 消费.
static MEMORY_REGION: OnceLock<(u64, u64)> = OnceLock::new();

/// 保存 `/memory` 报告的物理 RAM 区 (仅引导阶段写入一次, 重复写入被忽略).
///
/// `/memory` 可能有多条, 本内核只管理**第一条** `device_type = "memory"` 的节点;
/// 多节点内存热插拔属后续工程, 此处不静默合并成一段.
pub fn set_memory_region(base: u64, size: u64) {
    let _ = MEMORY_REGION.set((base, size));
}

/// 读取 `/memory` 报告的物理 RAM 区; 无 DTB 或节点缺失时返回 `None`.
#[must_use]
pub fn memory_region() -> Option<(u64, u64)> {
    MEMORY_REGION.get().copied()
}

/// 设备树 blob 自身占用的物理区 (base, size); 供 PMM 早期预留登记
static DTB_REGION: OnceLock<(u64, u64)> = OnceLock::new();

/// 保存设备树 blob 自身的物理区 (仅引导阶段写入一次, 重复写入被忽略).
///
/// DTB 由引导器放在它自选的地址上, 与内核固定布局无协商; 登记后由 PMM 早期预留表
/// 统一置位, 防止被当空闲页分配出去. DTB 在 PMM 存在之前就已解析完并持久化了
/// 拓扑/PSCI/initrd 三项, 故只预留不搬移.
pub fn set_dtb_region(base: u64, size: u64) {
    let _ = DTB_REGION.set((base, size));
}

/// 读取设备树 blob 自身的物理区; 未探测到时返回 `None`
#[must_use]
pub fn dtb_region() -> Option<(u64, u64)> {
    DTB_REGION.get().copied()
}

/// 解码 DTB 单元格值 (大端): 4 字节 = 1 cell (u32), 8 字节 = 2 cells (u64).
fn decode_be_cells(value: &[u8]) -> Option<u64> {
    match value.len() {
        4 => Some(u64::from(read_be32(value, 0)?)),
        8 => {
            let hi = u64::from(read_be32(value, 0)?);
            let lo = u64::from(read_be32(value, 4)?);
            Some(hi << 32 | lo)
        }
        _ => None,
    }
}

/// 单个节点的属性切片集合 (仅在节点结束时用于资源识别)
#[derive(Debug, Clone, Copy, Default)]
struct NodeScan<'a> {
    name: &'a [u8],
    compatible: &'a [u8],
    device_type: &'a [u8],
    reg: &'a [u8],
    /// 该节点是否为 `/chosen` 的直接子节点
    is_chosen_child: bool,
    /// `simple-framebuffer` 的 `width` 属性
    width: Option<u32>,
    /// `simple-framebuffer` 的 `height` 属性
    height: Option<u32>,
    /// `simple-framebuffer` 的 `stride` 属性
    stride: Option<u32>,
    /// `simple-framebuffer` 的 `format` 属性 (NUL 结尾字符串)
    format: &'a [u8],
}

/// FDT 解析器状态
struct Parser<'a> {
    blob: &'a [u8],
    struct_cur: usize,
    struct_end: usize,
    strings: &'a [u8],
    addr_cells: u32,
    size_cells: u32,
    stack: [NodeScan<'a>; MAX_DEPTH],
    depth: usize,
    info: DtbInfo,
    /// `/cpus` 节点自身属性所在深度 (0 = 尚未遇到 `/cpus`)
    cpus_depth: usize,
    /// `/cpus` 节点的 `#address-cells` (决定 `cpu@N` 的 `reg` 解码宽度)
    cpus_addr_cells: u32,
    /// `/psci` 节点自身属性所在深度 (0 = 尚未遇到 `/psci`)
    psci_depth: usize,
    /// `/chosen` 节点自身属性所在深度 (0 = 尚未遇到 `/chosen`)
    chosen_depth: usize,
    /// 已枚举的 CPU 数量
    cpus_count: u32,
    /// 已枚举的 CPU MPIDR
    cpus_mpidrs: [u64; CPU_MPIDR_MAX],
}

impl<'a> Parser<'a> {
    /// 校验头部并构造解析器
    fn new(blob: &'a [u8]) -> Option<Self> {
        if blob.len() < FDT_HEADER_SIZE {
            return None;
        }
        if read_be32(blob, 0)? != FDT_MAGIC {
            return None;
        }
        let totalsize = read_be32(blob, HDR_TOTALSIZE)? as usize;
        if totalsize > blob.len() {
            return None;
        }
        let struct_off = read_be32(blob, HDR_OFF_STRUCT)? as usize;
        let strings_off = read_be32(blob, HDR_OFF_STRINGS)? as usize;
        let struct_len = read_be32(blob, HDR_SIZE_STRUCT)? as usize;
        let strings_len = read_be32(blob, HDR_SIZE_STRINGS)? as usize;

        let struct_end = struct_off.checked_add(struct_len)?;
        let strings_end = strings_off.checked_add(strings_len)?;
        if struct_end > totalsize || strings_end > totalsize {
            return None;
        }
        let strings = blob.get(strings_off..strings_end)?;

        Some(Self {
            blob,
            struct_cur: struct_off,
            struct_end,
            strings,
            addr_cells: 2,
            size_cells: 2,
            stack: [NodeScan::default(); MAX_DEPTH],
            depth: 0,
            info: DtbInfo {
                memory_base: 0,
                memory_size: 0,
                uart_base: None,
                gic_dist_base: None,
                gic_redist_base: None,
                rtc_base: None,
                rtc_epoch_hint: None,
                init_path: None,
                cmdline: None,
                cpus: None,
                psci_method: None,
                initrd_start: None,
                initrd_end: None,
                framebuffer: None,
            },
            cpus_depth: 0,
            cpus_addr_cells: 0,
            psci_depth: 0,
            chosen_depth: 0,
            cpus_count: 0,
            cpus_mpidrs: [0; CPU_MPIDR_MAX],
        })
    }

    /// 遍历结构块直至 `FDT_END`
    fn run(&mut self) -> Option<DtbInfo> {
        loop {
            match self.read_struct_u32()? {
                FDT_BEGIN_NODE => self.begin_node()?,
                FDT_END_NODE => self.end_node()?,
                FDT_PROP => self.read_property()?,
                FDT_NOP => {}
                FDT_END => break,
                _ => return None,
            }
        }
        // 仅在确实枚举到 `/cpus` 下的 CPU 节点时回填拓扑 (否则保持 None 供回退)
        if self.cpus_depth != 0 && self.cpus_count > 0 {
            self.info.cpus = Some(CpuTopology {
                count: self.cpus_count,
                mpidrs: self.cpus_mpidrs,
            });
        }
        Some(self.info)
    }

    /// 读取结构块内一个大端 u32, 并前移游标
    fn read_struct_u32(&mut self) -> Option<u32> {
        let next = self.struct_cur.checked_add(4)?;
        if next > self.struct_end {
            return None;
        }
        let value = read_be32(self.blob, self.struct_cur)?;
        self.struct_cur = next;
        Some(value)
    }

    /// 读取结构块内以 NUL 结尾的字符串 (节点名), 游标按 4 字节对齐前移
    fn read_cstr_struct(&mut self) -> Option<&'a [u8]> {
        let start = self.struct_cur;
        let mut idx = start;
        while idx < self.struct_end {
            if self.blob.get(idx).copied()? == 0 {
                let name = self.blob.get(start..idx)?;
                let next = align4(idx.checked_add(1)?)?;
                if next > self.struct_end {
                    return None;
                }
                self.struct_cur = next;
                return Some(name);
            }
            idx = idx.checked_add(1)?;
        }
        None
    }

    /// 处理 `FDT_BEGIN_NODE`: 压入新节点帧
    fn begin_node(&mut self) -> Option<()> {
        if self.depth >= MAX_DEPTH {
            return None;
        }
        let name = self.read_cstr_struct()?;
        // 只有 `/chosen` 的直接子节点才算帧缓冲候选; 单看深度会把 `/soc/fb@...`
        // 这类任意二级节点误判成 chosen 子节点.
        let parent_is_chosen = self.depth > 0 && self.stack[self.depth - 1].name == b"chosen";
        // 识别根的 `/cpus` 节点: 其自身 `#address-cells` 决定 `cpu@N` 的 reg 宽度
        if self.depth == ROOT_DEPTH && name == b"cpus" {
            self.cpus_depth = self.depth + 1;
        }
        // 识别根的 `/psci` 节点: 其 `method` 属性决定 PSCI 调用通道
        if self.depth == ROOT_DEPTH && name == b"psci" {
            self.psci_depth = self.depth + 1;
        }
        // 识别根的 `/chosen` 节点: 其 `linux,initrd-start/end` 交出 initrd 物理区
        if self.depth == ROOT_DEPTH && name == b"chosen" {
            self.chosen_depth = self.depth + 1;
        }
        self.stack[self.depth] = NodeScan {
            name,
            compatible: &[],
            device_type: &[],
            reg: &[],
            is_chosen_child: self.chosen_depth != 0
                && self.depth == self.chosen_depth
                && parent_is_chosen,
            width: None,
            height: None,
            stride: None,
            format: &[],
        };
        self.depth += 1;
        Some(())
    }

    /// 处理 `FDT_END_NODE`: 弹出节点帧并识别资源
    fn end_node(&mut self) -> Option<()> {
        if self.depth == 0 {
            return None;
        }
        self.depth -= 1;
        let scan = self.stack[self.depth];
        self.record_node(&scan);
        Some(())
    }

    /// 处理 `FDT_PROP`: 记录节点属性, 或采样根节点的单元格数量
    fn read_property(&mut self) -> Option<()> {
        let len = self.read_struct_u32()? as usize;
        let name_off = self.read_struct_u32()? as usize;
        let value_start = self.struct_cur;
        let value_end = value_start.checked_add(len)?;
        if value_end > self.struct_end {
            return None;
        }
        let value = self.blob.get(value_start..value_end)?;
        let padded = align4(value_end)?;
        if padded > self.struct_end {
            return None;
        }
        self.struct_cur = padded;

        let name = cstr_at(self.strings, name_off)?;

        // 根节点的 #address-cells / #size-cells 决定子节点 reg 的解码宽度
        if self.depth == ROOT_DEPTH {
            if name == b"#address-cells" {
                self.addr_cells = read_be32(value, 0)?;
                return Some(());
            }
            if name == b"#size-cells" {
                self.size_cells = read_be32(value, 0)?;
                return Some(());
            }
        }

        // `/cpus` 节点自身的 #address-cells 决定 `cpu@N` 的 reg 解码宽度
        if self.cpus_depth != 0 && self.depth == self.cpus_depth && name == b"#address-cells" {
            self.cpus_addr_cells = read_be32(value, 0)?;
            return Some(());
        }

        // `/psci` 节点的 `method` 属性 (字符串) 决定 PSCI 调用通道
        if self.psci_depth != 0 && self.depth == self.psci_depth && name == b"method" {
            if self.info.psci_method.is_none() {
                self.info.psci_method = decode_psci_method(value);
            }
            return Some(());
        }

        // `/chosen` 节点的 initrd 物理区 (大端单元格: 4 或 8 字节)
        if self.chosen_depth != 0 && self.depth == self.chosen_depth {
            if name == b"linux,initrd-start" {
                self.info.initrd_start = decode_be_cells(value);
                return Some(());
            }
            if name == b"linux,initrd-end" {
                self.info.initrd_end = decode_be_cells(value);
                return Some(());
            }
            if name == b"edgine,rtc-epoch" {
                self.info.rtc_epoch_hint = decode_be_cells(value).filter(|v| *v > 0);
                return Some(());
            }
            if name == b"bootargs" {
                if let Some(epoch) = parse_epoch_hint(value) {
                    self.info.rtc_epoch_hint = Some(epoch);
                }
                self.info.init_path = InitPath::parse_cmdline(value);
                // PF-11: 同一份 `bootargs` 原文留一份快照, 供 `/proc/cmdline`.
                self.info.cmdline = Some(BootCmdline::from_bytes(value));
                return Some(());
            }
        }

        let idx = self.depth.checked_sub(1)?;
        let scan = self.stack.get_mut(idx)?;
        if name == b"compatible" {
            scan.compatible = value;
        } else if name == b"device_type" {
            scan.device_type = value;
        } else if name == b"reg" {
            scan.reg = value;
        } else if name == b"width" {
            scan.width = read_be32(value, 0);
        } else if name == b"height" {
            scan.height = read_be32(value, 0);
        } else if name == b"stride" {
            scan.stride = read_be32(value, 0);
        } else if name == b"format" {
            scan.format = value;
        }
        Some(())
    }

    /// 依据节点属性识别并记录内存/UART/GICv3 资源
    fn record_node(&mut self, scan: &NodeScan<'a>) {
        // `/cpus/cpu@N`: 记录 reg 首条目为 MPIDR; 缺属性/解析失败时回退 QEMU virt 约定 (Aff0 = 索引)
        // SIMPLIFIED: CPU 枚举上限 CPU_MPIDR_MAX(=8), 超出不记录; 影响面: 仅覆盖 ≤8 核;
        //   何时需扩展: 大核数 SoC 需改为动态/分页存储.
        if self.cpus_depth != 0 && self.depth == self.cpus_depth && node_name_is(scan.name, b"cpu")
        {
            if (self.cpus_count as usize) < CPU_MPIDR_MAX {
                let index = u64::from(self.cpus_count);
                let mpidr = if self.cpus_addr_cells == 0 {
                    index
                } else {
                    read_be_cells(scan.reg, 0, self.cpus_addr_cells as usize).unwrap_or(index)
                };
                self.cpus_mpidrs[self.cpus_count as usize] = mpidr;
                self.cpus_count += 1;
            }
            return;
        }

        // `/chosen/simple-framebuffer`: 引导器已设好显示控制器并留下线性帧缓冲.
        // 只消费描述, 不初始化硬件.
        if self.info.framebuffer.is_none()
            && scan.is_chosen_child
            && cstr_list_contains(scan.compatible, b"simple-framebuffer")
        {
            self.info.framebuffer =
                parse_simple_framebuffer(scan, self.addr_cells, self.size_cells);
            return;
        }

        if self.info.memory_size == 0
            && (scan.device_type == b"memory" || node_name_is(scan.name, b"memory"))
        {
            if let Some((base, size)) = decode_reg(scan.reg, self.addr_cells, self.size_cells, 0) {
                self.info.memory_base = base;
                self.info.memory_size = size;
            }
            return;
        }

        if self.info.uart_base.is_none() && cstr_list_contains(scan.compatible, b"arm,pl011") {
            if let Some((base, _)) = decode_reg(scan.reg, self.addr_cells, self.size_cells, 0) {
                self.info.uart_base = Some(base);
            }
            return;
        }

        if self.info.rtc_base.is_none() && cstr_list_contains(scan.compatible, b"arm,pl031") {
            if let Some((base, _)) = decode_reg(scan.reg, self.addr_cells, self.size_cells, 0) {
                self.info.rtc_base = Some(base);
            }
            return;
        }

        if self.info.gic_dist_base.is_none() && cstr_list_contains(scan.compatible, b"arm,gic-v3") {
            if let Some((dist, _)) = decode_reg(scan.reg, self.addr_cells, self.size_cells, 0) {
                self.info.gic_dist_base = Some(dist);
            }
            if let Some((redist, _)) =
                decode_reg(scan.reg, self.addr_cells, self.size_cells, GIC_REDIST_INDEX)
            {
                self.info.gic_redist_base = Some(redist);
            }
        }
    }
}

/// 读取大端 u32, 越界返回 `None`
fn read_be32(buf: &[u8], offset: usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(offset..end)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

/// 向上对齐到 4 字节边界
fn align4(value: usize) -> Option<usize> {
    value.checked_add(3).map(|v| v & !3)
}

/// 从字符串块中按偏移读取以 NUL 结尾的字符串
fn cstr_at(strings: &[u8], offset: usize) -> Option<&[u8]> {
    let rest = strings.get(offset..)?;
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    Some(&rest[..end])
}

/// 解析 `/psci` 节点的 `method` 字符串属性为 [`PsciMethod`]
///
/// 属性值为 NUL 结尾字符串 (`"hvc"` / `"smc"`); 其他取值返回 `None`.
fn decode_psci_method(value: &[u8]) -> Option<PsciMethod> {
    let method = cstr_at(value, 0)?;
    if method == b"hvc" {
        Some(PsciMethod::Hvc)
    } else if method == b"smc" {
        Some(PsciMethod::Smc)
    } else {
        None
    }
}

/// 解析 `/chosen/simple-framebuffer` 的 `format` 属性
fn decode_simple_fb_format(value: &[u8]) -> Option<SimpleFbFormat> {
    match cstr_at(value, 0)? {
        b"r5g6b5" => Some(SimpleFbFormat::R5G6B5),
        b"a8b8g8r8" | b"x8b8g8r8" => Some(SimpleFbFormat::A8B8G8R8),
        b"x8r8g8b8" => Some(SimpleFbFormat::X8R8G8B8),
        b"a8r8g8b8" => Some(SimpleFbFormat::A8R8G8B8),
        b"r8g8b8" => Some(SimpleFbFormat::R8G8B8),
        b"b8g8r8" => Some(SimpleFbFormat::B8G8R8),
        _ => None,
    }
}

/// 从 `/chosen/simple-framebuffer` 节点提取并校验帧缓冲描述
///
/// 必需属性: `reg` / `width` / `height` / `stride` / `format`; 区域必须覆盖
/// `stride * height`, 且 `stride` 不小于一行像素的紧凑宽度. 任一不满足即
/// fail-closed 返回 `None`, 避免把错误区域当显存写入.
fn parse_simple_framebuffer(
    scan: &NodeScan<'_>,
    addr_cells: u32,
    size_cells: u32,
) -> Option<SimpleFramebuffer> {
    let (addr, reg_size) = decode_reg(scan.reg, addr_cells, size_cells, 0)?;
    let width = scan.width?;
    let height = scan.height?;
    let stride = scan.stride?;
    let format = decode_simple_fb_format(scan.format)?;
    if addr == 0 || reg_size == 0 || width == 0 || height == 0 || stride == 0 {
        return None;
    }
    let min_stride = width.checked_mul(format.bytes_per_pixel())?;
    if stride < min_stride {
        return None;
    }
    let size = u64::from(stride).checked_mul(u64::from(height))?;
    if reg_size < size {
        return None;
    }
    Some(SimpleFramebuffer {
        addr,
        reg_size,
        width,
        height,
        stride,
        format,
    })
}

/// 判断以 NUL 分隔的字符串列表中是否包含目标字符串
fn cstr_list_contains(list: &[u8], needle: &[u8]) -> bool {
    let mut rest = list;
    while !rest.is_empty() {
        let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        if &rest[..end] == needle {
            return true;
        }
        if end >= rest.len() {
            return false;
        }
        rest = &rest[end + 1..];
    }
    false
}

/// 判断节点名 (忽略 `@` 后的单元地址) 是否等于目标名
fn node_name_is(name: &[u8], target: &[u8]) -> bool {
    let base = name
        .iter()
        .position(|&b| b == b'@')
        .map_or(name, |idx| &name[..idx]);
    base == target
}

/// 按大端读取指定起始单元格处的连续 `count` 个 32 位单元格, 拼接为 u64
fn read_be_cells(buf: &[u8], start_cell: usize, count: usize) -> Option<u64> {
    let mut value: u64 = 0;
    for i in 0..count {
        let cell = start_cell.checked_add(i)?;
        let word = read_be32(buf, cell.checked_mul(4)?)?;
        value = (value << 32) | u64::from(word);
    }
    Some(value)
}

/// 解码 `reg` 属性第 `index` 个条目为 (基址, 长度)
///
/// 条目宽度由父节点 (`addr_cells` + `size_cells`) 决定.
fn decode_reg(reg: &[u8], addr_cells: u32, size_cells: u32, index: usize) -> Option<(u64, u64)> {
    if addr_cells == 0 || size_cells == 0 || addr_cells > CELLS_MAX || size_cells > CELLS_MAX {
        return None;
    }
    let entry_cells = addr_cells.checked_add(size_cells)? as usize;
    let start_cell = index.checked_mul(entry_cells)?;
    let base = read_be_cells(reg, start_cell, addr_cells as usize)?;
    let size_start = start_cell.checked_add(addr_cells as usize)?;
    let size = read_be_cells(reg, size_start, size_cells as usize)?;
    Some((base, size))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// 测试用 FDT 构造器 (扁平化结构块 + 字符串块)
    struct BlobBuilder {
        block: Vec<u8>,
        strings: Vec<u8>,
    }

    impl BlobBuilder {
        fn new() -> Self {
            Self {
                block: Vec::new(),
                strings: Vec::new(),
            }
        }

        fn push_token(&mut self, token: u32) {
            self.block.extend_from_slice(&token.to_be_bytes());
        }

        fn begin_node(&mut self, name: &str) {
            self.push_token(FDT_BEGIN_NODE);
            self.block.extend_from_slice(name.as_bytes());
            self.block.push(0);
            while self.block.len() % 4 != 0 {
                self.block.push(0);
            }
        }

        fn end_node(&mut self) {
            self.push_token(FDT_END_NODE);
        }

        fn prop(&mut self, name: &str, value: &[u8]) {
            let name_off = self.strings.len();
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);

            self.push_token(FDT_PROP);
            self.block
                .extend_from_slice(&(value.len() as u32).to_be_bytes());
            self.block
                .extend_from_slice(&(name_off as u32).to_be_bytes());
            self.block.extend_from_slice(value);
            while self.block.len() % 4 != 0 {
                self.block.push(0);
            }
        }

        fn prop_u32(&mut self, name: &str, value: u32) {
            self.prop(name, &value.to_be_bytes());
        }

        fn prop_cells(&mut self, name: &str, cells: &[u32]) {
            let mut bytes = Vec::with_capacity(cells.len() * 4);
            for cell in cells {
                bytes.extend_from_slice(&cell.to_be_bytes());
            }
            self.prop(name, &bytes);
        }

        /// 收尾: 追加 FDT_END 并拼装为完整 blob
        fn finish(mut self) -> Vec<u8> {
            self.push_token(FDT_END);

            let struct_off = FDT_HEADER_SIZE;
            let struct_len = self.block.len();
            let strings_off = struct_off + struct_len;
            let strings_len = self.strings.len();
            let totalsize = strings_off + strings_len;

            let mut blob = Vec::with_capacity(totalsize);
            blob.extend_from_slice(&FDT_MAGIC.to_be_bytes());
            blob.extend_from_slice(&(totalsize as u32).to_be_bytes());
            blob.extend_from_slice(&(struct_off as u32).to_be_bytes());
            blob.extend_from_slice(&(strings_off as u32).to_be_bytes());
            blob.extend_from_slice(&0u32.to_be_bytes()); // off_mem_rsvmap
            blob.extend_from_slice(&17u32.to_be_bytes()); // version
            blob.extend_from_slice(&16u32.to_be_bytes()); // last_comp_version
            blob.extend_from_slice(&0u32.to_be_bytes()); // boot_cpuid_phys
            blob.extend_from_slice(&(strings_len as u32).to_be_bytes());
            blob.extend_from_slice(&(struct_len as u32).to_be_bytes());
            blob.extend_from_slice(&self.block);
            blob.extend_from_slice(&self.strings);
            blob
        }
    }

    /// 构造 QEMU virt 风格的设备树 blob
    fn qemu_virt_blob() -> Vec<u8> {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);

        b.begin_node("memory@40000000");
        b.prop("device_type", b"memory\0");
        b.prop_cells("reg", &[0, 0x4000_0000, 0, 0x2000_0000]);
        b.end_node();

        b.begin_node("pl011@9000000");
        b.prop("compatible", b"arm,pl011\0arm,primecell\0");
        b.prop_cells("reg", &[0, 0x0900_0000, 0, 0x1000]);
        b.end_node();

        b.begin_node("intc@8000000");
        b.prop("compatible", b"arm,gic-v3\0");
        b.prop_cells(
            "reg",
            &[0, 0x0800_0000, 0, 0x1_0000, 0, 0x080A_0000, 0, 0x2_0000],
        );
        b.end_node();

        b.begin_node("rtc@9010000");
        b.prop("compatible", b"arm,pl031\0arm,primecell\0");
        b.prop_cells("reg", &[0, 0x0901_0000, 0, 0x1000]);
        b.end_node();

        b.begin_node("psci");
        b.prop("compatible", b"arm,psci-1.0\0arm,psci-0.2\0");
        b.prop("method", b"hvc\0");
        b.end_node();

        b.begin_node("chosen");
        b.prop(
            "bootargs",
            b"console=ttyAMA0 edgine.rtc_epoch=1795700000 rdinit=/opt/edgine-test/bin/init-test quiet\0",
        );
        b.end_node();

        b.end_node();
        b.finish()
    }

    #[test]
    fn parse_qemu_virt_extracts_resources() {
        let info = parse(&qemu_virt_blob()).expect("valid blob");
        assert_eq!(info.memory_base, 0x4000_0000);
        assert_eq!(info.memory_size, 0x2000_0000);
        assert_eq!(info.uart_base, Some(0x0900_0000));
        assert_eq!(info.gic_dist_base, Some(0x0800_0000));
        assert_eq!(info.gic_redist_base, Some(0x080A_0000));
        assert_eq!(info.rtc_base, Some(0x0901_0000));
        assert_eq!(info.rtc_epoch_hint, Some(1_795_700_000));
        let init_path = info.init_path.expect("rdinit path");
        assert_eq!(init_path.as_str(), "/opt/edgine-test/bin/init-test");
        assert_eq!(info.psci_method, Some(PsciMethod::Hvc));
    }

    #[test]
    fn parse_only_root_yields_defaults() {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.end_node();
        let info = parse(&b.finish()).expect("valid blob");
        assert_eq!(info.memory_size, 0);
        assert_eq!(info.uart_base, None);
        assert_eq!(info.gic_dist_base, None);
        assert_eq!(info.gic_redist_base, None);
        assert_eq!(info.psci_method, None);
    }

    /// 构造带 `/psci { method = <method> }` 的最小设备树
    fn psci_blob(method: &[u8]) -> Vec<u8> {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.begin_node("psci");
        b.prop("method", method);
        b.end_node();
        b.end_node();
        b.finish()
    }

    #[test]
    fn parse_psci_method_smc() {
        let info = parse(&psci_blob(b"smc\0")).expect("valid blob");
        assert_eq!(info.psci_method, Some(PsciMethod::Smc));
    }

    #[test]
    fn parse_psci_method_unknown_is_none() {
        let info = parse(&psci_blob(b"hyp\0")).expect("valid blob");
        assert_eq!(info.psci_method, None);
    }

    #[test]
    fn parse_memory_without_device_type() {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("memory@80000000");
        b.prop_cells("reg", &[0, 0x8000_0000, 0, 0x4000_0000]);
        b.end_node();
        b.end_node();
        let info = parse(&b.finish()).expect("valid blob");
        assert_eq!(info.memory_base, 0x8000_0000);
        assert_eq!(info.memory_size, 0x4000_0000);
    }

    #[test]
    fn parse_rejects_bad_magic() {
        let mut blob = qemu_virt_blob();
        blob[0] = 0xFF;
        assert_eq!(parse(&blob), None);
    }

    #[test]
    fn parse_rejects_truncated_header() {
        let blob = [0u8; FDT_HEADER_SIZE - 1];
        assert_eq!(parse(&blob), None);
    }

    #[test]
    fn parse_rejects_totalsize_overflow() {
        let mut blob = qemu_virt_blob();
        let bogus = (blob.len() as u32) + 0x1000;
        blob[HDR_TOTALSIZE..HDR_TOTALSIZE + 4].copy_from_slice(&bogus.to_be_bytes());
        assert_eq!(parse(&blob), None);
    }

    #[test]
    fn header_prefix_yields_totalsize() {
        let blob = qemu_virt_blob();
        assert_eq!(decode_header_prefix(&blob), Some(blob.len()));
    }

    /// 构造带 `/chosen/simple-framebuffer` 的最小设备树
    fn simple_fb_blob(
        reg_size: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: &[u8],
    ) -> Vec<u8> {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("chosen");
        b.begin_node("framebuffer@5f000000");
        b.prop("compatible", b"simple-framebuffer\0");
        b.prop_cells("reg", &[0, 0x5F00_0000, 0, reg_size]);
        b.prop_u32("width", width);
        b.prop_u32("height", height);
        b.prop_u32("stride", stride);
        b.prop("format", format);
        b.end_node();
        b.end_node();
        b.end_node();
        b.finish()
    }

    #[test]
    fn parse_simple_framebuffer_extracts_descriptor() {
        let info =
            parse(&simple_fb_blob(0x12C000, 640, 480, 2560, b"x8r8g8b8\0")).expect("valid blob");
        let fb = info.framebuffer.expect("framebuffer parsed");
        assert_eq!(
            fb,
            SimpleFramebuffer {
                addr: 0x5F00_0000,
                reg_size: 0x12C000,
                width: 640,
                height: 480,
                stride: 2560,
                format: SimpleFbFormat::X8R8G8B8,
            }
        );
        assert_eq!(fb.size(), 0x12C000);
    }

    #[test]
    fn parse_simple_framebuffer_accepts_rgba_and_rgb565() {
        let rgba = parse(&simple_fb_blob(0x12C000, 640, 480, 2560, b"a8b8g8r8\0"))
            .expect("valid blob")
            .framebuffer
            .expect("framebuffer parsed");
        assert_eq!(rgba.format, SimpleFbFormat::A8B8G8R8);

        let rgb565 = parse(&simple_fb_blob(0x96000, 640, 480, 1280, b"r5g6b5\0"))
            .expect("valid blob")
            .framebuffer
            .expect("framebuffer parsed");
        assert_eq!(rgb565.format, SimpleFbFormat::R5G6B5);
    }

    #[test]
    fn parse_simple_framebuffer_requires_chosen_parent() {
        let mut b = BlobBuilder::new();
        b.begin_node("");
        b.prop_u32("#address-cells", 2);
        b.prop_u32("#size-cells", 2);
        b.begin_node("soc");
        b.begin_node("framebuffer@5f000000");
        b.prop("compatible", b"simple-framebuffer\0");
        b.prop_cells("reg", &[0, 0x5F00_0000, 0, 0x12C000]);
        b.prop_u32("width", 640);
        b.prop_u32("height", 480);
        b.prop_u32("stride", 2560);
        b.prop("format", b"x8r8g8b8\0");
        b.end_node();
        b.end_node();
        b.end_node();
        let info = parse(&b.finish()).expect("valid blob");
        assert_eq!(info.framebuffer, None);
    }

    #[test]
    fn parse_simple_framebuffer_rejects_small_reg() {
        // stride * height = 0x12C000, reg 少 1 字节
        let info =
            parse(&simple_fb_blob(0x12BFFF, 640, 480, 2560, b"x8r8g8b8\0")).expect("valid blob");
        assert_eq!(info.framebuffer, None);
    }

    #[test]
    fn parse_simple_framebuffer_rejects_short_stride() {
        // 640 * 4 = 2560, stride 2556 不足一行
        let info =
            parse(&simple_fb_blob(0x12C000, 640, 480, 2556, b"x8r8g8b8\0")).expect("valid blob");
        assert_eq!(info.framebuffer, None);
    }

    #[test]
    fn parse_simple_framebuffer_rejects_unknown_format() {
        let info =
            parse(&simple_fb_blob(0x12C000, 640, 480, 2560, b"bogus\0")).expect("valid blob");
        assert_eq!(info.framebuffer, None);
    }

    #[test]
    fn header_prefix_rejects_bad_magic_and_size() {
        let blob = qemu_virt_blob();
        assert_eq!(decode_header_prefix(&blob[..4]), None);

        let mut small = qemu_virt_blob();
        small[HDR_TOTALSIZE..HDR_TOTALSIZE + 4].copy_from_slice(&4u32.to_be_bytes());
        assert_eq!(decode_header_prefix(&small), None);

        let mut huge = qemu_virt_blob();
        let oversize = (FDT_MAX_SIZE as u32) + 1;
        huge[HDR_TOTALSIZE..HDR_TOTALSIZE + 4].copy_from_slice(&oversize.to_be_bytes());
        assert_eq!(decode_header_prefix(&huge), None);
    }
}
