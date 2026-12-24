#![deny(unsafe_code)]
#![deny(missing_docs)]
use crate::functions::fs::KernelError;
use crate::functions::fs::egfs::arc::{EgfsArc, EgfsArcBufType, EgfsArcKey, HV_ARC_DEFAULT_BYTES};
use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType, EgfsCompType, HV_DVA_MAX};
use crate::functions::fs::egfs::checksum::EgfsChecksum;
use crate::functions::fs::egfs::dva::EgfsDva;
use crate::functions::fs::egfs::kernel_device::KernelBlockDevice;
use crate::functions::fs::egfs::metaslab::EgfsMetaslab;
use crate::functions::fs::egfs::portable::block::{EgfsBlockDevice, EgfsFailPoint};
use crate::functions::fs::egfs::spacemap::{
    self, EgfsSpacemapSnapshot, HV_SPACEMAP_SLOTS, SpacemapRecord,
};
use crate::functions::fs::egfs::vdev::{EgfsVdev, EgfsVdevConfig, EgfsVdevState};
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

/// SPA uberblock 魔数 (小端 "HVSF"), 用于识别本池的根元数据块.
pub const HV_SPA_MAGIC: u32 = 0x4856_4653;
/// 每个 vdev 标签内的 uberblock 槽位数, 写出时按 txg 取模环形复用.
pub const HV_UBERBLOCK_COUNT: usize = 128;
/// uberblock 区的起始扇区号.
pub const HV_UBERBLOCK_SECTOR: u32 = 0;
/// vdev 标签区字节数, 位于 metaslab 分配区之前.
pub const HV_VDEV_LABEL_SIZE: u64 = 262_144;
/// 池名缓冲区长度上限 (含结尾 NUL).
pub const HV_POOL_MAX_NAME: usize = 64;

/// 池内块大小的基线, 分配尺寸按此对齐.
pub const HV_POOL_BLOCK_SIZE: u64 = 4096;
/// 单个 metaslab 大小的移位量 (2^24 = 16 MiB).
pub const HV_POOL_METASLAB_SHIFT: u8 = 24;
/// 单个 metaslab 的字节数.
pub const HV_POOL_METASLAB_SIZE: u64 = 1 << HV_POOL_METASLAB_SHIFT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
/// 池的生命周期状态.
pub enum EgfsPoolState {
    /// 池尚未初始化.
    Uninit = 0,
    /// 池已导入并正常服务.
    Active = 1,
    /// 池已导出, 可在其他系统重新导入.
    Exported = 2,
    /// 池已销毁, 数据不可再使用.
    Destroyed = 3,
    /// 因 I/O 错误或管理操作暂停服务.
    Suspended = 4,
    /// 只读模式, 拒绝一切写入.
    ReadOnly = 5,
}

#[derive(Debug, Clone, Copy, zerocopy::IntoBytes, zerocopy::Immutable)]
#[repr(C)]
/// 池的根元数据块, 记录最近一次成功事务组的位置与校验信息.
pub struct EgfsUberblock {
    /// 该 uberblock 对应的事务组编号.
    pub txg: u64,
    /// 指向对象集根块树的块指针.
    pub root_bp: EgfsBlockPointer,
    /// 最近一次写入的 ZIL 提交块指针 (空表示无).
    pub zil_head_bp: EgfsBlockPointer,
    /// 写入该 uberblock 的时间戳 (秒).
    pub timestamp: u64,
    /// 根数据集对象号.
    pub root_dataset_obj: u64,
    /// 池的全局唯一标识.
    pub pool_guid: u64,
    /// 最近一次 checkpoint 的事务组编号; 0 表示无.
    pub checkpoint_txg: u64,
    /// 已持久化的分配水位 (字节偏移; 之后的新分配不得低于该值).
    pub alloc_watermark: u64,
    /// 覆盖本块其余字段的 4×64 位 Fletcher4 校验和.
    pub checksum: [u64; 4],
    /// 魔数; 等于 `HV_SPA_MAGIC` 时才视为有效.
    pub magic: u32,
    /// 归属的 PWM (功率/写管理) 域编号.
    pub subject_domain_id: u16,
    /// 对齐填充, 使块尾保持 8 字节边界.
    pub pad: [u8; 2],
}

impl EgfsUberblock {
    /// 构造全零的无效 uberblock (magic 为 0).
    #[must_use]
    pub const fn null() -> Self {
        Self {
            txg: 0,
            root_bp: EgfsBlockPointer::null(),
            zil_head_bp: EgfsBlockPointer::null(),
            timestamp: 0,
            root_dataset_obj: 0,
            pool_guid: 0,
            checkpoint_txg: 0,
            alloc_watermark: 0,
            checksum: [0; 4],
            magic: 0,
            subject_domain_id: 0,
            pad: [0; 2],
        }
    }

    /// 魔数匹配时返回 `true`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.magic == HV_SPA_MAGIC
    }

    /// 以 Fletcher4 重算校验和并写回 (计算前先把校验和字段清零).
    pub fn compute_checksum(&mut self) {
        self.checksum = [0; 4];
        let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, self.as_bytes());
        self.checksum = ck.value;
    }

    /// 按存储的校验和重算比对, 一致时返回 `true`.
    #[must_use]
    pub fn verify_checksum(&self) -> bool {
        let mut copy = *self;
        let saved = copy.checksum;
        copy.checksum = [0; 4];
        let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, copy.as_bytes());
        ck.value == saved
    }

    /// E6-6: 使用 `IntoBytes` + Immutable derive 编译期验证无 padding, `as_bytes` 为 safe 方法
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        zerocopy::IntoBytes::as_bytes(self)
    }

    /// E6-6: safe 反序列化, 逐字段读取替代 unsafe `read_unaligned`
    #[must_use]
    pub fn from_bytes_unaligned(bytes: &[u8]) -> Option<Self> {
        let size = core::mem::size_of::<Self>();
        if bytes.len() < size {
            return None;
        }
        let mut off = 0usize;
        let txg = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let root_bp = EgfsBlockPointer::from_bytes(&bytes[off..off + EgfsBlockPointer::BYTES])?;
        off += EgfsBlockPointer::BYTES;
        let zil_head_bp = EgfsBlockPointer::from_bytes(&bytes[off..off + EgfsBlockPointer::BYTES])?;
        off += EgfsBlockPointer::BYTES;
        let timestamp = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let root_dataset_obj = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let pool_guid = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let checkpoint_txg = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let alloc_watermark = u64::from_le_bytes(bytes[off..off + 8].try_into().ok()?);
        off += 8;
        let mut checksum = [0u64; 4];
        for i in 0..4 {
            checksum[i] = u64::from_le_bytes(bytes[off + i * 8..off + i * 8 + 8].try_into().ok()?);
        }
        off += 32;
        let magic = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
        off += 4;
        let subject_domain_id = u16::from_le_bytes(bytes[off..off + 2].try_into().ok()?);
        Some(Self {
            txg,
            root_bp,
            zil_head_bp,
            timestamp,
            root_dataset_obj,
            pool_guid,
            checkpoint_txg,
            alloc_watermark,
            checksum,
            magic,
            subject_domain_id,
            pad: [0; 2],
        })
    }
}

