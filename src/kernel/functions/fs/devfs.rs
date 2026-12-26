#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! 设备文件系统 (`DevFS`) — functions 策略实现
//!
//! ## 阶段 4b 归属收敛 (当前权威)
//!
//! 自阶段 4b 起 `DevFS` 实装归 `functions::fs` (依 Minimalism 准则下沉),
//! privileged 侧不再持有设备表。依赖闭包: IrqSpinLock/OnceLock 经
//! privileged safe API, Inode trait 归 `functions::fs::inode`, 0 unsafe。
//!
//! ## DECISION-J 归属反转记录 (2026-09-13) — 已被阶段 4b 取代
//!
//! 实现曾于 E6-7 (2026-06-10) 迁至 `functions::fs::devfs`, privileged 侧仅
//! re-export。当时按"机制持有的数据结构归 privileged"统一判据反转, 将
//! `DevFS` 设备表 (被 privileged VFS 挂载机制内联消费) 迁回 privileged; 阶段
//! 4b 依 Minimalism 准则再次下沉 functions, 上述反转已失效。
//!
//! ## 设计原则
//!
//! - **零 unsafe**: 所有硬件交互通过 privileged safe API
//! - **类型安全**: 设备类型用 `DevKind` 枚举, 而非裸 `u8`
//! - **完整实现**: 包含设备注册/IO/目录读取, 不再依赖 privileged 实现
//!
//! E6-7: `DevFS` 策略提取

use core::sync::atomic::{AtomicU32, Ordering};

use crate::privileged::sync::IrqSpinLock as Mutex;

// ============================================================================
// 常量
// ============================================================================

use super::subject;
/// 最大设备数
pub const DEVFS_MAX_DEVICES: usize = 16;
/// 设备名最大长度
pub const DEVFS_MAX_NAME: usize = 32;

// ============================================================================
// 设备类型
// ============================================================================

/// 设备类型 (强类型枚举, 替代裸 `u8`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DevKind {
    /// 空设备 /dev/null
    Null = 0,
    /// 零字节源 /dev/zero
    Zero = 1,
    /// 控制台 /dev/console
    Console = 2,
    /// TTY /dev/tty
    Tty = 3,
    /// SGEG 能力 (PWM) 接口 /dev/sgeg
    Sgeg = 4,
    /// 块设备 (如 /dev/sda)
    Block = 5,
    /// 字符设备 (如 /dev/serial0)
    Char = 6,
    /// 网络设备 (如 /dev/eth0)
    Net = 7,
    /// 输入设备 (如 /dev/input/event0; devfs 内核输入核心创建)
    Input = 8,
    /// 输入设备子目录占位 (`/dev/input` 自身)
    InputDir = 9,
    /// DRM 字符设备 (`/dev/dri/card0`)
    Drm = 10,
    /// DRM 子目录占位 (`/dev/dri` 自身)
    DrmDir = 11,
}

impl DevKind {
    /// 从 `u8` 解析 (容忍未知值, 返回 `None`)
    #[must_use]
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Null),
            1 => Some(Self::Zero),
            2 => Some(Self::Console),
            3 => Some(Self::Tty),
            4 => Some(Self::Sgeg),
            5 => Some(Self::Block),
            6 => Some(Self::Char),
            7 => Some(Self::Net),
            8 => Some(Self::Input),
            9 => Some(Self::InputDir),
            10 => Some(Self::Drm),
            11 => Some(Self::DrmDir),
            _ => None,
        }
    }

    /// 是否为虚拟设备 (内核内部实现)
    #[must_use]
    pub fn is_virtual(self) -> bool {
        matches!(
            self,
            Self::Null
                | Self::Zero
                | Self::Console
                | Self::Tty
                | Self::Sgeg
                | Self::InputDir
                | Self::Drm
                | Self::DrmDir
        )
    }

    /// 是否为物理设备 (由 EGDF 驱动提供)
    #[must_use]
    pub fn is_physical(self) -> bool {
        matches!(self, Self::Block | Self::Char | Self::Net | Self::Input)
    }
}

// ============================================================================
// 内部辅助
// ============================================================================

fn write_u32_dec(buf: &mut [u8], mut off: usize, mut val: u32) -> usize {
    if val == 0 {
        if off < buf.len() {
            buf[off] = b'0';
            off += 1;
        }
        return off;
    }
    let mut digits = [0u8; 10];
    let mut i = 0;
    while val > 0 {
        digits[i] = b'0' + (val % 10) as u8;
        val /= 10;
        i += 1;
    }
    for j in (0..i).rev() {
        if off < buf.len() {
            buf[off] = digits[j];
            off += 1;
        }
    }
    off
}

// ============================================================================
// 设备条目
// ============================================================================

/// 设备条目
#[derive(Debug, Clone, Copy)]
pub struct DevfsDevice {
    /// 设备名（NUL 结尾，定长存储）。
    pub name: [u8; DEVFS_MAX_NAME],
    /// 设备类型（`DevKind` 的 `u8` 表示）。
    pub dev_type: u8,
    /// 表项是否已占用。
    pub used: bool,
}

impl Default for DevfsDevice {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl DevfsDevice {
    /// 构造空设备条目。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            name: [0; DEVFS_MAX_NAME],
            dev_type: 0,
            used: false,
        }
    }
}

// ============================================================================
// DevfsData
// ============================================================================

/// `DevFS` 核心数据
pub struct DevfsData {
    devices: Mutex<[DevfsDevice; DEVFS_MAX_DEVICES]>,
    device_count: AtomicU32,
}

// DevfsData 自动 Send + Sync: IrqSpinLock<T> (privileged) 已实现 unsafe impl Send/Sync,
// AtomicU32 也是 Send + Sync, 无需手动实现.

