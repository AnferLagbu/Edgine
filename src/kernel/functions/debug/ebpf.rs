#![deny(unsafe_code)]
//! eBPF 系统调用与 fd 对象模型 — functions 层 (0 unsafe)
//!
//! 封装 `privileged::debug::ebpf` 的对象机制，并在本层完成 Linux `bpf(2)`
//! UAPI 解析与进程 fd 生命周期：
//!
//! - `BPF_MAP_CREATE` / `BPF_PROG_LOAD` 返回当前进程 fd 表中的真实 fd；
//! - `close(2)` 经 `OpenFileTable` 归零引用并回收对象（`Arc<BpfMap>` /
//!   `Arc<BpfProg>`）；
//! - map 元素操作与 `BPF_OBJ_GET_INFO_BY_FD` 只从当前进程 fd 表按 fd 解析
//!   对象并 downcast，天然隔离跨进程句柄；
//! - 未实现的命令/类型/属性字段一律 fail-closed，禁止静默退化.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use edgine_abi::bpf as abi;

use crate::functions::fs::api::copy_user_cstr;
use crate::functions::fs::file::{File, PollEvents};
use crate::functions::fs::open_file_table::OPEN_FILE_TABLE;
use crate::functions::fs::subject;
use crate::functions::fs::vfs_manager::VFS_MANAGER;
use crate::functions::fs::vfs_types::{
    BpfAccessMode, BpfPinObject, FsType, KernelError, KernelResult, MountFsRef, OpenFile,
    VFS_MAX_PATH, VfsFileType,
};
use crate::privileged::syscall::Errno;

// 重导出强类型
pub use crate::privileged::debug::{
    BPF_MAX_ENTRIES, BPF_MAX_INSNS, BPF_MAX_KEY_SIZE, BPF_MAX_MAP_BYTES, BPF_MAX_MAPS,
    BPF_MAX_PROGS, BPF_MAX_VALUE_SIZE, BPF_REG_NUM, BPF_STACK_SIZE, BpfCtx, BpfHelper, BpfInsn,
    BpfInterpreter, BpfMap, BpfMapDef, BpfMapMeta, BpfMapType, BpfProg, BpfProgType, BpfSubsystem,
    BpfVerifier, percpu_user_buffer_size,
};

use crate::privileged::debug::{bpf_init, bpf_is_initialized, bpf_subsystem};

/// 初始化 eBPF 子系统 + 注册标准验证器 (Safe Policy Injection, T4-3)
///
/// ## 注册契约 (DECISION-K 统一模式: 机制 init 后立即注册策略)
///
/// 本函数是 functions 侧 eBPF 注册契约点: `bpf_init()` (幂等) + `set_verifier`
/// (重复注册覆盖 + 警告日志). 由 lib.rs `kernel_init` 在 scheduler init 之后
/// 调用. 此前生产路径中 `scheduler_init` FFI (含 verifier 注册) 无调用者,
/// verifier 从未注册 — 本契约同时修复该预存欠账. 未注册窗口内 `prog_load`
/// 走 fail-closed (`verifier()` 返回 None 拒绝加载), 启动早期无用户态进程,
/// 窗口安全.
pub fn init() {
    bpf_init();
    bpf_subsystem().set_verifier(&super::ebpf_verifier::STANDARD_VERIFIER);
}

/// eBPF 是否已初始化
#[must_use]
pub fn is_initialized() -> bool {
    bpf_is_initialized()
}

/// 获取全局 BPF 子系统
#[must_use]
pub fn subsystem() -> &'static BpfSubsystem {
    bpf_subsystem()
}

/// BPF map 的 fd 对象 — 持有 `Arc<BpfMap>`, fd 关闭即释放引用.
pub struct BpfMapFile {
    /// 底层 map 对象.
    map: Arc<BpfMap>,
    /// fd 访问模式 (`BPF_OBJ_GET` 的 `BPF_F_RDONLY`/`BPF_F_WRONLY`).
    access: BpfAccessMode,
}

impl BpfMapFile {
    /// 包装 map 对象为默认读写 fd 对象.
    #[must_use]
    pub fn new(map: Arc<BpfMap>) -> Self {
        Self::new_with_access(map, BpfAccessMode::ReadWrite)
    }

    /// 按指定访问模式包装 map 对象.
    #[must_use]
    pub fn new_with_access(map: Arc<BpfMap>, access: BpfAccessMode) -> Self {
        Self { map, access }
    }
}