// 编译期断言: EgfsUberblock 必须装入 512 字节的 uberblock 区 (UBERBLOCK_MAX_SIZE).
const _: () = assert!(core::mem::size_of::<EgfsUberblock>() <= 512);

/// 池的静态配置: 名称、GUID、块尺寸与只读标志.
pub struct EgfsSpaConfig {
    /// 池名, NUL 结尾.
    pub name: [u8; HV_POOL_MAX_NAME],
    /// 池的唯一标识; 0 表示尚未生成.
    pub guid: u64,
    /// 块大小移位量 (2^ashift 为最小块字节数).
    pub ashift: u8,
    /// 逻辑块字节数.
    pub block_size: u32,
    /// 允许加入的 vdev 数量上限.
    pub max_vdevs: u16,
    /// 是否以只读方式导入.
    pub readonly: bool,
}

impl EgfsSpaConfig {
    /// 由名称构造默认配置 (ashift=12, 4 KiB 块, 最多 8 个 vdev).
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut n = [0u8; HV_POOL_MAX_NAME];
        let b = name.as_bytes();
        let len = b.len().min(HV_POOL_MAX_NAME - 1);
        n[..len].copy_from_slice(&b[..len]);
        Self {
            name: n,
            guid: 0,
            ashift: 12,
            block_size: crate::functions::intcast::low_u32_from_u64(HV_POOL_BLOCK_SIZE),
            max_vdevs: 8,
            readonly: false,
        }
    }
}

/// 待释放项: 单块仅释放该节点 (COW 替换路径), 整树递归释放全部节点.
struct EgfsDeferredFree {
    bp: EgfsBlockPointer,
    whole_tree: bool,
}

/// 存储池抽象 (SPA), 聚合配置、vdev、metaslab、ARC 与事务组状态.
pub struct EgfsSpa {
    /// 池配置, 由自旋锁保护.
    pub config: Mutex<EgfsSpaConfig>,
    /// 池状态 (`EgfsPoolState` 的 u8 编码).
    pub state: AtomicU8,
    /// 当前生效的根元数据块.
    pub uberblock: Mutex<EgfsUberblock>,
    /// 已加入的虚拟设备列表.
    pub vdevs: Mutex<Vec<EgfsVdev>>,
    /// 全部 metaslab 分配单元.
    pub metaslabs: Mutex<Vec<EgfsMetaslab>>,
    /// 该池的读缓存.
    pub arc: EgfsArc,
    /// 当前事务组编号.
    pub txg_current: AtomicU64,
    /// 已持久化的分配水位 (当前单 vdev 的字节偏移).
    pub alloc_watermark: AtomicU64,
    /// 是否正在同步事务组.
    pub txg_syncing: AtomicBool,
    /// 累计分配次数.
    pub alloc_count: AtomicU64,
    /// 累计释放次数.
    pub free_count: AtomicU64,
    /// 累计块读取次数.
    pub read_count: AtomicU64,
    /// 累计块写入次数.
    pub write_count: AtomicU64,
    /// 池是否已完成初始化.
    pub initialized: AtomicBool,
    /// 底层磁盘是否存在.
    pub disk_present: AtomicBool,
    /// 磁盘上是否已有有效池格式.
    pub formatted: AtomicBool,
    /// 最近一次 uberblock 落盘的时间戳.
    pub last_sync_time: AtomicU64,
    /// 是否正在执行 scrub.
    pub scrub_in_progress: AtomicBool,
    /// 最近一次 scrub 覆盖的事务组.
    pub scrub_last_txg: AtomicU64,
    /// 等待提交后回收的旧块/旧树队列.
    deferred_frees: Mutex<Vec<EgfsDeferredFree>>,
}

// SAFETY (Framekernel P2.2.2): EgfsSpa 全部字段 (Mutex<T>, Atomic*, Vec) 自动 Send + Sync。

/// 把 `buf` 按 512 字节扇区写入，尾部不足 `need` 的部分补零.
///
/// `need` 必须是 512 的倍数。完整扇区直接借用 `buf` 下发；只有最后一个不完整
/// 扇区及 4K 对齐补零尾部使用 512 字节栈缓冲，**不分配与文件等大的 padded**.
/// 这样大文件写入不依赖超过 buddy 最大连续块 (2MB) 的堆分配.
fn write_padded_sectors<F>(base_sector: u64, buf: &[u8], need: usize, mut write: F) -> i32
where
    F: FnMut(u64, u32, &[u8]) -> i32,
{
    if !need.is_multiple_of(512) {
        return KernelError::InvalidArgument.as_i32();
    }
    let data_bytes = buf.len().min(need);
    let full_sectors = data_bytes / 512;
    if full_sectors > 0 {
        let full_bytes = full_sectors * 512;
        let rc = write(
            base_sector,
            crate::functions::intcast::low_u32_from_usize(full_sectors),
            &buf[..full_bytes],
        );
        if rc != 0 {
            return rc;
        }
    }
    let mut written = full_sectors * 512;
    while written < need {
        let mut sector_buf = [0u8; 512];
        let avail = data_bytes.saturating_sub(written).min(512);
        if avail > 0 {
            sector_buf[..avail].copy_from_slice(&buf[written..written + avail]);
        }
        let sector = base_sector + (written / 512) as u64;
        let rc = write(sector, 1, &sector_buf);
        if rc != 0 {
            return rc;
        }
        written += 512;
    }
    0
}

