#![deny(unsafe_code)]
#![deny(missing_docs)]
use crate::functions::fs::egfs::bp::EgfsBlockPointer;
use crate::functions::fs::egfs::dmu::{EgfsDmuObject, EgfsObjSet, EgfsObjType};
use crate::functions::fs::egfs::meta_lazy::EgfsLazyMeta;
use crate::functions::fs::egfs::spa::EgfsSpa;
use crate::functions::fs::egfs::zap::EgfsZap;
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

/// 数据集名/快照名的最大字节数.
pub const HV_DS_MAX_NAME: usize = 128;
/// 单个存储池可注册的数据集上限.
pub const HV_DS_MAX_DATASETS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
/// 数据集生命周期状态.
pub enum EgfsDsState {
    /// 未初始化.
    Uninit = 0,
    /// 正在创建.
    Creating = 1,
    /// 正常可用.
    Active = 2,
    /// 正在销毁.
    Destroying = 3,
    /// 已挂起 (不可访问).
    Suspended = 4,
    /// 只读挂载.
    ReadOnly = 5,
}

#[derive(Debug, Clone)]
/// 数据集属性: 记录大小、压缩/校验策略、配额与属主等.
pub struct EgfsDsProps {
    /// 记录大小 (字节).
    pub record_size: u32,
    /// 压缩算法编码.
    pub compression: u8,
    /// 校验算法编码.
    pub checksum: u8,
    /// 是否更新访问时间.
    pub atime: bool,
    /// 同步写入策略编码.
    pub sync: u8,
    /// 敏感度等级.
    pub label_level: u8,
    /// 属主 PWM 身份字.
    pub owner_subject: u64,
    /// 数据配额 (字节).
    pub quota: u64,
    /// 空间预留 (字节).
    pub reservation: u64,
    /// 引用计数配额.
    pub ref_quota: u64,
    /// 引用计数空间预留.
    pub ref_reservation: u64,
}

impl Default for EgfsDsProps {
    /// 返回 ZFS 风格默认属性: 128 KiB 记录、Fletcher4 校验、开启 atime.
    fn default() -> Self {
        Self {
            record_size: 131_072,
            compression: 0,
            checksum: 2,
            atime: true,
            sync: 0,
            label_level: 0,
            owner_subject: 0,
            quota: 0,
            reservation: 0,
            ref_quota: 0,
            ref_reservation: 0,
        }
    }
}

/// 一个数据集 (文件系统实例): 对象集、目录 ZAP 与快照链.
pub struct EgfsDataset {
    /// 数据集编号.
    pub ds_id: u64,
    /// 数据集名 (NUL 填充的定长字节数组).
    pub name: [u8; HV_DS_MAX_NAME],
    /// 生命周期状态 (`EgfsDsState` 编码).
    pub state: AtomicU8,
    /// 数据集属性.
    pub props: EgfsDsProps,
    /// 本数据集的对象集.
    pub objset: EgfsObjSet,
    /// 根目录项 ZAP (名字 → 对象编号).
    pub dir_zap: EgfsZap,
    /// 扩展属性 ZAP.
    pub xattr_zap: EgfsZap,
    /// 按需加载的元数据流描述 (无基流时为 `None`).
    pub lazy_meta: Mutex<Option<EgfsLazyMeta>>,
    /// 父数据集编号.
    pub parent_id: Option<u64>,
    /// 子数据集编号列表.
    pub child_ids: Vec<u64>,
    /// 已用空间 (字节).
    pub used_space: AtomicU64,
    /// 引用计数.
    pub ref_count: AtomicU64,
    /// 出生事务组号.
    pub birth_txg: AtomicU64,
    /// 根块指针 (受锁保护).
    pub root_bp: Mutex<EgfsBlockPointer>,
    /// 是否为快照.
    pub is_snapshot: bool,
    /// 快照对应的源数据集编号.
    pub snapshot_origin: Option<u64>,
    /// 快照链上的前一个快照.
    pub prev_snap: Option<u64>,
    /// 快照链上的后一个快照.
    pub next_snap: Option<u64>,
    /// 快照名 (定长字节数组).
    pub snap_name: [u8; HV_DS_MAX_NAME],
    /// 是否允许写入.
    pub writeable: bool,
    /// 是否已挂载.
    pub mounted: AtomicBool,
}

