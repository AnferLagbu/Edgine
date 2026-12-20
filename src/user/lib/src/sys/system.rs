//! 模块 `system`。

use super::{
    EG_EGDF_DRIVER, FbInfo, SYS_AHCI_QD_FAULT, SYS_AHCI_QD_RACE, SYS_AHCI_QD_WAKE, SYS_CHDIR,
    SYS_CHROOT, SYS_FB_MMAP, SYS_FB_OPEN, SYS_FB_RELEASE, SYS_GETCWD, SYS_PIVOT_ROOT,
    SYS_SGEG_DISK_FORMAT, SYS_SGEG_DISK_INFO, SYS_SGEG_DISK_INSTALL, SYS_SGEG_DISK_LIST,
    SYS_SGEG_DISK_PARTITION, SYS_SGEG_FAT_FORMAT, SYS_SGEG_GETHOSTNAME, SYS_SGEG_HOTPLUG_STATUS,
    SYS_SGEG_PROC_LIST, SYS_SGEG_REBOOT, SYS_SGEG_SCHED_SNAPSHOT, SYS_SGEG_SETHOSTNAME,
    SYS_SYSINFO, SysInfo, UserDiskInfo, arg_bits, ret_i32, sys0, sys1, sys2, sys3, sys4,
};

#[must_use]
pub fn sysinfo(info: &mut SysInfo) -> i32 {
    // SAFETY: T 类 — `SysInfo` 是 repr(C) 定长结构, 指针由 `from_mut` 从活借用
    // 取得; 内核 `write_struct_to_user` 先校验整个用户区间再写, 调用期间借用存活.
    unsafe { ret_i32(sys1(SYS_SYSINFO, core::ptr::from_mut(info) as u64)) }
}

/// `EG_EGDF_DRIVER` 统一入口：`cmd` 为子命令，`a0..a2` 为子命令参数。
///
/// 返回 `0`/正数表示成功，负数表示 `-errno`。
#[must_use]
pub fn egdf_driver(cmd: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    // SAFETY: S 类 — 四个标量值；`a1` 若为 INFO 的用户缓冲区指针，其有效性由
    // 调用方按 T 类结构借用保证，内核 copy_to_user 先校验用户区间。
    unsafe { sys4(EG_EGDF_DRIVER, cmd, a0, a1, a2) }
}

pub fn env_getcwd(buf: &mut [u8]) -> i32 {
    // SAFETY: B 类 — 指针与长度同取自 buf 这一个活借用; 内核 getcwd_syscall 先
    // validate_user_buf(ptr, size) 校验整段可写, 再由 vfs_get_cwd 以 size 为上界
    // 写入, 借用存活至返回, 不会写到借用之外.
    unsafe { ret_i32(sys2(SYS_GETCWD, buf.as_mut_ptr() as u64, buf.len() as u64)) }
}

#[must_use]
pub fn env_chdir(path: &[u8]) -> i32 {
    // SAFETY: P 类 — 路径串取自活借用, NUL 结尾由调用方保证; 内核
    // checked_user_path 先校验用户地址下界再 as_kstr 上限扫描, 不越借用读.
    unsafe { ret_i32(sys1(SYS_CHDIR, path.as_ptr() as u64)) }
}

/// `chroot(path)` — 切换本进程视图根 (需 `CAP_SYS_ADMIN`).
#[must_use]
pub fn env_chroot(path: &[u8]) -> i32 {
    // SAFETY: P 类 — 同 env_chdir: 活借用 + 调用方 NUL 契约, 内核
    // checked_user_path 校验后 as_kstr 上限扫描.
    unsafe { ret_i32(sys1(SYS_CHROOT, path.as_ptr() as u64)) }
}

/// `pivot_root(new_root, put_old)` — 把视图根换成挂载点 `new_root` 并摘除旧根
/// (需 `CAP_SYS_ADMIN`). 两路径都须 NUL 结尾; `put_old` 须严格位于 `new_root` 之下.
#[must_use]
pub fn env_pivot_root(new_root: &[u8], put_old: &[u8]) -> i32 {
    // SAFETY: P 类 — 两路径各取自一个活借用, NUL 结尾由调用方保证 (见上文档);
    // 内核对两指针分别走 checked_user_path (校验 + as_kstr 上限扫描).
    unsafe {
        ret_i32(sys2(
            SYS_PIVOT_ROOT,
            new_root.as_ptr() as u64,
            put_old.as_ptr() as u64,
        ))
    }
}