impl Default for DevfsData {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl DevfsData {
    /// 构造空的 `DevFS` 数据实例。
    #[must_use]
    pub const fn new() -> Self {
        Self {
            devices: Mutex::new([const { DevfsDevice::new() }; DEVFS_MAX_DEVICES]),
            device_count: AtomicU32::new(0),
        }
    }

    fn set_name(device: &mut DevfsDevice, name: &str) {
        let bytes = name.as_bytes();
        let len = bytes.len().min(DEVFS_MAX_NAME - 1);
        device.name[..len].copy_from_slice(&bytes[..len]);
        device.name[len] = 0;
    }

    /// 注册设备到 devfs, 使其可被 `open` 打开.
    ///
    /// # Errors
    /// 当同名设备已注册时返回 `AlreadyExists`; 当设备表已满时返回 `NoSpace`.
    pub fn register_device(&self, name: &str, dev_type: u8) -> KernelResult<()> {
        let mut devices = self.devices.lock();
        for device in devices.iter() {
            if device.used {
                let end = device
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(DEVFS_MAX_NAME);
                let existing = core::str::from_utf8(&device.name[..end]).unwrap_or("");
                if existing == name {
                    return Err(KernelError::AlreadyExists);
                }
            }
        }
        for device in devices.iter_mut() {
            if !device.used {
                Self::set_name(device, name);
                device.dev_type = dev_type;
                device.used = true;
                self.device_count.fetch_add(1, Ordering::SeqCst);
                return Ok(());
            }
        }
        Err(KernelError::NoSpace)
    }

    /// 注销设备, 释放设备表项.
    ///
    /// # Errors
    /// 当不存在名为 `name` 的已注册设备时返回 `FileNotFound`.
    pub fn unregister_device(&self, name: &str) -> KernelResult<()> {
        let mut devices = self.devices.lock();
        for device in devices.iter_mut() {
            if device.used {
                let end = device
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(DEVFS_MAX_NAME);
                let existing = core::str::from_utf8(&device.name[..end]).unwrap_or("");
                if existing == name {
                    device.used = false;
                    device.dev_type = 0;
                    self.device_count.fetch_sub(1, Ordering::SeqCst);
                    return Ok(());
                }
            }
        }
        Err(KernelError::FileNotFound)
    }

    /// 挂载 `DevFS` 到指定路径，并清零设备计数。
    pub fn mount(&self, _path: &str) -> i32 {
        // E6-9a: 不再硬编码设备, 改为通过 register_device 注册
        // 标准虚拟设备由启动流程显式调用 register_standard() 注册
        self.device_count.store(0, Ordering::SeqCst);
        0
    }

    /// 按路径查找设备，返回 `(节点索引, 设备类型)`。
    pub fn open(&self, path: &str) -> Option<(u32, u8)> {
        let dev_name = path.trim_start_matches('/');

        let devices = self.devices.lock();
        for device in devices.iter() {
            if device.used {
                let end = device
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(DEVFS_MAX_NAME);
                let name = core::str::from_utf8(&device.name[..end]).unwrap_or("");
                if name == dev_name {
                    return Some((u32::from(device.dev_type), device.dev_type));
                }
            }
        }
        None
    }

    /// 按设备类型读取, 返回写入 `buf` 的字节数.
    ///
    /// 终端语义 (Linux `/dev/console` / `/dev/tty`):
    /// - `Console` 读**当前 active** VT 的输入环 (跟随切换);
    /// - `Tty` 读 open 时绑定的 VT, `vt` 为 `None` 时 fail-closed;
    /// - 环空返回 [`KernelError::WouldBlock`] (EAGAIN), 由 syscall 层决定阻塞
    ///   还是立即返回 —— `Inode::read` 在 fd 表锁内执行, 此处不能睡眠.
    ///
    /// # Errors
    /// 终端未绑定 / 无 active 控制器 → `InvalidArgument` / `NoDevice`;
    /// 暂无可读字节 → `WouldBlock`.
    pub fn read(dev_type: u8, vt: Option<u8>, buf: &mut [u8]) -> KernelResult<usize> {
        match DevKind::from_u8(dev_type) {
            Some(DevKind::Null) => Ok(0),
            Some(DevKind::Console) => {
                let active =
                    crate::privileged::console::active_vt().ok_or(KernelError::NoDevice)?;
                read_vt_input(active, buf)
            }
            Some(DevKind::Tty) => {
                let bound = vt.ok_or(KernelError::InvalidArgument)?;
                read_vt_input(bound, buf)
            }
            Some(DevKind::Zero) => {
                buf.fill(0);
                Ok(buf.len())
            }
            Some(DevKind::Sgeg) => {
                let pwm = crate::functions::fs::subject::current_raw();
                let euid = subject::current_euid();
                let uid = subject::current_uid();
                if pwm != 0 {
                    let mut off = 0;
                    let blen = buf.len();
                    if off < blen {
                        buf[off] = b'O';
                        off += 1;
                    }
                    if off < blen {
                        buf[off] = b'K';
                        off += 1;
                    }
                    if off < blen {
                        buf[off] = b' ';
                        off += 1;
                    }
                    for &b in b"pwm=0x" {
                        if off < blen {
                            buf[off] = b;
                            off += 1;
                        }
                    }
                    let hex = b"0123456789ABCDEF";
                    for shift in (0..64).rev().step_by(4) {
                        let nibble = ((pwm >> shift) & 0xF) as usize;
                        if off < blen {
                            buf[off] = hex[nibble];
                            off += 1;
                        }
                    }
                    for &b in b" uid=" {
                        if off < blen {
                            buf[off] = b;
                            off += 1;
                        }
                    }
                    off = write_u32_dec(buf, off, uid);
                    for &b in b" euid=" {
                        if off < blen {
                            buf[off] = b;
                            off += 1;
                        }
                    }
                    off = write_u32_dec(buf, off, euid);
                    if off < blen {
                        buf[off] = b'\n';
                        off += 1;
                    }
                    Ok(off)
                } else {
                    let msg = b"ERR not_authenticated\n";
                    let len = msg.len().min(buf.len());
                    buf[..len].copy_from_slice(&msg[..len]);
                    Ok(len)
                }
            }
            // E6-9a: 物理设备 I/O 路由待 E6-9b (EGDF 桥接) 实现; 未知类型同样拒绝.
            // 保持历史 errno (EIO): 这批只改终端读语义, 不顺带改其它设备的错误码.
            Some(
                DevKind::Block
                | DevKind::Char
                | DevKind::Net
                | DevKind::Input
                | DevKind::InputDir
                | DevKind::Drm
                | DevKind::DrmDir,
            )
            | None => Err(KernelError::Io),
        }
    }

