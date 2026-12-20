#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `ProcFS` 核心实现 — functions 层 (E6-8 迁移)
//!
//! 从 privileged/fs/procfs/procfs.rs 迁移而来, 0 unsafe, 纯策略.
//! privileged 层转为 re-export 层.

use crate::functions::fs::vfs_manager::{VFS_MANAGER, VfsMount};
use crate::privileged::mm::api as pmm_api;
use crate::privileged::mm::api::{SlabCacheInfo, slab_get_cache_infos, slab_get_stats};
use crate::privileged::proc::ProcessState;
use crate::privileged::sync::IrqSpinLock as Mutex;
use core::sync::atomic::{AtomicU32, Ordering};

/// 把 `ProcessState` 映射成 Linux `/proc/<pid>/stat|status` 的状态字母与说明.
///
/// `Created`/`Ready`/`Running` 都是可运行态，统一显示 `R`；`Blocked` 是
/// 可中断睡眠 `S`；`Frozen` 与作业控制 `Stopped` 分开显示 `D` / `T`，
/// 避免把 cgroup freezer 的挂起伪装成可被信号唤醒的睡眠。
fn process_state_label(state: ProcessState) -> (char, &'static str) {
    match state {
        ProcessState::Created | ProcessState::Ready | ProcessState::Running => ('R', "running"),
        ProcessState::Blocked => ('S', "sleeping"),
        ProcessState::Zombie => ('Z', "zombie"),
        ProcessState::Frozen => ('D', "uninterruptible"),
        ProcessState::Stopped => ('T', "stopped"),
        ProcessState::Terminated => ('X', "dead"),
    }
}

// ---- PF-12 maps 渲染 ------------------------------------------------

/// 定长文档的单次渲染上限 (字节).
///
/// 除 `maps` 外的 proc 文件都是「整份文档远小于该值」的定长文本, 走这条
/// 路径: 先渲染到该长度再按 `offset` 切片, 避免调用方给出的巨大 `offset`
/// 直接变成一次巨量分配. `maps` 不适用 —— 它的长度随目标进程的 VMA 数量
/// 增长, 上限会变成「不可达的尾巴」(PF-12d 改为按 `offset` 流式窗口渲染).
pub(super) const PROCFS_READ_MAX: usize = 64 * 1024;

/// `maps` 的表头行 —— 也是唯一的书写来源.
const MAPS_HEADER: &str = "# start-end perms offset inode label (dev 与文件路径未采集)\n";

/// 单行 `maps` 的最坏长度: 8+1+8+1+4+1+8+1+5+1+9+1 = 48, 取 64 留余量.
///
/// 行长必须整体放得下: 渲染按「整行原子」写入, 半行会被读成列错位.
const MAPS_LINE_MAX: usize = 64;

/// `procfs` 条目表容量
pub const PROCFS_MAX_ENTRIES: usize = 32;
/// `procfs` 条目名最大字节数 (含结束符)
pub const PROCFS_MAX_NAME: usize = 32;

/// 单个 `procfs` 目录项
#[derive(Debug, Clone, Copy)]
pub struct ProcfsEntry {
    /// 条目名 (NUL 结尾，单段路径，不含 `/`)
    pub name: [u8; PROCFS_MAX_NAME],
    /// 关联进程 pid (0 = 全局条目)
    pub pid: u32,
    /// 父节点号 (根条目为 0；其余对应静态树节点号)
    pub parent: u32,
    /// 条目类型 (1 = 目录, 2 = 文件, 3 = 进程, 4 = 只读伪文件)
    pub entry_type: u8,
    /// 槽位是否占用
    pub used: bool,
}

impl Default for ProcfsEntry {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl ProcfsEntry {
    /// 构造空条目 (const, 供静态初始化)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            name: [0; PROCFS_MAX_NAME],
            pid: 0,
            parent: 0,
            entry_type: 0,
            used: false,
        }
    }
}

