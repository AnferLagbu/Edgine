#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! AHCI (Advanced Host Controller Interface) SATA 驱动 — functions 层安全代理 (Phase 2.1.4)
//!
//! 封装 AHCI HBA 的 MMIO 操作, 通过 `privileged::IoMem` 提供 100% safe API。
//!
//! ## 设计原则
//!
//! - **零 unsafe**: 内部 `IoMem` 由 TCB 抽象, functions 层只调用 safe 方法
//! - **类型安全**: 端口号、命令寄存器位用枚举/常量
//! - **完整驱动逻辑**: 命令列表管理、FIS 传输、DMA 引擎、端口初始化/读写
//! - **DMA 通过 privileged**: 所有 DMA 分配/释放通过 privileged safe wrapper
//!
//! ## 硬件接口
//!
//! ```text
//! ABAR (SATA HBA MMIO region):
//! ├── 0x00 GHC_CAP: Host Capabilities
//! ├── 0x04 GHC_GHC: Global Host Control
//! ├── 0x08 GHC_IS:  Interrupt Status
//! ├── 0x0C GHC_PI:  Ports Implemented
//! ├── 0x10 GHC_VS:  Version
//! ├── 0x100 + n*0x80: Port n registers
//! │   ├── 0x00 PxCLB: Command List Base
//! │   ├── 0x08 PxFB:  FIS Base
//! │   ├── 0x10 PxIS:  Interrupt Status
//! │   ├── 0x14 PxIE:  Interrupt Enable
//! │   ├── 0x18 PxCMD: Command and Status
//! │   ├── 0x20 PxTFD: Task File Data
//! │   ├── 0x24 PxSIG: Signature
//! │   ├── 0x28 PxSSTS: SATA Status
//! │   └── 0x38 PxCI:  Command Issue
//! ```
//!
//! 评估日期: 2026-06-04
//! Phase 2.1.4 任务: 存储设备 (AHCI) 迁移

use crate::privileged::driver::BlockDevice;
use crate::privileged::driver::storage::{AhciCmdListHandle, H2dFis, ahci_irq_unregister_waiter};
use crate::privileged::egdf::{BlockBatchOp, BlockBatchRequest};
use crate::privileged::error::KernelError;
use crate::privileged::iomem::IoMem;
use crate::privileged::mm::PhysAddr;
use crate::privileged::proc::scheduler::BlockCancelOutcome;
use crate::privileged::proc::{
    BlockReason, Scheduler, process_block_finish, process_block_prepare, process_get_current_pid,
    process_sleep_until_clear,
};
use crate::privileged::timer::{get_ticks, ms_to_ticks, poll_until_ms};
use crate::sync::interrupt_enable;
use crate::sync::{disable_interrupts, restore_interrupts};

use super::AHCI_CONTROLLERS;

// Functions 层日志
use crate::slog_info;
use crate::slog_warn;

/// AHCI 端口命令失败
///
/// 涵盖: 端口未初始化/设备缺席、参数非法、DMA 缓冲区分配失败、
/// 命令提交超时或端口报错 (TFE/`PxSERR`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AhciError;

// ============================================================================
// 等待预算 (墙钟)
// ============================================================================

/// 链路建立 (COMRESET 后 `PxSSTS.DET==3`) 的墙钟预算 (毫秒)
const AHCI_LINK_TIMEOUT_MS: u64 = 5_000;

/// 设备检出的等待窗口 (毫秒; COMRESET 释放后 `PxSSTS.DET` 离开 0)
///
/// SATA 协议要求设备在 COMRESET 释放后 10 ms 内回应; 空端口在此窗口后
/// 立即判缺位, 不进入链路预算 —— 否则每个空端口各烧满 [`AHCI_LINK_TIMEOUT_MS`],
/// 6 空端口会把启动拖慢 25 s (线程压测单次 25 s 超时实测被此拖死).
const AHCI_LINK_PRESENCE_TIMEOUT_MS: u64 = 100;

/// 端口引擎状态位 (`PxCMD.FR` / `CR` / `PxCI` 空闲) 的墙钟预算 (毫秒)
const AHCI_ENGINE_TIMEOUT_MS: u64 = 1_000;

/// 命令完成的墙钟预算 (毫秒; 与 Linux `ATA_TMOUT_INTERNAL_QUICK` 同量级)
const AHCI_COMMAND_TIMEOUT_MS: u64 = 5_000;

/// B-04.2 负控制: 下一次 NCQ 批在“全部完成”后强制按超时返回.
///
/// 与早期“在途强制超时”不同, 此时所有 tag 已完成、`PxCI/PxSACT` 清零,
/// `finish_ncq_batch` 走 `recover_port` 不会使在途命令的 tag 失效, 因而
/// 可稳定覆盖错误恢复路径而不触发内核异常循环.
#[cfg(feature = "ahci-wake-fault")]
static AHCI_FORCE_POST_COMPLETION_FAULT_ONCE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// 武装一次“完成后超时”注入.
#[cfg(feature = "ahci-wake-fault")]
pub fn ahci_force_post_completion_fault_once() {
    AHCI_FORCE_POST_COMPLETION_FAULT_ONCE.store(true, core::sync::atomic::Ordering::SeqCst);
}

/// 消费一次已武装的注入; 返回 true 表示本次等待按失败收尾.
#[cfg(feature = "ahci-wake-fault")]
fn take_post_completion_fault() -> bool {
    AHCI_FORCE_POST_COMPLETION_FAULT_ONCE.swap(false, core::sync::atomic::Ordering::SeqCst)
}

/// B-04.2 负控制: 强制一次完成竞态 (完成落在 check 与 prepare 之间).
#[cfg(feature = "ahci-wake-fault")]
static AHCI_FORCE_COMPLETION_RACE_ONCE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// 武装一次完成竞态注入.
#[cfg(feature = "ahci-wake-fault")]
pub fn ahci_force_completion_race_once() {
    AHCI_FORCE_COMPLETION_RACE_ONCE.store(true, core::sync::atomic::Ordering::SeqCst);
}

/// 消费一次竞态注入.
#[cfg(feature = "ahci-wake-fault")]
fn take_completion_race() -> bool {
    AHCI_FORCE_COMPLETION_RACE_ONCE.swap(false, core::sync::atomic::Ordering::SeqCst)
}

/// 启动期引导进程的 PID 上限 (pid 4 = EGFS init 所在内核引导进程).
///
/// 该进程在 `IS_KERNEL` 标记落位前就可能发起块 I/O, 且运行于 IF=0;
/// 等待必须按 PID 窗口走轮询, 不能依赖可能被用户子进程继承的 `IS_KERNEL`.
const AHCI_BOOT_POLL_PID_MAX: u32 = 4;

/// HBA 全局复位 (`GHC.HR` 自清) 的墙钟预算 (毫秒)
const AHCI_HBA_RESET_TIMEOUT_MS: u64 = 1_000;

/// COMRESET 保持时长 (毫秒; 真实硬件 PHY 时序要求 >1ms)
const AHCI_COMRESET_HOLD_MS: u64 = 2;

/// 迭代上限 (时基不可用时的回退; 与原实现同值)
const AHCI_POLL_ITERS: u32 = 1_000_000;

/// 命令完成轮询迭代上限 (时基不可用时的回退; 与原实现同值)
const AHCI_COMMAND_POLL_ITERS: u32 = 5_000_000;

// ============================================================================
// HBA 寄存器偏移
// ============================================================================

/// Host Capabilities (R)
pub const GHC_CAP: usize = 0x00;
/// 全局主控控制 (RW)
pub const GHC_GHC: usize = 0x04;
/// Interrupt Status (R)
pub const GHC_IS: usize = 0x08;
/// Ports Implemented (R)
pub const GHC_PI: usize = 0x0C;
/// Version (R)
pub const GHC_VS: usize = 0x10;

// ============================================================================
// GHC 寄存器位
// ============================================================================

/// HBA Reset
pub const GHC_HR: u32 = 1 << 0;
/// Interrupt Enable
pub const GHC_IE: u32 = 1 << 1;
/// AHCI Enable
pub const GHC_AE: u32 = 1 << 31;
/// 支持 NCQ (`GHC_CAP.SNCQ`)
pub const GHC_CAP_SNCQ: u32 = 1 << 30;

// ============================================================================
// 端口寄存器区域
// ============================================================================

/// 第一个端口寄存器偏移
pub const PORT_REG_BASE: usize = 0x100;
/// 端口寄存器步长
pub const PORT_REG_STRIDE: usize = 0x80;
/// AHCI 最大端口数
pub const AHCI_MAX_PORTS: usize = 32;

// ============================================================================
// 端口寄存器偏移 (相对端口基址)
// ============================================================================

/// Command List Base (低)
pub const PX_CLB: usize = 0x00;
/// Command List Base (高)
pub const PX_CLBU: usize = 0x04;
/// FIS Base (低)
pub const PX_FB: usize = 0x08;
/// FIS Base (高)
pub const PX_FBU: usize = 0x0C;
/// Interrupt Status
pub const PX_IS: usize = 0x10;
/// Interrupt Enable
pub const PX_IE: usize = 0x14;
/// Command and Status
pub const PX_CMD: usize = 0x18;
/// 任务文件数据
pub const PX_TFD: usize = 0x20;
/// Signature
pub const PX_SIG: usize = 0x24;
/// SATA Status
pub const PX_SSTS: usize = 0x28;
/// SATA Control
pub const PX_SCTL: usize = 0x2C;
/// SATA Error
pub const PX_SERR: usize = 0x30;
/// SATA Active
pub const PX_SACT: usize = 0x34;
/// Command Issue
pub const PX_CI: usize = 0x38;
/// SATA Notification
pub const PX_SNTF: usize = 0x3C;

// ============================================================================
// PxCMD 寄存器位
// ============================================================================

/// 启动 (PxCMD.ST)
pub const PX_CMD_ST: u32 = 1 << 0;
/// FIS 接收使能 (PxCMD.FRE)
pub const PX_CMD_FRE: u32 = 1 << 4;
/// FIS 接收进行中 (PxCMD.FR)
pub const PX_CMD_FR: u32 = 1 << 14;
/// 命令列表进行中 (PxCMD.CR)
pub const PX_CMD_CR: u32 = 1 << 15;

// ============================================================================
// PxTFD 寄存器位
// ============================================================================

/// Error (PxTFD.ERR)
pub const PX_TFD_ERR: u32 = 1 << 0;
/// DRQ (data request)
pub const PX_TFD_DRQ: u32 = 1 << 3;
/// Busy
pub const PX_TFD_BSY: u32 = 1 << 7;

