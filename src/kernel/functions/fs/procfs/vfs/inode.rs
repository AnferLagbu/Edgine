//! procfs inode 实现与 VFS Inode 适配。

use super::nodes::{
    can_read_pid_entry, current_pid_link, pid_entry_denied, pid_node_id, stat_for, static_child_at,
    static_child_count,
};
use super::{
    Inode, KernelError, KernelResult, MAX_PROCESSES, MmPin, PID_SUB_COMM, PID_SUB_FD, PID_SUB_MAPS,
    PID_SUB_NAMES, PID_SUB_STATUS, PROC_SELF_NODE, PROCFS_READ_MAX, PROCFS_ROOT_NODE, PidSnapshot,
    PinnedMm, ProcfsData, ProcfsNodeKind, ProcfsNodeRef, SubjectId, VfsFileType, VfsSeekWhence,
    VfsStat, authorize, pin_mm, proc_get_create_time, proc_scan_pids, process_with,
    vma_snapshot_pid,
};

/// 已打开的 procfs 节点
///
/// 静态节点带固定节点号；动态 PID 节点在打开时捕获
/// `proc_get_create_time(pid)`，之后每次 `read` / `readdir` / `stat` 都
/// 与当前值比对，因此进程退出或 PID 复用后旧 fd 不会读到新进程。
/// 打开主体用于敏感条目判定与 PID 目录的 `fd` 过滤；经 inode 号还原
/// （`open_by_handle_at`）时拿不到路径打开主体，按 `None` 失败关闭，
/// 不假设调用者已被授权。
pub struct ProcfsInode {
    /// 静态或动态节点
    node: ProcfsNodeRef,
    /// 挂载点索引
    mount_idx: u32,
    /// 打开主体；`None` 表示 inode 号还原，敏感判定按拒绝处理
    subject: Option<SubjectId>,
    /// 动态节点打开时捕获的创建时间；静态节点为 0
    create_time: u64,
    /// `maps` 节点在打开时钉住的目标地址空间 (PF-12c)
    ///
    /// 只有 `/proc/<pid>/maps` 会填这个字段: 其余节点按 pid 重新解析一次就够,
    /// 不需要把 `MmStruct` 的生命周期拉长到 fd 关闭。`None` 表示「不需要钉住」
    /// 或「打开当下就钉不住」(进程已退出 / 无用户地址空间), 后者退回每次 `read`
    /// 按 pid 重新解析的老路径。
    maps_pin: Option<PinnedMm>,
}

impl ProcfsInode {
    /// 构造节点 Inode
    pub(super) fn new(
        node: ProcfsNodeRef,
        mount_idx: u32,
        subject: SubjectId,
        create_time: u64,
    ) -> Self {
        Self {
            maps_pin: Self::pin_maps(node),
            node,
            mount_idx,
            subject: Some(subject),
            create_time,
        }
    }

    /// 由 inode 号还原节点；没有路径打开主体，敏感条目按拒绝处理
    pub(super) fn new_unattributed(node: ProcfsNodeRef, mount_idx: u32, create_time: u64) -> Self {
        Self {
            maps_pin: None,
            node,
            mount_idx,
            subject: None,
            create_time,
        }
    }

    /// `maps` 节点在打开时钉住目标地址空间 (PF-12c)。
    ///
    /// 钉住的意义: 同一 fd 的多次 `read` 必须面对同一份地址空间。没有它时目标
    /// 进程 exec 换表后, 同一个 fd 会读到新进程的映射 (Linux 的
    /// `proc_mem_open` 在 open 时就钉住, 正是为了避免这种串台)。
    pub(super) fn pin_maps(node: ProcfsNodeRef) -> Option<PinnedMm> {
        let pid = Self::maps_pid_of(node)?;
        match pin_mm(pid) {
            MmPin::Pinned(pin) => Some(pin),
            // 打不开就没有可钉的对象: 保留按 pid 重新解析的路径, 由 read 侧
            // 如实渲染「进程已退出」/「无用户地址空间」说明行。
            MmPin::Gone | MmPin::NoAddressSpace => None,
        }
    }

