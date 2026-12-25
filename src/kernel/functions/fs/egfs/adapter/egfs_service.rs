#![deny(unsafe_code)]
#![deny(missing_docs)]
//! Edgine 的 EGFS 服务适配器.
//!
//! 本模块收拢 Edgine 专属职责: 全局单例、块设备扫描、分区探测、热插拔与 FREG 恢复注册.
//! 文件系统核心状态由 [`Egfs`] 实例持有, 核心不依赖全局单例.

use crate::functions::fs::egfs::dmu::HV_DMU_OBJ_ROOT;
use crate::functions::fs::egfs::egfs_core::Egfs;
use crate::functions::fs::egfs::egfs_data::{EgfsData, EgfsMode};
use crate::functions::fs::egfs::kernel_device::KernelBlockDevice;
use crate::functions::fs::egfs::portable::block::EgfsBlockDevice;
use crate::functions::fs::egfs::portable::mem::MemBlockDevice;
use crate::functions::fs::egfs::vdev::{EgfsVdevConfig, EgfsVdevState};
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use crate::functions::sync::once::OnceCell;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Deref;
use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

fn egfs_save() {}

fn egfs_restore() {
    let core = get_egfs_service().data();
    core.initialized.store(false, Ordering::Release);
    core.mounted.store(false, Ordering::Release);
    core.spa.init("edgine-pool");
    core.setup_zil_datasets();
    core.root_ds_id.store(0, Ordering::Release);
    core.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
    core.mounted.store(true, Ordering::Release);
    core.initialized.store(true, Ordering::Release);
    crate::slog_info!(FS, "[EGFS] Recovery: domain restored");
}

fn egfs_reset() {
    crate::slog_warn!(FS, "[EGFS] Recovery: domain hard reset");
    // J-03 (2026-09-08, G-10 方案 C): 空壳实装 — 显式重建 objset, 供FREG硬重置恢复路径
    get_egfs_service().data().reset();
}

/// EGFS 的 Edgine 适配器: 持有核心实例与磁盘发现状态.
pub struct EgfsService {
    core: Egfs,
    drives_discovered: Mutex<Vec<(u8, u32)>>,
    disk_drive: AtomicU8,
    partition_start: AtomicU32,
}

impl EgfsService {
    fn new() -> Self {
        Self {
            core: Egfs::from_data(EgfsData::new()),
            drives_discovered: Mutex::new(Vec::new()),
            disk_drive: AtomicU8::new(0),
            partition_start: AtomicU32::new(0),
        }
    }

    /// 访问核心文件系统数据 (文件读写/目录/快照等).
    pub fn data(&self) -> &EgfsData {
        self.core.data()
    }

    /// 已发现的 Edgine/EGFS 磁盘驱动器列表.
    pub fn drives_discovered(&self) -> Vec<(u8, u32)> {
        self.drives_discovered.lock().clone()
    }

    /// 扫描所有已注册的块设备，返回检测到的驱动器列表 (`drive_id`, `partition_start_lba`)
    /// 对于已格式化的磁盘读取 `Edgine` 签名，对于空白磁盘使用默认分区起始偏移
    fn scan_all_drives() -> Vec<(u8, u32)> {
        let mut discovered = Vec::new();
        // 扫描 0..8 号驱动器 (足够覆盖当前硬件)
        for drive in 0..8u8 {
            let device = KernelBlockDevice::new(drive);
            if device.sector_count() == 0 {
                continue;
            }
            let mut cfg = [0u8; 512];
            let r = device.read_sectors(2046, 1, &mut cfg);
            // 检查 Edgine/EGFS 签名扇区 (LBA 2046)
            let part_start =
                if r >= 0 && cfg[0] == b'A' && cfg[1] == b'N' && cfg[2] == b'T' && cfg[3] == b'X' {
                    u32::from_le_bytes([cfg[4], cfg[5], cfg[6], cfg[7]])
                } else {
                    16384u32 // BOOT_PART_SECTORS 默认值 (空白磁盘)
                };
            discovered.push((drive, part_start));
        }
        crate::slog_info!(
            FS,
            "[EGFS] scan: {} block device(s) in registry, {} drive(s) available",
            KernelBlockDevice::device_count(),
            discovered.len()
        );
        discovered
    }

    /// 首次初始化: 探测并挂载磁盘 (磁盘模式) 或建立内存数据集, 幂等.
    ///
    /// 保留旧 auto-format 行为供显式初始化入口使用; 内核启动路径改用
    /// [`EgfsService::init_existing_only`], 不在 boot 临界路径写入空盘.
    pub fn init(&self) {
        self.init_with_policy(true);
    }