// ============================================================================
// PxSSTS 寄存器位
// ============================================================================

/// Device Detection (`PxSSTS` `[3:0]`)
pub const PX_SSTS_DET: u32 = 0xF;

// ============================================================================
// PxSCTL 寄存器位
// ============================================================================

/// Device Control (`PxSCTL` `[3:0]`)
pub const PX_SCTL_DET: u32 = 0xF;
/// DET=1: 发起 COMRESET (端口复位, 重建 PHY 链路)
pub const PX_SCTL_DET_COMRESET: u32 = 0x1;

// ============================================================================
// PxIS 寄存器位
// ============================================================================

/// D2H Register FIS
pub const PX_IS_DHRS: u32 = 1 << 0;
/// NCQ 完成 (Set Device Bits FIS) 中断状态.
pub const PX_IS_SDBS: u32 = 1 << 3;
/// DMA Setup FIS
pub const PX_IS_DPS: u32 = 1 << 5;
/// 端口连接变更
pub const PX_IS_PCS: u32 = 1 << 9;
/// Task File Error
pub const PX_IS_TFE: u32 = 1 << 30;

/// D2H Register FIS 中断使能
pub const PX_IE_DHRE: u32 = 1 << 0;
/// NCQ 完成中断使能 (Set Device Bits).
pub const PX_IE_SDBE: u32 = 1 << 3;
/// Task File Error 中断使能
pub const PX_IE_TFEE: u32 = 1 << 30;

// ============================================================================
// 设备签名 (PxSIG)
// ============================================================================

/// SATA 设备签名
pub const SATA_SIG_ATA: u32 = 0x0000_0101;
/// ATAPI 设备签名
pub const SATA_SIG_ATAPI: u32 = 0xEB14_0101;

// ============================================================================
// 常量
// ============================================================================

/// 命令槽数量
pub const CMD_SLOTS: usize = 32;
/// 每个端口命令槽数量
pub const PORT_CMD_SLOTS: usize = 32;
/// 命令头大小 (字节)
pub const CMD_HEADER_SIZE: usize = 32;
/// 命令列表总大小
pub const CMD_LIST_SIZE: usize = PORT_CMD_SLOTS * CMD_HEADER_SIZE;
/// FIS 接收缓冲区大小 (一页)
pub const FIS_BUFFER_SIZE: usize = 4096;
/// 命令表大小 (CFIS + ACMD + PRDT)
pub const CMD_TABLE_SIZE: usize = 256;
/// 单次传输最大扇区数
pub const MAX_SECTORS_PER_CMD: u16 = 128;
/// 扇区大小
pub const SECTOR_SIZE: usize = 512;

// ============================================================================
// 设备类型
// ============================================================================

/// AHCI 端口连接的设备类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AhciDeviceKind {
    /// SATA 磁盘 (ATA)
    Ata,
    /// ATAPI 光驱
    Atapi,
    /// 无设备
    None,
}

impl AhciDeviceKind {
    /// 从 `PxSIG` 寄存器解析
    #[must_use]
    pub fn from_signature(sig: u32) -> Self {
        match sig {
            SATA_SIG_ATA => Self::Ata,
            SATA_SIG_ATAPI => Self::Atapi,
            // 0xFFFF_FFFF / 0x0000_0000 及未知签名均视为无设备
            _ => Self::None,
        }
    }
}

// ============================================================================
// 端口状态
// ============================================================================

/// AHCI 端口 SATA 状态 (`PxSSTS`) 解析
#[derive(Debug, Clone, Copy)]
pub struct SataStatus {
    /// 设备检测 (`PxSSTS` `[3:0]`)
    /// 0=未连接, 1=已连接但未建立通信, 3=建立通信, 4=离线
    pub device_detection: u8,
    /// 接口速度 (`PxSSTS` `[7:4]`)
    pub interface_speed: u8,
}

impl SataStatus {
    /// 从 `PxSSTS` 寄存器解析
    #[must_use]
    pub fn from_register(val: u32) -> Self {
        Self {
            device_detection: (val & 0x0F) as u8,
            interface_speed: ((val >> 4) & 0x0F) as u8,
        }
    }

    /// 设备是否在位 (DET 处于 1..=3 的检出态; 0 = 无设备, 4 = 离线)
    #[must_use]
    pub fn is_present(self) -> bool {
        matches!(self.device_detection, 1..=3)
    }

    /// 设备是否已建立通信 (PxSSTS.DET == 3)
    #[must_use]
    pub fn is_connected(self) -> bool {
        self.device_detection == 3
    }
}

// ============================================================================
// AHCI 端口 (functions 层安全驱动)
// ============================================================================

/// AHCI 端口 — functions 层安全驱动
pub struct AhciPort {
    /// 端口号
    pub port_num: u8,
    /// 端口寄存器基址 (MMIO offset from ABAR)
    port_offset: usize,
    /// 设备是否存在
    pub device_present: bool,
    /// 设备签名
    pub signature: u32,
    /// 设备类型
    pub device_kind: AhciDeviceKind,
    /// 该端口对应的 EGDF 块设备下标 (无盘或未注册时为 `None`)
    drive: Option<u8>,
    /// DMA 资源
    dma: Option<AhciCmdListHandle>,
    /// 端口已初始化
    port_initialized: bool,
    /// 设备支持 NCQ 且队列深度 > 1
    ncq: bool,
    /// NCQ 队列深度 (1 表示回退单命令)
    queue_depth: u16,
}

/// 已下发但尚未收尾的 NCQ 批上下文.
///
/// 由 `start_batch` 在 `AHCI_CONTROLLERS` 锁内构造, 锁释放后由
/// `wait_ncq_batch` 在锁外等待完成, 再由 `finish_ncq_batch` 在重新取锁后
/// 校验/拷贝数据. DMA bounce buffer 由本结构持有到批收尾.
struct AhciBatchState {
    /// 本批占用的 tag 位图.
    mask: u32,
    /// 每个请求对应的 DMA bounce buffer (下标 = slot / tag).
    dma_bufs: alloc::vec::Vec<crate::privileged::dma_buf::DmaStream>,
}

/// AHCI 的 [`BlockBatchWaitState`] 实现: 持有批上下文, 等待锁外完成,
/// 收尾时重新取 `AHCI_CONTROLLERS` 并调用端口 finish.
struct AhciBatchWait {
    /// 控制器索引.
    controller_index: usize,
    /// 端口索引.
    port_index: usize,
    /// 待收尾的批上下文 (finish 时取走).
    state: Option<AhciBatchState>,
}

impl crate::privileged::egdf::BlockBatchWaitState for AhciBatchWait {
    fn wait(&mut self) -> bool {
        let Some(state) = self.state.as_ref() else {
            return false;
        };
        AhciBlockDevice::wait_ncq_batch(
            self.controller_index,
            self.port_index,
            state.mask,
            AHCI_COMMAND_TIMEOUT_MS,
        )
    }

    fn finish(&mut self, requests: &mut [BlockBatchRequest], completed: bool) {
        let Some(state) = self.state.take() else {
            for request in requests.iter_mut() {
                request.result = KernelError::Io.as_i32();
            }
            return;
        };
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            for request in requests.iter_mut() {
                request.result = KernelError::Io.as_i32();
            }
            return;
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            for request in requests.iter_mut() {
                request.result = KernelError::Io.as_i32();
            }
            return;
        };
        port.finish_ncq_batch(hba, requests, &state, completed);
    }
}

impl AhciPort {
    /// 创建端口实例
    #[must_use]
    pub fn new(port_num: u8) -> Self {
        Self {
            port_num,
            port_offset: PORT_REG_BASE + (port_num as usize) * PORT_REG_STRIDE,
            device_present: false,
            signature: 0,
            device_kind: AhciDeviceKind::None,
            drive: None,
            dma: None,
            port_initialized: false,
            ncq: false,
            queue_depth: 1,
        }
    }

    /// 端口对应的 EGDF 块设备下标 (无盘/未注册为 `None`)
    #[must_use]
    pub fn drive(&self) -> Option<u8> {
        self.drive
    }

    /// 记录端口对应的 EGDF 块设备下标
    pub fn set_drive(&mut self, drive: Option<u8>) {
        self.drive = drive;
    }

    /// 记录 NCQ 能力探测结果 (注册期只读一次).
    pub fn set_ncq(&mut self, ncq: bool, queue_depth: u16) {
        self.ncq = ncq && queue_depth > 1;
        self.queue_depth = if self.ncq {
            queue_depth.clamp(2, 32)
        } else {
            1
        };
    }

    /// 端口是否启用 NCQ 多命令.
    #[must_use]
    pub fn ncq(&self) -> bool {
        self.ncq
    }

    /// 端口可接纳的在飞命令数.
    #[must_use]
    pub fn queue_depth(&self) -> u16 {
        self.queue_depth
    }

    /// 端口 MMIO 基址偏移 (相对 ABAR)
    #[must_use]
    pub fn port_offset(&self) -> usize {
        self.port_offset
    }

    // ── 端口寄存器读写 (通过 IoMem) ──

    /// 读端口 32 位寄存器 (使用控制器的 `IoMem`)
    #[must_use]
    pub fn port_read32(&self, hba: &AhciHba, offset: usize) -> u32 {
        hba.port_read32(self.port_num, offset)
    }

    /// 写端口 32 位寄存器
    pub fn port_write32(&self, hba: &AhciHba, offset: usize, val: u32) {
        hba.port_write32(self.port_num, offset, val);
    }