/// `procfs` 全局数据 (条目表 + 有效条目计数)
pub struct ProcfsData {
    entries: Mutex<[ProcfsEntry; PROCFS_MAX_ENTRIES]>,
    entry_count: AtomicU32,
}

// SAFETY (Framekernel P2.2.3): ProcfsData 全部字段自动 Send + Sync。

impl Default for ProcfsData {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl ProcfsData {
    /// 构造空 `procfs` 数据 (const, 供静态初始化)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Mutex::new([const { ProcfsEntry::new() }; PROCFS_MAX_ENTRIES]),
            entry_count: AtomicU32::new(0),
        }
    }

    fn set_name(entry: &mut ProcfsEntry, name: &str) {
        let bytes = name.as_bytes();
        let len = bytes.len().min(PROCFS_MAX_NAME - 1);
        entry.name[..len].copy_from_slice(&bytes[..len]);
        entry.name[len] = 0;
    }

    /// 挂载 `procfs` 并填充固定条目 (成功返回 0)
    ///
    /// 条目表只存单段名称与父节点号，不再把 `sys/cpu` 这类整串路径当成
    /// 根目录项。24 个静态节点与 VFS 适配层的节点号保持一一对应；容量由
    /// 编译期断言约束，超出 `PROCFS_MAX_ENTRIES` 无法通过构建。
    pub fn mount(&self, _path: &str) -> i32 {
        // 静态条目: (单段名称, 父节点号, 条目类型)
        const STATIC_ENTRIES: [(&str, u32, u8); 26] = [
            ("", 0, 1),
            ("sys", 1, 1),
            ("fs", 1, 1),
            ("klog", 2, 1),
            ("current", 1, 2),
            ("cpuinfo", 1, 4),
            ("meminfo", 1, 4),
            ("version", 1, 4),
            ("uptime", 1, 4),
            ("stat", 1, 4),
            ("mounts", 1, 4),
            ("slabinfo", 1, 4),
            ("cpu", 2, 4),
            ("memory", 2, 4),
            ("config", 2, 4),
            ("config.json", 2, 4),
            ("sinks", 4, 4),
            ("sinks.json", 4, 4),
            ("dcache", 3, 4),
            ("egfs", 3, 4),
            // PF-7: /sys/kernel 下两个可写 sysctl 节点（type=2 普通文件）.
            ("kernel", 2, 1),
            ("hostname", 32, 2),
            ("domainname", 32, 2),
            // PF-9: /proc/self 符号链接（type=3 匹配 VFS Symlink）.
            ("self", 1, 3),
            // PF-10: /proc/filesystems 读取运行时文件系统注册表.
            ("filesystems", 1, 2),
            // PF-11: /proc/cmdline 输出引导器原始命令行.
            ("cmdline", 1, 2),
        ];
        const _: () = assert!(STATIC_ENTRIES.len() <= PROCFS_MAX_ENTRIES);

        let mut entries = self.entries.lock();

        for entry in entries.iter_mut() {
            *entry = ProcfsEntry::new();
        }

        for (slot, &(name, parent, entry_type)) in STATIC_ENTRIES.iter().enumerate() {
            let entry = &mut entries[slot];
            Self::set_name(entry, name);
            entry.parent = parent;
            entry.entry_type = entry_type;
            entry.used = true;
        }

        self.entry_count.store(26, Ordering::SeqCst);

        0
    }

    /// 读取命名条目内容到 `buf`, 返回写入字节数 (未知条目返回 ENOENT)
    pub fn read(name: &str, buf: &mut [u8]) -> i32 {
        // /proc/cpuinfo
        if name == "cpuinfo" {
            return Self::read_cpuinfo(buf);
        }
        // /proc/meminfo
        if name == "meminfo" {
            return Self::read_meminfo(buf);
        }
        // /proc/version
        if name == "version" {
            return Self::read_version(buf);
        }
        // /proc/uptime
        if name == "uptime" {
            return Self::read_uptime(buf);
        }
        // /proc/stat
        if name == "stat" {
            return Self::read_stat(buf);
        }
        // /proc/slabinfo
        if name == "slabinfo" {
            return Self::read_slabinfo(buf);
        }
        // /proc/fs/dcache
        if name == "fs/dcache" {
            return Self::read_dcache(buf);
        }
        // /proc/fs/egfs
        if name == "fs/egfs" {
            return Self::read_egfs(buf);
        }
        // /proc/mounts
        if name == "mounts" {
            return Self::read_mounts(buf);
        }
        // PF-10: /proc/filesystems — 运行时 FS 注册表（真实条目，非硬编码清单）.
        if name == "filesystems" {
            return Self::read_filesystems(buf);
        }
        // PF-11: /proc/cmdline — 引导器原始命令行（由 boot 层持久化）.
        if name == "cmdline" {
            return Self::read_boot_cmdline(buf);
        }
        // 进程相关条目 /proc/[pid]/status, /cmdline, /fd, /stat
        if let Some(ret) = Self::read_process_entry(name, buf) {
            return ret;
        }
        if name == "sys/cpu" {
            return Self::read_sys_cpu(buf);
        }
        if name == "sys/memory" {
            return Self::read_sys_memory(buf);
        }
        if name == "current" {
            return Self::read_current(buf);
        }
        if name == "sys/config" {
            return crate::functions::intcast::low_i32_from_usize(
                crate::functions::config::procfs::read_sys_config(buf),
            );
        }
        if name == "sys/config.json" {
            return crate::functions::intcast::low_i32_from_usize(
                crate::functions::config::procfs::read_sys_config_json(buf),
            );
        }
        // TD-09 V2: /proc/sys/klog/sinks — 运行时 sink 列表
        if name == "sys/klog/sinks" {
            return crate::functions::intcast::low_i32_from_usize(
                crate::functions::klog::render_text(buf),
            );
        }
        if name == "sys/klog/sinks.json" {
            return crate::functions::intcast::low_i32_from_usize(
                crate::functions::klog::render_json(buf),
            );
        }
        // PF-7: /proc/sys/kernel 下两个可写 sysctl 节点，读当前 UTS 名称.
        if name == "sys/kernel/hostname" {
            return Self::read_uts_name(buf, false);
        }
        if name == "sys/kernel/domainname" {
            return Self::read_uts_name(buf, true);
        }

        // 未知 entry → ENOENT (VFS 边界约定, 不要返回裸 -1)
        crate::functions::fs::KernelError::FileNotFound.as_i32()
    }

    /// 按父节点号与索引枚举直接子项, 返回 (名称, pid, 条目类型).
    ///
    /// `parent` 是父节点号：枚举根目录直接子项传 `1`，`/sys` 传 `2`，
    /// `/fs` 传 `3`，`/sys/klog` 传 `4`；根条目自身用 `parent=0` 作哨兵，
    /// 不参与任何目录枚举。
    /// 旧实现按全表扁平下标枚举，会把 `sys/cpu` 这类整串路径当成根目录项；
    /// PF-2 起只返回 `entry.parent == parent` 的直接子项。
    pub fn readdir(&self, parent: u32, index: usize) -> Option<([u8; 32], u32, u8)> {
        if parent == 0 {
            return None;
        }
        let entries = self.entries.lock();
        let mut count = 0;

        for entry in entries.iter() {
            if entry.used && entry.parent == parent {
                if count == index {
                    let mut name = [0u8; 32];
                    let end = entry.name.iter().position(|&b| b == 0).unwrap_or(32);
                    name[..end].copy_from_slice(&entry.name[..end]);
                    return Some((name, entry.pid, entry.entry_type));
                }
                count += 1;
            }
        }
        None
    }

    /// 当前有效条目数
    pub fn entry_count(&self) -> u32 {
        self.entry_count.load(Ordering::SeqCst)
    }
}

/// `procfs` 全局数据实例
pub static PROCFS_DATA: ProcfsData = ProcfsData::new();

/// 初始化 `procfs` (条目由 `mount` 填充, 此入口当前为空)
pub fn init() {}

mod process_ops;
mod render_sys;

#[cfg(test)]
mod tests;