    /// 严格启动初始化: 只挂载已有有效 uberblock 的磁盘, 绝不格式化空盘.
    ///
    /// 所有已发现磁盘都无有效 uberblock 时保持磁盘原样, 回落内存模式;
    /// 调用方 (boot) 随后因 `is_disk_mode()==false` 走 ramfs 救援/安装介质路径.
    pub fn init_existing_only(&self) {
        self.init_with_policy(false);
    }

    fn init_with_policy(&self, allow_format: bool) {
        // J-03 (2026-09-08, G-10 方案 C): init 幂等化 — 重复 init 不再重建 objset.
        // 原行为: 重复 init 经 setup_zil_datasets → EgfsObjSet::init 清空 objects,
        // 静默清空磁盘数据 (挂载重试/热插拔重建/FREG故障恢复场景灾难性).
        // 显式重建改经 reset() (FREG恢复钩子 egfs_reset/egfs_restore 调用).
        let core = self.data();
        if core.is_initialized() {
            crate::slog_info!(
                FS,
                "[EGFS] init() skipped: already initialized (idempotent, data preserved)"
            );
            return;
        }
        crate::slog_info!(FS, "[EGFS] Initializing...");

        // Step 1: 扫描所有块设备, 发现 Edgine/EGFS 磁盘
        let discovered = Self::scan_all_drives();
        let has_any_disk = !discovered.is_empty();

        core.spa.disk_present.store(has_any_disk, Ordering::Release);
        {
            let mut list = self.drives_discovered.lock();
            list.clone_from(&discovered);
        }

        // 初始化 SPA (根据是否有磁盘选择 disk / memory 模式)
        core.spa.init("edgine-pool");

        if has_any_disk {
            // Step 2: 尝试从已发现的磁盘挂载 EGFS (uberblock 验证)
            let first = discovered[0];
            self.disk_drive.store(first.0, Ordering::Release);
            let mut mounted_any = false;

            for (drive_id, part_start) in &discovered {
                self.disk_drive.store(*drive_id, Ordering::Release);
                self.partition_start.store(*part_start, Ordering::Release);

                if self.mount_drive(*drive_id, *part_start) {
                    mounted_any = true;
                }
            }

            if !mounted_any && allow_format {
                // 旧入口: 格式化第一个磁盘 (全新 EGFS)
                crate::slog_warn!(
                    FS,
                    "[EGFS] No valid uberblock found, formatting first drive..."
                );
                let (drive_id, part_start) = discovered[0];
                self.disk_drive.store(drive_id, Ordering::Release);
                self.format_drive(drive_id, part_start);

                // 其余磁盘也添加为 vdev
                for (drive_id, part_start) in &discovered[1..] {
                    self.disk_drive.store(*drive_id, Ordering::Release);
                    let mut vdev_cfg = EgfsVdevConfig::new_disk(u16::from(*drive_id), "disk", 12);
                    vdev_cfg.asize = Self::probe_partition_size_for_drive(*drive_id, *part_start);
                    vdev_cfg.partition_start = *part_start;
                    core.spa.add_vdev_with_device(
                        vdev_cfg,
                        Arc::new(KernelBlockDevice::new(*drive_id)),
                    );
                }
            }

            if !mounted_any && !allow_format {
                // 严格模式: 空盘/未安装盘不写入, 不注册为 vdev, 回落内存模式
                crate::slog_warn!(
                    FS,
                    "[EGFS] No valid uberblock on {} disk(s); leaving disks untouched (installer required)",
                    discovered.len()
                );
                core.spa.disk_present.store(false, Ordering::Release);
                core.mode.store(EgfsMode::Memory as u8, Ordering::Release);
                core.spa.add_vdev_with_device(
                    EgfsVdevConfig::new_disk(0, "memory", 12),
                    Arc::new(MemBlockDevice::new(0)),
                );
            } else {
                // 恢复到 primary drive
                self.disk_drive.store(discovered[0].0, Ordering::Release);
                self.partition_start
                    .store(discovered[0].1, Ordering::Release);
                crate::slog_info!(
                    FS,
                    "[EGFS] Initialized: pool=edgine-pool (disk, {} drive(s))",
                    discovered.len()
                );
            }
        } else {
            crate::slog_info!(FS, "[EGFS] No disk, running in memory mode");
            core.spa.add_vdev_with_device(
                EgfsVdevConfig::new_disk(0, "ata0", 12),
                Arc::new(KernelBlockDevice::new(0)),
            );
        }

        // mount_drive 成功时已建立 txg/zil/datasets 并恢复盘上元数据 (它把 initialized
        // 置真); 重做会 push 出第二个 root 数据集, 并把 txg 从盘上值回退到 1 ⇒ 新写入
        // 落回旧槽位. 只有格式化路径与内存模式需要在这里补齐.
        if !core.is_initialized() {
            core.setup_zil_datasets();
        }
        core.root_ds_id.store(0, Ordering::Release);
        core.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
        core.mounted.store(true, Ordering::Release);
        core.initialized.store(true, Ordering::Release);
        if !core.is_disk_mode() {
            core.mode.store(EgfsMode::Memory as u8, Ordering::Release);
        }
        if !core.is_disk_mode() {
            crate::slog_info!(FS, "[EGFS] Initialized: pool=edgine-pool (memory)");
        }

        crate::privileged::freg::recovery::recovery_domain_register(
            "egfs",
            2,
            &[],
            egfs_save,
            egfs_restore,
            egfs_reset,
        );
    }