    /// 读 `PxCLB` (Command List Base Address, 32-bit)
    #[must_use]
    pub fn cmd_list_base(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_CLB)
    }

    /// 写 `PxCLB`
    pub fn set_cmd_list_base(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_CLB, val);
    }

    /// 写 `PxCLBU`
    pub fn set_cmd_list_base_upper(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_CLBU, val);
    }

    /// 设置 Command List 64-bit 物理地址
    pub fn set_cmd_list(&self, hba: &AhciHba, paddr: u64) {
        self.set_cmd_list_base(hba, (paddr & 0xFFFF_FFFF) as u32);
        self.set_cmd_list_base_upper(hba, ((paddr >> 32) & 0xFFFF_FFFF) as u32);
    }

    /// 读 `PxFB` (FIS Base Address, 32-bit)
    #[must_use]
    pub fn fis_base(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_FB)
    }

    /// 写 `PxFB`
    pub fn set_fis_base(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_FB, val);
    }

    /// 写 `PxFBU`
    pub fn set_fis_base_upper(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_FBU, val);
    }

    /// 设置 FIS 64-bit 物理地址
    pub fn set_fis(&self, hba: &AhciHba, paddr: u64) {
        self.set_fis_base(hba, (paddr & 0xFFFF_FFFF) as u32);
        self.set_fis_base_upper(hba, ((paddr >> 32) & 0xFFFF_FFFF) as u32);
    }

    /// 读 `PxIS` (Interrupt Status)
    #[must_use]
    pub fn interrupt_status(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_IS)
    }

    /// 应答端口中断 (`PxIS` write-1-to-clear)
    pub fn ack_interrupt(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_IS, val);
    }

    /// 读 `PxIE` (Interrupt Enable)
    #[must_use]
    pub fn interrupt_enable(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_IE)
    }

    /// 写 `PxIE`
    pub fn set_interrupt_enable(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_IE, val);
    }

    /// 读 `PxCMD`
    #[must_use]
    pub fn port_cmd(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_CMD)
    }

    /// 写 `PxCMD`
    pub fn set_port_cmd(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_CMD, val);
    }

    /// 读 `PxTFD` (Task File Data)
    #[must_use]
    pub fn port_tfd(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_TFD)
    }

    /// 读 `PxSIG` (设备签名)
    #[must_use]
    pub fn port_signature(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_SIG)
    }

    /// 读 `PxSSTS`
    #[must_use]
    pub fn port_sata_status(&self, hba: &AhciHba) -> SataStatus {
        SataStatus::from_register(self.port_read32(hba, PX_SSTS))
    }

    /// 读 `PxCI` (Command Issue)
    #[must_use]
    pub fn port_cmd_issue(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_CI)
    }

    /// 写 `PxCI` (发布命令)
    pub fn set_port_cmd_issue(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_CI, val);
    }

    /// 读 `PxSACT` (NCQ 在飞 tag 位图)
    #[must_use]
    pub fn port_sata_active(&self, hba: &AhciHba) -> u32 {
        self.port_read32(hba, PX_SACT)
    }

    /// 写 `PxSACT` (声明 NCQ tag 已交给设备)
    pub fn set_port_sata_active(&self, hba: &AhciHba, val: u32) {
        self.port_write32(hba, PX_SACT, val);
    }

    /// 清 `PxSERR` 状态位 (W1C)
    pub fn clear_sata_error(&self, hba: &AhciHba) {
        self.port_write32(hba, PX_SERR, 0xFFFF_FFFF);
    }

    /// 使能端口完成/错误中断
    pub fn enable_completion_irq(&self, hba: &AhciHba) {
        self.set_interrupt_enable(hba, PX_IE_DHRE | PX_IE_SDBE | PX_IE_TFEE);
    }

    /// 端口是否忙碌 (PxTFD.BSY)
    #[must_use]
    pub fn port_is_busy(&self, hba: &AhciHba) -> bool {
        self.port_tfd(hba) & PX_TFD_BSY != 0
    }

    /// 端口是否有数据请求 (PxTFD.DRQ)
    #[must_use]
    pub fn port_has_drq(&self, hba: &AhciHba) -> bool {
        self.port_tfd(hba) & PX_TFD_DRQ != 0
    }

    /// 端口是否有错误 (PxTFD.ERR)
    #[must_use]
    pub fn port_has_error(&self, hba: &AhciHba) -> bool {
        self.port_tfd(hba) & PX_TFD_ERR != 0
    }

    // ── 端口操作 ──

    /// 发起 COMRESET 序列重建端口 PHY 链路 (AHCI 1.3.1 §3.3.4)
    ///
    /// HBA 复位 (GHC.HR) 会清除端口链路状态; 软件必须经 `PxSCTL.DET`
    /// 发起 COMRESET (置 1 保持 → 写 0 释放) 后, 设备侧才会重建
    /// `PxSSTS.DET=3` (在位 + 通信建立)。缺失该序列时带盘端口扫描
    /// 恒报"设备不在位" (首次带盘冒烟发现, privileged 版同构缺失,
    /// pc ich9-ahci 与 q35 内建 SATA 均复现)。
    pub fn comreset(&self, hba: &AhciHba) {
        // DET=1: 发出 COMRESET 并保持 (真实硬件 PHY 时序要求 >1ms)
        let sctl = self.port_read32(hba, PX_SCTL);
        self.port_write32(hba, PX_SCTL, (sctl & !PX_SCTL_DET) | PX_SCTL_DET_COMRESET);
        crate::privileged::timer::busy_wait_ms(AHCI_COMRESET_HOLD_MS);

        // DET=0: 释放 COMRESET, 设备开始链路建立
        let sctl = self.port_read32(hba, PX_SCTL);
        self.port_write32(hba, PX_SCTL, sctl & !PX_SCTL_DET);

        // 先等设备被检出: 空端口在协议窗口后立即判缺位, 不烧满链路预算
        // (Linux 对空端口同样即时打 "SATA link down" 后继续枚举).
        let present = crate::privileged::timer::poll_until_ms(
            AHCI_LINK_PRESENCE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || SataStatus::from_register(self.port_read32(hba, PX_SSTS)).is_present(),
        );
        if !present {
            return;
        }

        // 轮询 PxSSTS.DET==3 (设备在位 + 通信建立); 超时按设备缺位
        // 处理, 由调用方 detect_device 最终判定
        // 忽略理由：超时等价于设备缺位，后续 detect_device 会按 PxSSTS 重判。
        let _ =
            crate::privileged::timer::poll_until_ms(AHCI_LINK_TIMEOUT_MS, AHCI_POLL_ITERS, || {
                SataStatus::from_register(self.port_read32(hba, PX_SSTS)).is_connected()
            });
    }

    /// 使能 FIS 接收 (PxCMD.FRE) 并等待设备签名锁存
    ///
    /// COMRESET 后设备在位信息经 D2H Register FIS 上报, HBA 须先开
    /// FIS 接收引擎 `PxSIG` 才会被锁存 (AHCI 1.3.1 §3.3.5)。QEMU 于
    /// `PxCMD` 写入时惰性补发 init D2H (hw/ide/ahci.c `ahci_init_d2h`,
    /// 其注释自述为 hack), 不使能 FRE 则 `PxSIG` 恒 `0xFFFFFFFF`,
    /// 端口扫描判不出设备 (带盘冒烟实证)。
    pub fn enable_fis_receive(&mut self, hba: &AhciHba) -> bool {
        // 清零中断状态
        self.port_write32(hba, PX_IS, 0xFFFF_FFFF);

        // FRE=1
        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd | PX_CMD_FRE);

        // 等待 FR 置位 (墙钟 1 s)
        let fr_ready = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_FR != 0,
        );
        if !fr_ready {
            slog_warn!(Driver, "端口 {} FRE 超时", self.port_num);
            return false;
        }

        // 等待设备签名锁存 (D2H FIS 到达; QEMU 同步锁存, 真实硬件轮询).
        // 签名未到达不判失败 (调用方 detect_device 自行判定), 仅等待有界时间.
        let _ = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_signature(hba) != 0xFFFF_FFFF,
        );
        true
    }

    /// 检测设备 (读 `PxSSTS` + `PxSIG`)
    pub fn detect_device(&mut self, hba: &AhciHba) -> bool {
        let ssts = self.port_sata_status(hba);
        if ssts.is_connected() {
            self.signature = self.port_signature(hba);
            self.device_kind = AhciDeviceKind::from_signature(self.signature);
            self.device_present = matches!(self.device_kind, AhciDeviceKind::Ata);
            self.device_present
        } else {
            self.device_present = false;
            self.device_kind = AhciDeviceKind::None;
            false
        }
    }

    /// 分配 DMA 内存并设置寄存器 (幂等: 已分配时直接返回)
    pub fn setup_dma(&mut self, hba: &AhciHba) -> bool {
        // 幂等防护: enable() 与 init_controller 检测序列都会调用,
        // 重复分配会泄漏先前的 DMA 资源
        if self.dma.is_some() {
            return true;
        }
        let Some(handle) = crate::privileged::driver::storage::ahci_alloc_port_dma() else {
            slog_warn!(Driver, "端口 {} DMA 分配失败", self.port_num);
            return false;
        };

        // 写入寄存器
        self.set_cmd_list(hba, handle.cmd_list_phys);
        self.set_fis(hba, handle.fis_phys);

        self.dma = Some(handle);

        true
    }

    /// 启用端口 (FRE + ST)
    pub fn enable(&mut self, hba: &AhciHba) -> bool {
        // 分配 DMA
        if !self.setup_dma(hba) {
            return false;
        }

        // 清零中断状态
        self.port_write32(hba, PX_IS, 0xFFFF_FFFF);

        // 启用 FIS 接收 (FRE)
        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd | PX_CMD_FRE);

        // 等待 FR 置位 (墙钟 1 s)
        let fr_ready = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_FR != 0,
        );
        if !fr_ready {
            slog_warn!(Driver, "端口 {} FRE 超时", self.port_num);
            return false;
        }

        // 启动命令处理 (ST)
        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd | PX_CMD_ST);

        // 等待 CR 置位 (墙钟 1 s)
        let cr_ready = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_CR != 0,
        );
        if !cr_ready {
            slog_warn!(Driver, "端口 {} CR 超时", self.port_num);
            return false;
        }

        self.port_initialized = true;
        true
    }

    /// 停止端口 (ST=0, FRE=0)
    pub fn disable(&mut self, hba: &AhciHba) {
        if !self.port_initialized {
            return;
        }

        // 停止命令处理 (ST=0)
        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd & !PX_CMD_ST);
        let _ = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_CR == 0,
        );

        // 停止 FIS 接收 (FRE=0)
        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd & !PX_CMD_FRE);
        let _ = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_FR == 0,
        );

        self.port_initialized = false;
    }

    /// 提交 DMA 命令并等待完成
    ///
    /// 通过 privileged safe wrapper 填充命令头、FIS、PRDT,
    /// 然后发布命令并轮询完成。
    fn submit_dma_command(
        &mut self,
        hba: &AhciHba,
        fis: &H2dFis,
        buffer_phys: u64,
        byte_count: u32,
        is_write: bool,
    ) -> Result<(), AhciError> {
        self.submit_command(hba, fis, Some((buffer_phys, byte_count)), is_write)
    }

    /// 提交一条命令; `data` 为 `None` 时使用 PRDTL=0, 不下发数据阶段.
    fn submit_command(
        &mut self,
        hba: &AhciHba,
        fis: &H2dFis,
        data: Option<(u64, u32)>,
        is_write: bool,
    ) -> Result<(), AhciError> {
        let Some(dma) = self.dma.as_ref() else {
            return Err(AhciError);
        };

        let slot = 0u32; // 使用 slot 0

        // 1. 填充命令表: H2D FIS + 可选 PRDT
        crate::privileged::driver::storage::ahci_fill_h2d_fis(
            dma.cmd_table_virt,
            core::ptr::from_ref(fis).cast::<u8>() as usize,
            core::mem::size_of::<H2dFis>(),
        );
        if let Some((buffer_phys, byte_count)) = data {
            crate::privileged::driver::storage::ahci_fill_prdt(
                dma.cmd_table_virt,
                0,
                buffer_phys,
                byte_count,
                true, // IOC
            );
        }

        // 2. 填充命令头
        crate::privileged::driver::storage::ahci_fill_cmd_header(
            dma.cmd_list_virt,
            slot,
            5, // FIS length = 5 DWORDs
            is_write,
            u16::from(data.is_some()), // PRDTL
            dma.cmd_table_phys,
        );

        // 3. 等待端口空闲 (墙钟 5 s)
        if !crate::privileged::timer::poll_until_ms(
            AHCI_COMMAND_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || !self.port_is_busy(hba) && !self.port_has_drq(hba),
        ) {
            return Err(AhciError);
        }

        // 4. 清零中断状态
        self.ack_interrupt(hba, 0xFFFF_FFFF);

        // 5. 发布命令 (sfence + PxCI)
        crate::arch!(fence_w());
        self.set_port_cmd_issue(hba, 1 << slot);

        // 6. 等待完成 (错误完成 TFES 同样视为完成信号, 否则越界/中止类
        //    失败只置 TFES 不置 DHRS, 会白烧满超时 — 首次带盘冒烟实证).
        //    MSI 完成中断会先清 PxIS.DHRS/SDBS 并唤醒阻塞等待者, 同步轮询
        //    必须同时观察 PxCI 位是否已由硬件清零, 否则 FLUSH 等走轮询的
        //    单命令会被 ISR 偷走完成位后误判超时.
        let slot_mask = 1u32 << slot;
        let completed = crate::privileged::timer::poll_until_ms(
            AHCI_COMMAND_TIMEOUT_MS,
            AHCI_COMMAND_POLL_ITERS,
            || {
                self.port_cmd_issue(hba) & slot_mask == 0
                    || self.interrupt_status(hba) & (PX_IS_DHRS | PX_IS_DPS | PX_IS_PCS | PX_IS_TFE)
                        != 0
            },
        );

        if !completed {
            self.clear_port_error_status(hba);
            return Err(AhciError);
        }

        // 7. 检查错误
        if self.interrupt_status(hba) & PX_IS_TFE != 0 {
            self.clear_port_error_status(hba);
            return Err(AhciError);
        }
        if self.port_has_error(hba) {
            self.clear_port_error_status(hba);
            return Err(AhciError);
        }

        Ok(())
    }

    /// 命令失败后的最小错误恢复 (AHCI 1.3.1 §6.4.2)
    ///
    /// `PxSERR` 状态/诊断位为 W1C, 错误完成后保持置位; 不清除将影响
    /// 端口后续命令处理。PxIS 同步清除避免残留中断状态误判。
    fn clear_port_error_status(&self, hba: &AhciHba) {
        self.port_write32(hba, PX_SERR, 0xFFFF_FFFF);
        self.ack_interrupt(hba, 0xFFFF_FFFF);
    }

    /// 读取扇区 (DMA)
    ///
    /// # Errors
    ///
    /// - 端口未初始化或设备未就绪时返回 [`AhciError`]
    /// - `count` 为 0 或超过单命令最大扇区数时返回 [`AhciError`]
    /// - DMA 缓冲区分配失败时返回 [`AhciError`]
    /// - 命令提交超时、传输错误 (TFE) 或端口出错时返回 [`AhciError`]
    pub fn read(
        &mut self,
        hba: &AhciHba,
        lba: u64,
        count: u16,
        buffer: *mut u8,
    ) -> Result<(), AhciError> {
        if !self.port_initialized || !self.device_present {
            return Err(AhciError);
        }
        if count == 0 || count > MAX_SECTORS_PER_CMD {
            return Err(AhciError);
        }

        let byte_count =
            u32::from(count) * crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE);

        // 分配 DMA 缓冲区 (RAII 句柄: 函数返回即归还)
        let Some(buf) =
            crate::privileged::driver::storage::ahci_alloc_dma_buffer(byte_count as usize)
        else {
            return Err(AhciError);
        };
        let buf_vaddr = buf.cpu_addr().as_ptr() as u64;
        let buf_dma_addr = buf.dma_addr().as_u64();

        let fis = H2dFis::read_dma(lba, count);
        let result = self.submit_dma_command(hba, &fis, buf_dma_addr, byte_count, false);

        // 复制数据到用户 buffer
        if result.is_ok() {
            crate::privileged::driver::storage::ahci_copy_from_dma(
                buffer as u64,
                buf_vaddr,
                byte_count as usize,
            );
        }

        result
    }

    /// 写入扇区 (DMA)
    ///
    /// # Errors
    ///
    /// - 端口未初始化或设备未就绪时返回 [`AhciError`]
    /// - `count` 为 0 或超过单命令最大扇区数时返回 [`AhciError`]
    /// - DMA 缓冲区分配失败时返回 [`AhciError`]
    /// - 命令提交超时、传输错误 (TFE) 或端口出错时返回 [`AhciError`]
    pub fn write(
        &mut self,
        hba: &AhciHba,
        lba: u64,
        count: u16,
        buffer: *const u8,
    ) -> Result<(), AhciError> {
        if !self.port_initialized || !self.device_present {
            return Err(AhciError);
        }
        if count == 0 || count > MAX_SECTORS_PER_CMD {
            return Err(AhciError);
        }

        let byte_count =
            u32::from(count) * crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE);

        // 分配 DMA 缓冲区 (RAII 句柄: 函数返回即归还)
        let Some(buf) =
            crate::privileged::driver::storage::ahci_alloc_dma_buffer(byte_count as usize)
        else {
            return Err(AhciError);
        };
        let buf_vaddr = buf.cpu_addr().as_ptr() as u64;
        let buf_dma_addr = buf.dma_addr().as_u64();

        // 复制数据到 DMA 缓冲区
        crate::privileged::driver::storage::ahci_copy_to_dma(
            buf_vaddr,
            buffer as u64,
            byte_count as usize,
        );

        let fis = H2dFis::write_dma(lba, count);

        self.submit_dma_command(hba, &fis, buf_dma_addr, byte_count, true)
    }

    /// 下发 ATA FLUSH CACHE (0xE7), 无数据阶段.
    ///
    /// # Errors
    ///
    /// - 端口未初始化或设备未就绪时返回 [`AhciError`]
    /// - 命令提交超时、传输错误 (TFE) 或端口出错时返回 [`AhciError`]
    pub fn flush(&mut self, hba: &AhciHba) -> Result<(), AhciError> {
        if !self.port_initialized || !self.device_present {
            return Err(AhciError);
        }
        let fis = H2dFis::flush_cache();
        self.submit_command(hba, &fis, None, false)
    }

    /// 准备一个批: 顺序回退直接执行完毕并返回 `None`; NCQ 批下发后返回
    /// 待等待的上下文.
    ///
    /// 本函数必须在 `AHCI_CONTROLLERS` 锁内调用. NCQ 路径只负责校验、
    /// 分配 DMA、填命令表并发布 `PxSACT/PxCI`, 完成等待由调用方在释放
    /// 控制器锁后经 [`Self::wait_ncq_batch`] 完成, 避免持锁睡眠.
    fn start_batch(
        &mut self,
        hba: &AhciHba,
        requests: &mut [BlockBatchRequest],
    ) -> Option<AhciBatchState> {
        if requests.is_empty() {
            return None;
        }
        if requests.len() > PORT_CMD_SLOTS {
            // 队列层按 `blk_queue_depth` 截断, 驱动侧再兜底: 超过 tag 宽度
            // 的批不能构造 `1u32 << slot`, 直接整批拒绝.
            for request in requests {
                request.result = KernelError::InvalidArgument.as_i32();
            }
            return None;
        }
        if !self.port_initialized || !self.device_present {
            for request in requests {
                request.result = KernelError::Io.as_i32();
            }
            return None;
        }

        if !self.ncq || (requests.len() == 1 && requests[0].op == BlockBatchOp::Flush) {
            // 无 NCQ, 或队列屏障单独成批: 走既有单命令路径 (slot 0, 轮询).
            for request in requests {
                request.result = self.execute_one(hba, request);
            }
            return None;
        }

        for request in requests.iter() {
            if request.op == BlockBatchOp::Flush {
                // Flush 必须独占: 队列已保证, 驱动侧再兜底拒绝混合批.
                for request in requests.iter_mut() {
                    request.result = KernelError::Busy.as_i32();
                }
                return None;
            }
        }

        let Some(dma) = self.dma.as_ref() else {
            for request in requests.iter_mut() {
                request.result = KernelError::Io.as_i32();
            }
            return None;
        };

        // 先校验全部请求, 避免半批下发后才发现非法参数.
        for request in requests.iter() {
            if request.sectors == 0
                || request.sectors > u32::from(MAX_SECTORS_PER_CMD)
                || request.buf_len != request.sectors as usize * SECTOR_SIZE
            {
                for request in requests.iter_mut() {
                    request.result = KernelError::InvalidArgument.as_i32();
                }
                return None;
            }
        }

        let mut dma_bufs = alloc::vec::Vec::with_capacity(requests.len());
        for request in requests.iter() {
            let Some(buf) =
                crate::privileged::driver::storage::ahci_alloc_dma_buffer(request.buf_len)
            else {
                for request in requests.iter_mut() {
                    request.result = KernelError::Io.as_i32();
                }
                return None;
            };
            if request.op == BlockBatchOp::Write {
                crate::privileged::driver::storage::ahci_copy_to_dma(
                    buf.cpu_addr().as_ptr() as u64,
                    request.buf_addr as u64,
                    request.buf_len,
                );
            }
            dma_bufs.push(buf);
        }

        self.clear_sata_error(hba);
        self.ack_interrupt(hba, 0xFFFF_FFFF);
        hba.ack_interrupt(0xFFFF_FFFF);
        let mask = self.issue_ncq_commands(hba, dma, requests, &dma_bufs);
        Some(AhciBatchState { mask, dma_bufs })
    }

    /// 单请求顺序路径 (NCQ 关闭/单请求回退).
    fn execute_one(&mut self, hba: &AhciHba, request: &BlockBatchRequest) -> i32 {
        match request.op {
            BlockBatchOp::Flush => match self.flush(hba) {
                Ok(()) => 0,
                Err(_) => KernelError::Io.as_i32(),
            },
            BlockBatchOp::Read => {
                let Ok(count) = u16::try_from(request.sectors) else {
                    return KernelError::InvalidArgument.as_i32();
                };
                match self.read(hba, request.lba, count, request.buf_addr as *mut u8) {
                    Ok(()) => 0,
                    Err(_) => KernelError::Io.as_i32(),
                }
            }
            BlockBatchOp::Write => {
                let Ok(count) = u16::try_from(request.sectors) else {
                    return KernelError::InvalidArgument.as_i32();
                };
                match self.write(hba, request.lba, count, request.buf_addr as *const u8) {
                    Ok(()) => 0,
                    Err(_) => KernelError::Io.as_i32(),
                }
            }
        }
    }

    /// 填充每个槽的命令表/命令头, 并一次发布 `PxSACT`/`PxCI`.
    ///
    /// 返回本批占用的 tag 位图; 调用方用它等待完成.
    fn issue_ncq_commands(
        &self,
        hba: &AhciHba,
        dma: &AhciCmdListHandle,
        requests: &[BlockBatchRequest],
        dma_bufs: &[crate::privileged::dma_buf::DmaStream],
    ) -> u32 {
        let mut mask = 0u32;
        for (slot, request) in requests.iter().enumerate() {
            let tag = crate::functions::intcast::low_u8_from_usize(slot);
            let table_virt = dma.cmd_table_virt_for(slot);
            let table_phys = dma.cmd_table_phys_for(slot);
            let count = crate::functions::intcast::low_u16_from_u32(request.sectors);
            let fis = match request.op {
                BlockBatchOp::Read => H2dFis::read_fpdma_queued(request.lba, count, tag),
                BlockBatchOp::Write => H2dFis::write_fpdma_queued(request.lba, count, tag),
                BlockBatchOp::Flush => unreachable!("混合 Flush 批已在入口拒绝"),
            };
            crate::privileged::driver::storage::ahci_fill_h2d_fis(
                table_virt,
                core::ptr::from_ref(&fis).cast::<u8>() as usize,
                core::mem::size_of::<H2dFis>(),
            );
            crate::privileged::driver::storage::ahci_fill_prdt(
                table_virt,
                0,
                dma_bufs[slot].dma_addr().as_u64(),
                crate::functions::intcast::low_u32_from_usize(request.buf_len),
                true,
            );
            crate::privileged::driver::storage::ahci_fill_cmd_header(
                dma.cmd_list_virt,
                crate::functions::intcast::low_u32_from_usize(slot),
                5,
                request.op == BlockBatchOp::Write,
                1,
                table_phys,
            );
            mask |= 1u32 << slot;
        }

        crate::arch!(fence_w());
        self.set_port_sata_active(hba, mask);
        crate::arch!(fence_w());
        self.set_port_cmd_issue(hba, mask);
        mask
    }

    /// NCQ 批收尾: 校验完成/错误, 必要时复位端口, 拷贝读数据并回填结果.
    ///
    /// 调用方已重新取得 `AHCI_CONTROLLERS` 锁; `completed` 为等待阶段是否在
    /// 超时前看到本批 tag 清零. 失败统一走 `recover_port`, 保证不遗留 slot.
    fn finish_ncq_batch(
        &mut self,
        hba: &AhciHba,
        requests: &mut [BlockBatchRequest],
        state: &AhciBatchState,
        completed: bool,
    ) {
        let mask = state.mask;
        let pending = (self.port_cmd_issue(hba) | self.port_sata_active(hba)) & mask;
        let hardware_failed = pending != 0
            || self.interrupt_status(hba) & PX_IS_TFE != 0
            || self.port_has_error(hba)
            || self.port_read32(hba, PX_SERR) != 0;
        if hardware_failed {
            slog_warn!(
                Driver,
                "端口 {} NCQ 批失败: completed={} PxIS={:#010x} TFD={:#010x} SERR={:#010x} CI={:#010x} SACT={:#010x}",
                self.port_num,
                completed,
                self.interrupt_status(hba),
                self.port_read32(hba, PX_TFD),
                self.port_read32(hba, PX_SERR),
                self.port_cmd_issue(hba),
                self.port_sata_active(hba)
            );
            // 端口复位会清空 PxCI/PxSACT 并使本批所有 tag 失效; 不存在
            // 半完成 slot 留到下一批的情况.
            self.recover_port(hba);
            self.ack_interrupt(hba, 0xFFFF_FFFF);
            for request in requests.iter_mut() {
                request.result = KernelError::Io.as_i32();
            }
            hba.ack_interrupt(0xFFFF_FFFF);
            return;
        }

        self.ack_interrupt(hba, 0xFFFF_FFFF);
        hba.ack_interrupt(0xFFFF_FFFF);
        for (index, request) in requests.iter_mut().enumerate() {
            if request.op == BlockBatchOp::Read {
                crate::privileged::driver::storage::ahci_copy_from_dma(
                    request.buf_addr as u64,
                    state.dma_bufs[index].cpu_addr().as_ptr() as u64,
                    request.buf_len,
                );
            }
            request.result = 0;
        }
    }

    /// 命令超时/错误后的端口复位 (AHCI 1.3.1 §6.4.2).
    ///
    /// 先停 ST 等 CR 清零, 再用 COMRESET 重建链路并重新使能 FRE/ST.
    /// 复位失败时端口保持不可用, 由 `device_present`/`port_initialized`
    /// 让后续请求快速失败, 不把队列永久挂住.
    fn recover_port(&mut self, hba: &AhciHba) {
        self.clear_sata_error(hba);
        self.ack_interrupt(hba, 0xFFFF_FFFF);
        hba.ack_interrupt(0xFFFF_FFFF);

        let cmd = self.port_cmd(hba);
        self.set_port_cmd(hba, cmd & !PX_CMD_ST);
        let _ = crate::privileged::timer::poll_until_ms(
            AHCI_ENGINE_TIMEOUT_MS,
            AHCI_POLL_ITERS,
            || self.port_cmd(hba) & PX_CMD_CR == 0,
        );

        self.comreset(hba);
        self.port_initialized = false;
        if self.enable(hba) {
            // COMRESET/重新使能后恢复端口级完成/错误中断掩码.
            self.enable_completion_irq(hba);
        } else {
            self.device_present = false;
            slog_warn!(Driver, "端口 {} 错误复位后重新使能失败", self.port_num);
        }
    }

    /// ATA IDENTIFY DEVICE (0xEC, PIO-in 经 PRDT 传输)
    ///
    /// 读取 512B 设备标识到 `buffer`。AHCI 下 PIO-in 数据同样经命令表
    /// PRDT 由 HBA 搬运, 与 DMA 读共用提交路径。
    ///
    /// # Errors
    ///
    /// - 端口未初始化或设备未就绪时返回 [`AhciError`]
    /// - DMA 缓冲区分配失败或命令提交失败时返回 [`AhciError`]
    pub fn identify(&mut self, hba: &AhciHba, buffer: *mut u8) -> Result<(), AhciError> {
        if !self.port_initialized || !self.device_present {
            return Err(AhciError);
        }

        let byte_count = crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE);

        // 分配 DMA 缓冲区 (RAII 句柄: 函数返回即归还)
        let Some(buf) =
            crate::privileged::driver::storage::ahci_alloc_dma_buffer(byte_count as usize)
        else {
            return Err(AhciError);
        };
        let buf_vaddr = buf.cpu_addr().as_ptr() as u64;
        let buf_dma_addr = buf.dma_addr().as_u64();

        let fis = H2dFis::identify();
        let result = self.submit_dma_command(hba, &fis, buf_dma_addr, byte_count, false);

        if result.is_ok() {
            crate::privileged::driver::storage::ahci_copy_from_dma(
                buffer as u64,
                buf_vaddr,
                byte_count as usize,
            );
        }

        result
    }
}