impl EgfsSpa {
    /// 构造未初始化的空池: 状态 Uninit, 计数与时间戳归零.
    #[must_use]
    pub fn new() -> Self {
        Self {
            config: Mutex::new(EgfsSpaConfig::new("")),
            state: AtomicU8::new(EgfsPoolState::Uninit as u8),
            uberblock: Mutex::new(EgfsUberblock::null()),
            vdevs: Mutex::new(Vec::new()),
            metaslabs: Mutex::new(Vec::new()),
            arc: EgfsArc::new(),
            txg_current: AtomicU64::new(0),
            alloc_watermark: AtomicU64::new(0),
            txg_syncing: AtomicBool::new(false),
            alloc_count: AtomicU64::new(0),
            free_count: AtomicU64::new(0),
            read_count: AtomicU64::new(0),
            write_count: AtomicU64::new(0),
            initialized: AtomicBool::new(false),
            disk_present: AtomicBool::new(false),
            formatted: AtomicBool::new(false),
            last_sync_time: AtomicU64::new(0),
            scrub_in_progress: AtomicBool::new(false),
            scrub_last_txg: AtomicU64::new(0),
            deferred_frees: Mutex::new(Vec::new()),
        }
    }

    fn generate_guid() -> u64 {
        let t = crate::arch!(timestamp());
        let mut h: u64 = 14_695_981_039_346_656_037;
        h ^= t;
        h = h.wrapping_mul(1_099_511_628_211);
        h ^= t.rotate_left(17);
        h = h.wrapping_mul(1_099_511_628_211);
        h | 1
    }

    /// 取 uberblock 扇区 I/O 的目标 (EGDF 全局驱动器下标, 分区起始 LBA).
    ///
    /// 唯一权威来源是已注册的 vdev 列表: 未注册 vdev 时返回 `None`, 由调用方显式失败.
    /// 不得回落 drive 0 —— 0 号全局下标未必是块设备, 静默兜底会把 I/O 打到错设备上;
    /// 分区偏移亦取自同一 vdev, 避免多盘循环把独立计数器漂移到非首盘.
    fn sector_io_target(&self) -> Option<(Arc<dyn EgfsBlockDevice>, u32)> {
        self.vdevs
            .lock()
            .first()
            .map(|v| (v.device(), v.config.partition_start))
    }

    fn read_sector(&self, sector: u32, buf: &mut [u8]) -> i32 {
        if buf.len() < 512 {
            return KernelError::InvalidArgument.as_i32();
        }
        let Some((device, part_start)) = self.sector_io_target() else {
            return KernelError::NotInitialized.as_i32();
        };
        let phys = sector + part_start;
        device.read_sectors(u64::from(phys), 1, &mut buf[..512])
    }

    fn write_sector(&self, sector: u32, buf: &[u8]) -> i32 {
        if buf.len() < 512 {
            return KernelError::InvalidArgument.as_i32();
        }
        self.write_sectors(sector, &buf[..512])
    }

    /// 连续写入多个扇区到首个 vdev (调用方保证长度是 512 的整数倍).
    fn write_sectors(&self, sector: u32, buf: &[u8]) -> i32 {
        if buf.is_empty() || !buf.len().is_multiple_of(512) {
            return KernelError::InvalidArgument.as_i32();
        }
        let Ok(count) = u32::try_from(buf.len() / 512) else {
            return KernelError::InvalidArgument.as_i32();
        };
        let Some((device, part_start)) = self.sector_io_target() else {
            return KernelError::NotInitialized.as_i32();
        };
        let phys = u64::from(sector) + u64::from(part_start);
        device.write_sectors(phys, count, buf)
    }