impl File for BpfMapFile {
    fn read_at(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn poll(&self, _events: PollEvents) -> PollEvents {
        PollEvents::empty()
    }

    fn io_control(&self, _cmd: u32, _arg: usize) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn file_type(&self) -> VfsFileType {
        VfsFileType::File
    }

    fn stream(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// BPF 程序的 fd 对象 — 持有 `Arc<BpfProg>`, fd 关闭即释放引用.
pub struct BpfProgFile {
    /// 底层程序对象.
    prog: Arc<BpfProg>,
}

impl BpfProgFile {
    /// 包装程序对象为 fd 对象.
    #[must_use]
    pub fn new(prog: Arc<BpfProg>) -> Self {
        Self { prog }
    }
}

impl File for BpfProgFile {
    fn read_at(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn poll(&self, _events: PollEvents) -> PollEvents {
        PollEvents::empty()
    }

    fn io_control(&self, _cmd: u32, _arg: usize) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn file_type(&self) -> VfsFileType {
        VfsFileType::File
    }

    fn stream(&self) -> bool {
        true
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

// ============================================================================
// 用户内存拷贝与 attr 解析
// ============================================================================

/// 用户态指针不可读/不可写时的 BPF 返回值 (`EFAULT`).
fn efault() -> i64 {
    Errno::Efault.as_ret()
}

/// 参数错误 (`EINVAL`).
fn einval() -> i64 {
    Errno::Einval.as_ret()
}

/// 调用者缺少 BPF 能力 (`EPERM`).
fn eperm() -> i64 {
    Errno::Eperm.as_ret()
}

/// 内存配额超限或分配失败 (`ENOMEM`).
fn enomem() -> i64 {
    Errno::Enomem.as_ret()
}

/// 首期未实现的合法 Linux 命令/类型 (`EOPNOTSUPP`).
fn enotsup() -> i64 {
    Errno::Enotsup.as_ret()
}

/// 可失败分配 `len` 字节并清零；分配失败返回 `None`（由调用方转 `ENOMEM`）.
fn alloc_zeroed_bytes(len: usize) -> Option<Vec<u8>> {
    if len == 0 {
        return Some(Vec::new());
    }
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).ok()?;
    buf.resize(len, 0);
    Some(buf)
}

/// 从用户态拷入 `len` 字节 (判据与逐页翻译由 `copy_from_user` 承担).
///
/// 分配失败返回 `Err(ENOMEM)`，用户指针非法返回 `Err(EFAULT)`.
fn bpf_copy_in(ptr: u64, len: usize) -> Result<Vec<u8>, i64> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let Some(mut buf) = alloc_zeroed_bytes(len) else {
        return Err(enomem());
    };
    crate::privileged::mm::copy_user::copy_from_user(&mut buf, ptr, len)
        .map(|_| buf)
        .map_err(|_| efault())
}

/// 把内核缓冲回写用户态; 空缓冲视为成功.
fn bpf_copy_out(ptr: u64, bytes: &[u8]) -> bool {
    bytes.is_empty()
        || crate::privileged::mm::copy_user::copy_to_user(ptr, bytes, bytes.len()).is_ok()
}

/// 读取并校验一个 Linux `union bpf_attr`：
/// - `size` 必须 8 字节对齐且位于 `[min_size, BPF_ATTR_SIZE]`；
/// - attr 经 `copy_from_user` 整体拷入零填充的 168 字节缓冲，尾部未覆盖字节恒为 0.
fn bpf_read_attr(attr: u64, size: u64, min_size: usize) -> Result<[u8; abi::BPF_ATTR_SIZE], i64> {
    if size == 0 || !size.is_multiple_of(8) {
        return Err(einval());
    }
    let Ok(size_usize) = usize::try_from(size) else {
        return Err(Errno::E2BIG.as_ret());
    };
    if size_usize > abi::BPF_ATTR_SIZE {
        return Err(Errno::E2BIG.as_ret());
    }
    if size_usize < min_size {
        return Err(einval());
    }
    let raw = bpf_copy_in(attr, size_usize)?;
    let mut buf = [0u8; abi::BPF_ATTR_SIZE];
    buf[..size_usize].copy_from_slice(&raw);
    Ok(buf)
}

/// `attr` 缓冲内的原生序 `u32`.
fn attr_u32(buf: &[u8; abi::BPF_ATTR_SIZE], off: usize) -> u32 {
    u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// `attr` 缓冲内的原生序 `u64`.
fn attr_u64(buf: &[u8; abi::BPF_ATTR_SIZE], off: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&buf[off..off + 8]);
    u64::from_ne_bytes(bytes)
}

/// 若 `size` 完整覆盖偏移 `off` 处的 u32，则要求它为 0；用于拒绝未支持字段.
fn require_zero_u32(buf: &[u8; abi::BPF_ATTR_SIZE], size: usize, off: usize) -> Result<(), i64> {
    if size >= off + 4 && attr_u32(buf, off) != 0 {
        return Err(einval());
    }
    Ok(())
}

/// 若 `size` 完整覆盖偏移 `off` 处的 u64，则要求它为 0；用于拒绝未支持字段.
fn require_zero_u64(buf: &[u8; abi::BPF_ATTR_SIZE], size: usize, off: usize) -> Result<(), i64> {
    if size >= off + 8 && attr_u64(buf, off) != 0 {
        return Err(einval());
    }
    Ok(())
}

/// 校验 `[start, end)` 全 0（尾部未支持字段 fail-closed）.
fn require_zero_range(
    buf: &[u8; abi::BPF_ATTR_SIZE],
    size: usize,
    start: usize,
    end: usize,
) -> Result<(), i64> {
    if size > start && buf[start..end.min(size)].iter().any(|&b| b != 0) {
        return Err(einval());
    }
    Ok(())
}

/// 从 attr 中解析 16 字节对象名（不足部分补 0）.
fn parse_obj_name(buf: &[u8; abi::BPF_ATTR_SIZE], off: usize, size: usize) -> [u8; 16] {
    let mut name = [0u8; 16];
    if size > off {
        let n = (size - off).min(16);
        name[..n].copy_from_slice(&buf[off..off + n]);
    }
    name
}

/// 将新 BPF fd 对象安装到当前进程 fd 表，返回 fd 编号.
fn install_bpf_file(file: Arc<dyn File>) -> Result<usize, Errno> {
    let pwm = subject::current_raw();
    let open_file = OpenFile::from_file(file, 0, pwm);
    let Some(handle_id) = OPEN_FILE_TABLE.alloc(open_file) else {
        return Err(Errno::Enfile);
    };
    let Some(fd_idx) =
        crate::privileged::proc::with_current_fd_table(|t| t.alloc_fd(handle_id, false)).flatten()
    else {
        OPEN_FILE_TABLE.close(handle_id);
        return Err(Errno::Emfile);
    };
    Ok(fd_idx)
}

/// `SocketFilter` 最小 `struct __sk_buff` 上下文字节（`len` 字段写入报文长度）.
pub(crate) fn socket_filter_ctx(packet_len: u32) -> [u8; abi::BPF_SKB_CTX_MIN_SIZE] {
    let mut ctx = [0u8; abi::BPF_SKB_CTX_MIN_SIZE];
    let off = abi::BPF_SKB_CTX_LEN_OFFSET;
    if let Some(slot) = ctx.get_mut(off..off + abi::BPF_SKB_CTX_LEN_SIZE) {
        slot.copy_from_slice(&packet_len.to_ne_bytes());
    }
    ctx
}

/// 以 `SocketFilter` 程序过滤一段报文；`None` 表示丢弃.
///
/// 返回的 `Some(len)` 已按原报文长度截断（Linux socket filter 返回值语义）.
/// 程序运行失败或报文长度超 u32 时 fail-closed 返回 `Err(Errno::Einval)`.
pub(crate) fn apply_socket_filter(prog: &BpfProg, packet: &[u8]) -> Result<Option<usize>, Errno> {
    let Ok(packet_len) = u32::try_from(packet.len()) else {
        return Err(Errno::Einval);
    };
    let ctx = socket_filter_ctx(packet_len);
    let verdict = BpfSubsystem::prog_run(prog, packet, &ctx).map_err(|_| Errno::Einval)?;
    let verdict_u32 = u32::try_from(verdict & 0xffff_ffffu64).unwrap_or(0);
    if verdict_u32 == 0 {
        return Ok(None);
    }
    Ok(Some(
        usize::try_from(verdict_u32)
            .unwrap_or(usize::MAX)
            .min(packet.len()),
    ))
}

/// 从当前进程 fd 表解析 BPF map 对象及其访问模式；fd 非 map 或不存在返回 `None`.
fn lookup_bpf_map_with_access(fd: u32) -> Option<(Arc<BpfMap>, BpfAccessMode)> {
    let fd_idx = usize::try_from(fd).ok()?;
    let handle_id = crate::functions::fs::handle::vfs_get_fd_handle(fd_idx)?;
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            open_file
                .file()
                .as_any()
                .downcast_ref::<BpfMapFile>()
                .map(|file| (Arc::clone(&file.map), file.access))
        })
        .flatten()
}

/// 从当前进程 fd 表解析 BPF map 对象（忽略访问模式，供 info/pin/加载期绑定使用）.
fn lookup_bpf_map(fd: u32) -> Option<Arc<BpfMap>> {
    lookup_bpf_map_with_access(fd).map(|(map, _)| map)
}

/// 收集当前进程 fd 表内所有 BPF map 引用（加载期传给程序并永久钉住）.
fn current_bpf_map_table() -> Result<BTreeMap<u32, Arc<BpfMap>>, i64> {
    let Some(fds) = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::get_all_fds,
    ) else {
        return Err(-(1i64));
    };
    let mut table = BTreeMap::new();
    for (fd, handle_id) in fds {
        let Ok(fd_u32) = u32::try_from(fd) else {
            continue;
        };
        let map = OPEN_FILE_TABLE
            .with_file(handle_id, |open_file| {
                open_file
                    .file()
                    .as_any()
                    .downcast_ref::<BpfMapFile>()
                    .map(|file| Arc::clone(&file.map))
            })
            .flatten();
        if let Some(map) = map {
            if table.len() >= BPF_MAX_MAPS as usize {
                return Err(-(12i64));
            }
            table.insert(fd_u32, map);
        }
    }
    Ok(table)
}

/// 从当前进程 fd 表解析 BPF 程序对象；fd 非程序或不存在返回 `None`.
pub(crate) fn lookup_bpf_prog(fd: u32) -> Option<Arc<BpfProg>> {
    let fd_idx = usize::try_from(fd).ok()?;
    let handle_id = crate::functions::fs::handle::vfs_get_fd_handle(fd_idx)?;
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            open_file
                .file()
                .as_any()
                .downcast_ref::<BpfProgFile>()
                .map(|file| Arc::clone(&file.prog))
        })
        .flatten()
}