// ============================================================================
// AHCI HBA (functions 层安全代理)
// ============================================================================

/// AHCI HBA (Host Bus Adapter) — functions 层安全代理
///
/// 封装 ABAR MMIO 区域, 提供所有 HBA + 端口寄存器的安全访问。
pub struct AhciHba {
    mmio: IoMem,
}

impl AhciHba {
    /// 创建 AHCI HBA 实例
    ///
    /// # 参数
    /// - `abar_phys`: ABAR MMIO 物理基地址 (来自 PCI BAR5)
    /// - `len`: ABAR MMIO 区域大小 (通常 0x2000 = 8KB)
    #[must_use]
    pub fn new(abar_phys: u64, len: usize) -> Option<Self> {
        let mmio = IoMem::from_pci_bar(PhysAddr::new(abar_phys), len, "ahci-abar").ok()?;
        Some(Self { mmio })
    }

    /// MMIO 虚拟基址; 供 ISR 无锁应答登记使用.
    #[must_use]
    pub fn mmio_virt(&self) -> usize {
        self.mmio.virt_addr()
    }

    // ── HBA 全局寄存器 ──

    /// 读 HBA 能力寄存器 (`GHC_CAP`)
    #[inline]
    #[must_use]
    pub fn capabilities(&self) -> u32 {
        self.mmio.read_u32(GHC_CAP)
    }