    /// 按设备类型写入，返回消耗的字节数（负数为错误码）。
    ///
    /// `vt` 是 open 时绑定的 VT 编号, 只有 `Tty` 使用:
    /// - `Console` 是**系统控制台**, 写 = 串口 + 当前 active VT (跟随切换);
    /// - `Tty` 是**进程控制终端**, 写只进绑定的那个 VT, 不跟 active, 也不上串口.
    ///
    /// `vt` 为 `None` 表示这条路径没有绑定信息 (legacy `DevFile`/handle 写),
    /// `Tty` 在这种情况下 fail-closed, 不退回"写 active" —— 那会把别人的输出
    /// 打到前台屏幕上.
    #[must_use]
    pub fn write(dev_type: u8, vt: Option<u8>, buf: &[u8]) -> i32 {
        match DevKind::from_u8(dev_type) {
            Some(DevKind::Null | DevKind::Zero) => {
                crate::functions::intcast::low_i32_from_usize(buf.len())
            }
            Some(DevKind::Console) => {
                // functions 层不能使用 klog_info! (含 unsafe), 改走 safe 的控制台写出单点
                // (持 LOG_EMIT_LOCK 的行原子写出, 不与内核日志互相插行); 该单点同时
                // 把字节镜像到当前 active VT, 与 Linux 的 console 链同口径.
                crate::privileged::klog::console_write_bytes(buf);
                crate::functions::intcast::low_i32_from_usize(buf.len())
            }
            Some(DevKind::Tty) => match vt {
                Some(vt) if crate::privileged::console::vt_write(vt, buf) => {
                    crate::functions::intcast::low_i32_from_usize(buf.len())
                }
                // 未绑定或目标槽位不存在: 返回错误, 不静默吞字节.
                _ => -1,
            },
            Some(DevKind::Sgeg) => {
                let input = core::str::from_utf8(buf).unwrap_or("");
                let input = input.trim_end_matches(['\n', '\r', '\0']);
                let mut parts = input.splitn(2, '\n');
                let note = parts.next().unwrap_or("").trim();
                let password = parts.next().unwrap_or("").trim();
                if note.is_empty() || password.is_empty() {
                    return KernelError::InvalidArgument.as_i32();
                }
                subject::login(note, password)
                    .map_or(KernelError::PermissionDenied.as_i32(), |_pwm| {
                        crate::functions::intcast::low_i32_from_usize(buf.len())
                    })
            }
            // E6-9a: 物理设备 I/O 路由待 E6-9b (EGDF 桥接) 实现; 未知类型同样拒绝
            Some(
                DevKind::Block
                | DevKind::Char
                | DevKind::Net
                | DevKind::Input
                | DevKind::InputDir
                | DevKind::Drm
                | DevKind::DrmDir,
            )
            | None => -1,
        }
    }

    /// 按索引读取目录项，返回 `(设备名, 设备类型)`。
    pub fn readdir(&self, index: usize) -> Option<([u8; 32], u8)> {
        self.readdir_filtered(None, index)
    }

    /// 读取 `/dev` 顶层目录项: 跳过嵌套在子目录里的设备 (`input/event0`).
    pub fn readdir_top_level(&self, index: usize) -> Option<([u8; 32], u8)> {
        self.readdir_filtered(Some(""), index)
    }

    /// 读取指定子目录下的目录项: 返回去掉 `prefix` 后的短名.
    pub fn readdir_under(&self, prefix: &str, index: usize) -> Option<([u8; 32], u8)> {
        self.readdir_filtered(Some(prefix), index)
    }

    /// 统一的目录项枚举: `None` = 全部, `Some("")` = 顶层, `Some(prefix)` = 子目录短名.
    fn readdir_filtered(&self, prefix: Option<&str>, index: usize) -> Option<([u8; 32], u8)> {
        let devices = self.devices.lock();
        let mut count = 0;
        for device in devices.iter() {
            if !device.used {
                continue;
            }
            let end = device.name.iter().position(|&b| b == 0).unwrap_or(32);
            let name = core::str::from_utf8(&device.name[..end]).unwrap_or("");
            let short = match prefix {
                None => name,
                Some("") => {
                    if name.contains('/') {
                        continue;
                    }
                    name
                }
                Some(prefix) => {
                    let Some(short) = name.strip_prefix(prefix) else {
                        continue;
                    };
                    if short.is_empty() || short.contains('/') {
                        continue;
                    }
                    short
                }
            };
            if count == index {
                let mut raw = [0u8; 32];
                let len = short.len().min(32);
                raw[..len].copy_from_slice(&short.as_bytes()[..len]);
                return Some((raw, device.dev_type));
            }
            count += 1;
        }
        None
    }