    /// 判断节点是否为 `maps`，是则给出目标 pid。
    ///
    /// `maps` 是唯一不按「整份渲染 + `offset` 切片」读的节点（长度无上限，
    /// PF-12d 改为流式窗口渲染）；判断只写在这一处，钉住与读分发共用，不
    /// 存在第二份「哪个子项是 maps」的口径。
    pub(super) fn maps_pid_of(node: ProcfsNodeRef) -> Option<u32> {
        match node {
            ProcfsNodeRef::PidFile { pid, sub } if sub == PID_SUB_MAPS => Some(pid),
            _ => None,
        }
    }

    /// 进程表里是否仍是节点打开时的那一代进程（PF-15 从 `ensure_alive` 抽出的判据）.
    ///
    /// `create_time == 0` 表示进程表不维护用户进程创建时间（例如内核线程或
    /// host 测试进程），此时退化为“PID 仍在表中”检查；用户进程正常路径
    /// 使用真实创建时间，PID 复用会被识别为代际变化。
    pub(super) fn generation_alive(&self) -> bool {
        let Some(pid) = self.node.pid() else {
            return true;
        };
        if self.create_time == 0 {
            process_with(pid, |_| ()).is_some()
        } else {
            proc_get_create_time(pid) == self.create_time
        }
    }

    /// 钉住的 `maps` 句柄的读权限（PF-15）.
    ///
    /// - 目标仍在且仍是打开时那一代：沿用 PF-13 统一判据（每次 `read` 按本次
    ///   读者与目标**当前**主体比），不弱化活进程的权限门；
    /// - 目标已不在表或 PID 已被复用：表里查不到打开时的主体了，改用打开时
    ///   随 `PinnedMm` 捕获并钉死的主体比（同主体或系统特权级放行）；
    /// - 捕获主体为 0（打开时目标未登记主体）时非特权读者一律拒，不回落全员可读。
    pub(super) fn pinned_maps_denied(&self, reader: SubjectId, captured_pwm: u64) -> bool {
        if authorize::is_system_privileged(reader) {
            return false;
        }
        if self.generation_alive() {
            return pid_entry_denied(self.node, reader);
        }
        captured_pwm == 0 || captured_pwm != reader.raw()
    }

    /// 校验动态节点的代际；静态节点恒通过.
    pub(super) fn ensure_alive(&self) -> KernelResult<()> {
        if self.generation_alive() {
            Ok(())
        } else {
            Err(KernelError::NoSuchProcess)
        }
    }

    /// 动态文件的读取键，如 `"42/status"`；调用前必须已通过 `ensure_alive`.
    pub(super) fn dynamic_read_key(&self) -> KernelResult<alloc::string::String> {
        let ProcfsNodeRef::PidFile { pid, sub } = self.node else {
            return Err(KernelError::NotSupported);
        };
        let idx = usize::from(sub.saturating_sub(PID_SUB_STATUS));
        let name = PID_SUB_NAMES.get(idx).ok_or(KernelError::NotSupported)?;
        Ok(alloc::format!("{pid}/{name}"))
    }
}