    /// 读 GHC 全局控制寄存器
    #[inline]
    #[must_use]
    pub fn ghc(&self) -> u32 {
        self.mmio.read_u32(GHC_GHC)
    }

    /// 写 GHC 全局控制寄存器
    #[inline]
    pub fn set_ghc(&self, val: u32) {
        self.mmio.write_u32(GHC_GHC, val);
    }

    /// 读中断状态 (`GHC_IS`)
    #[inline]
    #[must_use]
    pub fn interrupt_status(&self) -> u32 {
        self.mmio.read_u32(GHC_IS)
    }

    /// 写中断状态 (`GHC_IS`) 应答
    #[inline]
    pub fn ack_interrupt(&self, val: u32) {
        self.mmio.write_u32(GHC_IS, val);
    }

    /// 读已实现端口位图 (`GHC_PI`)
    #[inline]
    #[must_use]
    pub fn ports_implemented(&self) -> u32 {
        self.mmio.read_u32(GHC_PI)
    }

    /// 读 HBA 版本 (`GHC_VS`)
    #[inline]
    #[must_use]
    pub fn version(&self) -> u32 {
        self.mmio.read_u32(GHC_VS)
    }

    /// 启用 AHCI 模式 (GHC.AE = 1)
    pub fn enable_ahci(&self) {
        let val = self.ghc();
        self.set_ghc(val | GHC_AE);
    }

    /// 启用全局中断 (GHC.IE = 1)
    pub fn enable_interrupts(&self) {
        let val = self.ghc();
        self.set_ghc(val | GHC_IE);
    }