// SAFETY: EgfsDataset uses AtomicBool for mounted; other fields are plain
// SAFETY (Framekernel P2.2.2): EgfsDataset 全部字段自动 Send + Sync。

impl EgfsDataset {
    /// 以编号、名称与属主创建数据集, 初始状态 Creating、可写.
    #[must_use]
    pub fn new(ds_id: u64, name: &str, owner_subject: u64) -> Self {
        let mut n = [0u8; HV_DS_MAX_NAME];
        let b = name.as_bytes();
        let len = b.len().min(HV_DS_MAX_NAME - 1);
        n[..len].copy_from_slice(&b[..len]);
        let props = EgfsDsProps {
            owner_subject,
            ..EgfsDsProps::default()
        };
        Self {
            ds_id,
            name: n,
            state: AtomicU8::new(EgfsDsState::Creating as u8),
            props,
            objset: EgfsObjSet::new(),
            dir_zap: EgfsZap::new(),
            xattr_zap: EgfsZap::new(),
            lazy_meta: Mutex::new(None),
            parent_id: None,
            child_ids: Vec::new(),
            used_space: AtomicU64::new(0),
            ref_count: AtomicU64::new(1),
            birth_txg: AtomicU64::new(0),
            root_bp: Mutex::new(EgfsBlockPointer::null()),
            is_snapshot: false,
            snapshot_origin: None,
            prev_snap: None,
            next_snap: None,
            snap_name: [0; HV_DS_MAX_NAME],
            writeable: true,
            mounted: AtomicBool::new(false),
        }
    }

    /// 以 UTF-8 返回数据集名 (去除 NUL 填充; 非法编码返回空串).
    pub fn get_name(&self) -> &str {
        let end = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(HV_DS_MAX_NAME);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }

    /// 初始化对象集并把状态转为 Active、标记为已挂载.
    pub fn init(&self, owner_subject: u64) {
        self.objset.init(owner_subject);
        self.state
            .store(EgfsDsState::Active as u8, Ordering::Release);
        self.mounted.store(true, Ordering::Release);
    }

    /// 恢复既有对象集后转为 Active 并标记已挂载 (不重建根目录对象).
    ///
    /// `init` 会 `objset.init()` 推入全新根目录并复位 `next_obj_id`, 用在反序列化之后
    /// 会抹掉盘上恢复的对象表; 而只恢复数据不翻状态位, `state` 停在 `Creating` ⇒
    /// `is_writeable()` 恒假, 二启恢复出来的磁盘根是只读的.
    pub fn activate(&self) {
        self.state
            .store(EgfsDsState::Active as u8, Ordering::Release);
        self.mounted.store(true, Ordering::Release);
    }

    /// 恢复既有对象集后转为只读挂载状态 (不重建根目录对象).
    pub fn activate_read_only(&self) {
        self.state
            .store(EgfsDsState::ReadOnly as u8, Ordering::Release);
        self.mounted.store(true, Ordering::Release);
    }

