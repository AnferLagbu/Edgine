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

use alloc::sync::Arc;
use alloc::vec::Vec;

use edgine_abi::bpf as abi;

use crate::functions::fs::file::{File, PollEvents};
use crate::functions::fs::open_file_table::OPEN_FILE_TABLE;
use crate::functions::fs::subject;
use crate::functions::fs::vfs_types::{KernelError, KernelResult, OpenFile, VfsFileType};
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
}

impl BpfMapFile {
    /// 包装 map 对象为 fd 对象.
    #[must_use]
    pub fn new(map: Arc<BpfMap>) -> Self {
        Self { map }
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

/// 从当前进程 fd 表解析 BPF map 对象；fd 非 map 或不存在返回 `None`.
fn lookup_bpf_map(fd: u32) -> Option<Arc<BpfMap>> {
    let fd_idx = usize::try_from(fd).ok()?;
    let handle_id = crate::functions::fs::handle::vfs_get_fd_handle(fd_idx)?;
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            open_file
                .file()
                .as_any()
                .downcast_ref::<BpfMapFile>()
                .map(|file| Arc::clone(&file.map))
        })
        .flatten()
}

/// 收集当前进程 fd 表内所有 BPF map 的元数据快照（加载期传给验证器）.
fn current_bpf_map_metas() -> Result<Vec<BpfMapMeta>, i64> {
    let Some(fds) = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::get_all_fds,
    ) else {
        return Err(-(1i64));
    };
    let mut metas = Vec::new();
    for (fd, handle_id) in fds {
        let Ok(fd_u32) = u32::try_from(fd) else {
            continue;
        };
        let meta = OPEN_FILE_TABLE
            .with_file(handle_id, |open_file| {
                open_file
                    .file()
                    .as_any()
                    .downcast_ref::<BpfMapFile>()
                    .map(|file| file.map.meta_with_fd(fd_u32))
            })
            .flatten();
        if let Some(meta) = meta {
            metas.try_reserve(1).map_err(|_| -(12i64))?;
            metas.push(meta);
        }
    }
    Ok(metas)
}

/// 从当前进程 fd 表解析 BPF 程序对象；fd 非程序或不存在返回 `None`.
fn lookup_bpf_prog(fd: u32) -> Option<Arc<BpfProg>> {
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
fn current_has_bpf_capability() -> bool {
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
        abi::BPF_OBJ_GET_INFO_BY_FD => bpf_cmd_obj_get_info_by_fd(attr, size),
        abi::BPF_MAP_GET_NEXT_KEY
        | abi::BPF_OBJ_PIN
        | abi::BPF_OBJ_GET
        | abi::BPF_PROG_ATTACH
        | abi::BPF_PROG_DETACH
        | abi::BPF_PROG_TEST_RUN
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
    let Some(map) = lookup_bpf_map(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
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
    let Some(map) = lookup_bpf_map(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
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
    let Some(map) = lookup_bpf_map(map_fd) else {
        return Errno::Ebadf.as_ret();
    };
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
    let mut insns = Vec::new();
    if insns.try_reserve_exact(insn_cnt_usize).is_err() {
        return enomem();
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
    // B-17 验证器日志实现前，log_* 字段一律 fail-closed 拒绝.
    if let Err(e) = require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_LOG_LEVEL)
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_LOG_SIZE))
        .and_then(|()| require_zero_u64(&buf, size_usize, abi::BPF_PROG_LOAD_LOG_BUF))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_KERN_VERSION))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_PROG_FLAGS))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_PROG_IFINDEX))
        .and_then(|()| require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE))
        .and_then(|()| {
            require_zero_range(
                &buf,
                size_usize,
                abi::BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE + 4,
                abi::BPF_ATTR_SIZE,
            )
        })
    {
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
    let metas = match current_bpf_map_metas() {
        Ok(metas) => metas,
        Err(e) => return e,
    };
    let prog = match bpf_subsystem().prog_load_with_maps(prog_type, insns, license, name, &metas) {
        Ok(prog) => prog,
        Err(e) => return e,
    };
    match install_bpf_file(Arc::new(BpfProgFile::new(prog))) {
        Ok(fd) => i64::try_from(fd).unwrap_or(-1),
        Err(errno) => errno.as_ret(),
    }
}

/// 按对象信息字节布局写入一个 `u32`.
fn put_info_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_ne_bytes());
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