    /// 禁用全局中断 (GHC.IE = 0)
    pub fn disable_interrupts(&self) {
        let val = self.ghc();
        self.set_ghc(val & !GHC_IE);
    }

    /// 软重置 HBA (GHC.HR = 1; 墙钟 1 s 等待自清)
    pub fn reset(&self) {
        let val = self.ghc();
        self.set_ghc(val | GHC_HR);
        let _ = crate::privileged::timer::poll_until_ms(AHCI_HBA_RESET_TIMEOUT_MS, 100_000, || {
            self.ghc() & GHC_HR == 0
        });
    }

    /// 列出已实现的端口索引
    #[must_use]
    pub fn implemented_ports(&self) -> alloc::vec::Vec<u8> {
        let pi = self.ports_implemented();
        let mut ports = alloc::vec::Vec::new();
        for i in 0..AHCI_MAX_PORTS {
            if pi & (1 << i) != 0 {
                ports.push(crate::functions::intcast::low_u8_from_usize(i));
            }
        }
        ports
    }

    // ── 端口 MMIO 访问 ──

    /// 读端口 n 的 32 位寄存器
    #[must_use]
    pub fn port_read32(&self, port: u8, offset: usize) -> u32 {
        let off = PORT_REG_BASE + (port as usize) * PORT_REG_STRIDE + offset;
        self.mmio.read_u32(off)
    }

    /// 写端口 n 的 32 位寄存器
    pub fn port_write32(&self, port: u8, offset: usize, val: u32) {
        let off = PORT_REG_BASE + (port as usize) * PORT_REG_STRIDE + offset;
        self.mmio.write_u32(off, val);
    }
}

// ============================================================================
// AHCI 控制器 (functions 层安全驱动)
// ============================================================================

/// AHCI 控制器 — functions 层安全驱动
///
/// 管理 HBA 初始化、端口枚举、端口读写。
pub struct AhciController {
    /// HBA 安全代理
    hba: AhciHba,
    /// 端口列表
    ports: alloc::vec::Vec<AhciPort>,
    /// 已实现端口位图
    port_bitmap: u32,
    /// 控制器已初始化
    initialized: bool,
}

/// 端口扫描结果
///
/// 记录 [`AhciController::scan_ports`] 单次扫描发现的端口在位/离位变化,
/// 供 functions 侧热插拔分发使用。
#[derive(Debug, Default)]
pub struct PortChanges {
    /// 新近在位的端口: (`port_index`, 硬件端口号)
    pub added: alloc::vec::Vec<(usize, u8)>,
    /// 新近离位的端口: (`port_index`, 硬件端口号, 已注册的 EGDF 块设备下标)
    pub removed: alloc::vec::Vec<(usize, u8, u8)>,
}

impl AhciController {
    /// 创建 AHCI 控制器实例
    #[must_use]
    pub fn new(abar_phys: u64, len: usize) -> Option<Self> {
        let hba = AhciHba::new(abar_phys, len)?;
        #[cfg(target_arch = "x86_64")]
        crate::privileged::driver::storage::ahci_irq_register_hba(
            hba.mmio_virt(),
            hba.ports_implemented(),
        );
        Some(Self {
            hba,
            ports: alloc::vec::Vec::new(),
            port_bitmap: 0,
            initialized: false,
        })
    }

    /// 获取 HBA 引用
    #[must_use]
    pub fn hba(&self) -> &AhciHba {
        &self.hba
    }

    /// 获取端口数量
    #[must_use]
    pub fn port_count(&self) -> usize {
        self.ports.len()
    }

    /// 获取端口 (可变引用)
    pub fn get_port(&mut self, index: usize) -> Option<&mut AhciPort> {
        self.ports.get_mut(index)
    }

    /// 获取端口 (不可变引用)
    #[must_use]
    pub fn port(&self, index: usize) -> Option<&AhciPort> {
        self.ports.get(index)
    }

    /// 按硬件端口号查找 `ports` 下标
    ///
    /// `ports` 按下标与硬件端口号一一对应 (见 [`Self::init_controller`]),
    /// 该映射用于把热插拔事件携带的硬件端口号还原为内部索引。
    #[must_use]
    pub fn port_index_of(&self, port_num: u8) -> Option<usize> {
        self.ports.iter().position(|p| p.port_num == port_num)
    }

    /// 上电单个端口并按需返回是否带盘就绪
    ///
    /// 检测序列 (AHCI 1.3.1 §3.3.4/§3.3.5): COMRESET 重建 PHY 链路 →
    /// 分配端口 DMA → 使能 FIS 接收 (锁存 `PxSIG`) → 读 SSTS/SIG 判定
    /// 在位与设备类型 → 启用端口。
    ///
    /// COMRESET 后 `PxSSTS.DET != 3` 即设备缺位, 此时在分配 DMA 之前
    /// 短路返回, 避免为空端口浪费 DMA 资源 (QEMU ich9-ahci 默认实现 6 个
    /// 端口, 逐一分配会产生无用占用)。
    fn bring_up_port(port: &mut AhciPort, hba: &AhciHba) -> bool {
        port.comreset(hba);
        if !port.port_sata_status(hba).is_connected() {
            port.device_present = false;
            port.device_kind = AhciDeviceKind::None;
            return false;
        }

        if port.setup_dma(hba)
            && port.enable_fis_receive(hba)
            && port.detect_device(hba)
            && port.enable(hba)
        {
            slog_info!(
                Driver,
                "端口 {} 已启用 (sig={:08X}, kind={:?})",
                port.port_num,
                port.signature,
                port.device_kind
            );
            return true;
        }
        slog_warn!(Driver, "端口 {} 启用失败", port.port_num);
        false
    }

    /// 初始化控制器 (HBA reset + 端口枚举)
    pub fn init_controller(&mut self) -> bool {
        // 确保 AHCI 模式已启用
        let mut ghc_val = self.hba.ghc();
        if ghc_val & GHC_AE == 0 {
            ghc_val |= GHC_AE;
            self.hba.set_ghc(ghc_val);
        }

        // HBA 复位 (GHC.HR 自清零; 按 AHCI 1.3.1 §3.3.1 复位会清 GHC.AE,
        // 必须重新置位后方可访问端口寄存器)
        self.hba.reset();
        self.hba.enable_ahci();

        // 启用中断
        self.hba.enable_interrupts();

        // 获取已实现的端口
        self.port_bitmap = self.hba.ports_implemented();
        slog_info!(
            Driver,
            "HBA 就绪, 已实现端口位图 PI={:#010x}",
            self.port_bitmap
        );

        // 初始化每个端口: 无条件 push 全部已实现端口, 使 `ports` 下标与硬件
        // 端口号一一对应 (固定槽位)。这样 `AhciBlockDevice.port_index` 在设备
        // 热插拔前后保持有效, 而不会因中间端口无盘导致后续端口索引漂移。
        for i in 0..AHCI_MAX_PORTS {
            if self.port_bitmap & (1u32 << i) == 0 {
                continue;
            }
            let mut port = AhciPort::new(crate::functions::intcast::low_u8_from_usize(i));
            Self::bring_up_port(&mut port, &self.hba);
            self.ports.push(port);
        }

        self.initialized = true;
        let active = self.ports.iter().filter(|p| p.device_present).count();
        slog_info!(Driver, "控制器初始化完成, {} 端口活动", active);
        true
    }

    /// 扫描全部端口, 返回自上次扫描以来的在位/离位变化
    ///
    /// 用于 SATA 端口级热插拔: 逐端口读 `PxSSTS` 判定链路状态, 对新增在位
    /// 端口执行上电检测, 对离位端口执行停止并按已注册的 EGDF 块设备下标
    /// 记录移除。移除项的 `drive` 字段**保留不清**, 供后续分发阶段解析。
    pub fn scan_ports(&mut self) -> PortChanges {
        let mut changes = PortChanges::default();
        if !self.initialized {
            return changes;
        }

        let AhciController {
            hba,
            ports,
            port_bitmap: _,
            initialized: _,
        } = self;

        for (pi, port) in ports.iter_mut().enumerate() {
            let connected = port.port_sata_status(hba).is_connected();
            if connected && !port.device_present {
                if Self::bring_up_port(port, hba) {
                    changes.added.push((pi, port.port_num));
                }
            } else if !connected && port.device_present {
                port.disable(hba);
                port.device_present = false;
                port.device_kind = AhciDeviceKind::None;
                if let Some(drive) = port.drive() {
                    changes.removed.push((pi, port.port_num, drive));
                }
            }
        }
        changes
    }

    /// 关闭控制器
    pub fn shutdown(&mut self) {
        for port in &mut self.ports {
            port.disable(&self.hba);
        }

        // 清除 AHCI 模式
        let ghc = self.hba.ghc();
        self.hba.set_ghc(ghc & !GHC_AE);

        self.initialized = false;
    }

    /// 控制器是否已初始化
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 为所有活动端口使能完成/错误中断 (B-04; 仅在 ISR 已注册后调用).
    pub fn enable_completion_irqs(&mut self) {
        for port in &self.ports {
            if port.device_present && port.port_initialized {
                port.enable_completion_irq(&self.hba);
            }
        }
    }

    /// 拆借端口与 HBA (块适配器使用: [`AhciPort::read`]/[`AhciPort::write`]
    /// 需同时持有端口可变引用与 HBA 共享引用, 链式借用会产生双重可变借用)
    fn split_port_hba(&mut self, index: usize) -> Option<(&mut AhciPort, &AhciHba)> {
        let AhciController {
            hba,
            ports,
            port_bitmap: _,
            initialized: _,
        } = self;
        let port = ports.get_mut(index)?;
        Some((port, hba))
    }
}

// ============================================================================
// BlockDevice 适配器 (DECISION-H storage 专项 1 号子步: _block 路径迁 functions)
// ============================================================================

/// AHCI 端口的 `BlockDevice` 适配器
///
/// 不直接持有控制器, 经 (`controller_index`, `port_index`) 在 functions 全局
/// [`AHCI_CONTROLLERS`] 注册表中查找 (functions 权威, privileged `_block` 已随
/// 3 号子步退位删除)。仅含 `usize`/`u64` 纯数据字段, `Send + Sync` 自动派生, 0 unsafe。
pub struct AhciBlockDevice {
    /// 控制器在 [`AHCI_CONTROLLERS`] 中的索引
    controller_index: usize,
    /// 端口索引
    port_index: usize,
    /// 缓存的磁盘容量 (512 字节扇区数)
    total_sectors: u64,
    /// IDENTIFY 判定的旋转介质
    rotational: bool,
    /// 注册期固定的 NCQ 队列深度 (1 = 单命令回退)
    queue_depth: u16,
}