    /// 是否处于 Active 状态.
    pub fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == EgfsDsState::Active as u8
    }

    /// 是否可写 (写权限位为真且状态为 Active).
    pub fn is_writeable(&self) -> bool {
        self.writeable && self.state.load(Ordering::Acquire) == EgfsDsState::Active as u8
    }

    /// 在根目录创建普通文件并返回对象编号; 不可写或分配失败返回 `None`.
    pub fn create_file(&self, name: &str, owner_subject: u64) -> Option<u64> {
        if !self.is_writeable() {
            return None;
        }
        let obj_id = self.objset.alloc_obj(EgfsObjType::File, owner_subject)?;
        self.dir_zap.insert_u64(name, obj_id);
        Some(obj_id)
    }

    /// 在根目录创建子目录并返回对象编号; 不可写或分配失败返回 `None`.
    pub fn create_dir(&self, name: &str, owner_subject: u64) -> Option<u64> {
        if !self.is_writeable() {
            return None;
        }
        let obj_id = self.objset.alloc_obj(EgfsObjType::Dir, owner_subject)?;
        self.dir_zap.insert_u64(name, obj_id);
        Some(obj_id)
    }

    /// 按名字查根目录项, 返回对象编号.
    pub fn lookup(&self, name: &str) -> Option<u64> {
        self.dir_zap.lookup_u64(name)
    }

    /// 删除根目录下的名字并释放对应对象; 不可写或名字不存在返回 false.
    pub fn unlink(&self, name: &str) -> bool {
        if !self.is_writeable() {
            return false;
        }
        self.dir_zap.lookup_u64(name).is_some_and(|obj_id| {
            self.objset.free_obj(obj_id);
            self.dir_zap.remove(name);
            true
        })
    }

    /// 把已有对象编号以给定名字登记到根目录; 不可写返回 false.
    pub fn link(&self, name: &str, obj_id: u64) -> bool {
        if !self.is_writeable() {
            return false;
        }
        self.dir_zap.insert_u64(name, obj_id);
        true
    }

    /// 列出根目录全部 (名字, 对象编号) 项.
    pub fn list_entries(&self) -> Vec<(String, u64)> {
        let keys = self.dir_zap.keys();
        let mut result = Vec::new();
        for key in keys {
            if let Some(obj_id) = self.dir_zap.lookup_u64(&key) {
                result.push((key, obj_id));
            }
        }
        result
    }

    /// 安装元数据流懒加载描述并清空已物化缓存 (用于挂载/回滚/提交后释放内存).
    pub fn install_lazy_metadata(&self, meta: EgfsLazyMeta, next_obj_id: u64) {
        let mut lazy = self.lazy_meta.lock();
        *lazy = Some(meta);
        self.objset.clear_loaded();
        self.objset
            .next_obj_id
            .store(next_obj_id, Ordering::Release);
        self.dir_zap.clear();
        self.xattr_zap.clear();
    }

    /// 确保目录表已按需加载; 无懒加载源时视为已加载.
    pub fn ensure_dir_loaded(&self, spa: &EgfsSpa) -> bool {
        let mut lazy = self.lazy_meta.lock();
        match lazy.as_mut() {
            Some(meta) => meta.ensure_dir(spa, &self.dir_zap),
            None => true,
        }
    }

    /// 确保 xattr 表已按需加载; 无懒加载源时视为已加载.
    pub fn ensure_xattr_loaded(&self, spa: &EgfsSpa) -> bool {
        let mut lazy = self.lazy_meta.lock();
        match lazy.as_mut() {
            Some(meta) => meta.ensure_xattr(spa, &self.xattr_zap),
            None => true,
        }
    }

    /// 完整物化对象、目录与 xattr 元数据 (序列化/fsck/修复前调用).
    pub fn ensure_all_loaded(&self, spa: &EgfsSpa) -> bool {
        let mut lazy = self.lazy_meta.lock();
        let Some(meta) = lazy.as_mut() else {
            return true;
        };
        if !meta.ensure_all_objects(spa, &self.objset) {
            return false;
        }
        if !meta.ensure_dir(spa, &self.dir_zap) {
            return false;
        }
        meta.ensure_xattr(spa, &self.xattr_zap)
    }

    /// 估算目录表当前编码长度: 已加载时按内存叠加层计算, 否则取头部流长度.
    #[must_use]
    pub fn dir_len_estimate(&self) -> usize {
        {
            let lazy = self.lazy_meta.lock();
            if let Some(meta) = lazy.as_ref()
                && !meta.dir_loaded()
            {
                return meta.dir_len_hint();
            }
        }
        self.dir_zap.encoded_len()
    }

    /// 估算 xattr 表当前编码长度: 已加载时按内存叠加层计算, 否则取头部流长度.
    #[must_use]
    pub fn xattr_len_estimate(&self) -> usize {
        {
            let lazy = self.lazy_meta.lock();
            if let Some(meta) = lazy.as_ref()
                && !meta.xattr_loaded()
            {
                return meta.xattr_len_hint();
            }
        }
        self.xattr_zap.encoded_len()
    }

    /// 按需取对象副本: 先查叠加层, 再按墓碑过滤, 最后在基流中二分定位.
    #[must_use]
    pub fn get_obj_lazy(&self, spa: &EgfsSpa, obj_id: u64) -> Option<EgfsDmuObject> {
        if let Some(obj) = self.objset.get_obj(obj_id) {
            return Some(obj);
        }
        if self.objset.is_deleted(obj_id) {
            return None;
        }
        let lazy = self.lazy_meta.lock();
        lazy.as_ref()?.load_object(spa, obj_id)
    }

    /// 按需取根目录对象.
    #[must_use]
    pub fn get_root_lazy(&self, spa: &EgfsSpa) -> Option<EgfsDmuObject> {
        self.get_obj_lazy(spa, self.objset.root_obj)
    }

    /// 按需查根目录项.
    #[must_use]
    pub fn lookup_lazy(&self, spa: &EgfsSpa, name: &str) -> Option<u64> {
        if !self.ensure_dir_loaded(spa) {
            return None;
        }
        self.dir_zap.lookup_u64(name)
    }

    /// 按需在根目录创建普通文件并返回对象编号.
    pub fn create_file_lazy(&self, spa: &EgfsSpa, name: &str, owner_subject: u64) -> Option<u64> {
        if !self.is_writeable() || !self.ensure_dir_loaded(spa) {
            return None;
        }
        let obj_id = self.objset.alloc_obj(EgfsObjType::File, owner_subject)?;
        self.dir_zap.insert_u64(name, obj_id);
        Some(obj_id)
    }

    /// 按需在根目录创建子目录并返回对象编号.
    pub fn create_dir_lazy(&self, spa: &EgfsSpa, name: &str, owner_subject: u64) -> Option<u64> {
        if !self.is_writeable() || !self.ensure_dir_loaded(spa) {
            return None;
        }
        let obj_id = self.objset.alloc_obj(EgfsObjType::Dir, owner_subject)?;
        self.dir_zap.insert_u64(name, obj_id);
        Some(obj_id)
    }

    /// 按需删除根目录项并释放对象.
    pub fn unlink_lazy(&self, spa: &EgfsSpa, name: &str) -> bool {
        if !self.is_writeable() || !self.ensure_dir_loaded(spa) {
            return false;
        }
        self.dir_zap.lookup_u64(name).is_some_and(|obj_id| {
            self.objset.free_obj(obj_id);
            self.dir_zap.remove(name);
            true
        })
    }

    /// 按需把已有对象编号登记到根目录.
    pub fn link_lazy(&self, spa: &EgfsSpa, name: &str, obj_id: u64) -> bool {
        if !self.is_writeable() || !self.ensure_dir_loaded(spa) {
            return false;
        }
        self.dir_zap.insert_u64(name, obj_id);
        true
    }

    /// 读取已用空间 (字节).
    pub fn get_used(&self) -> u64 {
        self.used_space.load(Ordering::Relaxed)
    }
}

// DECISION-080: 数据集纯逻辑断言以本文件源侧 #[cfg(test)] 为唯一归属
// (host 可编译, 不再占用 kernel_test 注册表轨).
#[cfg(test)]
mod tests {
    use super::*;

    // ==== 数据集基础语义 ====

    /// 新建数据集应为 Creating 状态, init 后转为 Active 且可写.
    #[test]
    fn test_dataset_create() {
        let ds = EgfsDataset::new(1, "test-ds", 0);
        assert_eq!(ds.get_name(), "test-ds", "dataset name mismatch");
        assert!(
            !ds.is_active(),
            "new dataset should be Creating (not active)"
        );
        ds.init(0);
        assert!(ds.is_active(), "dataset should be active after init");
        assert!(ds.is_writeable(), "dataset should be writeable after init");
    }

    /// init 后应能读取已用空间.
    #[test]
    fn test_dataset_init() {
        let ds = EgfsDataset::new(2, "init-ds", 0);
        ds.init(0);
        let _used = ds.get_used();
    }
}