pub fn gethostname(buf: &mut [u8]) -> i32 {
    // SAFETY: B 类 — 指针与长度同取自 buf 活借用; 内核 gethostname_syscall 把
    // 主机名拷进 65 字节栈缓冲后, 以 min(名长+1, buf.len()) 为长度经
    // copy_to_user 写入, 上界不超过借用长度.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_GETHOSTNAME,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

#[must_use]
pub fn sethostname(name: &[u8]) -> i32 {
    // SAFETY: B 类 (只读方向) — 指针与长度同取自 name 活借用, 长度显式传入
    // 而非依赖 NUL; 内核 set_uts_name_syscall 拒 len>63 后经 copy_from_user
    // 只读该长度, 借用存活至返回.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_SETHOSTNAME,
            name.as_ptr() as u64,
            name.len() as u64,
        ))
    }
}

#[must_use]
pub fn reboot(cmd: i32) -> i64 {
    // SAFETY: S 类 — 唯一参数是命令码数值 (经 arg_bits 转 u64), 不是指针;
    // 门只搬运值, 内核按数值分派重启命令, 无用户内存访问.
    // cmd 取 [`REBOOT_CMD_RESTART`] / [`REBOOT_CMD_HALT`] (单一权威源 `edgine-abi`).
    unsafe { sys1(SYS_SGEG_REBOOT, arg_bits(i64::from(cmd))) }
}

pub fn proc_list(buf: &mut [u8], max_entries: u32) -> i32 {
    // SAFETY: B 类 + 调用方容量契约 — 写入上界由 max_entries × 内核定长条目
    // (ProcListEntry) 决定, **不是** buf.len(); 调用方须保证 buf 容量足够容纳
    // max_entries 条. 内核逐条经 write_struct_to_user 校验该条大小的用户区间
    // 后写入, 指针取自 buf 活借用且存活至返回.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_PROC_LIST,
            buf.as_mut_ptr() as u64,
            u64::from(max_entries),
        ))
    }
}

pub fn disk_list(disks: &mut [u64]) -> i32 {
    // SAFETY: B 类 — 指针与元素数同取自 disks 活借用; 内核 disk_list 以
    // max_count×8 校验整段可写 (checked_mul 防溢出), 再逐个 write_u64_to_user
    // 写 min(max_count, 设备数) 个 u64, 不越借用.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_DISK_LIST,
            disks.as_mut_ptr() as u64,
            disks.len() as u64,
        ))
    }
}

pub fn disk_info(id: u32, info: &mut UserDiskInfo) -> i32 {
    // SAFETY: T 类 — UserDiskInfo 是 repr(C) 定长结构, 指针由 from_mut 从活借用
    // 取得; 内核先 validate_user_buf(ptr, USER_DISK_INFO_SIZE) 再经
    // write_struct_to_user 写整个结构, 借用存活至返回.
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_DISK_INFO,
            u64::from(id),
            core::ptr::from_mut::<UserDiskInfo>(info) as u64,
        ))
    }
}

#[must_use]
pub fn disk_format(id: u32) -> i32 {
    // SAFETY: P 类 — 文件系统名是 c"egfs" 编译期 C 字面量, 自带 NUL 终止符且
    // 位于 'static 只读段, 生命周期覆盖整个 syscall; 内核 disk_format 当前只
    // validate_user_ptr 校验该指针 (实现为占位, 尚不解引用该串).
    unsafe {
        ret_i32(sys2(
            SYS_SGEG_DISK_FORMAT,
            u64::from(id),
            c"egfs".as_ptr() as u64,
        ))
    }
}

#[must_use]
pub fn disk_partition(id: u32, sectors: u64) -> i64 {
    // SAFETY: S 类 — 两参均为数值 (设备 ID 与扇区数), 门只搬运值不访存;
    // 内核按数值定位设备与分区大小, 无用户指针解引用.
    unsafe { sys2(SYS_SGEG_DISK_PARTITION, u64::from(id), sectors) }
}

#[must_use]
pub fn boot_install(id: u32) -> i64 {
    // SAFETY: S 类 — 唯一参数是设备 ID 数值, 不是指针; 内核 boot_install_syscall
    // 按该数值选设备, 引导码来自内核自身缓冲, 不读用户内存.
    unsafe { sys1(SYS_SGEG_DISK_INSTALL, u64::from(id)) }
}