    /// 以给定名称初始化池: 生成 GUID、激活 ARC、置 Active 并写入首个 uberblock.
    pub fn init(&self, name: &str) {
        {
            let mut cfg = self.config.lock();
            let mut new_cfg = EgfsSpaConfig::new(name);
            new_cfg.guid = Self::generate_guid();
            *cfg = new_cfg;
        }
        self.arc.init_bytes(HV_ARC_DEFAULT_BYTES);
        self.txg_current.store(1, Ordering::Release);
        self.alloc_watermark.store(0, Ordering::Release);
        self.deferred_frees.lock().clear();
        self.state
            .store(EgfsPoolState::Active as u8, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        self.reset_uberblock();
    }

    /// 重置内存态 uberblock 为当前池的新空根 (清掉旧 `root_bp` / ZIL 头等持久字段).
    ///
    /// 挂载失败转格式化时, `mount_on_device` 已把旧盘 uberblock 写入内存;
    /// 若格式化前不清空这些字段, 新盘会继续携带旧 `root_bp`, 导致重启后解析
    /// 到已废弃元数据或误判为已有持久根.
    pub fn reset_uberblock(&self) {
        let guid = self.config.lock().guid;
        let mut ub = self.uberblock.lock();
        *ub = EgfsUberblock::null();
        ub.magic = HV_SPA_MAGIC;
        ub.txg = 1;
        ub.pool_guid = guid;
        ub.root_dataset_obj = 0;
    }

    /// 加入 vdev 并按容量切分 metaslab; 超过 `max_vdevs` 时返回 `false`.
    ///
    /// 同一 `vdev_id` 重复加入为幂等 no-op (返回 `true`): mount 失败转 format 时
    /// 两条路径都会注册同一驱动器, 重复 push 会令 metaslab 与空闲计数翻倍.
    pub fn add_vdev(&self, config: EgfsVdevConfig) -> bool {
        let drive = crate::functions::intcast::low_u8_from_u16(config.vdev_id);
        self.add_vdev_with_device(config, Arc::new(KernelBlockDevice::new(drive)))
    }

    /// 以注入的块设备后端加入 vdev; 供 host/跨 OS 适配器使用.
    pub fn add_vdev_with_device(
        &self,
        config: EgfsVdevConfig,
        device: Arc<dyn EgfsBlockDevice>,
    ) -> bool {
        let mut vdevs = self.vdevs.lock();
        if vdevs.iter().any(|v| v.config.vdev_id == config.vdev_id) {
            return true;
        }
        let max_vdevs = self.config.lock().max_vdevs;
        if vdevs.len() >= max_vdevs as usize {
            return false;
        }
        let mut vdev = EgfsVdev::new(config, device);
        vdev.state = EgfsVdevState::Healthy;
        let vdev_id = vdev.config.vdev_id;
        let asize = vdev.config.asize;
        vdevs.push(vdev);
        drop(vdevs);
        if let Some(layout) = spacemap::spacemap_layout(asize) {
            let mut ms_list = self.metaslabs.lock();
            let base = layout.metaslab_start;
            let available = asize.saturating_sub(base);
            let n_ms = crate::functions::intcast::low_u32_from_u64(
                available.div_ceil(HV_POOL_METASLAB_SIZE),
            );
            for i in 0..n_ms {
                let ms_start = base + u64::from(i) * HV_POOL_METASLAB_SIZE;
                let ms_size = HV_POOL_METASLAB_SIZE.min(asize.saturating_sub(ms_start));
                if ms_size == 0 {
                    break;
                }
                let ms = EgfsMetaslab::new(
                    crate::functions::intcast::low_u32_from_usize(ms_list.len()),
                    vdev_id,
                    ms_start,
                    ms_size,
                );
                ms_list.push(ms);
            }
        }
        true
    }

    fn vdev_region_target(
        &self,
        vdev_id: u16,
    ) -> Option<(EgfsVdevConfig, Arc<dyn EgfsBlockDevice>)> {
        let vdevs = self.vdevs.lock();
        vdevs
            .iter()
            .find(|v| v.config.vdev_id == vdev_id)
            .map(|v| (v.config.clone(), v.device()))
    }

    fn read_vdev_region(&self, vdev_id: u16, offset: u64, buf: &mut [u8]) -> i32 {
        let Some((config, device)) = self.vdev_region_target(vdev_id) else {
            return KernelError::NoDevice.as_i32();
        };
        if !offset.is_multiple_of(512) || !buf.len().is_multiple_of(512) || buf.is_empty() {
            return KernelError::InvalidArgument.as_i32();
        }
        let Ok(count) = u32::try_from(buf.len() / 512) else {
            return KernelError::InvalidArgument.as_i32();
        };
        let sector = u64::from(config.partition_start) + offset / 512;
        device.read_sectors(sector, count, buf)
    }

    fn write_vdev_region(&self, vdev_id: u16, offset: u64, buf: &[u8]) -> i32 {
        let Some((config, device)) = self.vdev_region_target(vdev_id) else {
            return KernelError::NoDevice.as_i32();
        };
        if !offset.is_multiple_of(512) || !buf.len().is_multiple_of(512) || buf.is_empty() {
            return KernelError::InvalidArgument.as_i32();
        }
        let Ok(count) = u32::try_from(buf.len() / 512) else {
            return KernelError::InvalidArgument.as_i32();
        };
        let sector = u64::from(config.partition_start) + offset / 512;
        device.write_sectors(sector, count, buf)
    }

    /// 将当前全部 vdev 的 metaslab 位图写入各自保留区的双槽 spacemap.
    ///
    /// `seq` 同时决定槽位奇偶; 提交前与提交后两次写入使用不同 seq, 使掉电时
    /// 总能选到与 uberblock txg 匹配且语义安全的一份位图.
    pub fn write_spacemaps_to_disk(&self, txg: u64, seq: u64) -> i32 {
        let pool_guid = { self.uberblock.lock().pool_guid };
        let vdevs: Vec<(u16, u64)> = {
            let guard = self.vdevs.lock();
            guard
                .iter()
                .map(|v| (v.config.vdev_id, v.config.asize))
                .collect()
        };
        for (vdev_id, asize) in vdevs {
            let Some(layout) = spacemap::spacemap_layout(asize) else {
                return KernelError::NoSpace.as_i32();
            };
            let records: Vec<SpacemapRecord> = {
                let ms_list = self.metaslabs.lock();
                spacemap::collect_records(&ms_list, vdev_id)
            };
            let Ok(slot_bytes) = usize::try_from(layout.slot_bytes) else {
                return KernelError::NoSpace.as_i32();
            };
            let Some(encoded) =
                spacemap::encode_spacemap(vdev_id, pool_guid, txg, seq, &records, slot_bytes)
            else {
                crate::slog_err!(
                    FS,
                    "[EGFS] spacemap 编码失败: vdev={} txg={} records={}",
                    vdev_id,
                    txg,
                    records.len()
                );
                return KernelError::NoSpace.as_i32();
            };
            let slot = (seq % HV_SPACEMAP_SLOTS) * layout.slot_bytes;
            let offset = layout.area_offset.saturating_add(slot);
            let rc = self.write_vdev_region(vdev_id, offset, &encoded);
            if rc != 0 {
                crate::slog_err!(
                    FS,
                    "[EGFS] spacemap 写盘失败: vdev={} txg={} offset={} rc={}",
                    vdev_id,
                    txg,
                    offset,
                    rc
                );
                return rc;
            }
        }
        0
    }

    /// 从各 vdev 保留区按 txg 精确恢复 metaslab 位图.
    ///
    /// 要求所有 vdev 都存在 `txg == committed_txg` 的有效快照且记录与当前
    /// metaslab 布局逐项一致; 任一不满足返回 `false`, 由调用方回退水位模式.
    pub fn load_spacemaps_from_disk(&self, committed_txg: u64, pool_guid: u64) -> bool {
        let vdevs: Vec<(u16, u64)> = {
            let guard = self.vdevs.lock();
            guard
                .iter()
                .map(|v| (v.config.vdev_id, v.config.asize))
                .collect()
        };
        if vdevs.is_empty() {
            return false;
        }
        let vdev_count = vdevs.len();
        let mut snapshots: Vec<EgfsSpacemapSnapshot> = Vec::new();
        for (vdev_id, asize) in vdevs {
            let Some(layout) = spacemap::spacemap_layout(asize) else {
                return false;
            };
            let Ok(slot_bytes) = usize::try_from(layout.slot_bytes) else {
                return false;
            };
            let mut best: Option<EgfsSpacemapSnapshot> = None;
            for slot_idx in 0..HV_SPACEMAP_SLOTS {
                let offset = layout
                    .area_offset
                    .saturating_add(slot_idx.saturating_mul(layout.slot_bytes));
                let mut slot = alloc::vec![0u8; slot_bytes];
                if self.read_vdev_region(vdev_id, offset, &mut slot) != 0 {
                    continue;
                }
                let Some(snapshot) = spacemap::decode_spacemap(&slot) else {
                    continue;
                };
                if snapshot.vdev_id != vdev_id
                    || snapshot.pool_guid != pool_guid
                    || snapshot.txg > committed_txg
                {
                    continue;
                }
                if best
                    .as_ref()
                    .is_none_or(|cur| (snapshot.txg, snapshot.seq) > (cur.txg, cur.seq))
                {
                    best = Some(snapshot);
                }
            }
            match best {
                Some(snapshot) if snapshot.txg == committed_txg => snapshots.push(snapshot),
                _ => return false,
            }
        }
        // 先完整校验布局与位图长度, 通过后再一次性改位图, 避免半恢复状态.
        let mut ms_list = self.metaslabs.lock();
        if snapshots.len() != vdev_count {
            return false;
        }
        let mut matched = alloc::vec![false; ms_list.len()];
        let mut updates: Vec<(usize, SpacemapRecord)> = Vec::new();
        for snapshot in snapshots {
            for record in snapshot.records {
                let Some(idx) = ms_list.iter().position(|ms| {
                    ms.vdev_id == record.vdev_id
                        && ms.start == record.start
                        && ms.size == record.size
                        && ms.max_block == record.max_block
                }) else {
                    return false;
                };
                if matched[idx] {
                    return false;
                }
                let words = (record.max_block as usize).div_ceil(64);
                if record.bitmap.len() != words || ms_list[idx].bitmap.len() != words {
                    return false;
                }
                matched[idx] = true;
                updates.push((idx, record));
            }
        }
        if !matched.iter().all(|&v| v) {
            return false;
        }
        for (idx, record) in updates {
            if !ms_list[idx].restore_bitmap(&record.bitmap, record.max_block) {
                return false;
            }
        }
        true
    }

    /// 登记一个已过期的单块, 等待提交后回收.
    pub fn defer_free_block(&self, bp: &EgfsBlockPointer) {
        if bp.is_null() || bp.is_hole() {
            return;
        }
        self.deferred_frees.lock().push(EgfsDeferredFree {
            bp: *bp,
            whole_tree: false,
        });
    }

    /// 登记一棵已过期的整树, 等待提交后递归回收.
    pub fn defer_free_tree(&self, root: &EgfsBlockPointer) {
        if root.is_null() || root.is_hole() {
            return;
        }
        self.deferred_frees.lock().push(EgfsDeferredFree {
            bp: *root,
            whole_tree: true,
        });
    }

    /// 丢弃尚未回收的延迟释放队列 (例如回滚使旧根重新成为当前根时).
    pub fn discard_deferred_frees(&self) {
        self.deferred_frees.lock().clear();
    }

    /// 回收全部已登记的旧块/旧树; 仅在对应提交已落盘且无快照/克隆引用时调用.
    pub fn release_deferred_frees(&self) -> usize {
        let pending = {
            let mut guard = self.deferred_frees.lock();
            core::mem::take(&mut *guard)
        };
        let txg = self.current_txg();
        let mut released = 0usize;
        for item in pending {
            if item.whole_tree {
                released = released.saturating_add(
                    crate::functions::fs::egfs::block_tree::free_bp_tree(self, &item.bp, txg),
                );
            } else {
                self.free(&item.bp, txg);
                released = released.saturating_add(1);
            }
        }
        released
    }

    /// 冷恢复时按持久化水位占用首 vdev 中水位以下的块, 并更新内存水位.
    pub fn restore_alloc_watermark(&self, watermark: u64) {
        let first_vdev_id = {
            let vdevs = self.vdevs.lock();
            vdevs.first().map(|v| v.config.vdev_id)
        };
        {
            let mut ms_list = self.metaslabs.lock();
            for ms in ms_list.iter_mut() {
                if Some(ms.vdev_id) == first_vdev_id {
                    ms.reserve_below(watermark);
                }
            }
        }
        self.alloc_watermark.store(watermark, Ordering::Release);
    }

    /// 返回当前已持久化的分配水位 (字节偏移).
    #[must_use]
    pub fn alloc_watermark(&self) -> u64 {
        self.alloc_watermark.load(Ordering::Acquire)
    }

    /// 在可用 metaslab 中顺序挑选首个可用者, 分配对齐块并返回块指针.
    pub fn allocate(
        &self,
        size: u64,
        kind: EgfsCksumType,
        comp: EgfsCompType,
        txg: u64,
    ) -> Option<EgfsBlockPointer> {
        let rounded = size.div_ceil(HV_POOL_BLOCK_SIZE) * HV_POOL_BLOCK_SIZE;
        let mut ms_list = self.metaslabs.lock();
        // 顺序优先选择编号最小的可用 metaslab, 使物理分配单调前进;
        // 配合持久化分配水位即可在冷恢复后从水位之后继续分配.
        let mut selected: Option<(usize, u16, u64)> = None;
        let candidates = ms_list.len();
        for i in 0..candidates {
            {
                let ms = &ms_list[i];
                if !ms.is_available() || ms.free_space.load(Ordering::Relaxed) < rounded {
                    continue;
                }
            }
            let vdev_id = ms_list[i].vdev_id;
            if let Some(offset) = ms_list[i].alloc(rounded) {
                selected = Some((i, vdev_id, offset));
                break;
            }
        }
        let Some((ms_idx, best_vdev_id, offset)) = selected else {
            let total_free: u64 = ms_list
                .iter()
                .map(|m| m.free_space.load(Ordering::Relaxed))
                .sum();
            crate::slog_err!(
                FS,
                "[EGFS] allocate failed: size={} rounded={} ms_count={} total_free={}",
                size,
                rounded,
                ms_list.len(),
                total_free
            );
            return None;
        };
        let _ = ms_idx;
        drop(ms_list);
        self.alloc_watermark
            .fetch_max(offset.saturating_add(rounded), Ordering::AcqRel);
        let dva = EgfsDva::new(
            best_vdev_id,
            offset,
            crate::functions::intcast::low_u32_from_u64(rounded),
        );
        let mut bp = EgfsBlockPointer::null();
        bp.set_dva(0, dva);
        bp.prop.set_cksum_type(kind);
        bp.prop.set_comp_type(comp);
        bp.prop.logical_size = crate::functions::intcast::low_u32_from_u64(size);
        bp.prop.physical_size = crate::functions::intcast::low_u32_from_u64(rounded);
        bp.set_birth(txg);
        self.alloc_count.fetch_add(1, Ordering::Relaxed);
        Some(bp)
    }

    /// 按块指针中的 DVA 把空间归还给对应的 metaslab.
    pub fn free(&self, bp: &EgfsBlockPointer, _txg: u64) {
        for i in 0..HV_DVA_MAX {
            if let Some(dva) = bp.get_dva(i) {
                let mut ms_list = self.metaslabs.lock();
                for ms in ms_list.iter_mut() {
                    if ms.vdev_id == dva.vdev_id {
                        let rel = dva.offset.saturating_sub(ms.start);
                        if rel < ms.size {
                            ms.free(dva.offset, u64::from(dva.asize));
                            break;
                        }
                    }
                }
            }
        }
        self.free_count.fetch_add(1, Ordering::Relaxed);
    }

    /// 按块指针把数据块读入 `buf`; 成功返回 0, 全部 DVA 失败返回 -1.
    ///
    /// B-05: vdev 锁只保护查找与配置快照, 实际块 I/O 在锁外执行. 这样多个
    /// 用户读可同时进入块队列, 由队列/驱动形成多请求在途; 不得在 vdev 锁内
    /// 等待 I/O (锁序硬规则).
    pub fn read_bp(&self, bp: &EgfsBlockPointer, buf: &mut [u8]) -> i32 {
        for i in 0..HV_DVA_MAX {
            if let Some(dva) = bp.get_dva(i) {
                let len = crate::functions::intcast::usize_from_u64(u64::from(dva.asize));
                if buf.len() < len {
                    continue;
                }
                if self.read_dva(*dva, 0, len, buf) == 0 {
                    self.note_read(dva.vdev_id);
                    return 0;
                }
            }
        }
        -1
    }

    /// 按块指针读取并经 ARC 缓存; 命中时直接复制, 未命中读盘后按预算尝试缓存.
    ///
    /// 缓存失败 (预算不足/脏块阻塞) 不影响本次读取返回; `buf_type` 决定数据类型记账.
    pub fn read_bp_cached(
        &self,
        bp: &EgfsBlockPointer,
        buf: &mut [u8],
        buf_type: EgfsArcBufType,
    ) -> i32 {
        let Some(dva) = bp.get_dva(0).copied() else {
            return self.read_bp(bp, buf);
        };
        let len = crate::functions::intcast::usize_from_u64(u64::from(dva.asize));
        if len == 0 || buf.len() < len {
            return self.read_bp(bp, buf);
        }
        let key = EgfsArcKey::new(dva.vdev_id, dva.offset, bp.birth_txg);
        if let Some(data) = self.arc.lookup_slice(&key) {
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            return 0;
        }
        let rc = self.read_bp(bp, buf);
        if rc == 0 {
            let _ = self.arc.insert(key, &buf[..len], buf_type);
        }
        rc
    }

    /// 按块指针读取逻辑区间 `[offset, offset+len)`, 不要求整块读入.
    ///
    /// 数据块通常是未压缩、未加密的连续 DVA; 文件系统按 4 KiB 块读取时只
    /// 下发所需扇区, 避免每次读 4 KiB 都把整文件块指针读一遍. 非对齐区间
    /// 先读覆盖扇区到临时缓冲区再切片. 压缩/加密块返回 `NotSupported`, 由
    /// 调用方回退整块读.
    pub fn read_bp_range(
        &self,
        bp: &EgfsBlockPointer,
        offset: u64,
        len: usize,
        buf: &mut [u8],
    ) -> i32 {
        if buf.len() < len {
            return KernelError::InvalidArgument.as_i32();
        }
        if bp.prop.comp_type != EgfsCompType::Off as u8 || bp.prop.encrypted != 0 {
            return KernelError::NotSupported.as_i32();
        }
        for i in 0..HV_DVA_MAX {
            if let Some(dva) = bp.get_dva(i) {
                let Some(end) = offset.checked_add(u64::try_from(len).unwrap_or(u64::MAX)) else {
                    continue;
                };
                if end <= u64::from(dva.asize) && self.read_dva(*dva, offset, len, buf) == 0 {
                    self.note_read(dva.vdev_id);
                    return 0;
                }
            }
        }
        -1
    }

    /// 在 vdev 锁外读一个 DVA 的逻辑区间; 返回 0 或负 errno.
    fn read_dva(&self, dva: EgfsDva, offset: u64, len: usize, buf: &mut [u8]) -> i32 {
        let target = {
            let vdevs = self.vdevs.lock();
            vdevs
                .iter()
                .find(|v| v.config.vdev_id == dva.vdev_id)
                .map(|v| (v.config.clone(), v.device()))
        };
        let Some((config, device)) = target else {
            return KernelError::NoDevice.as_i32();
        };
        let Some(abs) = dva.offset.checked_add(offset) else {
            return KernelError::InvalidArgument.as_i32();
        };
        let delta = crate::functions::intcast::usize_from_u64(abs % 512);
        let start_sector = abs / 512;
        let Some(end_sector) = abs
            .checked_add(u64::try_from(len).unwrap_or(u64::MAX))
            .map(|end| end.div_ceil(512))
        else {
            return KernelError::InvalidArgument.as_i32();
        };
        let count = match u32::try_from(end_sector.saturating_sub(start_sector)) {
            Ok(count) if count > 0 => count,
            _ => return KernelError::InvalidArgument.as_i32(),
        };
        if delta == 0 && len.is_multiple_of(512) {
            return EgfsVdev::read_sectors_with_device(
                device.as_ref(),
                &config,
                start_sector,
                count,
                &mut buf[..len],
            );
        }
        let Ok(need) = usize::try_from(u64::from(count) * 512) else {
            return KernelError::InvalidArgument.as_i32();
        };
        let mut tmp = alloc::vec![0u8; need];
        let rc = EgfsVdev::read_sectors_with_device(
            device.as_ref(),
            &config,
            start_sector,
            count,
            &mut tmp,
        );
        if rc != 0 {
            return rc;
        }
        if delta + len > tmp.len() {
            return KernelError::InvalidArgument.as_i32();
        }
        buf[..len].copy_from_slice(&tmp[delta..delta + len]);
        0
    }

    /// 记录一次成功读并推进 vdev 统计; 短锁, 不跨 I/O.
    fn note_read(&self, vdev_id: u16) {
        self.read_count.fetch_add(1, Ordering::Relaxed);
        if let Some(vdev) = self
            .vdevs
            .lock()
            .iter_mut()
            .find(|v| v.config.vdev_id == vdev_id)
        {
            vdev.note_read();
        }
    }

    /// 按块指针写入数据块; 成功返回 0, 否则返回底层错误码.
    pub fn write_bp(&self, bp: &EgfsBlockPointer, buf: &[u8]) -> i32 {
        for i in 0..HV_DVA_MAX {
            if let Some(dva) = bp.get_dva(i) {
                let mut vdevs = self.vdevs.lock();
                if let Some(vdev) = vdevs.iter_mut().find(|v| v.config.vdev_id == dva.vdev_id) {
                    let sector = dva.offset / 512;
                    let count = dva.asize.div_ceil(512);
                    // 块设备按整扇区写: 逻辑长度不是 512 倍数时补零到块物理尺寸,
                    // 否则 write_sectors 的缓冲区下界校验会拒写 (数据丢失级).
                    // 完整扇区直接引用 buf; 仅尾部 (最多一个 4K 块) 用 512 字节栈缓冲补零,
                    // 不为整个文件分配 padded —— LC-2-c 真实 Python ELF 6.8MB 会请求
                    // >2MB 的 GlobalAlloc 连续物理块, 超出 buddy MAX_BUDDY_ORDER(2MB)
                    // 上限, 旧路径分配被截断后按 6.8MB 清零写穿相邻物理页 (包括
                    // SOCKET_STORAGE), 表现为 DHCP 掉配置 + socket_egress #GP.
                    let need = crate::functions::intcast::usize_from_u64(u64::from(count) * 512);
                    let result = write_padded_sectors(sector, buf, need, |sec, cnt, data| {
                        vdev.write_sectors(sec, cnt, data)
                    });
                    if result != 0 {
                        return result;
                    }
                }
            }
        }
        self.write_count.fetch_add(1, Ordering::Relaxed);
        0
    }

    /// 下发一次设备持久化屏障, 不写 uberblock, 成功返回 0.
    ///
    /// 提交路径必须在写中间 uberblock 之前调用: 只有先把 ZIL/元数据/spacemap
    /// 刷到介质, 掉电时才不会出现 uberblock 指向半写 ZIL block 的悬挂状态.
    pub fn flush_device(&self) -> i32 {
        self.sector_io_target()
            .map_or(KernelError::NotInitialized.as_i32(), |(device, _)| {
                let before = device.failpoint(EgfsFailPoint::FlushBefore);
                if before != 0 {
                    return before;
                }
                let rc = device.flush();
                if rc != 0 {
                    return rc;
                }
                device.failpoint(EgfsFailPoint::FlushAfter)
            })
    }

    /// 清空全部 uberblock 环形槽位并刷盘, 供重新格式化复用旧盘时消除旧高 txg 槽.
    ///
    /// 挂载按最高有效 txg 选槽; 若只写一个新 txg=1 槽而不清理旧槽, 重新格式化
    /// 后会把旧文件系统的 uberblock 重新选回来.
    pub fn clear_uberblock_ring(&self) -> i32 {
        // 128 个环形槽位连续排列, 一次性批量清零; 逐扇区同步写会让格式化在
        // 慢盘上退化成上百次等待轮次.
        let zeros = alloc::vec![0u8; HV_UBERBLOCK_COUNT * 512];
        let rc = self.write_sectors(HV_UBERBLOCK_SECTOR, &zeros);
        if rc != 0 {
            return rc;
        }
        self.flush_device()
    }

    /// 计算校验和, 把当前 uberblock 写入环形槽位, 并更新落盘时间戳.
    ///
    /// 成功返回 0; uberblock 无效或扇区写失败时返回错误码并打印诊断,
    /// 且**不**推进 `last_sync_time` (避免失败被读成"已同步").
    pub fn write_uberblock_to_disk(&self) -> i32 {
        let mut ub = self.uberblock.lock();
        if !ub.is_valid() {
            crate::slog_err!(FS, "[EGFS] uberblock 落盘失败: magic 无效 (池未初始化)");
            return KernelError::NotInitialized.as_i32();
        }
        ub.compute_checksum();
        let copy = *ub;
        drop(ub);
        let ub_bytes = copy.as_bytes();
        let ub_sector =
            crate::functions::intcast::low_u32_from_u64(self.txg_current.load(Ordering::Relaxed))
                % crate::functions::intcast::low_u32_from_usize(HV_UBERBLOCK_COUNT);
        let sector = HV_UBERBLOCK_SECTOR + ub_sector;
        let mut sector_buf = [0u8; 512];
        let copy_len = ub_bytes.len().min(512);
        sector_buf[..copy_len].copy_from_slice(&ub_bytes[..copy_len]);
        let before_rc = self.failpoint(EgfsFailPoint::UberblockBefore);
        if before_rc != 0 {
            return before_rc;
        }
        let rc = self.write_sector(sector, &sector_buf);
        if rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] uberblock 落盘失败: sector={} rc={} (drive 未绑定或 I/O 错误)",
                sector,
                rc
            );
            return rc;
        }
        let after_rc = self.failpoint(EgfsFailPoint::UberblockAfter);
        if after_rc != 0 {
            return after_rc;
        }
        // 块层写完成只代表请求已交给驱动; uberblock 是本轮提交的根,
        // 必须再下发一次持久化屏障, 才能把 sync 成功与设备缓存分离.
        let flush_rc = self.flush_device();
        if flush_rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] uberblock 持久化屏障失败: sector={} rc={}",
                sector,
                flush_rc
            );
            return flush_rc;
        }
        self.last_sync_time
            .store(crate::arch!(timestamp()), Ordering::Relaxed);
        0
    }

    /// 从全部槽位中扫描, 返回 magic 与校验和均有效且 txg 最大的 uberblock.
    ///
    /// 环形槽位回绕后高编号槽位可能是旧事务组, 不能简单取首个有效槽位.
    pub fn read_uberblock_from_disk(&self) -> Option<EgfsUberblock> {
        let mut best: Option<EgfsUberblock> = None;
        for i in 0..HV_UBERBLOCK_COUNT {
            let sector = HV_UBERBLOCK_SECTOR + crate::functions::intcast::low_u32_from_usize(i);
            let mut sector_buf = [0u8; 512];
            if self.read_sector(sector, &mut sector_buf) != 0 {
                continue;
            }
            let Some(ub) = EgfsUberblock::from_bytes_unaligned(&sector_buf) else {
                continue;
            };
            if ub.is_valid() && ub.verify_checksum() && best.is_none_or(|prev| ub.txg >= prev.txg) {
                best = Some(ub);
            }
        }
        best
    }

    /// 调用设备 failpoint 钩子; 默认设备返回 0, 故障注入设备可在此模拟掉电.
    pub fn failpoint(&self, point: EgfsFailPoint) -> i32 {
        self.sector_io_target()
            .map_or(KernelError::NotInitialized.as_i32(), |(device, _)| {
                device.failpoint(point)
            })
    }

    /// 把当前 uberblock 同步落盘, 返回底层错误码 (0 表示成功).
    pub fn sync_uberblock(&self) -> i32 {
        self.write_uberblock_to_disk()
    }

    /// 返回计数器快照: (分配数, 释放数, 读次数, 写次数, 当前 txg).
    pub fn get_stats(&self) -> (u64, u64, u64, u64, u64) {
        (
            self.alloc_count.load(Ordering::Relaxed),
            self.free_count.load(Ordering::Relaxed),
            self.read_count.load(Ordering::Relaxed),
            self.write_count.load(Ordering::Relaxed),
            self.txg_current.load(Ordering::Relaxed),
        )
    }

    /// 池是否已完成初始化.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// 底层磁盘是否在位.
    pub fn is_disk_present(&self) -> bool {
        self.disk_present.load(Ordering::Acquire)
    }

    /// 磁盘上是否已有有效的池格式.
    pub fn is_formatted(&self) -> bool {
        self.formatted.load(Ordering::Acquire)
    }

    /// 事务组自增并返回新编号.
    pub fn advance_txg(&self) -> u64 {
        self.txg_current.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// 返回当前事务组编号.
    pub fn current_txg(&self) -> u64 {
        self.txg_current.load(Ordering::Acquire)
    }
}

