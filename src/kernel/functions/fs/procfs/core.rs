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

    /// 读取 `/proc/sys/kernel/hostname|domainname`：当前值 + `\n`（Linux 语义）.
    fn read_uts_name(buf: &mut [u8], domain: bool) -> i32 {
        let Some(uts) = crate::privileged::proc::namespace::uts_current() else {
            return crate::functions::fs::KernelError::NoSuchProcess.as_i32();
        };
        let value = if domain {
            uts.get_domainname()
        } else {
            uts.get_nodename()
        };
        let mut pos = 0usize;
        Self::write_str(buf, &mut pos, &value);
        Self::write_str(buf, &mut pos, "\n");
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 将字符串写入 `buf` (超出容量的部分截断, 累计写入位置)
    fn write_str(buf: &mut [u8], pos: &mut usize, s: &str) {
        let b = s.as_bytes();
        let end = (*pos + b.len()).min(buf.len());
        let len = end - *pos;
        buf[*pos..end].copy_from_slice(&b[..len]);
        *pos += len;
    }

    /// 以十进制写入 `u64` (值为 0 时也写一位, 超出容量的部分截断)
    pub(super) fn write_u64(buf: &mut [u8], pos: &mut usize, val: u64) {
        if val == 0 && *pos < buf.len() {
            buf[*pos] = b'0';
            *pos += 1;
            return;
        }
        let mut tmp = [0u8; 20];
        let mut i = 20;
        let mut v = val;
        while v > 0 && i > 0 {
            i -= 1;
            tmp[i] = (v % 10) as u8 + b'0';
            v /= 10;
        }
        let end = (*pos + (20 - i)).min(buf.len());
        let len = end - *pos;
        buf[*pos..end].copy_from_slice(&tmp[i..i + len]);
        *pos += len;
    }

    /// 以小写十六进制写入 `u64`, 左侧补零到 `width` 位 (超容量截断).
    ///
    /// 用于 `maps` 的地址与偏移列: 定宽 8 位, 与 Linux 形状一致; 不做
    /// `format!` (内核侧无分配).
    fn write_hex_fixed(buf: &mut [u8], pos: &mut usize, val: u64, width: usize) {
        let mut tmp = [b'0'; 16];
        let mut v = val;
        for i in (0..16).rev() {
            let digit = (v & 0xF) as u8;
            tmp[i] = if digit < 10 {
                b'0' + digit
            } else {
                b'a' + digit - 10
            };
            v >>= 4;
        }
        let start = 16 - width.min(16);
        let end = (*pos + width.min(16)).min(buf.len());
        let len = end.saturating_sub(*pos);
        buf[*pos..end].copy_from_slice(&tmp[start..start + len]);
        *pos += len;
    }

    /// 十进制位数；`0` 计 1 位.
    fn u64_dec_len(val: u64) -> usize {
        let mut digits = 1usize;
        let mut v = val;
        while v >= 10 {
            v /= 10;
            digits += 1;
        }
        digits
    }

    /// 写入指定数量的空格，用于对齐 procfs 表格列.
    fn write_pad(buf: &mut [u8], pos: &mut usize, count: usize) {
        for _ in 0..count {
            Self::write_str(buf, pos, " ");
        }
    }

    /// 写 `limits` 的软/硬限制列：`infinity` 输出 `unlimited`，其余十进制，
    /// 再用空格补齐到 `width` 列宽.
    fn write_limit_value(buf: &mut [u8], pos: &mut usize, val: u64, width: usize, infinity: u64) {
        if val == infinity {
            Self::write_str(buf, pos, "unlimited");
            Self::write_pad(buf, pos, width.saturating_sub(9));
        } else {
            let digits = Self::u64_dec_len(val);
            Self::write_u64(buf, pos, val);
            Self::write_pad(buf, pos, width.saturating_sub(digits));
        }
    }

    /// 读取 `/proc/cpuinfo` 内容
    fn read_cpuinfo(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;

        let Some(info) = crate::privileged::cpu::get_cpu_info() else {
            Self::write_str(buf, &mut pos, "processor\t: 0\nmodel name\t: Unknown CPU\n");
            return crate::functions::intcast::low_i32_from_usize(pos);
        };

        Self::write_str(buf, &mut pos, "processor\t: 0\n");
        #[cfg(target_arch = "x86_64")]
        {
            Self::write_str(buf, &mut pos, "vendor_id\t: ");
            Self::write_str(buf, &mut pos, info.vendor.name());
            Self::write_str(buf, &mut pos, "\n");
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Self::write_str(buf, &mut pos, "vendor\t\t: ");
            Self::write_str(buf, &mut pos, info.vendor.name());
            Self::write_str(buf, &mut pos, "\n");
        }
        Self::write_str(buf, &mut pos, "model name\t: ");
        Self::write_str(buf, &mut pos, info.brand_name());
        Self::write_str(buf, &mut pos, "\n");

        let hz = crate::privileged::timer::hw_counter_frequency_hz().unwrap_or(0);
        if hz > 0 {
            let mhz_int = hz / 1_000_000;
            let mhz_frac = (hz % 1_000_000) / 10_000;
            Self::write_str(buf, &mut pos, "cpu MHz\t\t: ");
            Self::write_str(buf, &mut pos, &alloc::format!("{mhz_int}.{mhz_frac:02}"));
            Self::write_str(buf, &mut pos, "\n");
        }

        let cache_kb = info.cache.l1d_size / 1024;
        if cache_kb > 0 {
            Self::write_str(buf, &mut pos, "cache size\t: ");
            Self::write_str(buf, &mut pos, &alloc::format!("{cache_kb} KB"));
            Self::write_str(buf, &mut pos, "\n");
        }

        Self::write_str(buf, &mut pos, "siblings\t: ");
        Self::write_u64(buf, &mut pos, u64::from(info.topology.logical_threads));
        Self::write_str(buf, &mut pos, "\ncpu cores\t: ");
        Self::write_u64(buf, &mut pos, u64::from(info.topology.physical_cores));
        Self::write_str(buf, &mut pos, "\n");

        if hz > 0 {
            let bogo_hz = hz.saturating_mul(2);
            let bogo_int = bogo_hz / 1_000_000;
            let bogo_frac = (bogo_hz % 1_000_000) / 10_000;
            Self::write_str(buf, &mut pos, "bogomips\t: ");
            Self::write_str(buf, &mut pos, &alloc::format!("{bogo_int}.{bogo_frac:02}"));
            Self::write_str(buf, &mut pos, "\n");
        }

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/meminfo` (内存总量/空闲/使用与 slab 统计)
    fn read_meminfo(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;
        Self::write_meminfo_memory(buf, &mut pos);
        Self::write_meminfo_slab(buf, &mut pos);
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 写入 `/proc/meminfo` 的内存总量/空闲/使用字段
    fn write_meminfo_memory(buf: &mut [u8], pos: &mut usize) {
        let total = pmm_api::pmm_get_total_pages() * 4; // KB
        let free = pmm_api::pmm_get_free_pages() * 4;
        let used = total - free;

        Self::write_str(buf, pos, "MemTotal:        ");
        Self::write_str(buf, pos, &alloc::format!("{total} kB"));
        Self::write_str(buf, pos, "\nMemFree:         ");
        Self::write_str(buf, pos, &alloc::format!("{free} kB"));
        Self::write_str(buf, pos, "\nMemAvailable:    ");
        Self::write_str(buf, pos, &alloc::format!("{free} kB"));
        Self::write_str(
            buf,
            pos,
            "\nBuffers:         0 kB\nCached:          0 kB\nSwapCached:      0 kB\n",
        );
        Self::write_str(buf, pos, "Active:          ");
        Self::write_str(buf, pos, &alloc::format!("{used} kB"));
        Self::write_str(
            buf,
            pos,
            "\nInactive:        0 kB\nSwapTotal:       0 kB\nSwapFree:        0 kB\n",
        );
        Self::write_str(
            buf,
            pos,
            "Dirty:           0 kB\nWriteback:       0 kB\nAnonPages:       ",
        );
        Self::write_str(buf, pos, &alloc::format!("{used} kB"));
        Self::write_str(
            buf,
            pos,
            "\nMapped:          0 kB\nShmem:           0 kB\nKReclaimable:    0 kB\n",
        );
    }

    /// 写入 `/proc/meminfo` 的 slab/kmalloc 与常量字段
    fn write_meminfo_slab(buf: &mut [u8], pos: &mut usize) {
        let slab = slab_get_stats();
        let slab_kb = (slab.total_memory / 1024) as u64;
        let slab_used_kb = (slab.used_memory / 1024) as u64;
        Self::write_str(buf, pos, "Slab:            ");
        Self::write_str(buf, pos, &alloc::format!("{slab_kb} kB"));
        Self::write_str(buf, pos, "\nSReclaimable:    ");
        Self::write_str(buf, pos, &alloc::format!("{slab_used_kb} kB"));
        Self::write_str(buf, pos, "\nSUnreclaim:      ");
        Self::write_str(
            buf,
            pos,
            &alloc::format!("{} kB", slab_kb.saturating_sub(slab_used_kb)),
        );
        Self::write_str(buf, pos, "\n");
        Self::write_str(
            buf,
            pos,
            "KernelStack:     0 kB\nPageTables:      0 kB\nNFS_Unstable:    0 kB\n",
        );
        Self::write_str(
            buf,
            pos,
            "Bounce:          0 kB\nWritebackTmp:    0 kB\nCommitLimit:     0 kB\n",
        );
        let kmalloc = pmm_api::kmalloc_get_stats();
        let kmalloc_kb = (kmalloc.current_usage / 1024) as u64;
        Self::write_str(
            buf,
            pos,
            "Committed_AS:    0 kB\nVmallocTotal:    0 kB\nVmallocUsed:     ",
        );
        Self::write_str(buf, pos, &alloc::format!("{kmalloc_kb} kB"));
        Self::write_str(buf, pos, "\n");
        Self::write_str(
            buf,
            pos,
            "Percpu:          0 kB\nHardwareCorrupted: 0 kB\nAnonHugePages:   0 kB\n",
        );
        Self::write_str(
            buf,
            pos,
            "ShmemHugePages:  0 kB\nShmemPmdMapped:  0 kB\nFileHugePages:   0 kB\n",
        );
        Self::write_str(
            buf,
            pos,
            "FilePmdMapped:   0 kB\nHugePages_Total: 0\nHugePages_Free:  0\nHugePages_Rsvd:  0\n",
        );
        Self::write_str(
            buf,
            pos,
            "HugePages_Surp:  0\nHugepagesize:    2048 kB\nHugetlb:         0 kB\n",
        );
        Self::write_str(
            buf,
            pos,
            "DirectMap4k:     0 kB\nDirectMap2M:     0 kB\nDirectMap1G:     0 kB\n",
        );
    }

    /// 读取 `/proc/version`
    fn read_version(buf: &mut [u8]) -> i32 {
        let arch = if cfg!(target_arch = "x86_64") {
            "x86_64"
        } else if cfg!(target_arch = "aarch64") {
            "aarch64"
        } else {
            "unknown"
        };
        // `CARGO_PKG_VERSION` 是构建期版本；不再写死 rustc 版本与构建日期。
        let version = alloc::format!(
            "Edgine version {} (edgine@build) {arch}\n",
            env!("CARGO_PKG_VERSION")
        );
        let bytes = version.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        crate::functions::intcast::low_i32_from_usize(len)
    }

    /// 读取 `/proc/uptime`
    fn read_uptime(buf: &mut [u8]) -> i32 {
        let uptime_ms = crate::arch!(timestamp());
        let uptime_secs = uptime_ms / 1000;
        let hundredths = (uptime_ms % 1000) / 10;
        // 只输出已采集的 uptime；idle 秒数当前没有累计源，不写 0.00 冒充真实值。
        let s = alloc::format!("{uptime_secs}.{hundredths:02}\n# idle seconds not collected\n");
        let bytes = s.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        crate::functions::intcast::low_i32_from_usize(len)
    }

    /// 读取 `/proc/stat`
    fn read_stat(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;
        let uptime_secs = crate::arch!(timestamp()) / 1000;

        // 当前内核没有 per-CPU 时间记账，也没有 ctxt/processes 计数器；
        // 不再输出一整排 0 冒充 Linux 统计量。btime 能由 RTC 与 uptime 反推时
        // 才输出真实值，RTC 不可用则明确标注未采集。
        Self::write_str(buf, &mut pos, "# per-cpu time accounting not collected\n");
        if let Some(now) = crate::privileged::timer::rtc::read_unix_seconds() {
            Self::write_str(buf, &mut pos, "btime ");
            Self::write_u64(buf, &mut pos, now.saturating_sub(uptime_secs));
            Self::write_str(buf, &mut pos, "\n");
        } else {
            Self::write_str(buf, &mut pos, "# btime not collected (RTC unavailable)\n");
        }

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/slabinfo`
    fn read_slabinfo(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;

        let mut infos = [SlabCacheInfo {
            object_size: 0,
            total_objects: 0,
            active_objects: 0,
            total_slabs: 0,
        }; 16];
        let count = slab_get_cache_infos(&mut infos);

        Self::write_str(
            buf,
            &mut pos,
            "# <name> <active_objs> <num_objs> <objsize> <objperslab> <pagesperslab>\n",
        );

        for info in infos.iter().take(count) {
            let objperslab = if info.object_size > 0 {
                crate::functions::intcast::low_u32_from_usize(
                    crate::functions::intcast::usize_from_u64(crate::privileged::mm::PAGE_SIZE)
                        / info.object_size as usize,
                )
            } else {
                0
            };
            // pagesperslab: 每个 slab 占用的页数, 由 slab 配置决定
            let pagesperslab = crate::functions::intcast::low_u32_from_usize(
                crate::functions::config::slab::SLAB_DEFAULT_SIZE
                    / crate::functions::intcast::usize_from_u64(crate::privileged::mm::PAGE_SIZE),
            );
            Self::write_str(
                buf,
                &mut pos,
                &alloc::format!(
                    "slab-{} {} {} {} {} {}\n",
                    info.object_size,
                    info.active_objects,
                    info.total_objects,
                    info.object_size,
                    objperslab,
                    pagesperslab,
                ),
            );
        }

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/fs/dcache` (dcache/icache 命中率)
    fn read_dcache(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;

        let (d_hits, d_lookups) = crate::functions::fs::dcache::dcache_hit_rate();
        let (i_hits, i_lookups) = crate::functions::fs::dcache::icache_hit_rate();
        let d_count = crate::functions::fs::dcache::dcache_count();
        let i_count = crate::functions::fs::dcache::icache_count();

        Self::write_str(buf, &mut pos, "dcache_lookups: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{d_lookups}\n"));
        Self::write_str(buf, &mut pos, "dcache_hits: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{d_hits}\n"));
        Self::write_str(buf, &mut pos, "dcache_entries: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{d_count}\n"));
        Self::write_str(buf, &mut pos, "icache_lookups: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{i_lookups}\n"));
        Self::write_str(buf, &mut pos, "icache_hits: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{i_hits}\n"));
        Self::write_str(buf, &mut pos, "icache_entries: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{i_count}\n"));

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/fs/egfs` (EGFS 池统计)
    fn read_egfs(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;

        // 获取 EGFS 池统计
        let egfs = crate::functions::fs::egfs::entry::get_egfs();
        let (allocs, frees, reads, writes) = egfs.get_stats();

        Self::write_str(buf, &mut pos, "allocs: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{allocs}\n"));
        Self::write_str(buf, &mut pos, "frees: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{frees}\n"));
        Self::write_str(buf, &mut pos, "reads: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{reads}\n"));
        Self::write_str(buf, &mut pos, "writes: ");
        Self::write_str(buf, &mut pos, &alloc::format!("{writes}\n"));

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/filesystems`
    ///
    /// 条目来自运行时 `FsRegistry`；`nodev` 前缀由 `FsType` 的静态能力判定，
    /// 不在此处另建一份文件系统名单。注册表尚未安装时输出明确的未初始化说明，
    /// 不用空文件或硬编码清单冒充。
    fn read_filesystems(buf: &mut [u8]) -> i32 {
        let (names, count) = crate::functions::fs::registered_filesystem_names();
        let mut pos = 0usize;
        if count == 0 {
            Self::write_str(buf, &mut pos, "# filesystem registry not initialized\n");
            return crate::functions::intcast::low_i32_from_usize(pos);
        }
        for name in names.iter().take(count) {
            if crate::functions::fs::FsType::from_name(name).is_nodev() {
                Self::write_str(buf, &mut pos, "nodev\t");
            } else {
                Self::write_str(buf, &mut pos, "\t");
            }
            Self::write_str(buf, &mut pos, name);
            Self::write_str(buf, &mut pos, "\n");
        }
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/cmdline`
    ///
    /// 输出引导器真正给出的字节 + 行尾换行 (Linux 语义). 引导路径没捕获到命令行
    /// 时输出明确的未捕获说明, 不用空文件冒充"引导器给了空命令行"; 原文超出保存
    /// 上限时追加截断说明, 不假装完整.
    fn read_boot_cmdline(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;
        match crate::privileged::boot::cmdline::get() {
            None => Self::write_str(buf, &mut pos, "# boot cmdline not captured by loader\n"),
            Some(raw) => {
                let bytes = raw.as_bytes();
                let len = bytes.len().min(buf.len());
                buf[..len].copy_from_slice(bytes.get(..len).unwrap_or(&[]));
                pos = len;
                Self::write_str(buf, &mut pos, "\n");
                if raw.is_truncated() {
                    Self::write_str(
                        buf,
                        &mut pos,
                        "# truncated at 512 bytes (boot cmdline longer than buffer)\n",
                    );
                }
            }
        }
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/mounts` — 从真实 VFS 挂载表生成，不伪造未挂载点.
    ///
    /// 选项字段当前没有在 `VfsMount` 中建模，统一写 `-` 表示未知；不复制
    /// Linux 默认的 `rw,nosuid,nodev,...` 组合来冒充真实挂载参数.
    fn read_mounts(buf: &mut [u8]) -> i32 {
        // 挂载表按真实路径登记 (`/disk/proc`), 但 `/proc/mounts` 是用户视图,
        // 必须按当前进程根前缀归一到视图路径 (`/proc`). 先取根再取挂载表:
        // 两者不嵌套持锁, 且切根后不会把旧根路径泄露给用户.
        let root = VFS_MANAGER.current_root_string();
        let mounts = VFS_MANAGER.mounts.lock();
        Self::render_mounts(&mounts[..], &root, buf)
    }

    /// 把挂载表渲染为 `/proc/mounts` 行 (供全局表与单测共用)
    fn render_mounts(mounts: &[VfsMount], root: &str, buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;
        for mount in mounts.iter().filter(|mount| mount.used) {
            let fs_name = mount.get_fs_name();
            Self::write_str(buf, &mut pos, fs_name);
            Self::write_str(buf, &mut pos, " ");
            Self::write_str(buf, &mut pos, Self::mount_view_path(mount.get_path(), root));
            Self::write_str(buf, &mut pos, " ");
            Self::write_str(buf, &mut pos, fs_name);
            Self::write_str(buf, &mut pos, " - 0 0\n");
        }
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 把真实挂载路径折算为当前根下的视图路径.
    ///
    /// 根为 `/` 时原样返回；挂载点恰为根时返回 `/`；仅在路径边界处剥离，
    /// 避免 `/disk2` 被 `/disk` 误裁。
    fn mount_view_path<'a>(path: &'a str, root: &str) -> &'a str {
        if root == "/" || root.is_empty() {
            return path;
        }
        if path == root {
            return "/";
        }
        if let Some(rest) = path.strip_prefix(root)
            && rest.starts_with('/')
        {
            return rest;
        }
        path
    }

    /// 分发 `/proc/[pid]/*` 进程条目读取 (未匹配返回 `None`)
    ///
    /// 接受 `"<pid>/status"` 与旧的 `"/<pid>/status"` 两种形态；VFS 适配层
    /// 使用前者，旧入口仍保留以兼容已有调用。只有 PID 段是纯数字且后缀
    /// 属于已知六类时才分发，避免把未知路径误判成进程读取。
    fn read_process_entry(name: &str, buf: &mut [u8]) -> Option<i32> {
        let relative = name.strip_prefix('/').unwrap_or(name);
        let (pid_str, suffix) = relative.split_once('/')?;
        if pid_str.is_empty() || suffix.contains('/') {
            return None;
        }
        let pid = pid_str.parse::<u32>().ok()?;
        match suffix {
            "status" => Some(Self::read_process_status(pid, buf)),
            "cmdline" => Some(Self::read_process_cmdline(pid, buf)),
            "fd" => Some(Self::read_process_fd(pid, buf)),
            "stat" => Some(Self::read_process_stat(pid, buf)),
            "comm" => Some(Self::read_process_comm(pid, buf)),
            "limits" => Some(Self::read_process_limits(pid, buf)),
            "maps" => Some(Self::read_process_maps(pid, buf)),
            _ => None,
        }
    }

    /// 读取进程名 /proc/[pid]/comm（Linux：名字 + `\n`）.
    fn read_process_comm(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;

        let result = process_with(pid, |proc| {
            let name = proc.name.lock().clone();
            let mut pos = 0usize;
            Self::write_str(buf, &mut pos, &name);
            Self::write_str(buf, &mut pos, "\n");
            crate::functions::intcast::low_i32_from_usize(pos)
        });
        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }

    /// 读取 `/proc/<pid>/maps` — 目标进程的 VMA 快照.
    ///
    /// 三种结局分开渲染 (PF-12b): 进程已退出 / 进程存在但无用户地址空间 /
    /// 真实快照。前两种写一行显式说明而不是空表 —— 空表会被读成「该进程没有
    /// 映射」, 那是假读数。读侧走 `privileged::proc::proc_mm::vma_snapshot_pid`:
    /// 进程表锁内取指针并 `mm_retain`, 出锁后才取 `vmas` 锁渲染, 两段不嵌套。
    ///
    /// 列口径: `start-end perms offset inode label`。Linux 的 `dev` 列与文件
    /// 路径列本工程未采集 (VMA 只存 inode 编号, 没有设备号与路径), 故**不印**
    /// `00:00` 之类的占位; 首行注释声明缺哪一列, 读者不会把 5 列当 7 列解析。
    ///
    /// 这个入口是「从文档开头读」的通用形态 (`ProcfsData::read` 没有 `offset`
    /// 参数); 带 `offset` 的读由 `ProcfsInode::read` 直接调
    /// [`Self::render_process_maps`], 两条路径共用同一份渲染。
    fn read_process_maps(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::proc_mm::vma_snapshot_pid;

        let written = Self::render_process_maps(vma_snapshot_pid(pid), 0, buf);
        crate::functions::intcast::low_i32_from_usize(written)
    }

    /// 把一份**既有快照**的 `[offset, offset+buf.len())` 窗口渲染进 `buf` (PF-12c/PF-12d)。
    ///
    /// 与 [`Self::read_process_maps`] 拆开的理由: fd 级钉住 (`ProcfsInode` 的
    /// `maps_pin`) 已经持有目标地址空间, 不能再按 pid 重新解析一次 —— 否则目标
    /// exec 之后同一个 fd 会换到新地址空间, 钉住就白做了。三态说明行与表头
    /// 只在下面这一处实现, 各入口共用, 不存在第二份口径。
    ///
    /// **按字节窗口而不是「整份渲染后切片」**: `maps` 的长度由目标进程的 VMA
    /// 数量决定, 没有上限; 先渲染进定长 scratch 会让超出部分彻底不可达
    /// (读者看到的是「像 EOF」)。这里只产出调用方要的那一段, 文档多长都不影响
    /// 单次读的内存占用。
    pub(crate) fn render_process_maps(
        snapshot: crate::privileged::proc::proc_mm::PidSnapshot,
        offset: usize,
        buf: &mut [u8],
    ) -> usize {
        use crate::privileged::proc::proc_mm::PidSnapshot;

        let mut skip = offset;
        let mut pos = 0usize;
        let vmas = match snapshot {
            PidSnapshot::Vmas(vmas) => vmas,
            PidSnapshot::Gone => {
                Self::copy_window(
                    "# 进程已退出: 无地址空间可采集\n".as_bytes(),
                    &mut skip,
                    buf,
                    &mut pos,
                );
                return pos;
            }
            PidSnapshot::NoAddressSpace => {
                Self::copy_window(
                    "# 该进程无用户地址空间 (内核线程或未挂载 mm)\n".as_bytes(),
                    &mut skip,
                    buf,
                    &mut pos,
                );
                return pos;
            }
        };
        if Self::copy_window(MAPS_HEADER.as_bytes(), &mut skip, buf, &mut pos) {
            return pos;
        }
        pos += Self::write_maps_window(&vmas, skip, buf.get_mut(pos..).unwrap_or(&mut []));
        pos
    }

    /// 把 maps 正文 (不含表头) 的 `[offset, offset+buf.len())` 窗口写进 `buf`.
    ///
    /// `offset` 是**文档内字节偏移**, 不是行号: 落在某一行中间时就从该行的对应
    /// 字节续写, 相邻两次读拼起来必须逐字节等于一次性渲染的全文。这是
    /// `pread` 能用的前提 —— 读者按 7 字节一读也不会丢字节或重复。
    ///
    /// 代价: 定位偏移只能靠逐行量长度 (行的宽度随 label 与 inode 位数变化,
    /// 没有定长格式), 故单次读的成本是 `O(offset 之前的行数 + 本次字节数)`。
    /// 不为此在 inode 上缓存游标: `Inode::read` 拿的是 `&self`, 缓存要么加锁
    /// 要么改成 `&mut self`, 与「同一个 fd 的两次读互不影响」冲突。
    fn write_maps_window(
        vmas: &[crate::privileged::mm::api::VmaInfo],
        offset: usize,
        buf: &mut [u8],
    ) -> usize {
        let mut skip = offset;
        let mut pos = 0usize;
        let mut line = [0u8; MAPS_LINE_MAX];
        for vma in vmas {
            let len = Self::render_maps_line(vma, &mut line);
            if Self::copy_window(&line[..len], &mut skip, buf, &mut pos) {
                break;
            }
        }
        // `skip` 没走到 0 说明 `offset` 落在文档末尾之外: `pos` 保持 0, 由调用方
        // 读成 EOF。不返回错误 —— 过了末尾就是没有数据, 与 Linux 一致。
        pos
    }

    /// 把 `src` 中从 `*skip` 字节起的部分拷进 `buf[*pos..]`, 并推进两个游标.
    ///
    /// 返回 `true` 表示 `buf` 已写满 (调用方应立即停止); `false` 表示 `src`
    /// 整段已消费完. `*skip` 是「文档前缀还要跳过多少字节」, 只在 `offset`
    /// 落在本段中间时非零, 之后恒为 0。
    fn copy_window(src: &[u8], skip: &mut usize, buf: &mut [u8], pos: &mut usize) -> bool {
        if *skip >= src.len() {
            *skip -= src.len();
            return false;
        }
        let tail = &src[*skip..];
        *skip = 0;
        let room = buf.len().saturating_sub(*pos);
        let n = tail.len().min(room);
        buf[*pos..*pos + n].copy_from_slice(&tail[..n]);
        *pos += n;
        n < tail.len()
    }

    /// 渲染单条 VMA 为一行 `maps` 文本, 返回行长 (含 `\n`).
    ///
    /// 行长上限见 `MAPS_LINE_MAX`; 渲染按整行原子写入, 故行长必须整体放得下.
    fn render_maps_line(vma: &crate::privileged::mm::api::VmaInfo, line: &mut [u8]) -> usize {
        let mut pos = 0usize;
        Self::write_hex_fixed(line, &mut pos, vma.start, 8);
        Self::write_str(line, &mut pos, "-");
        Self::write_hex_fixed(line, &mut pos, vma.end, 8);
        Self::write_str(line, &mut pos, " ");
        Self::write_maps_perms(line, &mut pos, vma.flags_bits, vma.shared);
        Self::write_str(line, &mut pos, " ");
        Self::write_hex_fixed(line, &mut pos, vma.offset, 8);
        Self::write_str(line, &mut pos, " ");
        let inode = u64::from(vma.inode_id.unwrap_or(0));
        Self::write_pad(
            line,
            &mut pos,
            5usize.saturating_sub(Self::u64_dec_len(inode)),
        );
        Self::write_u64(line, &mut pos, inode);
        Self::write_str(line, &mut pos, " ");
        Self::write_str(line, &mut pos, Self::vma_kind_label(vma.kind));
        Self::write_str(line, &mut pos, "\n");
        pos
    }

    /// 写 maps 的 perms 列: `r` = PRESENT, `w` = WRITABLE, `x` = 无 `NX`,
    /// 末位 `p` / `s` 来自 VMA 的 `MAP_SHARED`. 位掩码用 `PageFlags` 常量
    /// 判定, 不在 functions 层重复硬编码位值.
    fn write_maps_perms(buf: &mut [u8], pos: &mut usize, flags_bits: u64, shared: bool) {
        use crate::privileged::mm::PageFlags;

        let flags = PageFlags::from_bits_truncate(flags_bits);
        let mut perms = [b'-'; 4];
        if flags.contains(PageFlags::PRESENT) {
            perms[0] = b'r';
        }
        if flags.contains(PageFlags::WRITABLE) {
            perms[1] = b'w';
        }
        if !flags.contains(PageFlags::NX) {
            perms[2] = b'x';
        }
        perms[3] = if shared { b's' } else { b'p' };
        let end = (*pos + perms.len()).min(buf.len());
        let len = end - *pos;
        buf[*pos..end].copy_from_slice(&perms[..len]);
        *pos += len;
    }

    /// maps 的 label 列: 只按 `VmaType` 编码标注, 不伪造文件名.
    fn vma_kind_label(kind: u8) -> &'static str {
        match kind {
            0 => "[anon]",
            1 => "[file]",
            2 => "[stack]",
            3 => "[heap]",
            4 => "[vdso]",
            5 => "[vvar]",
            6 => "[guard]",
            7 => "[dev]",
            _ => "[unknown]",
        }
    }

    /// 读取 `/proc/<pid>/limits`
    ///
    /// 字段顺序与 Linux `limits` 一致：资源名、软限制、硬限制、单位。
    /// `RLIM_INFINITY` 渲染为 `unlimited`；其余按十进制整数输出，不伪造
    /// 未采集的限制值。这里全程用栈上缓冲拼行，不在 `rlimit_table` 锁内
    /// 触发堆分配。
    fn read_process_limits(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;
        use crate::privileged::proc::rlimit::{RLIM_INFINITY, RLIMIT_NLIMITS};

        const FIELDS: [(&str, &str); RLIMIT_NLIMITS] = [
            ("Max cpu time", "seconds"),
            ("Max file size", "bytes"),
            ("Max data size", "bytes"),
            ("Max stack size", "bytes"),
            ("Max core file size", "bytes"),
            ("Max resident set", "bytes"),
            ("Max processes", "processes"),
            ("Max open files", "files"),
            ("Max locked memory", "bytes"),
            ("Max address space", "bytes"),
            ("Max file locks", "locks"),
            ("Max pending signals", "signals"),
            ("Max msgqueue size", "bytes"),
            ("Max nice priority", "nice"),
            ("Max realtime priority", "rtprio"),
            ("Max realtime timeout", "us"),
        ];

        let result = process_with(pid, |proc| {
            let table = proc.rlimit_table.lock();
            let mut pos = 0usize;
            Self::write_str(
                buf,
                &mut pos,
                "Limit                     Soft Limit           Hard Limit           Units\n",
            );
            for (resource, (name, units)) in FIELDS.iter().enumerate() {
                let Some(limit) = table.get(resource) else {
                    continue;
                };
                Self::write_str(buf, &mut pos, name);
                Self::write_pad(buf, &mut pos, 25usize.saturating_sub(name.len()));
                Self::write_str(buf, &mut pos, " ");
                Self::write_limit_value(buf, &mut pos, limit.cur, 20, RLIM_INFINITY);
                Self::write_str(buf, &mut pos, " ");
                Self::write_limit_value(buf, &mut pos, limit.max, 20, RLIM_INFINITY);
                Self::write_str(buf, &mut pos, " ");
                Self::write_str(buf, &mut pos, units);
                Self::write_str(buf, &mut pos, "\n");
            }
            crate::functions::intcast::low_i32_from_usize(pos)
        });
        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }

    /// 读取 `/proc/sys/cpu`
    fn read_sys_cpu(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;

        let cpu_info = crate::privileged::cpu::get_cpu_info();
        if let Some(info) = cpu_info {
            Self::write_str(buf, &mut pos, "CPU: ");
            Self::write_str(buf, &mut pos, info.brand_name());
            Self::write_str(buf, &mut pos, "\nVendor: ");
            Self::write_str(buf, &mut pos, info.vendor.name());
            Self::write_str(buf, &mut pos, "\nCores: ");
            Self::write_u64(buf, &mut pos, u64::from(info.topology.physical_cores));
            Self::write_str(buf, &mut pos, "\n");
        } else {
            let info = b"CPU: Unknown\nVendor: N/A\n";
            let len = info.len().min(buf.len());
            buf[..len].copy_from_slice(&info[..len]);
            return crate::functions::intcast::low_i32_from_usize(len);
        }
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/sys/memory`
    fn read_sys_memory(buf: &mut [u8]) -> i32 {
        let total = pmm_api::pmm_get_total_pages();
        let free = pmm_api::pmm_get_free_pages();
        let total_mb = total * 4 / 1024;
        let free_mb = free * 4 / 1024;

        let mut pos = 0usize;
        Self::write_str(buf, &mut pos, "Total: ");
        Self::write_u64(buf, &mut pos, total);
        Self::write_str(buf, &mut pos, " pages (");
        Self::write_u64(buf, &mut pos, total_mb);
        Self::write_str(buf, &mut pos, " MB)\nFree:  ");
        Self::write_u64(buf, &mut pos, free);
        Self::write_str(buf, &mut pos, " pages (");
        Self::write_u64(buf, &mut pos, free_mb);
        Self::write_str(buf, &mut pos, " MB)\n");

        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 读取 `/proc/current`
    fn read_current(buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::{process_get_current_pid, process_with};

        let pid = process_get_current_pid();
        let name = process_with(pid, |proc| proc.name.lock().clone())
            .unwrap_or_else(|| alloc::string::String::from("unknown"));
        let rendered = alloc::format!("PID: {pid}\nName: {name}\n");
        let bytes = rendered.as_bytes();
        let len = bytes.len().min(buf.len());
        buf[..len].copy_from_slice(&bytes[..len]);
        crate::functions::intcast::low_i32_from_usize(len)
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

    /// 读取进程状态 /proc/[pid]/status
    fn read_process_status(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;

        let result = process_with(pid, |proc| {
            let mut pos = 0usize;
            let write_str = |buf: &mut [u8], pos: &mut usize, s: &str| {
                let b = s.as_bytes();
                let end = (*pos + b.len()).min(buf.len());
                let len = end - *pos;
                buf[*pos..end].copy_from_slice(&b[..len]);
                *pos += len;
            };

            let (state_char, state_name) = process_state_label(proc.get_state());
            let mut state_buf = [0u8; 4];
            let state_char = state_char.encode_utf8(&mut state_buf);
            let pwm = proc.get_pwm();
            let subject = super::super::vfs_types::SubjectId::new(pwm);
            let uid = super::super::subject::uid_of(subject);
            let gid = super::super::subject::gid_of(subject);
            let tgid = proc.group().tgid();
            let parent_pid = proc.group().parent();

            write_str(buf, &mut pos, "Name:\t");
            let name_guard = proc.name.lock();
            write_str(buf, &mut pos, &name_guard);
            drop(name_guard);

            write_str(buf, &mut pos, "\nState:\t");
            write_str(buf, &mut pos, state_char);
            write_str(buf, &mut pos, " (");
            write_str(buf, &mut pos, state_name);
            write_str(buf, &mut pos, ")\n");
            write_str(buf, &mut pos, &alloc::format!("Tgid:\t{tgid}\n"));
            write_str(buf, &mut pos, &alloc::format!("Pid:\t{pid}\n"));
            write_str(buf, &mut pos, &alloc::format!("PPid:\t{parent_pid}\n"));
            write_str(buf, &mut pos, "TracerPid:\t0\n");
            write_str(
                buf,
                &mut pos,
                &alloc::format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            );
            write_str(
                buf,
                &mut pos,
                &alloc::format!("Gid:\t{gid}\t{gid}\t{gid}\t{gid}\n"),
            );
            write_str(buf, &mut pos, "FDSize:\t256\n");
            write_str(buf, &mut pos, &alloc::format!("Groups:\t{gid} \n"));
            write_str(buf, &mut pos, &alloc::format!("NStgid:\t{pid}\n"));
            write_str(buf, &mut pos, &alloc::format!("NSpid:\t{pid}\n"));
            write_str(buf, &mut pos, &alloc::format!("NSpgid:\t{pid}\n"));
            write_str(buf, &mut pos, &alloc::format!("NSsid:\t{pid}\n"));
            write_str(
                buf,
                &mut pos,
                "VmPeak:\t   1024 kB\nVmSize:\t   1024 kB\nVmRSS:\t     256 kB\nVmSwap:\t       0 kB\n",
            );
            write_str(buf, &mut pos, "Threads:\t1\n");
            write_str(buf, &mut pos, "SigQ:\t0/30670\n");
            write_str(buf, &mut pos, "SigPnd:\t0000000000000000\n");
            write_str(buf, &mut pos, "SigBlk:\t0000000000000000\n");
            write_str(buf, &mut pos, "SigIgn:\t0000000000000000\n");
            write_str(buf, &mut pos, "SigCgt:\t0000000000000000\n");
            write_str(buf, &mut pos, "CapInh:\t0000000000000000\n");
            write_str(buf, &mut pos, "CapPrm:\t0000000000000000\n");
            write_str(buf, &mut pos, "CapEff:\t0000000000000000\n");
            write_str(buf, &mut pos, "CapBnd:\t0000000000000000\n");
            write_str(buf, &mut pos, "CapAmb:\t0000000000000000\n");
            write_str(buf, &mut pos, "Seccomp:\t0\n");
            write_str(buf, &mut pos, "Seccomp_filters:\t0\n");
            write_str(buf, &mut pos, "Cpus_allowed:\t1\n");
            write_str(buf, &mut pos, "Cpus_allowed_list:\t0\n");
            write_str(buf, &mut pos, "voluntary_ctxt_switches:\t0\n");
            write_str(buf, &mut pos, "nonvoluntary_ctxt_switches:\t0\n");

            crate::functions::intcast::low_i32_from_usize(pos)
        });

        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }

    /// 读取进程命令行 /proc/[pid]/cmdline
    fn read_process_cmdline(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;

        if buf.is_empty() {
            return 0;
        }

        let result = process_with(pid, |proc| {
            let name_guard = proc.name.lock();
            let name = name_guard.clone();
            drop(name_guard);

            let bytes = name.as_bytes();
            let len = bytes.len().min(buf.len() - 1);
            buf[..len].copy_from_slice(&bytes[..len]);
            buf[len] = 0;

            crate::functions::intcast::low_i32_from_usize(len + 1)
        });

        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }

    /// 读取进程文件描述符 /proc/[pid]/fd
    fn read_process_fd(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;

        let result = process_with(pid, |proc| {
            let fds = proc.fd_table.get_all_fds();
            let mut pos = 0usize;
            let write_str = |buf: &mut [u8], pos: &mut usize, s: &str| {
                let b = s.as_bytes();
                let end = (*pos + b.len()).min(buf.len());
                let len = end - *pos;
                buf[*pos..end].copy_from_slice(&b[..len]);
                *pos += len;
            };

            for (local_fd, global_fd) in &fds {
                write_str(
                    buf,
                    &mut pos,
                    &alloc::format!("{local_fd} -> [{global_fd}]\n"),
                );
            }

            crate::functions::intcast::low_i32_from_usize(pos)
        });

        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }

    /// 读取进程统计 /proc/[pid]/stat
    fn read_process_stat(pid: u32, buf: &mut [u8]) -> i32 {
        use crate::privileged::proc::api::process_with;

        let result = process_with(pid, |proc| {
            let name_guard = proc.name.lock();
            let name = name_guard.clone();
            drop(name_guard);

            // Linux /proc/[pid]/stat 格式 (字段顺序):
            // 进程标识, 进程名, 状态, 父进程, 进程组, 会话, 终端, 前台进程组,
            // 标志, 次缺页, 次缺页累计, 主缺页, 主缺页累计,
            // 用户时间, 系统时间, 子用户时间, 子系统时间, 优先级, nice值,
            // 线程数, 虚拟启动时间, 虚拟内存大小, 常驻集大小
            // 状态字符按 Linux `/proc/[pid]/stat` 的语义: R/S/D/T/Z/X.
            // 统一走 `process_state_label`, 与 `/status` 保持同一映射.
            let state = process_state_label(proc.get_state()).0;

            let parent_pid = proc.group().parent();
            let utime = proc.user_time.load(core::sync::atomic::Ordering::SeqCst);
            let stime = proc.sys_time.load(core::sync::atomic::Ordering::SeqCst);
            // 使用 create_time 作为进程启动时间 (ticks)
            let start = crate::privileged::proc::api::proc_get_create_time(pid);
            let vsize = 0u64; // 暂时返回 0

            let s = alloc::format!(
                "{pid} ({name}) {state} {parent_pid} {pid} 0 0 0 0 0 0 {utime} {stime} 0 0 0 {start} 1 0 0 {vsize} 0 0 0 0 0 0 0 0 0 0\n"
            );

            let bytes = s.as_bytes();
            let len = bytes.len().min(buf.len());
            buf[..len].copy_from_slice(&bytes[..len]);
            crate::functions::intcast::low_i32_from_usize(len)
        });

        result.unwrap_or(crate::functions::fs::KernelError::NoSuchProcess.as_i32())
    }
}

/// `procfs` 全局数据实例
pub static PROCFS_DATA: ProcfsData = ProcfsData::new();

/// 初始化 `procfs` (条目由 `mount` 填充, 此入口当前为空)
pub fn init() {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::mm::PageFlags;
    use crate::privileged::mm::api::VmaInfo;
    use crate::privileged::proc::proc_mm::PidSnapshot;

    /// 收集某个父节点的直接子项名
    fn child_names(data: &ProcfsData, parent: u32) -> alloc::vec::Vec<alloc::string::String> {
        let mut names = alloc::vec::Vec::new();
        let mut index = 0usize;
        while let Some((name, _, _)) = data.readdir(parent, index) {
            let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
            names.push(alloc::string::String::from_utf8_lossy(&name[..end]).into_owned());
            index += 1;
            assert!(index <= PROCFS_MAX_ENTRIES, "目录游标不得死循环");
        }
        names
    }

    #[test]
    fn static_table_is_a_parented_tree() {
        let data = ProcfsData::new();
        assert_eq!(data.mount("/proc"), 0);
        assert_eq!(data.entry_count(), 26);

        let root = child_names(&data, 1);
        assert_eq!(
            root,
            alloc::vec![
                "sys",
                "fs",
                "current",
                "cpuinfo",
                "meminfo",
                "version",
                "uptime",
                "stat",
                "mounts",
                "slabinfo",
                "self",
                "filesystems",
                "cmdline",
            ]
        );

        assert_eq!(
            child_names(&data, 2),
            alloc::vec!["klog", "cpu", "memory", "config", "config.json", "kernel"]
        );
        assert_eq!(child_names(&data, 3), alloc::vec!["dcache", "egfs"]);
        assert_eq!(child_names(&data, 4), alloc::vec!["sinks", "sinks.json"]);
        assert_eq!(
            child_names(&data, 32),
            alloc::vec!["hostname", "domainname"]
        );
        assert!(
            child_names(&data, 0).is_empty(),
            "根条目不能被当成自己的子项"
        );
    }

    #[test]
    fn render_mounts_lists_only_used_slots() {
        let mut mounts = [VfsMount::new(), VfsMount::new()];
        mounts[0].set_path("/");
        mounts[0].set_fs_type("ramfs");
        mounts[0].used = true;
        mounts[1].set_path("/dev");
        mounts[1].set_fs_type("devfs");
        mounts[1].used = true;

        let mut buf = [0u8; 256];
        let rc = ProcfsData::render_mounts(&mounts, "/", &mut buf);
        assert!(rc > 0);
        let text = core::str::from_utf8(&buf[..crate::functions::intcast::usize_from_i32(rc)])
            .expect("mounts 输出应为 UTF-8");
        assert_eq!(text, "ramfs / ramfs - 0 0\ndevfs /dev devfs - 0 0\n");
        assert!(!text.contains("/tmp"), "不得伪造 /tmp 挂载");
        assert!(!text.contains("nosuid"), "未建模的选项不能复制默认值");
    }

    #[test]
    fn render_mounts_strips_current_root_prefix() {
        let mut mounts = [VfsMount::new(), VfsMount::new(), VfsMount::new()];
        mounts[0].set_path("/disk");
        mounts[0].set_fs_type("egfs");
        mounts[0].used = true;
        mounts[1].set_path("/disk/dev");
        mounts[1].set_fs_type("devfs");
        mounts[1].used = true;
        mounts[2].set_path("/disk/proc");
        mounts[2].set_fs_type("procfs");
        mounts[2].used = true;

        let mut buf = [0u8; 256];
        let rc = ProcfsData::render_mounts(&mounts, "/disk", &mut buf);
        let text = core::str::from_utf8(&buf[..crate::functions::intcast::usize_from_i32(rc)])
            .expect("mounts 输出应为 UTF-8");
        assert_eq!(
            text,
            "egfs / egfs - 0 0\ndevfs /dev devfs - 0 0\nprocfs /proc procfs - 0 0\n"
        );
        assert_eq!(ProcfsData::mount_view_path("/disk2/x", "/disk"), "/disk2/x");
    }

    /// PF-12: maps 行的列宽与 perms 映射逐字节钉死.
    ///
    /// 这几处最容易「看起来对」: 地址少补一个零、inode 少补一位、`NX` 判反,
    /// 在 QEMU 探针里都只表现为「像一行十六进制」, 抓不出来.
    #[test]
    fn maps_lines_pin_columns_and_perms() {
        let vmas = [
            VmaInfo {
                start: 0x1000,
                end: 0x2000,
                flags_bits: (PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NX).bits(),
                kind: 0,
                offset: 0,
                inode_id: None,
                shared: false,
            },
            VmaInfo {
                start: 0x4000,
                end: 0x6000,
                flags_bits: (PageFlags::PRESENT | PageFlags::NX).bits(),
                kind: 1,
                offset: 0x1200,
                inode_id: Some(42),
                shared: true,
            },
        ];
        let mut buf = [0u8; 256];
        let n = ProcfsData::write_maps_window(&vmas, 0, &mut buf);
        let text = core::str::from_utf8(&buf[..n]).expect("maps 行必须是 ASCII");
        assert_eq!(
            text,
            "00001000-00002000 rw-p 00000000     0 [anon]\n\
                   00004000-00006000 r--s 00001200    42 [file]\n"
        );
    }

    /// 单行最坏长度必须真的落在暂存区里.
    ///
    /// 这个上限是「整行原子渲染」的前提: 行超出暂存区会被静默截半行, 读者
    /// 看到的是列错位。
    #[test]
    fn maps_line_fits_within_scratch() {
        let mut line = [0u8; MAPS_LINE_MAX];
        for kind in 0u8..=8 {
            let vma = VmaInfo {
                start: u64::MAX,
                end: u64::MAX,
                flags_bits: u64::MAX,
                kind,
                offset: u64::MAX,
                inode_id: Some(u32::MAX),
                shared: true,
            };
            let n = ProcfsData::render_maps_line(&vma, &mut line);
            assert!(n < MAPS_LINE_MAX, "maps 单行 {n} 字节超出暂存区");
        }
    }

    /// 构造 n 条互不相同的匿名映射，地址按 0x1000 递增.
    fn sample_vmas(count: usize) -> alloc::vec::Vec<VmaInfo> {
        let mut vmas = alloc::vec::Vec::with_capacity(count);
        for i in 0..count {
            let base = 0x1000u64.saturating_mul(i as u64);
            vmas.push(VmaInfo {
                start: base,
                end: base.saturating_add(0x1000),
                flags_bits: (PageFlags::PRESENT | PageFlags::NX).bits(),
                kind: 0,
                offset: 0,
                inode_id: None,
                shared: false,
            });
        }
        vmas
    }

    /// 任意分块大小下，连续 `read` 拼出来的字节必须等于一次性渲染的全文.
    ///
    /// 这是 `offset` 语义的全部内容：按字节窗口渲染不许丢字节、不许重复、
    /// 不许重排序。分块取 1 / 3 / 7 / 16 / 64 / 4096 —— 1 字节必然在每一行
    /// 中间续读，64 恰好等于单行暂存区，4096 远大于单行，四种情形各测一遍。
    #[test]
    fn maps_windows_concatenate_to_full_document() {
        let vmas = sample_vmas(40);
        let mut full = alloc::vec![0u8; 4096];
        let total = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), 0, &mut full);
        assert!(total > 0, "样例快照不该渲染出 0 字节");
        for chunk in [1usize, 3, 7, 16, 64, 4096] {
            let mut got = alloc::vec::Vec::new();
            let mut offset = 0usize;
            let mut buf = alloc::vec![0u8; chunk];
            loop {
                let n = ProcfsData::render_process_maps(
                    PidSnapshot::Vmas(vmas.clone()),
                    offset,
                    &mut buf,
                );
                assert!(n <= chunk, "单次读 {n} 字节超出缓冲 {chunk}");
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
                offset += n;
                assert!(offset <= full.len(), "分块 {chunk} 读出了超出全文的字节");
            }
            assert_eq!(got.len(), total, "分块 {chunk} 读出的总长与全文不符");
            assert!(got == full[..total], "分块 {chunk} 拼接结果与全文不一致");
        }
    }

    /// `offset` 落在行中间时，返回的必须是该行对应位置起的字节，不能重新
    /// 从行首开始（那会让读者重复读取一行）也不能跳过该行剩余部分.
    #[test]
    fn maps_window_resumes_mid_line() {
        let vmas = sample_vmas(3);
        let mut full = alloc::vec![0u8; 1024];
        let total = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), 0, &mut full);
        // 表头之后第 10 个字节：必然落在第一行内部.
        let offset = MAPS_HEADER.len() + 10;
        let mut buf = [0u8; 32];
        let n = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas), offset, &mut buf);
        assert_eq!(n, 32, "缓冲足够时应写满");
        assert!(
            buf[..n] == full[offset..offset + n],
            "行中间续读必须逐字节等于全文对应位置"
        );
        assert!(
            buf[..n] != full[MAPS_HEADER.len()..MAPS_HEADER.len() + n],
            "行中间续读不能退回行首重读"
        );
        // 末尾之后：返回 0，由调用方读成 EOF.
        let mut tail = [0u8; 32];
        assert_eq!(
            ProcfsData::render_process_maps(PidSnapshot::Vmas(sample_vmas(3)), total, &mut tail),
            0,
            "offset == 文档长度时必须返回 0"
        );
        assert_eq!(
            ProcfsData::render_process_maps(
                PidSnapshot::Vmas(sample_vmas(3)),
                total + 4096,
                &mut tail
            ),
            0,
            "offset 越过末尾时必须返回 0"
        );
    }

    /// 文档长度不受定长读上限约束：1600 条 VMA（约 72 KiB）必须整份可达.
    ///
    /// 回归锚点：改动前 `maps` 走「整份渲染进 `PROCFS_READ_MAX` scratch」的
    /// 路径，第 64 KiB 之后的内容被截断标记顶替，这条用例根本读不全 ——
    /// 只要有人把上限加回来，行数或总长立刻对不上。
    #[test]
    fn maps_document_longer_than_read_cap_is_fully_reachable() {
        let count = 1600usize;
        let vmas = sample_vmas(count);
        let mut got = alloc::vec::Vec::new();
        let mut offset = 0usize;
        let mut buf = [0u8; 4096];
        loop {
            let n =
                ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), offset, &mut buf);
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            offset += n;
            assert!(offset < 1 << 24, "读取没有收敛，疑似窗口不推进 offset");
        }
        assert!(
            got.len() > PROCFS_READ_MAX,
            "本例必须超过定长读上限才有判别力，实际只有 {} 字节",
            got.len()
        );
        let text = core::str::from_utf8(&got).expect("maps 行必须是 ASCII");
        assert!(!text.contains("# 截断"), "流式渲染不该再出现截断标记");
        assert!(text.ends_with('\n'), "末行必须完整");
        let rows = text.lines().count();
        assert_eq!(rows, count + 1, "行数应为表头 + {count} 条 VMA");
        // 最后一条 VMA 必须在场：这是「整份可达」的直接证据.
        let last = 0x1000u64.saturating_mul((count - 1) as u64);
        assert!(
            text.contains(&alloc::format!("{last:08x}-")),
            "末条 VMA {last:08x} 未出现在全文里"
        );
    }

    /// 空快照渲染出 0 字节: 「有表头无数据行」由调用方判, 渲染器不自己编一行.
    #[test]
    fn maps_lines_empty_snapshot_writes_nothing() {
        let mut buf = [0u8; 64];
        assert_eq!(ProcfsData::write_maps_window(&[], 0, &mut buf), 0);
        assert_eq!(
            ProcfsData::write_maps_window(&[], 8, &mut buf),
            0,
            "空正文无论 offset 多大都只有 0 字节"
        );
    }
}