    /// 返回当前已注册的设备数。
    pub fn device_count(&self) -> u32 {
        self.device_count.load(Ordering::SeqCst)
    }
}

// ============================================================================
// 全局实例
// ============================================================================

/// 全局 `DevFS` 数据
pub static DEVFS_DATA: DevfsData = DevfsData::new();

/// 初始化全局 `DevFS` 并注册标准虚拟设备
pub fn init() {
    register_standard();
}

/// 初始化 `DevFS` 并订阅 EGDF 设备注册回调 (E6-9b)
///
/// EGDF 驱动注册新设备时, `DevFS` 自动创建对应设备节点。
pub fn init_with_egdf_bridge() {
    register_standard();
    crate::privileged::egdf::egdf_set_register_callback(on_egdf_device_registered);
}

/// EGDF 设备注册回调 — 自动创建 `DevFS` 设备节点 (E6-9b)
fn on_egdf_device_registered(dev: &crate::privileged::egdf::EGDFDevice) {
    let kind = match dev.proto {
        crate::privileged::egdf::EGDFProto::Block => DevKind::Block,
        crate::privileged::egdf::EGDFProto::Char => DevKind::Char,
        crate::privileged::egdf::EGDFProto::Net => DevKind::Net,
        crate::privileged::egdf::EGDFProto::Input => DevKind::Input,
        // Bus/Other 不创建 DevFS 节点
        _ => return,
    };
    // I-20: register_device 现在返回 KernelResult<()>, 失败仅记录
    // (设备可能已存在, EGDF 重启场景), 不阻断 egdf 回调链.
    // 忽略理由：重复注册在 EGDF 重枚举场景是常态，失败不应阻断回调链。
    let _ = DEVFS_DATA.register_device(dev.name, kind as u8);
}

// ============================================================================
// 安全设备文件描述符
// ============================================================================

/// `DevFS` 文件描述符
#[derive(Debug, Clone, Copy)]
pub struct DevFile {
    /// 内部节点索引
    pub index: u32,
    /// 设备类型
    pub kind: DevKind,
}

impl DevFile {
    /// 设备名 (如 "null", "zero", "console")
    /// 物理设备无固定名称, 返回 "device"
    #[must_use]
    pub fn name(self) -> &'static str {
        match self.kind {
            DevKind::Null => "null",
            DevKind::Zero => "zero",
            DevKind::Console => "console",
            DevKind::Tty => "tty",
            DevKind::Sgeg => "sgeg",
            DevKind::Block | DevKind::Char | DevKind::Net | DevKind::Input => "device",
            DevKind::InputDir => "input",
            DevKind::Drm => "card0",
            DevKind::DrmDir => "dri",
        }
    }
}

// ============================================================================
// 安全 DevFS 代理
// ============================================================================

/// `DevFS` 安全代理 (functions 层)。
pub struct SafeDevFs {
    inner: &'static DevfsData,
}

impl SafeDevFs {
    /// 创建全局 `DevFS` 代理
    #[must_use]
    pub fn new() -> Self {
        Self { inner: &DEVFS_DATA }
    }

    /// 注册设备
    ///
    /// # Errors
    /// 当同名设备已存在时返回 `AlreadyExists`; 当设备表已满时返回 `NoSpace`.
    pub fn register(&self, name: &str, kind: DevKind) -> Result<(), KernelError> {
        self.inner.register_device(name, kind as u8)
    }

    /// 注销设备
    ///
    /// # Errors
    /// 当设备未注册时返回 `FileNotFound`.
    pub fn unregister(&self, name: &str) -> Result<(), KernelError> {
        self.inner.unregister_device(name)
    }

    /// 打开设备
    ///
    /// # Errors
    /// 当设备不存在时返回 `FileNotFound`; 当设备类型无效时返回 `InvalidArgument`.
    pub fn open(&self, path: &str) -> Result<DevFile, KernelError> {
        match self.inner.open(path) {
            Some((index, dev_type)) => {
                let kind = DevKind::from_u8(dev_type).ok_or(KernelError::InvalidArgument)?;
                Ok(DevFile { index, kind })
            }
            None => Err(KernelError::FileNotFound),
        }
    }

    /// 从设备读
    ///
    /// # Errors
    /// 当底层设备读操作失败时返回 `Io`.
    pub fn read(dev: DevFile, buf: &mut [u8]) -> Result<usize, KernelError> {
        // legacy 路径没有 tty 绑定信息: `Tty` 读在此 fail-closed (`InvalidArgument`).
        DevfsData::read(dev.kind as u8, None, buf)
    }

    /// 向设备写
    ///
    /// # Errors
    /// 当底层设备写操作失败时返回 `Io`.
    pub fn write(dev: DevFile, buf: &[u8]) -> Result<usize, KernelError> {
        // legacy `DevFile` 路径没有 tty 绑定信息: `Tty` 写在此 fail-closed.
        let rc = DevfsData::write(dev.kind as u8, None, buf);
        if rc < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(rc))
        }
    }

    /// 读目录项
    #[must_use]
    pub fn readdir(&self, index: usize) -> Option<(alloc::string::String, DevKind)> {
        let (raw_name, dev_type) = self.inner.readdir(index)?;
        let kind = DevKind::from_u8(dev_type)?;
        let end = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name = alloc::string::String::from_utf8_lossy(&raw_name[..end]).into_owned();
        Some((name, kind))
    }

    /// 设备总数
    #[must_use]
    pub fn device_count(&self) -> u32 {
        self.inner.device_count()
    }
}