impl Default for EgfsSpa {
    /// 委托 [`EgfsSpa::new`] 构造未初始化的空池.
    fn default() -> Self {
        Self::new()
    }
}

// DECISION-080: SPA 纯逻辑断言 (配置名 / uberblock) 以本文件源侧 #[cfg(test)] 为唯一归属.
#[cfg(test)]
mod tests {
    use super::*;

    // ==== SPA 配置 / Uberblock ====

    /// 池名写入应以 NUL 截断并保留前缀.
    #[test]
    fn test_spa_config_name() {
        let cfg = EgfsSpaConfig::new("test-pool");
        let name = core::str::from_utf8(&cfg.name)
            .unwrap_or("")
            .trim_end_matches('\0');
        assert!(name.starts_with("test-pool"), "expected test-pool prefix");
    }

    /// 空 uberblock magic 为 0, 应判定无效.
    #[test]
    fn test_spa_uberblock_null() {
        let ub = EgfsUberblock::null();
        assert!(!ub.is_valid(), "null uberblock should be invalid");
    }

    /// 计算校验和后应立即通过自校验.
    #[test]
    fn test_spa_uberblock_checksum() {
        let mut ub = EgfsUberblock {
            txg: 1,
            root_bp: EgfsBlockPointer::null(),
            zil_head_bp: EgfsBlockPointer::null(),
            timestamp: 100,
            root_dataset_obj: 0,
            pool_guid: 0xABCD,
            checkpoint_txg: 0,
            alloc_watermark: 0,
            checksum: [0; 4],
            magic: HV_SPA_MAGIC,
            subject_domain_id: 0,
            pad: [0; 2],
        };
        ub.compute_checksum();
        assert!(ub.verify_checksum(), "checksum should verify");
    }