#[must_use]
pub fn fat_format(id: u32) -> i64 {
    // SAFETY: S 类 — 唯一参数是设备 ID 数值; 内核 fat_format 按数值选设备,
    // 无用户指针解引用.
    unsafe { sys1(SYS_SGEG_FAT_FORMAT, u64::from(id)) }
}

// T2 批 5 (syscall-followup): 补 wrapper — 原仅常量无 wrapper 无调用 (T3 登记)
pub fn hotplug_status(buf: &mut [u8]) -> i64 {
    // SAFETY: B 类 — 指针与长度同取自 buf 活借用; 内核 sys_hotplug_status 先
    // check_user_buf 校验整段, 再经 UserWritePtr::checked_new 收敛为等长切片,
    // 后续写入全走安全索引, 上界即 buf.len().
    unsafe {
        sys2(
            SYS_SGEG_HOTPLUG_STATUS,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        )
    }
}

/// SGEG 私有: 导出 EEVDF 运行期观测快照 (K-07b 批3).
///
/// 内核向串口逐 CPU 输出账目 / lag / 唤醒计数器与线程组 lag 汇总;
/// 返回本次上报的在线 CPU 数.
#[must_use]
pub fn sched_snapshot() -> i64 {
    // SAFETY: S 类 — 无参数, 门只搬运编号; 内核只向串口输出账目, 不接收也不
    // 写入任何用户内存.
    unsafe { sys0(SYS_SGEG_SCHED_SNAPSHOT) }
}

/// B-04.2 诊断: 以当前进程上下文发起 `count` 个原始块读.
#[must_use]
pub fn ahci_qd_wake(count: u32) -> i32 {
    // SAFETY: S 类 — 唯一参数是数值; 内核只做块 I/O, 不解引用用户指针.
    unsafe { ret_i32(sys1(SYS_AHCI_QD_WAKE, u64::from(count))) }
}

/// B-04.2 负控制: 触发一次完成后的超时注入, 期望返回 `-EIO`.
///
/// 未编译 `ahci-wake-fault` 或 AHCI 盘不足两个时返回 `-ENOSYS`, 调用方跳过.
#[must_use]
pub fn ahci_qd_fault() -> i32 {
    // SAFETY: S 类 — 无参数, 内核不做用户指针解引用.
    unsafe { ret_i32(sys1(SYS_AHCI_QD_FAULT, 0)) }
}

/// B-04.2 负控制: 强制一次“完成落在检查与置 Blocked 之间”的竞态.
///
/// 未编译 `ahci-wake-fault` 或 AHCI 盘不足两个时返回 `-ENOSYS`, 调用方跳过.
#[must_use]
pub fn ahci_qd_race() -> i32 {
    // SAFETY: S 类 — 无参数, 内核不做用户指针解引用.
    unsafe { ret_i32(sys1(SYS_AHCI_QD_RACE, 0)) }
}

pub fn fb_open(info: &mut FbInfo) -> i64 {
    // SAFETY: T 类 — FbInfo 是 repr(C) 定长结构, 指针由 from_mut 从活借用取得且
    // 借用存活至返回; 内核 sys_fb_open 校验用户起始地址后经 write_struct 写入
    // 整个结构 (两侧布局同为 repr(C) 定长); 其 flags 形参在内核名为 _flags 且
    // 未被使用, 故 sys1 不显式传 a1 不影响语义.
    unsafe { sys1(SYS_FB_OPEN, core::ptr::from_mut::<FbInfo>(info) as u64) }
}

#[must_use]
pub fn fb_mmap(addr: u64, size: u64, prot: i32) -> i64 {
    // SAFETY: S 类 — 三参全是数值: addr 是请求映射的目标虚拟地址值, size 是
    // 长度, prot 是保护标志; 本层不解引用 addr, 映射由内核页表机制建立.
    unsafe { sys3(SYS_FB_MMAP, addr, size, arg_bits(i64::from(prot))) }
}

#[must_use]
pub fn fb_release(addr: u64) -> i64 {
    // SAFETY: S 类 — addr 是先前 fb_mmap 用过的虚拟地址数值, 本层不解引用;
    // 内核 sys_fb_release 按映射记录解除页表映射.
    unsafe { sys1(SYS_FB_RELEASE, addr) }
}