impl Default for SafeDevFs {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// 全局实例 (Once)
// ============================================================================

// I-16: 替换 spin::Once → 项目自研 OnceCell (privileged::sync::OnceLock 别名)
use crate::privileged::sync::OnceLock as OnceCell;
static GLOBAL_DEVFS: OnceCell<SafeDevFs> = OnceCell::new();

/// 初始化全局 `DevFS`
pub fn init_global() {
    let _ = GLOBAL_DEVFS.get_or_init(|slot| {
        slot.write(SafeDevFs::new());
    });
}

/// 获取全局 `DevFS` 引用
///
/// # Panics
/// 当 `init_global()` 尚未被调用、全局实例未初始化时发生 panic (内部使用 `expect`).
pub fn global() -> &'static SafeDevFs {
    GLOBAL_DEVFS
        .get()
        .expect("devfs::global() called before init_global()")
}

// ============================================================================
// 便利函数
// ============================================================================

/// 注册设备到全局 `DevFS`
///
/// # Errors
/// 错误条件与 [`SafeDevFs::register`] 相同.
pub fn register(name: &str, kind: DevKind) -> Result<(), KernelError> {
    global().register(name, kind)
}

/// 打开全局 `DevFS` 设备
///
/// # Errors
/// 错误条件与 [`SafeDevFs::open`] 相同.
pub fn open(path: &str) -> Result<DevFile, KernelError> {
    global().open(path)
}

/// 设备名最大长度
#[must_use]
pub const fn max_name_len() -> usize {
    DEVFS_MAX_NAME
}

// ============================================================================
// 标准设备预注册
// ============================================================================

/// 注册所有标准设备 (null/zero/console/tty/sgeg)
pub fn register_standard() {
    for (name, kind) in [
        ("null", DevKind::Null),
        ("zero", DevKind::Zero),
        ("console", DevKind::Console),
        ("tty", DevKind::Tty),
        ("sgeg", DevKind::Sgeg),
    ] {
        if let Err(e) = register(name, kind) {
            crate::privileged::klog_warn!(
                FS,
                "devfs: standard device '{}' registration failed: {}",
                name,
                e
            );
        }
    }
}

// ============================================================================
// DevFs Inode — 设备文件 Inode 实现
// ============================================================================

use crate::functions::fs::inode::Inode;
use alloc::sync::Arc;

/// devfs 目录种类.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DevFsDir {
    /// 设备文件 (非目录).
    None,
    /// 挂载根 `/dev`.
    Root,
    /// 输入设备子目录 `/dev/input`.
    Input,
    /// DRM 子目录 `/dev/dri`.
    Dri,
}

/// 设备文件 Inode — `DevFS` 的 Inode 实现
pub struct DevFsInode {
    dev_type: u8,
    mount_idx: u32,
    /// 打开 `/dev/tty`/`/dev/console` 时锁定的 VT; 最后 close/drop 归还.
    vt_ref: Option<u8>,
    /// 目录种类: `/dev` 根、`/dev/input` 子目录或普通设备节点.
    dir: DevFsDir,
}

impl DevFsInode {
    /// 构造设备文件 Inode (路径解析/元数据查询, 不持有 tty 引用).
    #[must_use]
    pub fn new(dev_type: u8, mount_idx: u32) -> Self {
        Self {
            dev_type,
            mount_idx,
            vt_ref: None,
            dir: DevFsDir::None,
        }
    }

    /// 构造 devfs 目录 Inode — 只用于挂载根 `/dev`。
    #[must_use]
    pub fn new_dir(mount_idx: u32) -> Self {
        Self {
            dev_type: 0,
            mount_idx,
            vt_ref: None,
            dir: DevFsDir::Root,
        }
    }

    /// 构造 `/dev/input` 子目录 Inode.
    #[must_use]
    pub fn new_input_dir(mount_idx: u32) -> Self {
        Self {
            dev_type: DevKind::InputDir as u8,
            mount_idx,
            vt_ref: None,
            dir: DevFsDir::Input,
        }
    }

    /// 构造 `/dev/dri` 子目录 Inode.
    #[must_use]
    pub fn new_dri_dir(mount_idx: u32) -> Self {
        Self {
            dev_type: DevKind::DrmDir as u8,
            mount_idx,
            vt_ref: None,
            dir: DevFsDir::Dri,
        }
    }

    /// 构造已打开的 tty 设备 Inode: 锁定要绑定的 VT 并持有一次引用.
    ///
    /// - `/dev/console`: 绑 active (系统控制台就是当前那块屏), 控制台未安装时
    ///   仍允许打开 (Linux 的 console 在引导期同样不因"没有屏"拒绝);
    /// - `/dev/tty`: 只绑**本会话的控制终端** — 有控制终端时它是一块具体的屏,
    ///   不随 active 切换而改变; 没有控制终端 (或所在 VT 已回收) 返回 `None`,
    ///   调用方按 Linux `tty_open` 报 `ENXIO`.
    ///   C2b2 曾对无控制终端回退 active (为了 init 的引导期探针), C4 起撤销 ——
    ///   `/dev/tty` 在没有控制终端时返回一块"随便哪块屏"是语义撒谎: 读会抢
    ///   走 active 的输入环, 写会落到别人的屏上.
    ///
    /// 只有 `fs_open` 调用本构造; `fs_resolve_inode` 等短生命周期查询走
    /// [`DevFsInode::new`], 否则会把元数据查询误记成 tty 打开.
    fn new_opened(dev_type: u8, mount_idx: u32) -> Option<Self> {
        let vt_ref = match DevKind::from_u8(dev_type) {
            Some(DevKind::Tty) => {
                let vt = crate::privileged::proc::current_controlling_vt()?;
                Some(crate::privileged::console::vt_open_at(vt)?)
            }
            Some(DevKind::Console) => crate::privileged::console::vt_open(),
            _ => None,
        };
        // 作业控制: 终端无主时由打开者认领前台组 (Linux `tty_open` 同款).
        // 已有主不改 —— 后开的进程不能靠 open 抢走前台.
        if let Some(vt) = vt_ref {
            // 返回值只表示"本次是否认领成功"; 已有主时无需动作, 故显式丢弃.
            let _ = crate::privileged::console::vt_claim_fg_pgrp(
                vt,
                crate::privileged::proc::current_pgid(),
            );
        }
        Some(Self {
            dev_type,
            mount_idx,
            vt_ref,
            dir: DevFsDir::None,
        })
    }
}