    /// 格式化首选驱动器: 已发现磁盘优先, 否则回退当前启动盘.
    pub fn format_primary_drive(&self) {
        let (drive_id, part_start) = self.drives_discovered.lock().first().copied().unwrap_or((
            self.disk_drive.load(Ordering::Acquire),
            self.partition_start.load(Ordering::Acquire),
        ));
        self.format_drive(drive_id, part_start);
    }

    /// 安装器格式化指定驱动器: 重置内存态并按给定量分区大小建立 EGFS v2.
    ///
    /// 与启动期 `format_drive` 的差别是显式清空旧挂载状态并设置 txg/datasets,
    /// 防止重装后继续写旧 uberblock 或旧 root 数据集.
    pub fn format_install_drive(&self, drive_id: u8, part_start: u32, part_sectors: u64) -> bool {
        let device = KernelBlockDevice::new(drive_id);
        if device.sector_count() == 0 {
            return false;
        }
        let core = self.data();
        core.reset();
        self.disk_drive.store(drive_id, Ordering::Release);
        self.partition_start.store(part_start, Ordering::Release);
        let asize = part_sectors.saturating_mul(512);
        if !core.format_on_device(Arc::new(device), drive_id, part_start, asize) {
            return false;
        }
        core.format_version.store(2, Ordering::Release);
        core.read_only.store(false, Ordering::Release);
        core.snap_mgr.reset();
        core.setup_zil_datasets();
        core.root_ds_id.store(0, Ordering::Release);
        core.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
        core.mounted.store(true, Ordering::Release);
        core.initialized.store(true, Ordering::Release);
        let mut discovered = self.drives_discovered.lock();
        if let Some(entry) = discovered.iter_mut().find(|(id, _)| *id == drive_id) {
            entry.1 = part_start;
        } else {
            discovered.push((drive_id, part_start));
        }
        true
    }

    /// 格式化指定驱动器: 建立存储池元数据并使用给定分区起始偏移.
    pub fn format_drive(&self, drive_id: u8, part_start: u32) {
        let device = KernelBlockDevice::new(drive_id);
        if device.sector_count() == 0 {
            crate::slog_warn!(FS, "[EGFS] FORMAT: No disk present");
            self.data().spa.disk_present.store(false, Ordering::Release);
            self.data().spa.formatted.store(false, Ordering::Release);
            return;
        }
        self.partition_start.store(part_start, Ordering::Release);
        let asize = Self::probe_partition_size_for_drive(drive_id, part_start);
        self.data()
            .format_on_device(Arc::new(device), drive_id, part_start, asize);
    }

    /// 热插拔: 新磁盘插入后将其添加为 vdev。
    ///
    /// 自动探测 `Edgine` 签名以获取 `partition_start`。如果磁盘未格式化则使用默认值。
    /// 返回 true 表示成功添加。
    pub fn hotplug_add_disk(&self, drive: u8) -> bool {
        if KernelBlockDevice::new(drive).sector_count() == 0 {
            crate::slog_warn!(FS, "[EGFS] HOTPLUG: drive not present, skip");
            return false;
        }

        // 检查是否已存在该驱动
        {
            let discovered = self.drives_discovered.lock();
            if discovered.iter().any(|(d, _)| *d == drive) {
                crate::slog_info!(FS, "[EGFS] HOTPLUG: drive already known, skip");
                return false;
            }
        }

        let part_start = {
            let mut cfg = [0u8; 512];
            let r = KernelBlockDevice::new(drive).read_sectors(2046, 1, &mut cfg);
            if r >= 0 && cfg[0] == b'A' && cfg[1] == b'N' && cfg[2] == b'T' && cfg[3] == b'X' {
                u32::from_le_bytes([cfg[4], cfg[5], cfg[6], cfg[7]])
            } else {
                16384u32
            }
        };

        let mut vdev_cfg = EgfsVdevConfig::new_disk(u16::from(drive), "disk", 12);
        vdev_cfg.asize = Self::probe_partition_size_for_drive(drive, part_start);
        vdev_cfg.partition_start = part_start;
        self.data()
            .spa
            .add_vdev_with_device(vdev_cfg, Arc::new(KernelBlockDevice::new(drive)));

        {
            let mut list = self.drives_discovered.lock();
            list.push((drive, part_start));
        }

        crate::slog_info!(FS, "[EGFS] HOTPLUG: disk added (drive={})", drive);
        true
    }