impl AhciBlockDevice {
    /// 为指定的 AHCI 端口创建适配器
    ///
    /// 端口无设备或探测容量为 0 时返回 `None`。
    pub fn new(controller_index: usize, port_index: usize) -> Option<Self> {
        {
            let mut controllers = AHCI_CONTROLLERS.lock();
            let controller = controllers.get_mut(controller_index)?;
            let (port, _hba) = controller.split_port_hba(port_index)?;
            if !port.device_present {
                return None;
            }
        }

        let (total_sectors, rotational, queue_depth) =
            Self::probe_disk_info(controller_index, port_index);
        if total_sectors == 0 {
            return None;
        }

        Some(Self {
            controller_index,
            port_index,
            total_sectors,
            rotational,
            queue_depth,
        })
    }

    /// 探测 AHCI 磁盘容量、旋转介质与 NCQ 队列深度 (ATA IDENTIFY DEVICE).
    ///
    /// 单命令直读容量, 取代二分探测 (二分需读越界 LBA 触发设备错误,
    /// TCG 下 24 次命令 × 5M 自旋超时 ≈ 50s, 首次带盘冒烟实证)。
    /// word 100-103 (字节偏移 200..208 LE, u48 有效) 按 de facto 语义
    /// 取总扇区数 (Linux `ata_id_u64(id,100)` 直接作 `n_sectors`);
    /// word 217 (字节偏移 434..436 LE) 为 1 表示非旋转介质。
    /// NCQ 需要 HBA `CAP.SNCQ` 与 IDENTIFY word 76 bit 8 同时成立;
    /// 队列深度取 word 75 低 5 位 + 1, 上限 32 (AHCI tag 宽度).
    fn probe_disk_info(ci: usize, pi: usize) -> (u64, bool, u16) {
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(ci) else {
            return (0, false, 1);
        };
        let hba_caps = controller.hba().capabilities();
        let Some((port, hba)) = controller.split_port_hba(pi) else {
            return (0, false, 1);
        };

        let mut buf = [0u8; SECTOR_SIZE];
        if port.identify(hba, buf.as_mut_ptr()).is_err() {
            return (0, false, 1);
        }

        let mut raw = [0u8; 8];
        raw.copy_from_slice(&buf[200..208]);
        // word100-103 按 de facto 语义 = 总扇区数 (Linux ata_id_u64(id,100)
        // 直接作 n_sectors, QEMU 写 nb_sectors); 不做 +1, 否则末扇区越界
        let total_sectors = u64::from_le_bytes(raw) & 0x0000_FFFF_FFFF_FFFF;
        let rotation = u16::from_le_bytes([buf[434], buf[435]]);
        let id_word75 = u16::from_le_bytes([buf[150], buf[151]]);
        let id_word76 = u16::from_le_bytes([buf[152], buf[153]]);
        let depth = ahci_ncq_depth(hba_caps, id_word75, id_word76);
        port.set_ncq(depth > 1, depth);
        slog_info!(
            Driver,
            "端口 {} NCQ {} depth={} (CAP.SNCQ={}, id75={:#06x}, id76={:#06x})",
            pi,
            if depth > 1 {
                "启用"
            } else {
                "回退单命令"
            },
            depth,
            hba_caps & GHC_CAP_SNCQ != 0,
            id_word75,
            id_word76
        );
        (total_sectors, rotation != 1, port.queue_depth())
    }

    /// 读取本批 tag 的完成/错误状态 (短临界区, 不持锁等待).
    fn ncq_batch_done(controller_index: usize, port_index: usize, mask: u32) -> bool {
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(controller_index) else {
            return true;
        };
        let Some((port, hba)) = controller.split_port_hba(port_index) else {
            return true;
        };
        let pending = (port.port_cmd_issue(hba) | port.port_sata_active(hba)) & mask;
        pending == 0 || port.interrupt_status(hba) & PX_IS_TFE != 0 || port.port_has_error(hba)
    }

    /// 在控制器锁外等待 NCQ 批完成.
    ///
    /// 进程上下文走「登记中断等待者 → 置 Blocked(Sleeping, 带超时死线) →
    /// 复核纪元/完成 → `process_block_finish` 切换」路径:
    /// - 完成中断 raise 的 Block softirq 只做 `scheduler_unblock`, 是本路径的
    ///   正常唤醒源;
    /// - `sleep_until` 是丢中断兜底, 到期由调度器 tick 唤醒;
    /// - 置 Blocked 后复核中断纪元, 封闭「完成落在 Blocked 之前, unblock 被
    ///   Running 判据丢弃」的窗口; 纪元变化时自撤销阻塞并重查完成状态.
    ///
    /// pid 0 (启动探针) 或等待槽满时回退到短临界区轮询, 不阻塞启动路径.
    fn wait_ncq_batch(
        controller_index: usize,
        port_index: usize,
        mask: u32,
        timeout_ms: u64,
    ) -> bool {
        if Self::ncq_batch_done(controller_index, port_index, mask) {
            #[cfg(feature = "ahci-wake-fault")]
            if take_post_completion_fault() {
                crate::slog_warn!(Driver, "[AHCI-QD] injected post-completion timeout");
                return false;
            }
            return true;
        }

        let pid = process_get_current_pid();
        // pid 0 与启动早期内核线程在 IF=0 上下文运行: 睡眠阻塞保存的 RFLAGS
        // 不含 IF, 完成 MSI 无法在阻塞窗口投递, 只能轮询收尾. pid 超过启动
        // 窗口后一律走阻塞等待; 不用 PCB 的 IS_KERNEL 标志判定, 因为用户
        // 子进程可能从内核态 init 继承该标志, 会把真实用户 I/O 误降级为轮询
        // (B-04.2: 用户进程完成中断唤醒证据要求走 process_block_* 路径).
        if pid == 0 || pid <= AHCI_BOOT_POLL_PID_MAX {
            return poll_until_ms(timeout_ms, AHCI_COMMAND_POLL_ITERS, || {
                Self::ncq_batch_done(controller_index, port_index, mask)
            });
        }

        #[cfg(feature = "ahci-wake")]
        crate::slog_info!(Driver, "[AHCI-QD] wait pid={} slow", pid);
        let deadline = get_ticks().saturating_add(ms_to_ticks(timeout_ms));
        // 启动期 EGFS init 可能在 IF=0 的内核上下文运行; 阻塞等待必须让
        // 本地中断可达, 否则完成 MSI 与定时唤醒都无法投递. 保存原状态,
        // 等待结束 (finish 之前) 恢复.
        let irq_flags = disable_interrupts();
        interrupt_enable();
        let mut completed = false;
        let mut waiter_pid = 0u32;
        loop {
            // 每轮先取中断纪元, 再检查完成: 若完成中断落在检查之后、登记之前,
            // 纪元变化会在阻塞前复核中被发现, 避免丢失唯一一次唤醒.
            let epoch = crate::privileged::driver::storage::ahci_irq_epoch();
            // `process_block_finish` 切回后可能带回 IF=0 的任务标志;
            // 每轮重新开中断, 保证下一轮阻塞仍可被 IRQ/tick 唤醒.
            interrupt_enable();
            if Self::ncq_batch_done(controller_index, port_index, mask) {
                completed = true;
                break;
            }
            if get_ticks() >= deadline {
                break;
            }

            // 软中断唤醒后会清槽, 每轮重新登记; 槽满则回退轮询.
            let Some(registered) = crate::privileged::driver::storage::ahci_irq_register_waiter()
            else {
                completed = poll_until_ms(timeout_ms, AHCI_COMMAND_POLL_ITERS, || {
                    Self::ncq_batch_done(controller_index, port_index, mask)
                });
                break;
            };
            waiter_pid = registered;

            let prepared = process_block_prepare(waiter_pid, BlockReason::Sleeping, deadline);
            #[cfg(feature = "ahci-wake")]
            crate::slog_info!(
                Driver,
                "[AHCI-QD] wait prepare pid={} ok={} epoch={}",
                waiter_pid,
                prepared,
                epoch
            );
            #[cfg(feature = "ahci-wake-fault")]
            if prepared && take_completion_race() {
                crate::slog_warn!(Driver, "[AHCI-QD] injected completion race");
                crate::privileged::driver::storage::ahci_irq_test_bump_epoch();
            }
            if !prepared {
                // 已不在当前核 (迁移/退出窗口): 不再阻塞, 用轮询收尾.
                completed = poll_until_ms(timeout_ms, AHCI_COMMAND_POLL_ITERS, || {
                    Self::ncq_batch_done(controller_index, port_index, mask)
                });
                break;
            }
            let epoch_changed = crate::privileged::driver::storage::ahci_irq_epoch() != epoch;
            // 完成可能落在“登记等待者/读纪元 → 置 Blocked”之间: 若软中断
            // 在任务仍 Running 时先跑掉, 唤醒会被丢弃, 单看纪元变化不够,
            // 必须同时复核硬件完成位.
            let done_after_block = Self::ncq_batch_done(controller_index, port_index, mask);
            if epoch_changed || done_after_block {
                ahci_irq_unregister_waiter(waiter_pid);
                let outcome = Scheduler::cancel_block(waiter_pid);
                match outcome {
                    BlockCancelOutcome::Canceled | BlockCancelOutcome::AlreadyRunning => continue,
                    BlockCancelOutcome::AlreadyAwake => {
                        process_block_finish(waiter_pid);
                        continue;
                    }
                    BlockCancelOutcome::NotCurrent => break,
                }
            }
            process_block_finish(waiter_pid);
            #[cfg(feature = "ahci-wake")]
            crate::slog_info!(Driver, "[AHCI-QD] wait woke pid={}", waiter_pid);
        }

        if waiter_pid != 0 {
            ahci_irq_unregister_waiter(waiter_pid);
            process_sleep_until_clear(waiter_pid);
        }
        restore_interrupts(irq_flags);
        #[cfg(feature = "ahci-wake-fault")]
        if completed && take_post_completion_fault() {
            crate::slog_warn!(Driver, "[AHCI-QD] injected post-completion timeout");
            return false;
        }
        completed
    }
}