impl Inode for ProcfsInode {
    fn read(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::File {
            return Err(KernelError::IsDirectory);
        }
        // 零长度读取直接成功：既有渲染函数里有按 `len - 1` 写 NUL 的分支，
        // 不能把空缓冲区送进去。
        if buf.is_empty() {
            return Ok(0);
        }
        let reader = SubjectId::new(pwm);
        // PF-15：打开成功的 `maps` 句柄自足 —— 目标被回收或 PID 被复用后，
        // 进程表里已没有打开时那一代进程，但 `maps_pin` 仍钉着当时的
        // `MmStruct` 与 VMA，读它不再需要 `ensure_alive`；权限也不能只看
        // 目标当前状态，改由 `pinned_maps_denied` 按捕获的主体判。
        if let Some(pin) = self.maps_pin.as_ref() {
            if self.pinned_maps_denied(reader, pin.owner_pwm()) {
                return Err(KernelError::PermissionDenied);
            }
            let offset = crate::functions::intcast::usize_from_u64(offset);
            // PF-12c：打开时已钉住目标地址空间, 直接渲染钉住的那一份。这里不能再
            // 按 pid 重新解析 —— 目标 exec 之后会读到新进程的映射, 钉住就白做了。
            return Ok(ProcfsData::render_process_maps(
                PidSnapshot::Vmas(pin.snapshot()),
                offset,
                buf,
            ));
        }
        self.ensure_alive()?;
        if pid_entry_denied(self.node, reader) {
            return Err(KernelError::PermissionDenied);
        }
        let offset = crate::functions::intcast::usize_from_u64(offset);
        // `maps` 的长度随目标进程的 VMA 数量增长、没有上限，故按 `offset` 流式
        // 窗口渲染（PF-12d）：只产出本次要的那一段，不经过下面的定长 scratch，
        // 也就不受 `PROCFS_READ_MAX` 约束。偏移超过文档末尾照样返回 0（EOF）。
        if let Some(pid) = Self::maps_pid_of(self.node) {
            // 打开时没钉住（进程已退出 / 无用户地址空间）才落到这里：按 pid 重新
            // 解析一次，由渲染侧如实给出说明行，而不是伪造空表。
            return Ok(ProcfsData::render_process_maps(
                vma_snapshot_pid(pid),
                offset,
                buf,
            ));
        }
        if offset >= PROCFS_READ_MAX {
            return Ok(0);
        }
        let want = offset.saturating_add(buf.len()).min(PROCFS_READ_MAX);
        let mut scratch = alloc::vec![0u8; want];
        let rc = match self.node {
            ProcfsNodeRef::Static(node) => {
                let Some(read_key) = node.read_key else {
                    return Err(KernelError::NotSupported);
                };
                ProcfsData::read(read_key, &mut scratch)
            }
            ProcfsNodeRef::PidFile { .. } => {
                let read_key = self.dynamic_read_key()?;
                ProcfsData::read(&read_key, &mut scratch)
            }
            ProcfsNodeRef::PidDir { .. } => return Err(KernelError::IsDirectory),
        };
        if rc < 0 {
            // `ProcfsData::read` 返回负 errno；还原成强类型时先取绝对值，
            // 不能把 `-2` 直接喂给 `from_i32`（那会落进 `Other`）。
            return Err(KernelError::from_i32(rc.saturating_neg()));
        }
        let written = crate::functions::intcast::usize_from_i32(rc);
        if offset >= written {
            return Ok(0);
        }
        let end = written.min(want);
        let len = end - offset;
        buf[..len].copy_from_slice(&scratch[offset..end]);
        Ok(len)
    }

    fn write(&self, _offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::File {
            return Err(KernelError::IsDirectory);
        }
        // POSIX：0 字节写入成功返回 0，不触发后端副作用.
        if buf.is_empty() {
            return Ok(0);
        }
        self.ensure_alive()?;
        if !self.node.writable() {
            // Linux procfs 对没有写后端的节点返回 EIO；EROFS 是只读挂载的
            // errno，procfs 本身不是 MS_RDONLY，不能拿它冒充.
            return Err(KernelError::Io);
        }
        // 静态白名单：hostname / domainname（能力门与长度校验在写后端）.
        if let Some(key) = self.node.static_write_key() {
            return super::super::write::write_uts_name(key, buf, pwm);
        }
        match self.node {
            ProcfsNodeRef::PidFile { pid, sub } if sub == PID_SUB_COMM => {
                super::super::write::write_comm(pid, buf, SubjectId::new(pwm))
            }
            // 可写集合已由 `writable()`/白名单限定；走到这里说明表与分发不同步，
            // 按“无写后端”返回 EIO，避免假装写成功.
            _ => Err(KernelError::Io),
        }
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        self.ensure_alive()?;
        Ok(stat_for(self.node))
    }