// ============================================================================
// 命令实现
// ============================================================================

/// 当前进程是否持有 SYSTEM 域 `SYSTEM_CAP_BPF` 能力（bootstrap PWM 0 恒有）.
pub(crate) fn current_has_bpf_capability() -> bool {
    crate::privileged::sgeg::pwm_has_capability(
        subject::current_raw(),
        crate::privileged::sgeg::CAP_DOMAIN_SYSTEM,
        crate::privileged::sgeg::SYSTEM_CAP_BPF,
    )
}

/// `bpf(2)` 系统调用入口（Linux 命令号与 `union bpf_attr` 偏移）.
///
/// 权限门先于命令解析：无 `SYSTEM_CAP_BPF` 的进程统一返回 `EPERM`；随后
/// 每个命令从当前进程 fd 表解析对象，跨进程 fd 天然不可解析.
///
/// `cmd`: Linux `bpf_cmd` 枚举；`attr`: 用户 attr 指针；`size`: attr 字节数.
#[must_use]
pub fn bpf_syscall(cmd: u64, attr: u64, size: u64) -> i64 {
    if !bpf_is_initialized() {
        return Errno::Eagain.as_ret();
    }
    if !current_has_bpf_capability() {
        return eperm();
    }
    let Ok(cmd_u32) = u32::try_from(cmd) else {
        return einval();
    };
    match cmd_u32 {
        abi::BPF_MAP_CREATE => bpf_cmd_map_create(attr, size),
        abi::BPF_MAP_LOOKUP_ELEM => bpf_cmd_map_lookup_elem(attr, size),
        abi::BPF_MAP_UPDATE_ELEM => bpf_cmd_map_update_elem(attr, size),
        abi::BPF_MAP_DELETE_ELEM => bpf_cmd_map_delete_elem(attr, size),
        abi::BPF_PROG_LOAD => bpf_cmd_prog_load(attr, size),
        abi::BPF_PROG_TEST_RUN => bpf_cmd_prog_test_run(attr, size),
        abi::BPF_OBJ_PIN => bpf_cmd_obj_pin(attr, size),
        abi::BPF_OBJ_GET => bpf_cmd_obj_get(attr, size),
        abi::BPF_OBJ_GET_INFO_BY_FD => bpf_cmd_obj_get_info_by_fd(attr, size),
        abi::BPF_MAP_GET_NEXT_KEY
        | abi::BPF_PROG_ATTACH
        | abi::BPF_PROG_DETACH
        | abi::BPF_PROG_GET_NEXT_ID
        | abi::BPF_MAP_GET_NEXT_ID
        | abi::BPF_PROG_GET_FD_BY_ID
        | abi::BPF_MAP_GET_FD_BY_ID => enotsup(),
        _ => einval(),
    }
}

/// `BPF_MAP_CREATE`: 解析 Linux `map_create` attr，创建 map 并安装进程 fd.
fn bpf_cmd_map_create(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_MAP_CREATE_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let Ok(size_usize) = usize::try_from(size) else {
        return Errno::E2BIG.as_ret();
    };
    let Some(map_type) = BpfMapType::from_u32(attr_u32(&buf, abi::BPF_MAP_CREATE_MAP_TYPE)) else {
        return einval();
    };
    if !map_type.is_supported() {
        return enotsup();
    }
    if let Err(e) = require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_MAP_FLAGS)
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_INNER_MAP_FD))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_NUMA_NODE))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_MAP_IFINDEX))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_BTF_FD))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_BTF_KEY_TYPE_ID))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_MAP_CREATE_BTF_VALUE_TYPE_ID))
        .and_then(|()| {
            require_zero_u32(
                &buf,
                size_usize,
                abi::BPF_MAP_CREATE_BTF_VMLINUX_VALUE_TYPE_ID,
            )
        })
        .and_then(|()| require_zero_u64(&buf, size_usize, abi::BPF_MAP_CREATE_MAP_EXTRA))
        .and_then(|()| {
            require_zero_range(
                &buf,
                size_usize,
                abi::BPF_MAP_CREATE_MAP_EXTRA + 8,
                abi::BPF_ATTR_SIZE,
            )
        })
    {
        return e;
    }
    let name = parse_obj_name(&buf, abi::BPF_MAP_CREATE_MAP_NAME, size_usize);
    let map = match bpf_subsystem().map_create(
        map_type,
        attr_u32(&buf, abi::BPF_MAP_CREATE_KEY_SIZE),
        attr_u32(&buf, abi::BPF_MAP_CREATE_VALUE_SIZE),
        attr_u32(&buf, abi::BPF_MAP_CREATE_MAX_ENTRIES),
        name,
    ) {
        Ok(map) => map,
        Err(e) => return e,
    };
    match install_bpf_file(Arc::new(BpfMapFile::new(map))) {
        Ok(fd) => i64::try_from(fd).unwrap_or(-1),
        Err(errno) => errno.as_ret(),
    }
}

