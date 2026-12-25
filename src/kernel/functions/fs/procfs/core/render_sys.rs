//! 系统级 /proc 文本渲染与输出辅助。

use super::{
    ProcfsData, SlabCacheInfo, VFS_MANAGER, VfsMount, pmm_api, slab_get_cache_infos, slab_get_stats,
};

impl ProcfsData {
    /// 读取 `/proc/sys/kernel/hostname|domainname`：当前值 + `\n`（Linux 语义）.
    pub(super) fn read_uts_name(buf: &mut [u8], domain: bool) -> i32 {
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
    pub(super) fn write_str(buf: &mut [u8], pos: &mut usize, s: &str) {
        let b = s.as_bytes();
        let end = (*pos + b.len()).min(buf.len());
        let len = end - *pos;
        buf[*pos..end].copy_from_slice(&b[..len]);
        *pos += len;
    }

    /// 以十进制写入 `u64` (值为 0 时也写一位, 超出容量的部分截断)
    pub(crate) fn write_u64(buf: &mut [u8], pos: &mut usize, val: u64) {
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
    pub(super) fn write_hex_fixed(buf: &mut [u8], pos: &mut usize, val: u64, width: usize) {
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
    pub(super) fn u64_dec_len(val: u64) -> usize {
        let mut digits = 1usize;
        let mut v = val;
        while v >= 10 {
            v /= 10;
            digits += 1;
        }
        digits
    }

    /// 写入指定数量的空格，用于对齐 procfs 表格列.
    pub(super) fn write_pad(buf: &mut [u8], pos: &mut usize, count: usize) {
        for _ in 0..count {
            Self::write_str(buf, pos, " ");
        }
    }

    /// 写 `limits` 的软/硬限制列：`infinity` 输出 `unlimited`，其余十进制，
    /// 再用空格补齐到 `width` 列宽.
    pub(super) fn write_limit_value(
        buf: &mut [u8],
        pos: &mut usize,
        val: u64,
        width: usize,
        infinity: u64,
    ) {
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
    pub(super) fn read_cpuinfo(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_meminfo(buf: &mut [u8]) -> i32 {
        let mut pos = 0usize;
        Self::write_meminfo_memory(buf, &mut pos);
        Self::write_meminfo_slab(buf, &mut pos);
        crate::functions::intcast::low_i32_from_usize(pos)
    }

    /// 写入 `/proc/meminfo` 的内存总量/空闲/使用字段
    pub(super) fn write_meminfo_memory(buf: &mut [u8], pos: &mut usize) {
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
    pub(super) fn write_meminfo_slab(buf: &mut [u8], pos: &mut usize) {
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
    pub(super) fn read_version(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_uptime(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_stat(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_slabinfo(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_dcache(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_egfs(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_filesystems(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_boot_cmdline(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_mounts(buf: &mut [u8]) -> i32 {
        // 挂载表按真实路径登记 (`/disk/proc`), 但 `/proc/mounts` 是用户视图,
        // 必须按当前进程根前缀归一到视图路径 (`/proc`). 先取根再取挂载表:
        // 两者不嵌套持锁, 且切根后不会把旧根路径泄露给用户.
        let root = VFS_MANAGER.current_root_string();
        let mounts = VFS_MANAGER.current_mounts();
        Self::render_mounts(&mounts[..], &root, buf)
    }

    /// 把挂载表渲染为 `/proc/mounts` 行 (供全局表与单测共用)
    pub(super) fn render_mounts(mounts: &[VfsMount], root: &str, buf: &mut [u8]) -> i32 {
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
    pub(super) fn mount_view_path<'a>(path: &'a str, root: &str) -> &'a str {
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

    /// 读取 `/proc/sys/cpu`
    pub(super) fn read_sys_cpu(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_sys_memory(buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_current(buf: &mut [u8]) -> i32 {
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
}