impl Drop for DevFsInode {
    fn drop(&mut self) {
        if let Some(vt) = self.vt_ref {
            crate::privileged::console::vt_close(vt);
        }
    }
}

impl Inode for DevFsInode {
    fn read(&self, _offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        DevfsData::read(self.dev_type, self.vt_ref, buf)
    }

    fn write(&self, _offset: u64, buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        let result = DevfsData::write(self.dev_type, self.vt_ref, buf);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        if let Some((node_id, mode)) = match self.dir {
            DevFsDir::Root => Some((1, 0o040_755)),
            DevFsDir::Input => Some((2, 0o040_755)),
            DevFsDir::Dri => Some((3, 0o040_755)),
            DevFsDir::None => None,
        } {
            return Ok(VfsStat {
                node_id,
                mode,
                file_type: VfsFileType::Dir.as_u8(),
                perm: 0o755,
                ..VfsStat::default()
            });
        }
        Ok(VfsStat {
            node_id: u32::from(self.dev_type),
            mode: 0o20666,
            file_type: VfsFileType::Dev.as_u8(),
            perm: 0o666,
            ..VfsStat::default()
        })
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn seek(
        &self,
        _offset: i64,
        _whence: crate::functions::fs::VfsSeekWhence,
        _current_offset: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::InvalidArgument)
    }

    fn is_dir(&self) -> bool {
        self.dir != DevFsDir::None
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        let idx = crate::functions::intcast::usize_from_u64(offset);
        let entry = match self.dir {
            DevFsDir::None => return Err(KernelError::NotADirectory),
            DevFsDir::Root => DEVFS_DATA.readdir_top_level(idx),
            DevFsDir::Input => DEVFS_DATA.readdir_under("input/", idx),
            DevFsDir::Dri => DEVFS_DATA.readdir_under("dri/", idx),
        };
        let Some((raw_name, dev_type)) = entry else {
            return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
        };
        let end = raw_name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_name.len());
        let name = alloc::string::String::from_utf8_lossy(&raw_name[..end]).into_owned();
        let file_type = match DevKind::from_u8(dev_type) {
            Some(DevKind::InputDir | DevKind::DrmDir) => VfsFileType::Dir,
            _ => VfsFileType::Dev,
        };
        Ok((
            name,
            file_type,
            u32::from(dev_type),
            offset.saturating_add(1),
        ))
    }

    fn is_terminal(&self) -> bool {
        matches!(
            DevKind::from_u8(self.dev_type),
            Some(DevKind::Tty | DevKind::Console)
        )
    }

    fn tty_vt(&self) -> Option<u8> {
        self.vt_ref
    }

    fn tty_current_vt(&self) -> Option<u8> {
        match DevKind::from_u8(self.dev_type) {
            // 系统控制台跟随 active: 它的读路径 (`DevfsData::read`) 就是这么取的,
            // 作业控制必须与它同源, 否则闸门会拦错屏.
            Some(DevKind::Console) => crate::privileged::console::active_vt(),
            _ => self.vt_ref,
        }
    }

    fn set_times(&self, _atime: u64, _mtime: u64, _pwm: u64) -> KernelResult<()> {
        // DevFS: 设备文件, 无时间戳
        Ok(())
    }

    fn node_id(&self) -> u32 {
        match self.dir {
            DevFsDir::Root => 1,
            DevFsDir::Input => 2,
            DevFsDir::Dri => 3,
            DevFsDir::None => u32::from(self.dev_type),
        }
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }
}

/// 解析 `eventN` 设备短名 (仅十进制数字, 至多 3 位).
fn parse_event_device(short: &str) -> Option<u8> {
    let digits = short.strip_prefix("event")?;
    if digits.is_empty() || digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u8>().ok()
}

// ============================================================================
// FileSystem trait 实现 (E6-9c: VFS 分发接入)
// ============================================================================

use crate::functions::fs::{
    FileSystem, KernelError, KernelResult, SubjectId, VfsDirEntry, VfsFileType, VfsStat,
};