/// 计算 AHCI NCQ 队列深度 (1 = 不可用).
///
/// 条件: HBA `CAP.SNCQ` 置位 + IDENTIFY word 76 bit 8 (NCQ supported).
/// 深度取 word 75 低 5 位 + 1, 上限 32 (tag 宽度).
fn ahci_ncq_depth(hba_caps: u32, id_word75: u16, id_word76: u16) -> u16 {
    // 诊断负控制: `ahci-ncq-off` 在能力探测处强制回退单命令, 使 QEMU 腿
    // 能验证「无 NCQ 时整条批量链路仍走顺序回退且数据通路正确」.
    #[cfg(feature = "ahci-ncq-off")]
    {
        let _ = (hba_caps, id_word75, id_word76);
        return 1;
    }
    #[cfg(not(feature = "ahci-ncq-off"))]
    {
        if hba_caps & GHC_CAP_SNCQ == 0 || id_word76 & 0x0100 == 0 {
            return 1;
        }
        (id_word75 & 0x001F).saturating_add(1).min(32)
    }
}

/// 单扇区入口的缓冲区契约: 至少 512 字节且为 512 的整数倍.
fn valid_sector_buf(len: usize) -> bool {
    len >= SECTOR_SIZE && len.is_multiple_of(SECTOR_SIZE)
}

impl BlockDevice for AhciBlockDevice {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        if !valid_sector_buf(buf.len()) {
            return KernelError::InvalidArgument.as_i32();
        }
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            return -1;
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            return -1;
        };
        match port.read(hba, sector, 1, buf.as_mut_ptr()) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        if !valid_sector_buf(buf.len()) {
            return KernelError::InvalidArgument.as_i32();
        }
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            return -1;
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            return -1;
        };
        match port.write(hba, sector, 1, buf.as_ptr()) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_max_sectors(&self) -> u16 {
        MAX_SECTORS_PER_CMD
    }

    fn blk_read_multi(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        let count = match ahci_batch_count(buf.len()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        let Some(end) = sector.checked_add(u64::from(count)) else {
            return KernelError::InvalidArgument.as_i32();
        };
        if end > self.total_sectors {
            return KernelError::InvalidArgument.as_i32();
        }
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            return KernelError::Io.as_i32();
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            return KernelError::Io.as_i32();
        };
        match port.read(hba, sector, count, buf.as_mut_ptr()) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_write_multi(&mut self, sector: u64, buf: &[u8]) -> i32 {
        let count = match ahci_batch_count(buf.len()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        let Some(end) = sector.checked_add(u64::from(count)) else {
            return KernelError::InvalidArgument.as_i32();
        };
        if end > self.total_sectors {
            return KernelError::InvalidArgument.as_i32();
        }
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            return KernelError::Io.as_i32();
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            return KernelError::Io.as_i32();
        };
        match port.write(hba, sector, count, buf.as_ptr()) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_is_present(&self) -> bool {
        let mut controllers = AHCI_CONTROLLERS.lock();
        controllers
            .get_mut(self.controller_index)
            .is_some_and(|controller| {
                controller
                    .split_port_hba(self.port_index)
                    .is_some_and(|(port, _hba)| port.device_present)
            })
    }

    fn blk_total_sectors(&self) -> u64 {
        self.total_sectors
    }

    fn blk_flush(&mut self) -> i32 {
        let mut controllers = AHCI_CONTROLLERS.lock();
        let Some(controller) = controllers.get_mut(self.controller_index) else {
            return KernelError::Io.as_i32();
        };
        let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
            return KernelError::Io.as_i32();
        };
        match port.flush(hba) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_is_rotational(&self) -> bool {
        self.rotational
    }

    fn blk_queue_depth(&self) -> u16 {
        self.queue_depth
    }

    fn blk_batch_begin(
        &mut self,
        requests: &mut [BlockBatchRequest],
    ) -> Option<crate::privileged::egdf::BlockBatchWait> {
        let state = {
            let mut controllers = AHCI_CONTROLLERS.lock();
            let Some(controller) = controllers.get_mut(self.controller_index) else {
                for request in requests {
                    request.result = KernelError::Io.as_i32();
                }
                return None;
            };
            let Some((port, hba)) = controller.split_port_hba(self.port_index) else {
                for request in requests {
                    request.result = KernelError::Io.as_i32();
                }
                return None;
            };
            port.start_batch(hba, requests)
        };
        state.map(|state| {
            crate::privileged::egdf::BlockBatchWait::new(alloc::boxed::Box::new(AhciBatchWait {
                controller_index: self.controller_index,
                port_index: self.port_index,
                state: Some(state),
            }))
        })
    }

    fn blk_execute_batch(&mut self, requests: &mut [BlockBatchRequest]) {
        if let Some(mut wait) = self.blk_batch_begin(requests) {
            let completed = wait.wait();
            wait.finish(requests, completed);
        }
    }
}

/// 校验 AHCI 批量缓冲区长度并返回扇区数.
fn ahci_batch_count(len: usize) -> Result<u16, KernelError> {
    if len == 0 || !len.is_multiple_of(SECTOR_SIZE) {
        return Err(KernelError::InvalidArgument);
    }
    let count = len / SECTOR_SIZE;
    let max = usize::from(MAX_SECTORS_PER_CMD);
    if count > max {
        return Err(KernelError::InvalidArgument);
    }
    Ok(crate::functions::intcast::low_u16_from_usize(count))
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_h2d_fis_read() {
        let fis = H2dFis::read_dma(0x1000, 8);
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0x25);
        assert_eq!(fis.count0, 8);
    }

    #[test]
    fn test_h2d_fis_write() {
        let fis = H2dFis::write_dma(0x2000, 16);
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0x35);
        assert_eq!(fis.count0, 16);
    }

    #[test]
    #[cfg(feature = "ahci-ncq-off")]
    fn test_ahci_ncq_forced_off() {
        assert_eq!(
            ahci_ncq_depth(GHC_CAP_SNCQ, 31, 0x0100),
            1,
            "ahci-ncq-off 必须无视能力位强制回退"
        );
    }

    #[test]
    #[cfg(not(feature = "ahci-ncq-off"))]
    fn test_ahci_ncq_depth_gate() {
        assert_eq!(ahci_ncq_depth(0, 31, 0x0100), 1, "HBA 无 SNCQ 必须回退");
        assert_eq!(
            ahci_ncq_depth(GHC_CAP_SNCQ, 31, 0),
            1,
            "设备无 NCQ 必须回退"
        );
        assert_eq!(ahci_ncq_depth(GHC_CAP_SNCQ, 31, 0x0100), 32);
        assert_eq!(ahci_ncq_depth(GHC_CAP_SNCQ, 0, 0x0100), 1);
        assert_eq!(ahci_ncq_depth(GHC_CAP_SNCQ, 15, 0x0100), 16);
        assert_eq!(
            ahci_ncq_depth(GHC_CAP_SNCQ, 0xFFFF, 0x0100),
            32,
            "深度不得超过 AHCI tag 宽度"
        );
    }

    #[test]
    fn test_h2d_fis_identify() {
        let fis = H2dFis::identify();
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0xEC);
        assert_eq!(fis.device, 0xA0);
    }

    #[test]
    fn test_ahci_device_kind_from_signature() {
        assert_eq!(
            AhciDeviceKind::from_signature(SATA_SIG_ATA),
            AhciDeviceKind::Ata
        );
        assert_eq!(
            AhciDeviceKind::from_signature(SATA_SIG_ATAPI),
            AhciDeviceKind::Atapi
        );
        assert_eq!(
            AhciDeviceKind::from_signature(0x00000000),
            AhciDeviceKind::None
        );
        assert_eq!(
            AhciDeviceKind::from_signature(0xFFFFFFFF),
            AhciDeviceKind::None
        );
    }

    #[test]
    fn test_sata_status_parse() {
        let ssts = SataStatus::from_register(0x0000_0313); // DET=3, Speed=1
        assert!(ssts.is_connected());
        assert_eq!(ssts.device_detection, 3);
        assert_eq!(ssts.interface_speed, 1);

        let ssts_disconnected = SataStatus::from_register(0x0000_0000);
        assert!(!ssts_disconnected.is_connected());
    }

    #[test]
    fn test_sata_status_presence() {
        // DET=0 (无设备) 与 DET=4 (离线) 非在位: comreset 的检出窗口据此
        // 让空端口立即退出, 不烧满链路预算.
        assert!(!SataStatus::from_register(0x0000_0000).is_present());
        assert!(!SataStatus::from_register(0x0000_0004).is_present());

        // DET=1 (已检出未建链) 与 DET=3 (已建链) 都是在位态.
        let detecting = SataStatus::from_register(0x0000_0001);
        assert!(detecting.is_present());
        assert!(!detecting.is_connected());

        let connected = SataStatus::from_register(0x0000_0313);
        assert!(connected.is_present());
        assert!(connected.is_connected());
    }

    #[test]
    fn test_constants() {
        assert_eq!(SECTOR_SIZE, 512);
        assert_eq!(CMD_SLOTS, 32);
        assert_eq!(AHCI_MAX_PORTS, 32);
        assert_eq!(MAX_SECTORS_PER_CMD, 128);
    }

    #[test]
    fn test_ahci_batch_count_contract() {
        assert_eq!(ahci_batch_count(512), Ok(1));
        assert_eq!(ahci_batch_count(512 * 2), Ok(2));
        assert_eq!(
            ahci_batch_count(usize::from(MAX_SECTORS_PER_CMD) * 512),
            Ok(MAX_SECTORS_PER_CMD)
        );
        assert_eq!(ahci_batch_count(0), Err(KernelError::InvalidArgument));
        assert_eq!(ahci_batch_count(513), Err(KernelError::InvalidArgument));
        assert_eq!(
            ahci_batch_count((usize::from(MAX_SECTORS_PER_CMD) + 1) * 512),
            Err(KernelError::InvalidArgument)
        );
    }

    #[test]
    fn test_ahci_port_drive_mapping() {
        // 端口 → EGDF 块设备下标的回写/读取/清除 (端口级热插拔墓碑化依赖)
        let mut port = AhciPort::new(3);
        assert_eq!(port.port_num, 3);
        assert_eq!(port.port_offset(), PORT_REG_BASE + 3 * PORT_REG_STRIDE);
        assert_eq!(port.drive(), None, "新建端口不应携带块设备下标");

        port.set_drive(Some(7));
        assert_eq!(port.drive(), Some(7), "应记录回写的块设备下标");

        port.set_drive(None);
        assert_eq!(port.drive(), None, "墓碑化后应清除块设备下标");
    }

    #[test]
    fn test_port_changes_default_empty() {
        let changes = PortChanges::default();
        assert!(changes.added.is_empty(), "默认无新增端口");
        assert!(changes.removed.is_empty(), "默认无移除端口");
    }

    #[test]
    fn test_valid_sector_buf_contract() {
        assert!(valid_sector_buf(512));
        assert!(valid_sector_buf(1024));
        assert!(!valid_sector_buf(0));
        assert!(!valid_sector_buf(256));
        assert!(!valid_sector_buf(513));
    }
}
