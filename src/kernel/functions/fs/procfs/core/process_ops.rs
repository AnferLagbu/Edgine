//! 进程级 /proc 条目与 maps 渲染。

use super::{MAPS_HEADER, MAPS_LINE_MAX, ProcfsData, process_state_label};

impl ProcfsData {
    /// 分发 `/proc/[pid]/*` 进程条目读取 (未匹配返回 `None`)
    ///
    /// 接受 `"<pid>/status"` 与旧的 `"/<pid>/status"` 两种形态；VFS 适配层
    /// 使用前者，旧入口仍保留以兼容已有调用。只有 PID 段是纯数字且后缀
    /// 属于已知六类时才分发，避免把未知路径误判成进程读取。
    pub(super) fn read_process_entry(name: &str, buf: &mut [u8]) -> Option<i32> {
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
    pub(super) fn read_process_comm(pid: u32, buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_process_maps(pid: u32, buf: &mut [u8]) -> i32 {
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
    pub(super) fn write_maps_window(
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
    pub(super) fn copy_window(
        src: &[u8],
        skip: &mut usize,
        buf: &mut [u8],
        pos: &mut usize,
    ) -> bool {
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
    pub(super) fn render_maps_line(
        vma: &crate::privileged::mm::api::VmaInfo,
        line: &mut [u8],
    ) -> usize {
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
    pub(super) fn write_maps_perms(buf: &mut [u8], pos: &mut usize, flags_bits: u64, shared: bool) {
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
    pub(super) fn vma_kind_label(kind: u8) -> &'static str {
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
    pub(super) fn read_process_limits(pid: u32, buf: &mut [u8]) -> i32 {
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

    /// 读取进程状态 /proc/[pid]/status
    pub(super) fn read_process_status(pid: u32, buf: &mut [u8]) -> i32 {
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
            let subject = crate::functions::fs::vfs_types::SubjectId::new(pwm);
            let uid = crate::functions::fs::subject::uid_of(subject);
            let gid = crate::functions::fs::subject::gid_of(subject);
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
    pub(super) fn read_process_cmdline(pid: u32, buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_process_fd(pid: u32, buf: &mut [u8]) -> i32 {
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
    pub(super) fn read_process_stat(pid: u32, buf: &mut [u8]) -> i32 {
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