/// `BPF_MAP_LOOKUP_ELEM`: 按 key 查值并回写用户 value 缓冲.
fn bpf_cmd_map_lookup_elem(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_MAP_LOOKUP_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let map_fd = attr_u32(&buf, abi::BPF_MAP_ELEM_MAP_FD);
    let key_ptr = attr_u64(&buf, abi::BPF_MAP_ELEM_KEY);
    let value_ptr = attr_u64(&buf, abi::BPF_MAP_ELEM_VALUE);
    let Some((map, access)) = lookup_bpf_map_with_access(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
    if !access.can_read() {
        return eperm();
    }
    let key_size = usize::try_from(map.def().key_size).unwrap_or(0);
    let value_size = if map.def().map_type.is_percpu() {
        percpu_user_buffer_size(map.def().value_size)
    } else {
        usize::try_from(map.def().value_size).unwrap_or(0)
    };
    let key = match bpf_copy_in(key_ptr, key_size) {
        Ok(key) => key,
        Err(e) => return e,
    };
    let Some(mut value) = alloc_zeroed_bytes(value_size) else {
        return enomem();
    };
    if map.lookup_all_cpus(&key, &mut value).is_none() {
        return Errno::Enoent.as_ret();
    }
    if !bpf_copy_out(value_ptr, &value) {
        return efault();
    }
    0
}

/// `BPF_MAP_UPDATE_ELEM`: 解析 Linux flags/attr，更新元素.
fn bpf_cmd_map_update_elem(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_MAP_UPDATE_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let flags = attr_u64(&buf, abi::BPF_MAP_ELEM_FLAGS);
    let map_fd = attr_u32(&buf, abi::BPF_MAP_ELEM_MAP_FD);
    let key_ptr = attr_u64(&buf, abi::BPF_MAP_ELEM_KEY);
    let value_ptr = attr_u64(&buf, abi::BPF_MAP_ELEM_VALUE);
    let Some((map, access)) = lookup_bpf_map_with_access(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
    if !access.can_write() {
        return eperm();
    }
    let key_size = usize::try_from(map.def().key_size).unwrap_or(0);
    let value_size = if map.def().map_type.is_percpu() {
        percpu_user_buffer_size(map.def().value_size)
    } else {
        usize::try_from(map.def().value_size).unwrap_or(0)
    };
    let key = match bpf_copy_in(key_ptr, key_size) {
        Ok(key) => key,
        Err(e) => return e,
    };
    let value = match bpf_copy_in(value_ptr, value_size) {
        Ok(value) => value,
        Err(e) => return e,
    };
    match map.update_all_cpus(&key, &value, flags) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

/// `BPF_MAP_DELETE_ELEM`: 按 key 删除元素.
fn bpf_cmd_map_delete_elem(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_MAP_DELETE_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let map_fd = attr_u32(&buf, abi::BPF_MAP_ELEM_MAP_FD);
    let key_ptr = attr_u64(&buf, abi::BPF_MAP_ELEM_KEY);
    let Some((map, access)) = lookup_bpf_map_with_access(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
    if !access.can_write() {
        return eperm();
    }
    let key_size = usize::try_from(map.def().key_size).unwrap_or(0);
    let key = match bpf_copy_in(key_ptr, key_size) {
        Ok(key) => key,
        Err(e) => return e,
    };
    if map.delete(&key) {
        0
    } else {
        Errno::Enoent.as_ret()
    }
}

/// `BPF_PROG_LOAD`: 解析 Linux `prog_load` attr，验证程序并安装进程 fd.
/// `BPF_PROG_LOAD` 日志请求（attr 合法性校验通过后的用户缓冲描述）.
struct ProgLoadLog {
    /// 用户日志缓冲指针.
    buf: u64,
    /// 用户日志缓冲容量（字节，包含结尾 NUL）.
    size: u32,
}

/// 解析并校验 `BPF_PROG_LOAD` 的 `log_level`/`log_size`/`log_buf`.
///
/// 仅支持 `log_level == 0`（不记日志）与 `BPF_LOG_LEVEL1`；合法但未实现的
/// Linux 级别/标志位返回 `EOPNOTSUPP`，未知位与矛盾字段组合返回 `EINVAL`.
fn parse_prog_load_log(
    buf: &[u8; abi::BPF_ATTR_SIZE],
    size: usize,
) -> Result<Option<ProgLoadLog>, i64> {
    let log_level = if size >= abi::BPF_PROG_LOAD_LOG_LEVEL + 4 {
        attr_u32(buf, abi::BPF_PROG_LOAD_LOG_LEVEL)
    } else {
        0
    };
    let log_size = if size >= abi::BPF_PROG_LOAD_LOG_SIZE + 4 {
        attr_u32(buf, abi::BPF_PROG_LOAD_LOG_SIZE)
    } else {
        0
    };
    let log_buf = if size >= abi::BPF_PROG_LOAD_LOG_BUF + 8 {
        attr_u64(buf, abi::BPF_PROG_LOAD_LOG_BUF)
    } else {
        0
    };
    if log_level & !abi::BPF_LOG_LEVEL_MASK != 0 {
        return Err(einval());
    }
    if log_level == 0 {
        if log_size != 0 || log_buf != 0 {
            return Err(einval());
        }
        return Ok(None);
    }
    if log_level != abi::BPF_LOG_LEVEL1 {
        return Err(enotsup());
    }
    if log_size == 0 || log_buf == 0 {
        return Err(einval());
    }
    Ok(Some(ProgLoadLog {
        buf: log_buf,
        size: log_size,
    }))
}

/// 把验证器日志写入用户缓冲：截断到容量内并保证 NUL 结尾.
fn write_prog_load_log(log: &ProgLoadLog, message: &[u8]) -> Result<(), i64> {
    let Ok(size_usize) = usize::try_from(log.size) else {
        return Err(einval());
    };
    if size_usize == 0 || log.buf == 0 {
        return Err(einval());
    }
    let payload_len = message.len().min(size_usize - 1);
    let mut out = Vec::new();
    if out.try_reserve_exact(payload_len + 1).is_err() {
        return Err(enomem());
    }
    out.extend_from_slice(&message[..payload_len]);
    out.push(0);
    if bpf_copy_out(log.buf, &out) {
        Ok(())
    } else {
        Err(efault())
    }
}

/// 构造成功加载时的最小 verifier 日志摘要（确定性文本，供测试/探针校验）.
fn prog_load_success_log(insn_cnt: u32) -> Vec<u8> {
    alloc::format!("verified: insns={insn_cnt}\n").into_bytes()
}

/// 把用户拷贝出的原始指令字节解析为 `BpfInsn` 列表；分配失败返回 `-ENOMEM`.
fn decode_prog_insns(raw_insns: &[u8], insn_cnt_usize: usize) -> Result<Vec<BpfInsn>, i64> {
    let mut insns = Vec::new();
    if insns.try_reserve_exact(insn_cnt_usize).is_err() {
        return Err(enomem());
    }
    for chunk in raw_insns
        .as_chunks::<{ core::mem::size_of::<BpfInsn>() }>()
        .0
    {
        insns.push(BpfInsn {
            op: chunk[0],
            dst_reg: chunk[1],
            off: i16::from_ne_bytes([chunk[2], chunk[3]]),
            imm: i32::from_ne_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
        });
    }
    Ok(insns)
}

/// 校验 `BPF_PROG_LOAD` 尾部尚未支持字段全部为 0.
fn require_prog_load_zero_tail(
    buf: &[u8; abi::BPF_ATTR_SIZE],
    size_usize: usize,
) -> Result<(), i64> {
    require_zero_u32(buf, size_usize, abi::BPF_PROG_LOAD_KERN_VERSION)
        .and_then(|()| require_zero_u32(buf, size_usize, abi::BPF_PROG_LOAD_PROG_FLAGS))
        .and_then(|()| require_zero_u32(buf, size_usize, abi::BPF_PROG_LOAD_PROG_IFINDEX))
        .and_then(|()| require_zero_u32(buf, size_usize, abi::BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE))
        .and_then(|()| {
            require_zero_range(
                buf,
                size_usize,
                abi::BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE + 4,
                abi::BPF_ATTR_SIZE,
            )
        })
}

fn bpf_cmd_prog_load(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_PROG_LOAD_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let Ok(size_usize) = usize::try_from(size) else {
        return Errno::E2BIG.as_ret();
    };
    let prog_type_raw = attr_u32(&buf, abi::BPF_PROG_LOAD_PROG_TYPE);
    let Some(prog_type) = BpfProgType::from_u32(prog_type_raw) else {
        return if prog_type_raw == abi::BPF_PROG_TYPE_SCHED_CLS
            || prog_type_raw == abi::BPF_PROG_TYPE_SCHED_ACT
        {
            enotsup()
        } else {
            einval()
        };
    };
    // BPF-6: 只有 `SocketFilter` 有真实挂载/触发消费者；Kprobe/Tracepoint 在
    // 挂载点实现前必须诚实拒绝，不能加载后无入口可调用.
    if prog_type != BpfProgType::SocketFilter {
        return enotsup();
    }
    let insn_cnt = attr_u32(&buf, abi::BPF_PROG_LOAD_INSN_CNT);
    if insn_cnt == 0 || insn_cnt > BPF_MAX_INSNS {
        return einval();
    }
    let Ok(insn_cnt_usize) = usize::try_from(insn_cnt) else {
        return einval();
    };
    let Some(total) = insn_cnt_usize.checked_mul(core::mem::size_of::<BpfInsn>()) else {
        return einval();
    };
    let insns_ptr = attr_u64(&buf, abi::BPF_PROG_LOAD_INSNS);
    let raw_insns = match bpf_copy_in(insns_ptr, total) {
        Ok(raw_insns) => raw_insns,
        Err(e) => return e,
    };
    let insns = match decode_prog_insns(&raw_insns, insn_cnt_usize) {
        Ok(insns) => insns,
        Err(e) => return e,
    };
    let log = match parse_prog_load_log(&buf, size_usize) {
        Ok(log) => log,
        Err(e) => return e,
    };
    if let Err(e) = require_prog_load_zero_tail(&buf, size_usize) {
        return e;
    }
    let license_ptr = attr_u64(&buf, abi::BPF_PROG_LOAD_LICENSE);
    let license = match crate::privileged::mm::copy_user::copy_string_from_user(
        license_ptr,
        abi::BPF_LICENSE_MAX_LEN,
    ) {
        Ok(s) => s.into_bytes(),
        Err(_) => return efault(),
    };
    let name = parse_obj_name(&buf, abi::BPF_PROG_LOAD_PROG_NAME, size_usize);
    let map_table = match current_bpf_map_table() {
        Ok(table) => table,
        Err(e) => return e,
    };
    let prog = match bpf_subsystem()
        .prog_load_with_map_table(prog_type, insns, license, name, map_table)
    {
        Ok(prog) => {
            if let Some(log) = log.as_ref() {
                let summary = prog_load_success_log(insn_cnt);
                if let Err(e) = write_prog_load_log(log, &summary) {
                    return e;
                }
            }
            prog
        }
        Err(err) => {
            if let Some(log) = log.as_ref()
                && let Err(e) = write_prog_load_log(log, &err.verifier_log)
            {
                return e;
            }
            return err.errno;
        }
    };
    match install_bpf_file(Arc::new(BpfProgFile::new(prog))) {
        Ok(fd) => i64::try_from(fd).unwrap_or(-1),
        Err(errno) => errno.as_ret(),
    }
}

/// `BPF_PROG_TEST_RUN` 允许的最大输入报文长度（有界测试缓冲）.
const BPF_MAX_TEST_RUN_DATA: usize = 65_535;

/// 回写 `attr` 中某个 u32 输出字段.
fn write_back_attr_u32(attr: u64, off: usize, value: u32) -> Result<(), i64> {
    let Some(ptr) = attr.checked_add(u64::try_from(off).map_err(|_| efault())?) else {
        return Err(efault());
    };
    if bpf_copy_out(ptr, &value.to_ne_bytes()) {
        Ok(())
    } else {
        Err(efault())
    }
}

/// `BPF_PROG_TEST_RUN`: 用户态给报文与可选上下文，内核跑一次 `SocketFilter` 并回写 retval.
///
/// 首期只支持 `SocketFilter`，`repeat` 仅接受 0/1（0 等价单次），flags/cpu/
/// `batch_size` 必须为 0；`data_out`/`ctx_out` 为空时分别把 `size_out` 回写 0，
/// 非空时必须提供足够容量（不足返回 ENOSPC），成功后将实际长度回写 attr.
fn bpf_cmd_prog_test_run(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_PROG_TEST_RUN_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let Ok(size_usize) = usize::try_from(size) else {
        return Errno::E2BIG.as_ret();
    };
    if let Err(e) = require_zero_range(
        &buf,
        size_usize,
        abi::BPF_PROG_TEST_RUN_FLAGS,
        abi::BPF_ATTR_SIZE,
    ) {
        return e;
    }
    let input = match parse_test_run_input(&buf) {
        Ok(input) => input,
        Err(e) => return e,
    };
    let output = match parse_test_run_output(&buf, input.packet.len(), &input.ctx) {
        Ok(output) => output,
        Err(e) => return e,
    };
    let start = crate::privileged::timer::get_uptime_ns();
    let Ok(retval) = BpfSubsystem::prog_run(&input.prog, &input.packet, &input.ctx) else {
        return einval();
    };
    let duration = crate::privileged::timer::get_uptime_ns().saturating_sub(start);
    let retval_u32 = u32::try_from(retval & 0xffff_ffffu64).unwrap_or(0);
    let duration_u32 = u32::try_from(duration).unwrap_or(u32::MAX);
    let (data_size_out_u32, ctx_size_out_u32) =
        match write_test_run_buffers(&output, &input.packet, &input.ctx) {
            Ok(sizes) => sizes,
            Err(e) => return e,
        };
    for (off, value) in [
        (abi::BPF_PROG_TEST_RUN_RETVAL, retval_u32),
        (abi::BPF_PROG_TEST_RUN_DATA_SIZE_OUT, data_size_out_u32),
        (abi::BPF_PROG_TEST_RUN_DURATION, duration_u32),
        (abi::BPF_PROG_TEST_RUN_CTX_SIZE_OUT, ctx_size_out_u32),
    ] {
        if let Err(e) = write_back_attr_u32(attr, off, value) {
            return e;
        }
    }
    0
}

/// `BPF_PROG_TEST_RUN` 的输入解析结果.
struct TestRunInput {
    /// 已加载并验证通过的 `SocketFilter` 程序.
    prog: Arc<BpfProg>,
    /// 从用户态拷入的报文数据.
    packet: Vec<u8>,
    /// 构造好的最小 `__sk_buff` 上下文（`len` 已按报文长度回写）.
    ctx: [u8; abi::BPF_SKB_CTX_MIN_SIZE],
}

/// `BPF_PROG_TEST_RUN` 的输出缓冲描述.
struct TestRunOutput {
    /// 用户 `data_out` 指针；0 表示不复制报文.
    data_out_ptr: u64,
    /// 用户 `ctx_out` 指针；0 表示不复制 ctx.
    ctx_out_ptr: u64,
}

/// 解析 `BPF_PROG_TEST_RUN` 输入报文/程序/可选 ctx.
fn parse_test_run_input(buf: &[u8; abi::BPF_ATTR_SIZE]) -> Result<TestRunInput, i64> {
    let prog_fd = attr_u32(buf, abi::BPF_PROG_TEST_RUN_PROG_FD);
    let Some(prog) = lookup_bpf_prog(prog_fd) else {
        return Err(Errno::Ebadf.as_ret());
    };
    if prog.prog_type != BpfProgType::SocketFilter {
        return Err(einval());
    }
    let repeat = attr_u32(buf, abi::BPF_PROG_TEST_RUN_REPEAT);
    if repeat > 1 {
        return Err(enotsup());
    }
    let Ok(data_size_in) = usize::try_from(attr_u32(buf, abi::BPF_PROG_TEST_RUN_DATA_SIZE_IN))
    else {
        return Err(einval());
    };
    if data_size_in > BPF_MAX_TEST_RUN_DATA {
        return Err(einval());
    }
    let data_in_ptr = attr_u64(buf, abi::BPF_PROG_TEST_RUN_DATA_IN);
    if data_size_in > 0 && data_in_ptr == 0 {
        return Err(efault());
    }
    let packet = bpf_copy_in(data_in_ptr, data_size_in)?;
    let Ok(packet_len) = u32::try_from(data_size_in) else {
        return Err(einval());
    };
    let mut ctx = socket_filter_ctx(packet_len);
    let Ok(ctx_size_in) = usize::try_from(attr_u32(buf, abi::BPF_PROG_TEST_RUN_CTX_SIZE_IN)) else {
        return Err(einval());
    };
    let ctx_in_ptr = attr_u64(buf, abi::BPF_PROG_TEST_RUN_CTX_IN);
    if ctx_size_in == 0 {
        if ctx_in_ptr != 0 {
            return Err(einval());
        }
    } else if ctx_size_in == abi::BPF_SKB_CTX_MIN_SIZE {
        if ctx_in_ptr == 0 {
            return Err(efault());
        }
        let supplied = bpf_copy_in(ctx_in_ptr, ctx_size_in)?;
        ctx.copy_from_slice(&supplied);
        let off = abi::BPF_SKB_CTX_LEN_OFFSET;
        ctx[off..off + abi::BPF_SKB_CTX_LEN_SIZE].copy_from_slice(&packet_len.to_ne_bytes());
    } else {
        return Err(einval());
    }
    Ok(TestRunInput { prog, packet, ctx })
}

/// 解析 `BPF_PROG_TEST_RUN` 输出缓冲容量/指针.
fn parse_test_run_output(
    buf: &[u8; abi::BPF_ATTR_SIZE],
    data_size_in: usize,
    ctx: &[u8; abi::BPF_SKB_CTX_MIN_SIZE],
) -> Result<TestRunOutput, i64> {
    let Ok(data_size_out) = usize::try_from(attr_u32(buf, abi::BPF_PROG_TEST_RUN_DATA_SIZE_OUT))
    else {
        return Err(einval());
    };
    let data_out_ptr = attr_u64(buf, abi::BPF_PROG_TEST_RUN_DATA_OUT);
    if data_out_ptr != 0 && data_size_out < data_size_in {
        return Err(Errno::Enospc.as_ret());
    }
    if data_out_ptr == 0 && data_size_out != 0 {
        return Err(einval());
    }
    let Ok(ctx_size_out) = usize::try_from(attr_u32(buf, abi::BPF_PROG_TEST_RUN_CTX_SIZE_OUT))
    else {
        return Err(einval());
    };
    let ctx_out_ptr = attr_u64(buf, abi::BPF_PROG_TEST_RUN_CTX_OUT);
    if ctx_out_ptr != 0 && ctx_size_out < ctx.len() {
        return Err(Errno::Enospc.as_ret());
    }
    if ctx_out_ptr == 0 && ctx_size_out != 0 {
        return Err(einval());
    }
    Ok(TestRunOutput {
        data_out_ptr,
        ctx_out_ptr,
    })
}

/// 将报文与 ctx 回写用户缓冲，返回写入 attr 的 `data_size_out`/`ctx_size_out`.
fn write_test_run_buffers(
    output: &TestRunOutput,
    packet: &[u8],
    ctx: &[u8; abi::BPF_SKB_CTX_MIN_SIZE],
) -> Result<(u32, u32), i64> {
    let data_size_out_u32 = if output.data_out_ptr == 0 {
        0
    } else {
        if !bpf_copy_out(output.data_out_ptr, packet) {
            return Err(efault());
        }
        u32::try_from(packet.len()).unwrap_or(u32::MAX)
    };
    let ctx_size_out_u32 = if output.ctx_out_ptr == 0 {
        0
    } else {
        if !bpf_copy_out(output.ctx_out_ptr, ctx) {
            return Err(efault());
        }
        u32::try_from(ctx.len()).unwrap_or(u32::MAX)
    };
    Ok((data_size_out_u32, ctx_size_out_u32))
}

/// 按对象信息字节布局写入一个 `u32`.
fn put_info_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_ne_bytes());
}

/// 解析 `BPF_OBJ_GET` 的 `file_flags` 为 map fd 访问模式.
///
/// `0` = 读写, `BPF_F_RDONLY` = 只读, `BPF_F_WRONLY` = 只写；同时置两位
/// 或出现未知位返回 `EINVAL`（fail-closed）.
fn parse_obj_get_access(flags: u32) -> Result<BpfAccessMode, i64> {
    const KNOWN: u32 = abi::BPF_F_RDONLY | abi::BPF_F_WRONLY;
    if flags & !KNOWN != 0 || flags == KNOWN {
        return Err(einval());
    }
    Ok(if flags == abi::BPF_F_RDONLY {
        BpfAccessMode::ReadOnly
    } else if flags == abi::BPF_F_WRONLY {
        BpfAccessMode::WriteOnly
    } else {
        BpfAccessMode::ReadWrite
    })
}

/// 校验 `BPF_OBJ_PIN` 的 `file_flags`: Linux 该命令不接受只读/只写文件标志，
/// 本子集未实现 `BPF_F_PATH_FD`，故任何非零值均按 `EINVAL` 拒绝.
fn validate_obj_pin_flags(flags: u32) -> Result<(), i64> {
    if flags == 0 { Ok(()) } else { Err(einval()) }
}

/// 把 `BPF_OBJ_PIN`/`BPF_OBJ_GET` 的用户 `pathname` 解析为 bpffs 挂载内相对路径
/// 及该路径所属的挂载实例绑定（pin 表按挂载实例隔离）.
fn resolve_bpffs_mount(pathname: u64) -> Result<(String, MountFsRef), i64> {
    let raw = copy_user_cstr(pathname).map_err(kernel_privileged::syscall::Errno::as_ret)?;
    let Some((&0, body)) = raw.split_last() else {
        return Err(einval());
    };
    let path = core::str::from_utf8(body).map_err(|_| einval())?;
    if path.is_empty() {
        return Err(einval());
    }
    let mut view = [0u8; VFS_MAX_PATH];
    let Some(resolved) = VFS_MANAGER.resolve_user_path(path, &mut view) else {
        return Err(einval());
    };
    let Some((mount_idx, fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(resolved) else {
        return Err(einval());
    };
    if fs_type != FsType::BpfFs {
        return Err(einval());
    }
    let fs = fs_opt.ok_or_else(einval)?;
    let rel = String::from(VFS_MANAGER.get_relative_path(resolved, mount_idx));
    Ok((rel, fs))
}

/// `BPF_OBJ_PIN`: 将当前进程 fd 指向的 map/prog 钉住到 bpffs 路径.
///
/// 只接受 bpffs 已挂载路径；路径非法/未挂载 `EINVAL`，fd 非 map/prog
/// `EBADF`，父目录缺失 `ENOENT`、父节点非目录 `ENOTDIR`、目标已存在
/// `EEXIST`，目标为根目录 `EISDIR`，pin 表满 `ENOSPC`.
fn bpf_cmd_obj_pin(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_OBJ_PIN_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let Ok(size_usize) = usize::try_from(size) else {
        return Errno::E2BIG.as_ret();
    };
    if let Err(e) = require_zero_range(
        &buf,
        size_usize,
        abi::BPF_OBJ_PIN_ATTR_MIN_SIZE,
        abi::BPF_ATTR_SIZE,
    ) {
        return e;
    }
    let flags = attr_u32(&buf, abi::BPF_OBJ_PIN_FILE_FLAGS);
    if let Err(e) = validate_obj_pin_flags(flags) {
        return e;
    }
    let bpf_fd = attr_u32(&buf, abi::BPF_OBJ_PIN_BPF_FD);
    let obj = if let Some(map) = lookup_bpf_map(bpf_fd) {
        BpfPinObject::Map(map)
    } else if let Some(prog) = lookup_bpf_prog(bpf_fd) {
        BpfPinObject::Prog(prog)
    } else {
        return Errno::Ebadf.as_ret();
    };
    let pathname = attr_u64(&buf, abi::BPF_OBJ_PIN_PATHNAME);
    let (rel, fs) = match resolve_bpffs_mount(pathname) {
        Ok(target) => target,
        Err(e) => return e,
    };
    let subject = crate::functions::fs::vfs_types::SubjectId::new(subject::current_raw());
    match fs.fs_bpf_pin(&rel, obj, subject) {
        Ok(()) => 0,
        Err(err) => i64::from(err.as_i32()),
    }
}

/// `BPF_OBJ_GET`: 从 bpffs 路径取回 pinned map/prog 并安装新 fd.
///
/// 路径非法/未挂载 `EINVAL`，目标缺失 `ENOENT`，目标是目录（含根）
/// `EISDIR`，`file_flags` 仅接受 `0`/`BPF_F_RDONLY`/`BPF_F_WRONLY`
/// （矛盾或未知位 `EINVAL`），权限不足 `EACCES`，fd 表耗尽 `EMFILE`.
fn bpf_cmd_obj_get(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_OBJ_GET_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let Ok(size_usize) = usize::try_from(size) else {
        return Errno::E2BIG.as_ret();
    };
    if let Err(e) = require_zero_range(
        &buf,
        size_usize,
        abi::BPF_OBJ_GET_STRUCT_END,
        abi::BPF_ATTR_SIZE,
    ) {
        return e;
    }
    let flags = attr_u32(&buf, abi::BPF_OBJ_GET_FILE_FLAGS);
    let access = match parse_obj_get_access(flags) {
        Ok(access) => access,
        Err(e) => return e,
    };
    let pathname = attr_u64(&buf, abi::BPF_OBJ_GET_PATHNAME);
    let (rel, fs) = match resolve_bpffs_mount(pathname) {
        Ok(target) => target,
        Err(e) => return e,
    };
    let subject = crate::functions::fs::vfs_types::SubjectId::new(subject::current_raw());
    if let Err(err) = fs.fs_bpf_authorize(&rel, subject, access) {
        return i64::from(err.as_i32());
    }
    let file: Arc<dyn File> = match fs.fs_bpf_get(&rel) {
        Ok(BpfPinObject::Map(map)) => Arc::new(BpfMapFile::new_with_access(map, access)),
        Ok(BpfPinObject::Prog(prog)) => Arc::new(BpfProgFile::new(prog)),
        Err(err) => return i64::from(err.as_i32()),
    };
    match install_bpf_file(file) {
        Ok(fd) => i64::try_from(fd).unwrap_or(-1),
        Err(errno) => errno.as_ret(),
    }
}

/// `BPF_OBJ_GET_INFO_BY_FD`: 返回 map/prog 最小元数据并按 Linux 语义回写 `info_len`.
fn bpf_cmd_obj_get_info_by_fd(attr: u64, size: u64) -> i64 {
    let buf = match bpf_read_attr(attr, size, abi::BPF_OBJ_GET_INFO_ATTR_MIN_SIZE) {
        Ok(buf) => buf,
        Err(e) => return e,
    };
    let bpf_fd = attr_u32(&buf, abi::BPF_OBJ_GET_INFO_BPF_FD);
    let info_len_u32 = attr_u32(&buf, abi::BPF_OBJ_GET_INFO_INFO_LEN);
    let info_ptr = attr_u64(&buf, abi::BPF_OBJ_GET_INFO_INFO);
    let Ok(info_len) = usize::try_from(info_len_u32) else {
        return einval();
    };
    if info_len == 0 || info_ptr == 0 {
        return einval();
    }
    if let Some(map) = lookup_bpf_map(bpf_fd) {
        let mut info = [0u8; abi::BPF_MAP_INFO_SIZE];
        put_info_u32(&mut info, abi::BPF_MAP_INFO_TYPE, map.def().map_type as u32);
        put_info_u32(&mut info, abi::BPF_MAP_INFO_ID, map.def().id);
        put_info_u32(&mut info, abi::BPF_MAP_INFO_KEY_SIZE, map.def().key_size);
        put_info_u32(
            &mut info,
            abi::BPF_MAP_INFO_VALUE_SIZE,
            map.def().value_size,
        );
        put_info_u32(
            &mut info,
            abi::BPF_MAP_INFO_MAX_ENTRIES,
            map.def().max_entries,
        );
        info[abi::BPF_MAP_INFO_NAME..abi::BPF_MAP_INFO_NAME + abi::BPF_OBJ_NAME_LEN]
            .copy_from_slice(&map.def().name);
        let copied = info_len.min(abi::BPF_MAP_INFO_SIZE);
        if !bpf_copy_out(info_ptr, &info[..copied]) {
            return efault();
        }
        return write_back_info_len(attr, copied);
    }
    if let Some(prog) = lookup_bpf_prog(bpf_fd) {
        let mut info = [0u8; abi::BPF_PROG_INFO_SIZE];
        put_info_u32(&mut info, abi::BPF_PROG_INFO_TYPE, prog.prog_type as u32);
        put_info_u32(&mut info, abi::BPF_PROG_INFO_ID, prog.id);
        info[abi::BPF_PROG_INFO_NAME..abi::BPF_PROG_INFO_NAME + abi::BPF_OBJ_NAME_LEN]
            .copy_from_slice(&prog.name);
        let gpl = prog.license.starts_with(b"GPL");
        put_info_u32(&mut info, abi::BPF_PROG_INFO_GPL_COMPATIBLE, u32::from(gpl));
        let copied = info_len.min(abi::BPF_PROG_INFO_SIZE);
        if !bpf_copy_out(info_ptr, &info[..copied]) {
            return efault();
        }
        return write_back_info_len(attr, copied);
    }
    Errno::Ebadf.as_ret()
}

/// 回写 `attr.info.info_len` 为实际输出字节数.
fn write_back_info_len(attr: u64, copied: usize) -> i64 {
    let Ok(copied_u32) = u32::try_from(copied) else {
        return einval();
    };
    let Some(len_ptr) =
        attr.checked_add(u64::try_from(abi::BPF_OBJ_GET_INFO_INFO_LEN).unwrap_or(u64::MAX))
    else {
        return efault();
    };
    if bpf_copy_out(len_ptr, &copied_u32.to_ne_bytes()) {
        0
    } else {
        efault()
    }
}

// ============================================================================
// 单元测试（纯 attr 解析逻辑；syscall 全链见 host-tests/tests/bpf_uapi_abi_test.rs）
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attr_field_reads_use_native_endianness() {
        let mut buf = [0u8; abi::BPF_ATTR_SIZE];
        buf[abi::BPF_MAP_CREATE_MAP_TYPE..abi::BPF_MAP_CREATE_MAP_TYPE + 4]
            .copy_from_slice(&abi::BPF_MAP_TYPE_HASH.to_ne_bytes());
        buf[abi::BPF_MAP_ELEM_KEY..abi::BPF_MAP_ELEM_KEY + 8]
            .copy_from_slice(&0x1122_3344_5566_7788u64.to_ne_bytes());
        assert_eq!(
            attr_u32(&buf, abi::BPF_MAP_CREATE_MAP_TYPE),
            abi::BPF_MAP_TYPE_HASH
        );
        assert_eq!(attr_u64(&buf, abi::BPF_MAP_ELEM_KEY), 0x1122_3344_5566_7788);
    }

    #[test]
    fn parse_obj_name_pads_and_truncates() {
        let mut buf = [0u8; abi::BPF_ATTR_SIZE];
        let name = b"bpfname";
        buf[abi::BPF_MAP_CREATE_MAP_NAME..abi::BPF_MAP_CREATE_MAP_NAME + name.len()]
            .copy_from_slice(name);
        let parsed = parse_obj_name(&buf, abi::BPF_MAP_CREATE_MAP_NAME, 48);
        assert_eq!(&parsed[..name.len()], name);
        assert!(parsed[name.len()..].iter().all(|&b| b == 0));
        // 仅部分覆盖名字区时，未覆盖字节必须保持 0.
        let partial = parse_obj_name(&buf, abi::BPF_MAP_CREATE_MAP_NAME, 32);
        assert_eq!(&partial[..4], b"bpfn");
        assert!(partial[4..].iter().all(|&b| b == 0));
    }

    #[test]
    fn unsupported_attr_fields_fail_closed() {
        let mut buf = [0u8; abi::BPF_ATTR_SIZE];
        buf[abi::BPF_MAP_CREATE_MAP_FLAGS..abi::BPF_MAP_CREATE_MAP_FLAGS + 4]
            .copy_from_slice(&1u32.to_ne_bytes());
        assert_eq!(
            require_zero_u32(&buf, 48, abi::BPF_MAP_CREATE_MAP_FLAGS),
            Err(einval())
        );
        buf.fill(0);
        buf[95] = 1;
        assert_eq!(
            require_zero_range(&buf, 168, 72, abi::BPF_ATTR_SIZE),
            Err(einval())
        );
        buf.fill(0);
        assert_eq!(
            require_zero_range(&buf, 168, 72, abi::BPF_ATTR_SIZE),
            Ok(())
        );
    }
}