    fn readlink(&self, buf: &mut [u8]) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::Symlink {
            return Err(KernelError::InvalidArgument);
        }
        self.ensure_alive()?;
        match self.node {
            ProcfsNodeRef::Static(node) if node.id == PROC_SELF_NODE => current_pid_link(buf),
            _ => Err(KernelError::NotSupported),
        }
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        if self.node.kind() == ProcfsNodeKind::Dir {
            return Err(KernelError::IsDirectory);
        }
        self.ensure_alive()?;
        // procfs 没有 truncate 后端；即使节点可写，也只能整段 replace 语义.
        Err(KernelError::Io)
    }

    fn chmod(&self, _mode: u16, _pwm: u64) -> KernelResult<()> {
        // Linux procfs 的 setattr 不允许改 mode，返回 EPERM 而非 EROFS.
        Err(KernelError::PermissionDenied)
    }

    fn chown(&self, _owner_pwm: u64, _group_pwm: u64, _pwm: u64) -> KernelResult<()> {
        // 与 chmod 同：procfs 节点属主由内核固定，不允许用户改.
        Err(KernelError::PermissionDenied)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        if self.node.kind() == ProcfsNodeKind::Dir {
            return Err(KernelError::IsDirectory);
        }
        let base = match whence {
            VfsSeekWhence::Set => 0,
            VfsSeekWhence::Cur => current_offset,
            // procfs 的内容是动态渲染的，PF-1 不伪造 `SEEK_END` 的长度。
            VfsSeekWhence::End => return Err(KernelError::NotSupported),
        };
        let delta = offset.unsigned_abs();
        let new_offset = if offset >= 0 {
            base.checked_add(delta)
        } else {
            base.checked_sub(delta)
        };
        new_offset.ok_or(KernelError::InvalidArgument)
    }

    fn is_dir(&self) -> bool {
        self.node.kind() == ProcfsNodeKind::Dir
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        if self.node.kind() != ProcfsNodeKind::Dir {
            return Err(KernelError::NotADirectory);
        }
        self.ensure_alive()?;
        let index = crate::functions::intcast::usize_from_u64(offset);

        match self.node {
            ProcfsNodeRef::Static(node) => {
                if node.id != PROCFS_ROOT_NODE {
                    return Ok(match static_child_at(node.id, index) {
                        Some(child) => (
                            alloc::string::String::from(child.name),
                            child.kind.file_type(),
                            child.id,
                            offset.saturating_add(1),
                        ),
                        None => (alloc::string::String::new(), VfsFileType::File, 0, 0),
                    });
                }

                // 根目录：先静态子项，再按进程表槽位升序追加动态 PID 目录。
                // 一次 `proc_scan_pids` 取一份快照，不按 PID 循环取表锁。
                let static_count = static_child_count(PROCFS_ROOT_NODE);
                if let Some(child) = static_child_at(PROCFS_ROOT_NODE, index) {
                    return Ok((
                        alloc::string::String::from(child.name),
                        child.kind.file_type(),
                        child.id,
                        offset.saturating_add(1),
                    ));
                }
                let dynamic_index = index.saturating_sub(static_count);
                let mut pids = [0u32; MAX_PROCESSES];
                let count = proc_scan_pids(&mut pids);
                let Some(&pid) = pids[..count].get(dynamic_index) else {
                    return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
                };
                Ok((
                    alloc::format!("{pid}"),
                    VfsFileType::Dir,
                    pid_node_id(pid, 0),
                    offset.saturating_add(1),
                ))
            }
            ProcfsNodeRef::PidDir { pid } => {
                // 列表口径未随 PF-13 收紧: 条目名是元数据, Linux 也把整排名字
                // 列给所有人; 无权主体能看见名字, 但 `fs_open` 对任一子项都会
                // 返回 `PermissionDenied`。`fd` 是唯一连名字都不列出的子项 ——
                // 这是 PF-4 的既有选择(数字索引会暴露「开了几个文件」), 本批
                // 保持不动, 不把「列表」和「读内容」混成一套判据.
                let can_see_fd = self
                    .subject
                    .is_some_and(|subject| can_read_pid_entry(pid, subject));
                let mut visible_subs = [0u8; PID_SUB_NAMES.len()];
                let mut visible = 0usize;
                for (idx, _) in PID_SUB_NAMES.iter().enumerate() {
                    let sub = PID_SUB_STATUS
                        + u8::try_from(idx).map_err(|_| KernelError::InvalidArgument)?;
                    if sub == PID_SUB_FD && !can_see_fd {
                        continue;
                    }
                    visible_subs[visible] = sub;
                    visible += 1;
                }
                if index >= visible {
                    return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
                }
                let sub = visible_subs[index];
                let name_idx = usize::from(sub.saturating_sub(PID_SUB_STATUS));
                let name = PID_SUB_NAMES
                    .get(name_idx)
                    .ok_or(KernelError::InvalidArgument)?;
                Ok((
                    alloc::string::String::from(*name),
                    VfsFileType::File,
                    pid_node_id(pid, sub),
                    offset.saturating_add(1),
                ))
            }
            ProcfsNodeRef::PidFile { .. } => Err(KernelError::NotADirectory),
        }
    }

    fn node_id(&self) -> u32 {
        self.node.id()
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn pread_inode(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        self.read(offset, buf, pwm)
    }
}