    /// magic 被篡改后应判定无效.
    #[test]
    fn test_spa_uberblock_invalid_magic() {
        let mut ub = EgfsUberblock::null();
        ub.magic = 0xDEADBEEF;
        assert!(!ub.is_valid(), "wrong magic should be invalid");
    }

    /// 尾部不足/4K 对齐补零只走 512B 缓冲，且完整扇区原样下发、扇区号连续.
    #[test]
    fn test_write_padded_sectors_tail_zero_fill() {
        let buf: Vec<u8> = (0..4097).map(|i| (i % 251) as u8).collect();
        let mut writes = Vec::new();
        let mut collected = Vec::new();
        let rc = write_padded_sectors(10, &buf, 8192, |sec, count, data| {
            assert_eq!(data.len(), count as usize * 512);
            writes.push((sec, count, data.len()));
            collected.extend_from_slice(data);
            0
        });
        assert_eq!(rc, 0);
        assert_eq!(writes[0], (10, 8, 4096), "完整扇区应一次直传");
        assert_eq!(
            writes.len(),
            9,
            "4097B 在 8192B 物理块内 = 1 整段 + 8 尾扇区"
        );
        let mut expect_sector = 10u64;
        for (sec, count, _) in &writes {
            assert_eq!(*sec, expect_sector);
            expect_sector += u64::from(*count);
        }
        assert_eq!(collected.len(), 8192);
        assert_eq!(&collected[..4097], &buf[..]);
        assert!(collected[4097..].iter().all(|&b| b == 0), "尾部应补零");
    }

    /// 恰好整块长度时只下发一次，不进入尾扇区循环.
    #[test]
    fn test_write_padded_sectors_exact_block() {
        let buf: Vec<u8> = core::iter::repeat_n(0x5A, 8192).collect();
        let mut writes = Vec::new();
        let rc = write_padded_sectors(0, &buf, 8192, |sec, count, data| {
            writes.push((sec, count, data.len()));
            0
        });
        assert_eq!(rc, 0);
        assert_eq!(writes, alloc::vec![(0, 16, 8192)]);
    }
}