impl FileSystem for DevfsData {
    fn name(&self) -> &'static str {
        "devfs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        Ok(())
    }

    fn fs_mount(&self, path: &str) -> KernelResult<()> {
        if self.mount(path) != 0 {
            return Err(KernelError::Io);
        }
        // E6-9a: mount 不再硬编码设备, 由 init() 或 init_with_egdf_bridge() 注册
        Ok(())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        _flags: u32,
        _subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        let rel = rel_path.trim_start_matches('/');
        if rel == "/" || rel.is_empty() {
            return Ok(Arc::new(DevFsInode::new_dir(0)));
        }
        if rel == "input" {
            return Ok(Arc::new(DevFsInode::new_input_dir(0)));
        }
        if rel == "dri" {
            if crate::functions::driver::drm::card_stat(0).is_none() {
                return Err(KernelError::FileNotFound);
            }
            return Ok(Arc::new(DevFsInode::new_dri_dir(0)));
        }
        if rel == "dri/card0" {
            return crate::functions::driver::drm::open_card_inode(0)
                .ok_or(KernelError::FileNotFound);
        }
        if rel == "dri/" {
            return Err(KernelError::FileNotFound);
        }
        if let Some(dev_path) = rel.strip_prefix("input/") {
            let Some(dev_id) = parse_event_device(dev_path) else {
                return Err(KernelError::FileNotFound);
            };
            return crate::functions::driver::input::open_event_inode(dev_id, 0)
                .ok_or(KernelError::FileNotFound);
        }
        match self.open(rel) {
            // Linux `tty_open`: 没有控制终端 (或控制终端那块屏已被回收) 时,
            // `/dev/tty` 一律 `ENXIO` —— 不换成"当前 active"这块屏.
            Some((_index, dev_type)) => DevFsInode::new_opened(dev_type, 0)
                .map(|inode| Arc::new(inode) as Arc<dyn Inode>)
                .ok_or(KernelError::NoSuchDeviceOrAddress),
            None => Err(KernelError::FileNotFound),
        }
    }

    fn fs_close(&self, _handle: u32) -> KernelResult<()> {
        Ok(())
    }

    fn fs_read(
        &self,
        handle: u32,
        _offset: u64,
        buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        // DevFS read 需要 dev_type, handle 即为 dev_type; 该路径无 tty 绑定信息.
        DevfsData::read(
            crate::functions::intcast::low_u8_from_u32(handle),
            None,
            buf,
        )
    }

    fn fs_write(
        &self,
        handle: u32,
        _offset: u64,
        buf: &[u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        // handle 只编码 dev_type, 不带 open 时的 VT 绑定; `Tty` 在此 fail-closed.
        let result = DevfsData::write(
            crate::functions::intcast::low_u8_from_u32(handle),
            None,
            buf,
        );
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        let rel = rel_path.trim_start_matches('/');
        if rel == "/" || rel.is_empty() {
            return Ok(VfsStat {
                node_id: 1,
                mode: 0o040_755,
                file_type: VfsFileType::Dir.as_u8(),
                perm: 0o755,
                ..VfsStat::default()
            });
        }
        if rel == "input" {
            return Ok(VfsStat {
                node_id: 2,
                mode: 0o040_755,
                file_type: VfsFileType::Dir.as_u8(),
                perm: 0o755,
                ..VfsStat::default()
            });
        }
        if rel == "dri" {
            if crate::functions::driver::drm::card_stat(0).is_none() {
                return Err(KernelError::FileNotFound);
            }
            return Ok(VfsStat {
                node_id: 3,
                mode: 0o040_755,
                file_type: VfsFileType::Dir.as_u8(),
                perm: 0o755,
                ..VfsStat::default()
            });
        }
        if rel == "dri/card0" {
            return crate::functions::driver::drm::card_stat(0).ok_or(KernelError::FileNotFound);
        }
        if let Some(dev_path) = rel.strip_prefix("input/") {
            let dev_id = parse_event_device(dev_path).ok_or(KernelError::FileNotFound)?;
            return crate::functions::driver::input::event_stat(dev_id, 0)
                .ok_or(KernelError::FileNotFound);
        }
        match self.open(rel_path) {
            Some((_index, dev_type)) => Ok(VfsStat {
                node_id: u32::from(dev_type),
                mode: 0o20666, // 字符设备, rw-rw-rw-
                size: 0,
                uid: 0,
                gid: 0,
                atime: 0,
                mtime: 0,
                ctime: 0,
                owner_pwm: 0,
                group_pwm: 0,
                perm: 0o666,
                file_type: VfsFileType::Dev.as_u8(),
                sensitivity: 0,
                rdev: 0,
            }),
            None => Err(KernelError::FileNotFound),
        }
    }

    fn fs_chmod(&self, _rel_path: &str, _mode: u16, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_chown(
        &self,
        _rel_path: &str,
        _owner_subject: SubjectId,
        _group_subject: SubjectId,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_mkdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_unlink(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_rmdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_rename(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_readdir(&self, _handle: u32, offset: u64, entry: &mut VfsDirEntry) -> KernelResult<bool> {
        match self.readdir(crate::functions::intcast::usize_from_u64(offset)) {
            Some((raw_name, dev_type)) => {
                let end = raw_name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(raw_name.len());
                let len = end.min(entry.name.len());
                entry.name[..len].copy_from_slice(&raw_name[..len]);
                // 剩余部分填零
                entry.name[len..].fill(0);
                entry.file_type = VfsFileType::Dev.as_u8();
                entry.node = u32::from(dev_type);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    // L4 重构: 扩展方法实现 (override trait 默认实现)
    fn fs_resolve_inode(
        &self,
        inode_id: u32,
        mount_idx: u32,
    ) -> Option<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>> {
        Some(alloc::sync::Arc::new(DevFsInode::new(
            crate::functions::intcast::low_u8_from_u32(inode_id),
            mount_idx,
        )))
    }
}

// ============================================================================
// 单元测试 (仅纯逻辑, `cargo test --features host-test --lib` 唯一一份)
// ============================================================================

// 4c-B2: 由 privileged/tests/test_devfs.rs 迁入。用例一律使用局部 `DevfsData::new()`
// 实例, 不触碰全局 `DEVFS_DATA`, 故天然并行安全、顺序无关; 仅
// `test_devfs_register_standard` 覆盖全局入口, 采用幂等注册 + 只读 open 断言。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_devfs_mount() {
        let devfs = DevfsData::new();
        assert_eq!(devfs.mount("/dev"), 0, "devfs mount failed");
        // E6-9a: mount 不再硬编码设备, 需显式注册标准设备
        assert!(
            devfs.register_device("null", DevKind::Null as u8).is_ok(),
            "register null"
        );
        assert!(
            devfs.register_device("zero", DevKind::Zero as u8).is_ok(),
            "register zero"
        );
        assert!(
            devfs
                .register_device("console", DevKind::Console as u8)
                .is_ok(),
            "register console"
        );
        assert!(
            devfs.register_device("tty", DevKind::Tty as u8).is_ok(),
            "register tty"
        );
        assert!(
            devfs.register_device("sgeg", DevKind::Sgeg as u8).is_ok(),
            "register sgeg"
        );
        assert_eq!(devfs.device_count(), 5, "expected 5 standard devices");
    }

    #[test]
    fn test_devfs_open_default_devices() {
        let devfs = DevfsData::new();
        assert!(devfs.register_device("null", DevKind::Null as u8).is_ok());
        assert!(devfs.register_device("zero", DevKind::Zero as u8).is_ok());
        assert!(
            devfs
                .register_device("console", DevKind::Console as u8)
                .is_ok()
        );
        assert!(devfs.register_device("tty", DevKind::Tty as u8).is_ok());
        assert!(devfs.open("null").is_some(), "should open null");
        assert!(devfs.open("zero").is_some(), "should open zero");
        assert!(devfs.open("console").is_some(), "should open console");
        assert!(devfs.open("tty").is_some(), "should open tty");
        assert!(
            devfs.open("nonexistent").is_none(),
            "should not open nonexistent device"
        );
    }

    #[test]
    fn test_devfs_read_null() {
        let mut buf = [0xAAu8; 16];
        let n = DevfsData::read(0, None, &mut buf);
        assert_eq!(n.ok(), Some(0), "null device should return 0 bytes");
    }

    #[test]
    fn test_devfs_read_zero() {
        let mut buf = [0xFFu8; 16];
        let n = DevfsData::read(1, None, &mut buf);
        assert_eq!(n.ok(), Some(16), "zero device should fill buffer");
        assert_eq!(buf, [0u8; 16], "zero device should fill with zeros");
    }

    #[test]
    fn test_devfs_register_device() {
        let devfs = DevfsData::new();
        let count_before = devfs.device_count();
        let result = devfs.register_device("testdev", 10);
        // I-20: register_device 改 KernelResult, 0 → Ok(()), -1 → Err(_)
        assert!(result.is_ok(), "register_device should succeed");
        assert_eq!(
            devfs.device_count(),
            count_before + 1,
            "device count should increase"
        );
        assert!(
            devfs.open("testdev").is_some(),
            "should open newly registered device"
        );
    }

    #[test]
    fn test_devfs_unregister_device() {
        let devfs = DevfsData::new();
        // 忽略理由：测试直接驱动注册路径，断言行随后覆盖注册结果。
        let _ = devfs.register_device("tempdev", 20);
        let count_before = devfs.device_count();
        let result = devfs.unregister_device("tempdev");
        // I-20: unregister_device 改 KernelResult
        assert!(result.is_ok(), "unregister_device should succeed");
        assert_eq!(
            devfs.device_count(),
            count_before - 1,
            "device count should decrease"
        );
        assert!(
            devfs.open("tempdev").is_none(),
            "should not open unregistered device"
        );
    }

    #[test]
    fn test_devfs_register_duplicate() {
        let devfs = DevfsData::new();
        assert!(devfs.register_device("null", 0).is_ok());
        // I-20: 重复注册从 `== -1` 改为 AlreadyExists (KernelError 变体)
        let result = devfs.register_device("null", 0);
        assert!(
            matches!(result, Err(KernelError::AlreadyExists)),
            "registering duplicate should return AlreadyExists"
        );
    }

    #[test]
    fn test_devfs_unregister_nonexistent() {
        let devfs = DevfsData::new();
        // I-20: 注销不存在从 `== -1` 改为 NotFound
        let result = devfs.unregister_device("nonexistent_dev");
        assert!(
            matches!(result, Err(KernelError::FileNotFound)),
            "unregistering nonexistent should return NotFound"
        );
    }

    #[test]
    fn test_devfs_readdir() {
        let devfs = DevfsData::new();
        assert!(devfs.register_device("null", 0).is_ok());
        let first = devfs.readdir(0);
        assert!(first.is_some(), "readdir(0) should return a device");
        let beyond = devfs.readdir(DEVFS_MAX_DEVICES + 10);
        assert!(beyond.is_none(), "readdir beyond count should return None");
    }

    /// 全局 `register_standard()` 入口 — 幂等注册 + 只读 open 顺序无关断言。
    #[test]
    fn test_devfs_register_standard() {
        init_global();
        // 幂等: 重复注册返回 AlreadyExists, 由 register_standard 内部忽略
        register_standard();
        let g = global();
        for name in ["null", "zero", "console", "tty", "sgeg"] {
            assert!(g.open(name).is_ok(), "global devfs should open {name}");
        }
    }

    #[test]
    fn test_devfs_dir_inode_shape() {
        let inode = DevFsInode::new_dir(0);
        assert!(inode.is_dir());
        let stat = inode.stat(0).expect("dir stat");
        assert_eq!(stat.node_id, 1);
        assert_eq!(stat.file_type, VfsFileType::Dir.as_u8());
        assert_eq!(stat.mode, 0o040_755);
        assert_eq!(stat.perm, 0o755);
    }

    #[test]
    fn test_devfs_device_inode_is_not_dir() {
        let inode = DevFsInode::new(DevKind::Null as u8, 0);
        assert!(!inode.is_dir());
        let stat = inode.stat(0).expect("device stat");
        assert_eq!(stat.file_type, VfsFileType::Dev.as_u8());
        assert_eq!(stat.node_id, u32::from(DevKind::Null as u8));
    }
}

/// 从指定 VT 的输入环取字节, 空环返回 `EAGAIN`.
///
/// 字节流语义 (非行规程): 有 1 字节就返回 1 字节, 不多等换行 —— termios /
/// 行规程属档 C3, 明确不做.
fn read_vt_input(vt: u8, buf: &mut [u8]) -> KernelResult<usize> {
    if buf.is_empty() {
        return Ok(0);
    }
    let n = crate::privileged::console::vt::read_input(vt, buf);
    if n == 0 {
        Err(KernelError::WouldBlock)
    } else {
        Ok(n)
    }
}