    /// 热插拔: 磁盘移除后将对应 vdev 标记为离线。
    ///
    /// 不移除 vdev (保持 uberblock 一致性)，仅标记状态为 Removed，
    /// 后续 I/O 将跳过该设备。
    /// 返回 true 表示找到并标记成功。
    pub fn hotplug_remove_disk(&self, drive: u8) -> bool {
        let mut vdevs = self.data().spa.vdevs.lock();
        if let Some(vdev) = vdevs
            .iter_mut()
            .find(|v| v.config.vdev_id == u16::from(drive))
        {
            vdev.state = EgfsVdevState::Removed;
            crate::slog_info!(FS, "[EGFS] HOTPLUG: disk removed (drive={})", drive);
            return true;
        }
        crate::slog_warn!(
            FS,
            "[EGFS] HOTPLUG: disk not found in vdevs (drive={})",
            drive
        );
        false
    }

    fn probe_partition_size_for_drive(drive_id: u8, part_start: u32) -> u64 {
        let device = KernelBlockDevice::new(drive_id);
        if device.sector_count() == 0 {
            return 0;
        }
        // GPT 磁盘按分区表边界返回大小, 避免把备份 GPT 区算进 EGFS 可写范围.
        let mut hdr = [0u8; 512];
        if device.read_sectors(1, 1, &mut hdr) >= 0 && &hdr[..8] == b"EFI PART" {
            let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap_or([0; 8]));
            let num_entries = u32::from_le_bytes(hdr[80..84].try_into().unwrap_or([0; 4]));
            let entry_size = u32::from_le_bytes(hdr[84..88].try_into().unwrap_or([0; 4]));
            if entry_size == 128 && num_entries > 0 && num_entries <= 128 {
                let mut sector = [0u8; 512];
                let mut index = 0u32;
                while index < num_entries {
                    let lba = entries_lba + u64::from(index / 4);
                    if device.read_sectors(lba, 1, &mut sector) < 0 {
                        break;
                    }
                    for slot in 0..4u32 {
                        if index + slot >= num_entries {
                            break;
                        }
                        let off = (slot as usize) * 128;
                        let first = u64::from_le_bytes(
                            sector[off + 32..off + 40].try_into().unwrap_or([0; 8]),
                        );
                        let last = u64::from_le_bytes(
                            sector[off + 40..off + 48].try_into().unwrap_or([0; 8]),
                        );
                        if first == u64::from(part_start) && last >= first {
                            return (last - first + 1).saturating_mul(512);
                        }
                    }
                    index += 4;
                }
            }
        }
        let mut lo: u32 = part_start;
        // 探测上界取设备真实扇区数, 不再硬编码 0xFFFF (原值把可用容量误截到约 32 MiB).
        let mut hi = u32::try_from(device.sector_count()).unwrap_or(u32::MAX);
        let mut buf = [0u8; 512];
        let mut last_ok = lo;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if device.read_sectors(u64::from(mid), 1, &mut buf) >= 0 {
                last_ok = mid;
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if last_ok > part_start {
            (u64::from(last_ok) - u64::from(part_start)) * 512
        } else {
            crate::functions::fs::egfs::vdev::EgfsVdev::probe_disk_size(&KernelBlockDevice::new(
                drive_id,
            ))
        }
    }

    /// 以给定分区起始偏移挂载指定驱动器, 成功返回 true.
    pub fn mount_drive(&self, drive_id: u8, part_start: u32) -> bool {
        let device = KernelBlockDevice::new(drive_id);
        if device.sector_count() == 0 {
            return false;
        }
        self.partition_start.store(part_start, Ordering::Release);
        let asize = Self::probe_partition_size_for_drive(drive_id, part_start);
        self.data()
            .mount_on_device(Arc::new(device), drive_id, part_start, asize)
    }
}

impl Deref for EgfsService {
    type Target = EgfsData;

    fn deref(&self) -> &Self::Target {
        self.data()
    }
}

static EGFS_SERVICE: OnceCell<EgfsService> = OnceCell::new();

/// 取得 EGFS 服务单例 (首次调用时惰性初始化).
pub fn get_egfs_service() -> &'static EgfsService {
    EGFS_SERVICE.get_or_init(|slot| {
        slot.write(EgfsService::new());
    })
}

/// 取得 EGFS 兼容入口: 返回适配器单例, 经 `Deref` 暴露核心数据面.
#[must_use]
pub fn get_egfs() -> &'static EgfsService {
    get_egfs_service()
}
