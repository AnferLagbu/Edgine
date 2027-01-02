//! BPF-1/BPF-2: Linux `bpf(2)` UAPI 对齐 + 进程 fd 对象模型 + 权限门/配额回归锁.
//!
//! 覆盖:
//! - 枚举/命令/attr 偏移/helper 编号与 Linux UAPI 值域一致（`edgine-abi` 单源）；
//! - `BPF_MAP_CREATE`/`BPF_PROG_LOAD` 返回真实进程 fd、`close` 回收、`dup` 共享；
//! - map 元素操作与 `BPF_OBJ_GET_INFO_BY_FD` 最小元数据；
//! - 跨进程 fd 隔离与未支持命令/类型/属性字段 fail-closed 负测试；
//! - 无 `SYSTEM_CAP_BPF` 身份统一 `EPERM`，授权后放行；
//! - map key/value/entries 上限、Array key 宽度与单 map 内存配额 (`ENOMEM`).

use std::sync::{Mutex, Once};

use edgine::kernel::functions::debug::ebpf::{self, BpfInsn};
use edgine::kernel::functions::fs::handle::vfs_dup;
use edgine::kernel::functions::fs::open::close_syscall;
use edgine::kernel::functions::net::socket_file::SocketFile;
use edgine::kernel::functions::net::unix;
use edgine::kernel::functions::sgeg::types::{CapBits, CapDomain};
use edgine::kernel::privileged::debug::ebpf::opcode;
use edgine::kernel::privileged::proc::{PROCESS_TABLE, Process, Scheduler};
use edgine::kernel::privileged::sgeg::SYSTEM_CAP_BPF;
use edgine::kernel::privileged::sgeg::identity;
use edgine::kernel::privileged::sgeg::session;
use edgine_abi::bpf as abi;

/// 本测试二进制内串行化全局进程表 / 当前进程 / `OpenFileTable` 操作.
static GLOBAL: Mutex<()> = Mutex::new(());
static INIT: Once = Once::new();

/// 临时当前进程: 真实 `Process::new` 插入全局表, Drop 时回收.
struct TestProc {
    pid: u32,
}

impl TestProc {
    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        PROCESS_TABLE.insert(Box::into_raw(proc));
        Scheduler::set_current(pid);
        Self { pid }
    }

    fn activate(&self) {
        Scheduler::set_current(self.pid);
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
        Scheduler::set_current(0);
    }
}

fn init_bpf_once() {
    INIT.call_once(|| {
        ebpf::init();
    });
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_ne_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_ne_bytes());
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn ptr_u64<T: ?Sized>(ptr: *const T) -> u64 {
    ptr.cast::<()>() as u64
}

fn syscall(cmd: u32, attr: &[u8]) -> i64 {
    ebpf::bpf_syscall(
        u64::from(cmd),
        ptr_u64(attr.as_ptr()),
        u64::try_from(attr.len()).expect("attr len"),
    )
}

fn syscall_mut(cmd: u32, attr: &mut [u8]) -> i64 {
    ebpf::bpf_syscall(
        u64::from(cmd),
        ptr_u64(attr.as_mut_ptr()),
        u64::try_from(attr.len()).expect("attr len"),
    )
}

fn map_create_attr(map_type: u32, key_size: u32, value_size: u32, max_entries: u32) -> [u8; 48] {
    let mut attr = [0u8; 48];
    put_u32(&mut attr, abi::BPF_MAP_CREATE_MAP_TYPE, map_type);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_KEY_SIZE, key_size);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_VALUE_SIZE, value_size);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_MAX_ENTRIES, max_entries);
    attr
}

fn map_lookup_attr(map_fd: u32, key_ptr: u64, value_ptr: u64) -> [u8; 24] {
    let mut attr = [0u8; 24];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_VALUE, value_ptr);
    attr
}

fn map_update_attr(map_fd: u32, key_ptr: u64, value_ptr: u64, flags: u64) -> [u8; 32] {
    let mut attr = [0u8; 32];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_VALUE, value_ptr);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_FLAGS, flags);
    attr
}

fn map_delete_attr(map_fd: u32, key_ptr: u64) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    attr
}

fn valid_insns() -> Vec<BpfInsn> {
    vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]
}

fn prog_load_attr(prog_type: u32, insns: &[BpfInsn], license: &[u8]) -> [u8; 64] {
    let mut attr = [0u8; 64];
    put_u32(&mut attr, abi::BPF_PROG_LOAD_PROG_TYPE, prog_type);
    put_u32(
        &mut attr,
        abi::BPF_PROG_LOAD_INSN_CNT,
        u32::try_from(insns.len()).expect("insn count"),
    );
    put_u64(&mut attr, abi::BPF_PROG_LOAD_INSNS, ptr_u64(insns.as_ptr()));
    put_u64(
        &mut attr,
        abi::BPF_PROG_LOAD_LICENSE,
        ptr_u64(license.as_ptr()),
    );
    let name = b"prog1";
    attr[abi::BPF_PROG_LOAD_PROG_NAME..abi::BPF_PROG_LOAD_PROG_NAME + name.len()]
        .copy_from_slice(name);
    attr
}

fn prog_load_attr_logged(
    prog_type: u32,
    insns: &[BpfInsn],
    license: &[u8],
    log_level: u32,
    log_size: u32,
    log_buf: u64,
) -> [u8; 64] {
    let mut attr = prog_load_attr(prog_type, insns, license);
    put_u32(&mut attr, abi::BPF_PROG_LOAD_LOG_LEVEL, log_level);
    put_u32(&mut attr, abi::BPF_PROG_LOAD_LOG_SIZE, log_size);
    put_u64(&mut attr, abi::BPF_PROG_LOAD_LOG_BUF, log_buf);
    attr
}

fn log_cstr(buf: &[u8]) -> &[u8] {
    let end = buf
        .iter()
        .position(|&b| b == 0)
        .expect("verifier log 需 NUL 结尾");
    &buf[..end]
}

fn info_attr(fd: u32, info_len: u32, info_ptr: u64) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u32(&mut attr, abi::BPF_OBJ_GET_INFO_BPF_FD, fd);
    put_u32(&mut attr, abi::BPF_OBJ_GET_INFO_INFO_LEN, info_len);
    put_u64(&mut attr, abi::BPF_OBJ_GET_INFO_INFO, info_ptr);
    attr
}

#[test]
fn linux_uapi_constants_and_layout_are_locked() {
    assert_eq!(abi::BPF_MAP_CREATE, 0);
    assert_eq!(abi::BPF_MAP_LOOKUP_ELEM, 1);
    assert_eq!(abi::BPF_MAP_UPDATE_ELEM, 2);
    assert_eq!(abi::BPF_MAP_DELETE_ELEM, 3);
    assert_eq!(abi::BPF_PROG_LOAD, 5);
    assert_eq!(abi::BPF_OBJ_GET_INFO_BY_FD, 15);
    assert_eq!(abi::BPF_MAP_TYPE_HASH, 1);
    assert_eq!(abi::BPF_MAP_TYPE_ARRAY, 2);
    assert_eq!(abi::BPF_MAP_TYPE_PROG_ARRAY, 3);
    assert_eq!(abi::BPF_MAP_TYPE_PERF_EVENT_ARRAY, 4);
    assert_eq!(abi::BPF_MAP_TYPE_PERCPU_HASH, 5);
    assert_eq!(abi::BPF_MAP_TYPE_PERCPU_ARRAY, 6);
    assert_eq!(abi::BPF_PROG_TYPE_SOCKET_FILTER, 1);
    assert_eq!(abi::BPF_PROG_TYPE_KPROBE, 2);
    assert_eq!(abi::BPF_PROG_TYPE_TRACEPOINT, 5);
    assert_eq!(abi::BPF_FUNC_MAP_LOOKUP_ELEM, 1);
    assert_eq!(abi::BPF_FUNC_MAP_UPDATE_ELEM, 2);
    assert_eq!(abi::BPF_FUNC_GET_CURRENT_PID_TGID, 14);
    assert_eq!(abi::BPF_PROG_TEST_RUN, 10);
    assert_eq!(abi::BPF_SKB_CTX_LEN_OFFSET, 0);
    assert_eq!(abi::BPF_SKB_CTX_LEN_SIZE, 4);
    assert_eq!(abi::BPF_SKB_CTX_MIN_SIZE, 68);
    assert_eq!(edgine_abi::socket::SO_ATTACH_BPF, 50);
    assert_eq!(edgine_abi::socket::SO_DETACH_BPF, 27);
    assert_eq!(abi::BPF_FUNC_MAP_DELETE_ELEM, 3);
    assert_eq!(abi::BPF_FUNC_KTIME_GET_NS, 5);
    assert_eq!(abi::BPF_FUNC_TRACE_PRINTK, 6);
    assert_eq!(abi::BPF_FUNC_GET_SMP_PROCESSOR_ID, 8);
    assert_eq!(abi::BPF_MAP_CREATE_MAP_TYPE, 0);
    assert_eq!(abi::BPF_MAP_CREATE_MAP_NAME, 28);
    assert_eq!(abi::BPF_MAP_ELEM_KEY, 8);
    assert_eq!(abi::BPF_MAP_ELEM_VALUE, 16);
    assert_eq!(abi::BPF_MAP_ELEM_FLAGS, 24);
    assert_eq!(abi::BPF_PROG_LOAD_INSNS, 8);
    assert_eq!(abi::BPF_PROG_LOAD_LICENSE, 16);
    assert_eq!(abi::BPF_PROG_LOAD_PROG_NAME, 48);
    assert_eq!(abi::BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE, 68);
    assert_eq!(abi::BPF_OBJ_GET_INFO_INFO_LEN, 4);
    assert_eq!(
        core::mem::size_of::<abi::BpfMapInfo>(),
        abi::BPF_MAP_INFO_SIZE
    );
    assert_eq!(
        core::mem::size_of::<abi::BpfProgInfo>(),
        abi::BPF_PROG_INFO_SIZE
    );
    assert_eq!(abi::BPF_MAP_INFO_SIZE, 104);
    assert_eq!(abi::BPF_PROG_INFO_SIZE, 232);
}

#[test]
fn map_fd_lifecycle_close_and_dup() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-map-fd");
    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let fd = syscall(abi::BPF_MAP_CREATE, &attr);
    assert!((3..=64).contains(&fd), "MAP_CREATE 应返回进程 fd, got {fd}");
    let fd = u32::try_from(fd).expect("fd 可转 u32");

    let key = 1u32.to_ne_bytes();
    let value = 0x0102_0304_0506_0708u64.to_ne_bytes();
    let upd = map_update_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(value.as_ptr()), 0);
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);

    let mut out = [0u8; 8];
    let look = map_lookup_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &look), 0);
    assert_eq!(out, value);

    // dup 后共享同一 OpenFile/BpfMap；关闭原 fd 不影响副本.
    let dup_fd = vfs_dup(fd);
    assert!(dup_fd >= 3);
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    let look_dup = map_lookup_attr(
        u32::try_from(dup_fd).expect("dup fd"),
        ptr_u64(key.as_ptr()),
        ptr_u64(out.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &look_dup), 0);
    assert_eq!(out, value);

    // 关闭最后一个引用后 fd 失效.
    assert_eq!(close_syscall(dup_fd), Ok(0));
    let look_closed = map_lookup_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));
    assert_eq!(
        syscall(abi::BPF_MAP_LOOKUP_ELEM, &look_closed),
        -9, // EBADF
        "关闭后的 BPF fd 必须不可解析"
    );

    // 新 fd 上 delete 成功，再次 delete 返回 ENOENT.
    let attr2 = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let fd2 = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr2)).expect("fd2");
    let upd2 = map_update_attr(fd2, ptr_u64(key.as_ptr()), ptr_u64(value.as_ptr()), 0);
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd2), 0);
    let del = map_delete_attr(fd2, ptr_u64(key.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_DELETE_ELEM, &del), 0);
    assert_eq!(syscall(abi::BPF_MAP_DELETE_ELEM, &del), -2); // ENOENT
    assert_eq!(close_syscall(i32::try_from(fd2).expect("fd2")), Ok(0));
}

#[test]
fn obj_get_info_reports_minimal_map_metadata() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-map-info");
    let mut attr = map_create_attr(abi::BPF_MAP_TYPE_ARRAY, 4, 8, 7);
    let name = b"mapname";
    attr[abi::BPF_MAP_CREATE_MAP_NAME..abi::BPF_MAP_CREATE_MAP_NAME + name.len()]
        .copy_from_slice(name);
    let fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("map fd");

    let mut info = [0u8; abi::BPF_MAP_INFO_SIZE];
    let mut iattr = info_attr(fd, 104, ptr_u64(info.as_mut_ptr()));
    assert_eq!(syscall_mut(abi::BPF_OBJ_GET_INFO_BY_FD, &mut iattr), 0);
    assert_eq!(get_u32(&iattr, abi::BPF_OBJ_GET_INFO_INFO_LEN), 104);
    assert_eq!(
        get_u32(&info, abi::BPF_MAP_INFO_TYPE),
        abi::BPF_MAP_TYPE_ARRAY
    );
    assert!(get_u32(&info, abi::BPF_MAP_INFO_ID) >= 1);
    assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_KEY_SIZE), 4);
    assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_VALUE_SIZE), 8);
    assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_MAX_ENTRIES), 7);
    assert_eq!(
        &info[abi::BPF_MAP_INFO_NAME..abi::BPF_MAP_INFO_NAME + name.len()],
        name
    );

    // 截断输出：按用户提供的 info_len 拷贝并回写实际长度.
    let mut short = [0xAAu8; 16];
    let mut short_attr = info_attr(fd, 12, ptr_u64(short.as_mut_ptr()));
    assert_eq!(syscall_mut(abi::BPF_OBJ_GET_INFO_BY_FD, &mut short_attr), 0);
    assert_eq!(get_u32(&short_attr, abi::BPF_OBJ_GET_INFO_INFO_LEN), 12);
    assert_eq!(get_u32(&short, 0), abi::BPF_MAP_TYPE_ARRAY);
    assert!(get_u32(&short, 4) >= 1);
    assert_eq!(get_u32(&short, 8), 4);
    assert_eq!(short[12], 0xAA, "不得越界写用户 info 缓冲");

    assert_eq!(close_syscall(i32::try_from(fd).expect("map fd")), Ok(0));
}

#[test]
fn prog_fd_load_info_and_close() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-prog-fd");
    let insns = valid_insns();
    let license = b"GPL\0";
    let attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &insns, license);
    let fd = syscall(abi::BPF_PROG_LOAD, &attr);
    assert!((3..=64).contains(&fd), "PROG_LOAD 应返回进程 fd, got {fd}");
    let fd = u32::try_from(fd).expect("fd");

    let mut info = [0u8; abi::BPF_PROG_INFO_SIZE];
    let mut iattr = info_attr(fd, 232, ptr_u64(info.as_mut_ptr()));
    assert_eq!(syscall_mut(abi::BPF_OBJ_GET_INFO_BY_FD, &mut iattr), 0);
    assert_eq!(get_u32(&iattr, abi::BPF_OBJ_GET_INFO_INFO_LEN), 232);
    assert_eq!(
        get_u32(&info, abi::BPF_PROG_INFO_TYPE),
        abi::BPF_PROG_TYPE_SOCKET_FILTER
    );
    assert!(get_u32(&info, abi::BPF_PROG_INFO_ID) >= 1);
    assert_eq!(
        &info[abi::BPF_PROG_INFO_NAME..abi::BPF_PROG_INFO_NAME + 5],
        b"prog1"
    );
    assert_ne!(
        get_u32(&info, abi::BPF_PROG_INFO_GPL_COMPATIBLE) & 1,
        0,
        "GPL license 应置 gpl_compatible 位"
    );

    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    let mut closed_attr = info_attr(fd, 232, ptr_u64(info.as_mut_ptr()));
    assert_eq!(
        syscall_mut(abi::BPF_OBJ_GET_INFO_BY_FD, &mut closed_attr),
        -9
    );
}

#[test]
fn cross_process_bpf_fd_is_isolated() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let proc_a = TestProc::new("bpf-proc-a");
    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("map fd");
    let key = 0u32.to_ne_bytes();
    let mut out = [0u8; 8];
    let look = map_lookup_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));

    let proc_b = TestProc::new("bpf-proc-b");
    assert_eq!(
        syscall(abi::BPF_MAP_LOOKUP_ELEM, &look),
        -9,
        "进程 B 不得解析进程 A 的 BPF fd"
    );
    drop(proc_b);

    proc_a.activate();
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    drop(proc_a);
}

#[test]
fn unsupported_commands_types_and_attrs_fail_closed() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-negative");

    // 未支持 / 未知命令.
    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    assert_eq!(syscall(abi::BPF_MAP_GET_NEXT_KEY, &attr), -95); // EOPNOTSUPP
    assert_eq!(syscall(99, &attr), -22); // EINVAL

    // 未支持 map 类型不得静默退化; Per-CPU map 已实现, 必须成功创建真实 fd.
    for map_type in [
        abi::BPF_MAP_TYPE_PROG_ARRAY,
        abi::BPF_MAP_TYPE_PERF_EVENT_ARRAY,
    ] {
        let a = map_create_attr(map_type, 4, 8, 4);
        assert_eq!(syscall(abi::BPF_MAP_CREATE, &a), -95);
    }
    for map_type in [
        abi::BPF_MAP_TYPE_PERCPU_HASH,
        abi::BPF_MAP_TYPE_PERCPU_ARRAY,
    ] {
        let a = map_create_attr(map_type, 4, 8, 4);
        let fd = syscall(abi::BPF_MAP_CREATE, &a);
        assert!(
            (3..=64).contains(&fd),
            "Per-CPU map type={map_type} 应成功创建"
        );
        assert_eq!(close_syscall(i32::try_from(fd).expect("percpu fd")), Ok(0));
    }
    let unknown_map = map_create_attr(99, 4, 8, 4);
    assert_eq!(syscall(abi::BPF_MAP_CREATE, &unknown_map), -22);

    // attr 长度/对齐/尾部与用户指针 fail-closed.
    assert_eq!(ebpf::bpf_syscall(0, ptr_u64(attr.as_ptr()), 12), -22);
    assert_eq!(ebpf::bpf_syscall(0, ptr_u64(attr.as_ptr()), 8), -22);
    assert_eq!(ebpf::bpf_syscall(0, ptr_u64(attr.as_ptr()), 176), -7);
    assert_eq!(ebpf::bpf_syscall(0, 0, 48), -14); // EFAULT
    let mut nonzero_tail = [0u8; 48];
    nonzero_tail[44] = 1; // map_ifindex 非零，未支持
    assert_eq!(syscall(abi::BPF_MAP_CREATE, &nonzero_tail), -22);

    // BPF-5: update flags 三态与非法 flags.
    let fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("map fd");
    let key = 0u32.to_ne_bytes();
    let value = 0u64.to_ne_bytes();
    let noexist = map_update_attr(
        fd,
        ptr_u64(key.as_ptr()),
        ptr_u64(value.as_ptr()),
        abi::BPF_NOEXIST,
    );
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &noexist), 0);
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &noexist), -17);
    let exist_missing = map_update_attr(
        fd,
        ptr_u64(key.as_ptr()),
        ptr_u64(value.as_ptr()),
        abi::BPF_EXIST,
    );
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &exist_missing), 0);
    let mut missing_key = 99u32.to_ne_bytes();
    let exist_missing = map_update_attr(
        fd,
        ptr_u64(missing_key.as_mut_ptr()),
        ptr_u64(value.as_ptr()),
        abi::BPF_EXIST,
    );
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &exist_missing), -2);
    let bad_flags = map_update_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(value.as_ptr()), 3);
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &bad_flags), -22);
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));

    // 未支持程序类型 / 非零日志字段 fail-closed.
    let insns = valid_insns();
    let license = b"GPL\0";
    let sched = prog_load_attr(abi::BPF_PROG_TYPE_SCHED_CLS, &insns, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &sched), -95);
    let mut log_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &insns, license);
    put_u32(&mut log_attr, abi::BPF_PROG_LOAD_LOG_LEVEL, 1);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &log_attr), -22);
}

#[test]
fn bpf_syscall_requires_system_bpf_capability() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-capability-gate");

    let table = identity::get_table();
    let note = "bpf2-cap-user";
    let password = "bpf2-cap-password";
    let pwm = table.create(password, note, 0).expect("测试身份创建应成功");
    session::login(note, password).expect("测试身份登录应成功");
    assert_eq!(session::get_current_pwm(), pwm);

    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    assert_eq!(
        syscall(abi::BPF_MAP_CREATE, &attr),
        -1,
        "无 SYSTEM_CAP_BPF 身份创建 map 必须返回 EPERM"
    );
    assert_eq!(syscall(99, &attr), -1, "权限门必须先于命令解析拒绝未知命令");

    // 仅补齐 BPF 能力位后放行，验证专用能力位确实被入口读取.
    identity::find(pwm)
        .expect("测试身份应存在")
        .fetch_or_caps(CapDomain::SYSTEM, CapBits(SYSTEM_CAP_BPF));
    let fd = syscall(abi::BPF_MAP_CREATE, &attr);
    assert!((3..=64).contains(&fd), "授权后 MAP_CREATE 应成功, got {fd}");
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));

    session::logout();
    assert_eq!(session::get_current_pwm(), 0, "登出应回到 bootstrap PWM 0");
    let fd0 = syscall(abi::BPF_MAP_CREATE, &attr);
    assert!(fd0 >= 3, "bootstrap PWM 0 应具备全部能力, got {fd0}");
    assert_eq!(close_syscall(i32::try_from(fd0).expect("fd0")), Ok(0));

    table.delete(pwm).expect("测试身份清理应成功");
}

#[test]
fn map_create_enforces_parameter_and_memory_quotas() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-map-quota");
    assert_eq!(ebpf::BPF_MAX_MAP_BYTES, 4 * 1024 * 1024);

    // 零值与单项越界统一 EINVAL.
    for (key_size, value_size, max_entries) in [
        (0u32, 8u32, 4u32),
        (4, 0, 4),
        (4, 8, 0),
        (ebpf::BPF_MAX_KEY_SIZE + 1, 8, 4),
        (4, ebpf::BPF_MAX_VALUE_SIZE + 1, 4),
        (4, 8, ebpf::BPF_MAX_ENTRIES + 1),
    ] {
        let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, key_size, value_size, max_entries);
        assert_eq!(
            syscall(abi::BPF_MAP_CREATE, &attr),
            -22,
            "越界参数 ({key_size}, {value_size}, {max_entries}) 必须 EINVAL"
        );
    }

    // Array key_size 仅允许 1/2/4/8，其他宽度在 create 即拒绝.
    for key_size in [1u32, 2, 4, 8] {
        let attr = map_create_attr(abi::BPF_MAP_TYPE_ARRAY, key_size, 8, 4);
        let fd = syscall(abi::BPF_MAP_CREATE, &attr);
        assert!((3..=64).contains(&fd), "Array key_size={key_size} 应允许");
        assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    }
    for key_size in [3u32, 5, 16, ebpf::BPF_MAX_KEY_SIZE] {
        let attr = map_create_attr(abi::BPF_MAP_TYPE_ARRAY, key_size, 8, 4);
        assert_eq!(
            syscall(abi::BPF_MAP_CREATE, &attr),
            -22,
            "Array key_size={key_size} 必须 EINVAL"
        );
    }

    // 单项合法但预估内存超过 4 MiB 预算：ENOMEM，不进入大块预分配.
    let big_array = map_create_attr(abi::BPF_MAP_TYPE_ARRAY, 4, ebpf::BPF_MAX_VALUE_SIZE, 2048);
    assert_eq!(syscall(abi::BPF_MAP_CREATE, &big_array), -12);
    let big_hash = map_create_attr(abi::BPF_MAP_TYPE_HASH, 8, ebpf::BPF_MAX_VALUE_SIZE, 2048);
    assert_eq!(syscall(abi::BPF_MAP_CREATE, &big_hash), -12);

    // 上限边界本身可按预算创建（Hash 无预分配，Array 4*8 key/value 组合约 2 MiB）.
    let max_hash = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, ebpf::BPF_MAX_ENTRIES);
    let hash_fd = syscall(abi::BPF_MAP_CREATE, &max_hash);
    assert!((3..=64).contains(&hash_fd), "Hash 上限边界应允许");
    assert_eq!(
        close_syscall(i32::try_from(hash_fd).expect("hash_fd")),
        Ok(0)
    );
    let max_array = map_create_attr(abi::BPF_MAP_TYPE_ARRAY, 4, 8, ebpf::BPF_MAX_ENTRIES);
    let array_fd = syscall(abi::BPF_MAP_CREATE, &max_array);
    assert!((3..=64).contains(&array_fd), "Array 上限边界应允许");
    assert_eq!(
        close_syscall(i32::try_from(array_fd).expect("array_fd")),
        Ok(0)
    );
}

#[test]
fn prog_load_verifier_cfg_ld64_and_atomic_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-verifier-bpf3");
    let license = b"GPL\0";

    // B-12: LD_IMM64 的高 32 位立即数不是 ctx 偏移, 必须加载成功.
    let ld64 = vec![
        BpfInsn::new(opcode::LD | opcode::IMM | opcode::DW, 0, 0, 0x2000, 0x1234),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let ld64_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &ld64, license);
    let fd = syscall(abi::BPF_PROG_LOAD, &ld64_attr);
    assert!((3..=64).contains(&fd), "高位 LD_IMM64 应通过验证, got {fd}");
    assert_eq!(close_syscall(i32::try_from(fd).expect("ld64 fd")), Ok(0));

    // B-10: 仅一路初始化 R2, 合流后使用必须被 CFG 验证器拒绝.
    let branch_uninit = vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 1, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 2, 0, 0, 7),
        BpfInsn::new(opcode::ALU64 | opcode::ADD, 2, 0, 0, 1),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let branch_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &branch_uninit, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &branch_attr), -22);

    // B-14: STX ATOMIC 不得静默降级为普通 store.
    let atomic = vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::STX | opcode::ATOMIC | opcode::DW, 10, 0, -8, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let atomic_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &atomic, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &atomic_attr), -22);

    // B-13 / BPF-4: SocketFilter 的 LD_ABS 已实现有界 packet 读取, 可加载并分配 fd.
    let ld_abs = vec![
        BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let ld_abs_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &ld_abs, license);
    let ld_abs_fd = syscall(abi::BPF_PROG_LOAD, &ld_abs_attr);
    assert!(
        (3..=64).contains(&ld_abs_fd),
        "SocketFilter LD_ABS 应通过验证, got {ld_abs_fd}"
    );
    assert_eq!(
        close_syscall(i32::try_from(ld_abs_fd).expect("ld_abs fd")),
        Ok(0)
    );
}

#[test]
fn prog_load_packet_ld_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-packet-ld");
    let license = b"GPL\0";

    // LD_ABS 仅允许 SocketFilter: Kprobe 必须拒绝.
    let ld_abs = vec![
        BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let kprobe_attr = prog_load_attr(abi::BPF_PROG_TYPE_KPROBE, &ld_abs, license);
    assert_eq!(
        syscall(abi::BPF_PROG_LOAD, &kprobe_attr),
        -95,
        "BPF-6: 无真实挂载点的 Kprobe 程序类型必须显式 EOPNOTSUPP"
    );

    // dst 必须为 R0, LD_ABS src 必须为 0.
    let bad_dst = vec![
        BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 1, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let bad_dst_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &bad_dst, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &bad_dst_attr), -22);
    let bad_src = vec![
        BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let bad_src_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &bad_src, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &bad_src_attr), -22);

    // LD_IND 标量索引合法, 指针索引拒绝.
    let ld_ind = vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 2, 0, 0, 1),
        BpfInsn::new(opcode::LD | opcode::IND | opcode::H, 0, 2, 0, 2),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let ind_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &ld_ind, license);
    let fd = syscall(abi::BPF_PROG_LOAD, &ind_attr);
    assert!(
        (3..=64).contains(&fd),
        "LD_IND 标量索引应加载成功, got {fd}"
    );
    assert_eq!(close_syscall(i32::try_from(fd).expect("ld_ind fd")), Ok(0));

    let ind_ptr = vec![
        BpfInsn::new(opcode::LD | opcode::IND | opcode::H, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let ind_ptr_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &ind_ptr, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &ind_ptr_attr), -22);
}

#[test]
fn map_percpu_and_update_flags_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-percpu-map");
    let key = [0u8; 4];

    for (map_type, expected_type) in [
        (abi::BPF_MAP_TYPE_PERCPU_HASH, abi::BPF_MAP_TYPE_PERCPU_HASH),
        (
            abi::BPF_MAP_TYPE_PERCPU_ARRAY,
            abi::BPF_MAP_TYPE_PERCPU_ARRAY,
        ),
    ] {
        let attr = map_create_attr(map_type, 4, 8, 4);
        let fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("percpu fd");
        let cpu_slots = ebpf::percpu_user_buffer_size(8);
        let mut input = vec![0u8; cpu_slots];
        let slot_count = cpu_slots / 8;
        for cpu in 0..slot_count {
            let marker = u8::try_from(cpu + 1).expect("cpu marker");
            input[cpu * 8..(cpu + 1) * 8].fill(marker);
        }
        let upd = map_update_attr(
            fd,
            ptr_u64(key.as_ptr()),
            ptr_u64(input.as_ptr()),
            abi::BPF_ANY,
        );
        assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);
        let mut out = vec![0u8; cpu_slots];
        let look = map_lookup_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));
        assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &look), 0);
        assert_eq!(out, input, "Per-CPU lookup 必须返回全部 CPU 槽");

        let noexist = map_update_attr(
            fd,
            ptr_u64(key.as_ptr()),
            ptr_u64(input.as_ptr()),
            abi::BPF_NOEXIST,
        );
        assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &noexist), -17);
        let exist = map_update_attr(
            fd,
            ptr_u64(key.as_ptr()),
            ptr_u64(input.as_ptr()),
            abi::BPF_EXIST,
        );
        assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &exist), 0);
        let invalid_flags = map_update_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(input.as_ptr()), 3);
        assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &invalid_flags), -22);

        let mut info = [0u8; abi::BPF_MAP_INFO_SIZE];
        let mut iattr = info_attr(fd, 104, ptr_u64(info.as_mut_ptr()));
        assert_eq!(syscall_mut(abi::BPF_OBJ_GET_INFO_BY_FD, &mut iattr), 0);
        assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_TYPE), expected_type);
        assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_KEY_SIZE), 4);
        assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_VALUE_SIZE), 8);
        assert_eq!(get_u32(&info, abi::BPF_MAP_INFO_MAX_ENTRIES), 4);

        let del = map_delete_attr(fd, ptr_u64(key.as_ptr()));
        assert_eq!(syscall(abi::BPF_MAP_DELETE_ELEM, &del), 0);
        let look_missing = map_lookup_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));
        assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &look_missing), -2);
        assert_eq!(close_syscall(i32::try_from(fd).expect("percpu fd")), Ok(0));
    }
}

/// `MapValuePtr` 测试程序前缀：取 map fd、栈上放 key、调用 `bpf_map_lookup_elem`.
fn map_lookup_prefix(fd_imm: i32) -> Vec<BpfInsn> {
    vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 1, 0, 0, fd_imm),
        BpfInsn::new(opcode::ST | opcode::W, 10, 0, -4, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
        BpfInsn::new(
            opcode::JMP | opcode::CALL,
            0,
            0,
            0,
            abi::BPF_FUNC_MAP_LOOKUP_ELEM.cast_signed(),
        ),
    ]
}

#[test]
fn prog_load_map_value_ptr_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-map-value-ptr");
    let license = b"GPL\0";

    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let map_fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("map fd");
    let key = [0u8; 4];
    let value = 5u64.to_le_bytes();
    let upd = map_update_attr(
        map_fd,
        ptr_u64(key.as_ptr()),
        ptr_u64(value.as_ptr()),
        abi::BPF_ANY,
    );
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);
    let fd_imm = i32::try_from(map_fd).expect("fd imm");

    // 正例: lookup -> null-check -> LDX/STX 边界内访问 -> 标量 EXIT.
    let mut good = map_lookup_prefix(fd_imm);
    good.extend([
        BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 4, 0),
        BpfInsn::new(opcode::LDX | opcode::DW | opcode::MEM, 1, 0, 0, 0),
        BpfInsn::new(opcode::STX | opcode::DW | opcode::MEM, 0, 1, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let good_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &good, license);
    let prog_fd = syscall(abi::BPF_PROG_LOAD, &good_attr);
    assert!(
        (3..=64).contains(&prog_fd),
        "合法 MapValuePtr 程序应通过验证, got {prog_fd}"
    );
    assert_eq!(
        close_syscall(i32::try_from(prog_fd).expect("prog fd")),
        Ok(0)
    );

    // 未做 null-check 直接 LDX.
    let mut unchecked = map_lookup_prefix(fd_imm);
    unchecked.extend([
        BpfInsn::new(opcode::LDX | opcode::DW | opcode::MEM, 1, 0, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let unchecked_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &unchecked, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &unchecked_attr), -22);

    // 越界读取 value_size=8 的尾部.
    let mut oob = map_lookup_prefix(fd_imm);
    oob.extend([
        BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 2, 0),
        BpfInsn::new(opcode::LDX | opcode::DW | opcode::MEM, 1, 0, 4, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let oob_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &oob, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &oob_attr), -22);

    // 保存旧指针 R6，再对同 map lookup 后旧指针失效.
    let mut stale = map_lookup_prefix(fd_imm);
    stale.extend([
        BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 7, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV | opcode::X, 6, 0, 0, 0),
    ]);
    stale.extend(map_lookup_prefix(fd_imm));
    stale.extend([
        BpfInsn::new(opcode::LDX | opcode::DW | opcode::MEM, 1, 6, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let stale_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &stale, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &stale_attr), -22);

    // 未知 map fd (关闭后) fail-closed.
    assert_eq!(close_syscall(i32::try_from(map_fd).expect("map fd")), Ok(0));
    let mut no_fd = map_lookup_prefix(fd_imm);
    no_fd.extend([
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let no_fd_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &no_fd, license);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &no_fd_attr), -22);
}

#[derive(Clone, Copy, Default)]
struct TestRunBuf {
    size_in: u32,
    size_out: u32,
    ptr_in: u64,
    ptr_out: u64,
}

#[derive(Clone, Copy, Default)]
struct TestRunAttr {
    prog_fd: u32,
    data: TestRunBuf,
    ctx: TestRunBuf,
    repeat: u32,
}

impl TestRunAttr {
    fn for_prog(prog_fd: u32) -> Self {
        Self {
            prog_fd,
            ..Self::default()
        }
    }

    fn build(&self) -> [u8; 72] {
        let mut attr = [0u8; 72];
        put_u32(&mut attr, abi::BPF_PROG_TEST_RUN_PROG_FD, self.prog_fd);
        put_u32(
            &mut attr,
            abi::BPF_PROG_TEST_RUN_DATA_SIZE_IN,
            self.data.size_in,
        );
        put_u32(
            &mut attr,
            abi::BPF_PROG_TEST_RUN_DATA_SIZE_OUT,
            self.data.size_out,
        );
        put_u64(&mut attr, abi::BPF_PROG_TEST_RUN_DATA_IN, self.data.ptr_in);
        put_u64(
            &mut attr,
            abi::BPF_PROG_TEST_RUN_DATA_OUT,
            self.data.ptr_out,
        );
        put_u32(
            &mut attr,
            abi::BPF_PROG_TEST_RUN_CTX_SIZE_IN,
            self.ctx.size_in,
        );
        put_u32(
            &mut attr,
            abi::BPF_PROG_TEST_RUN_CTX_SIZE_OUT,
            self.ctx.size_out,
        );
        put_u64(&mut attr, abi::BPF_PROG_TEST_RUN_CTX_IN, self.ctx.ptr_in);
        put_u64(&mut attr, abi::BPF_PROG_TEST_RUN_CTX_OUT, self.ctx.ptr_out);
        put_u32(&mut attr, abi::BPF_PROG_TEST_RUN_REPEAT, self.repeat);
        attr
    }
}

#[test]
fn bpf_prog_test_run_executes_and_reports_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-test-run");
    let license = b"GPL\0";

    // SocketFilter 读取 __sk_buff.len（偏移 0, u32）并返回作为 verdict.
    let len_prog = vec![
        BpfInsn::new(opcode::LDX | opcode::W | opcode::MEM, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let len_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &len_prog, license);
    let prog_fd = syscall(abi::BPF_PROG_LOAD, &len_attr);
    assert!((3..=64).contains(&prog_fd), "prog fd: {prog_fd}");
    let prog_fd = u32::try_from(prog_fd).expect("prog fd");

    let packet = [1u8, 2, 3, 4, 5];
    let mut data_out = [0u8; 8];
    let mut ctx_in = [0u8; abi::BPF_SKB_CTX_MIN_SIZE];
    let mut ctx_out = [0u8; abi::BPF_SKB_CTX_MIN_SIZE];
    // 用户提供的 ctx.len 被内核按实际报文长度覆盖; 其他字节保留.
    put_u32(&mut ctx_in, 0, 0xdead_beef);
    ctx_in[4] = 0x5a;
    let mut attr = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            size_out: 8,
            ptr_in: ptr_u64(packet.as_ptr()),
            ptr_out: ptr_u64(data_out.as_mut_ptr()),
        },
        ctx: TestRunBuf {
            size_in: u32::try_from(ctx_in.len()).expect("ctx len"),
            size_out: u32::try_from(ctx_out.len()).expect("ctx out len"),
            ptr_in: ptr_u64(ctx_in.as_ptr()),
            ptr_out: ptr_u64(ctx_out.as_mut_ptr()),
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut attr), 0);
    assert_eq!(get_u32(&attr, abi::BPF_PROG_TEST_RUN_RETVAL), 5);
    assert_eq!(get_u32(&attr, abi::BPF_PROG_TEST_RUN_DATA_SIZE_OUT), 5);
    assert_eq!(&data_out[..5], &packet);
    assert_eq!(
        get_u32(&attr, abi::BPF_PROG_TEST_RUN_CTX_SIZE_OUT),
        u32::try_from(abi::BPF_SKB_CTX_MIN_SIZE).expect("ctx size")
    );
    assert_eq!(get_u32(&ctx_out, 0), 5, "ctx_out.len 必须回写实际报文长度");
    assert_eq!(ctx_out[4], 0x5a, "ctx 保留用户非 len 字段");

    // 无 data_out 时 data_size_out 回写 0.
    let mut no_out = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut no_out), 0);
    assert_eq!(get_u32(&no_out, abi::BPF_PROG_TEST_RUN_DATA_SIZE_OUT), 0);
    assert_eq!(get_u32(&no_out, abi::BPF_PROG_TEST_RUN_RETVAL), 5);
    assert_eq!(
        close_syscall(i32::try_from(prog_fd).expect("prog fd")),
        Ok(0)
    );
}

#[test]
fn bpf_prog_test_run_fail_closed_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-test-run-errors");
    let license = b"GPL\0";
    let prog = vec![
        BpfInsn::new(opcode::LDX | opcode::W | opcode::MEM, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let load_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &prog, license);
    let prog_fd = u32::try_from(syscall(abi::BPF_PROG_LOAD, &load_attr)).expect("prog fd");
    let packet = [1u8, 2, 3, 4, 5];
    let mut data_out = [0u8; 8];

    // 输出容量不足: ENOSPC.
    let mut small = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            size_out: 4,
            ptr_in: ptr_u64(packet.as_ptr()),
            ptr_out: ptr_u64(data_out.as_mut_ptr()),
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut small), -28);

    // repeat>1 首期显式 EOPNOTSUPP; 非法 ctx 长度 EINVAL.
    let mut repeat = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        repeat: 2,
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut repeat), -95);
    let mut bad_ctx = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        ctx: TestRunBuf {
            size_in: 4,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut bad_ctx), -22);

    // 关闭 prog fd 后不可再执行.
    assert_eq!(
        close_syscall(i32::try_from(prog_fd).expect("prog fd")),
        Ok(0)
    );
    let mut closed = TestRunAttr {
        data: TestRunBuf {
            size_in: 5,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut closed), -9);
}

#[test]
fn bpf_prog_test_run_pid_tgid_helper() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let proc = TestProc::new("bpf-test-run-pid");
    let license = b"GPL\0";

    // bpf_get_current_pid_tgid: 返回 (tgid<<32)|pid；分别取低 32 位 PID
    // 与右移 32 位后的 TGID（retval 为 u32，无法一次装下完整 u64）.
    let pid_prog = vec![
        BpfInsn::new(
            opcode::JMP | opcode::CALL,
            0,
            0,
            0,
            abi::BPF_FUNC_GET_CURRENT_PID_TGID.cast_signed(),
        ),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let pid_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &pid_prog, license);
    let pid_fd = syscall(abi::BPF_PROG_LOAD, &pid_attr);
    assert!((3..=64).contains(&pid_fd), "pid prog fd: {pid_fd}");
    let pid_fd = u32::try_from(pid_fd).expect("pid fd");
    let mut pid_run = TestRunAttr::for_prog(pid_fd).build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut pid_run), 0);
    assert_eq!(
        get_u32(&pid_run, abi::BPF_PROG_TEST_RUN_RETVAL),
        proc.pid,
        "bpf_get_current_pid_tgid 低 32 位必须是当前 PID"
    );
    assert_eq!(close_syscall(i32::try_from(pid_fd).expect("pid fd")), Ok(0));

    let tgid_prog = vec![
        BpfInsn::new(
            opcode::JMP | opcode::CALL,
            0,
            0,
            0,
            abi::BPF_FUNC_GET_CURRENT_PID_TGID.cast_signed(),
        ),
        BpfInsn::new(opcode::ALU64 | opcode::RSH, 0, 0, 0, 32),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let tgid_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &tgid_prog, license);
    let tgid_fd = syscall(abi::BPF_PROG_LOAD, &tgid_attr);
    assert!((3..=64).contains(&tgid_fd), "tgid prog fd: {tgid_fd}");
    let tgid_fd = u32::try_from(tgid_fd).expect("tgid fd");
    let mut tgid_run = TestRunAttr::for_prog(tgid_fd).build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut tgid_run), 0);
    assert_eq!(
        get_u32(&tgid_run, abi::BPF_PROG_TEST_RUN_RETVAL),
        proc.pid,
        "单线程测试进程的 TGID 应与 PID 相同"
    );
    assert_eq!(
        close_syscall(i32::try_from(tgid_fd).expect("tgid fd")),
        Ok(0)
    );
}

#[test]
fn bpf_prog_test_run_pins_maps_after_fd_close() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-test-run-map");
    let license = b"GPL\0";

    let attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let map_fd = u32::try_from(syscall(abi::BPF_MAP_CREATE, &attr)).expect("map fd");
    let key = [0u8; 4];
    let value = 42u32.to_ne_bytes();
    let upd = map_update_attr(
        map_fd,
        ptr_u64(key.as_ptr()),
        ptr_u64(value.as_ptr()),
        abi::BPF_ANY,
    );
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);
    let fd_imm = i32::try_from(map_fd).expect("fd imm");

    let mut prog = map_lookup_prefix(fd_imm);
    prog.extend([
        BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 2, 0),
        BpfInsn::new(opcode::LDX | opcode::W | opcode::MEM, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let prog_attr = prog_load_attr(abi::BPF_PROG_TYPE_SOCKET_FILTER, &prog, license);
    let prog_fd = syscall(abi::BPF_PROG_LOAD, &prog_attr);
    assert!((3..=64).contains(&prog_fd), "prog fd: {prog_fd}");
    let prog_fd = u32::try_from(prog_fd).expect("prog fd");

    // 关闭 map fd, 程序仍应通过加载期钉住的 Arc 访问同一个 map.
    assert_eq!(close_syscall(i32::try_from(map_fd).expect("map fd")), Ok(0));
    let packet = [0u8; 4];
    let mut run = TestRunAttr {
        data: TestRunBuf {
            size_in: 4,
            ptr_in: ptr_u64(packet.as_ptr()),
            ..TestRunBuf::default()
        },
        ..TestRunAttr::for_prog(prog_fd)
    }
    .build();
    assert_eq!(syscall_mut(abi::BPF_PROG_TEST_RUN, &mut run), 0);
    assert_eq!(get_u32(&run, abi::BPF_PROG_TEST_RUN_RETVAL), 42);
    assert_eq!(
        close_syscall(i32::try_from(prog_fd).expect("prog fd")),
        Ok(0)
    );
}

#[test]
fn uds_socket_filter_applies_to_dgram_stream_and_detach() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-uds-filter");
    let license = b"GPL\0";
    let load = |insns: Vec<BpfInsn>| {
        ebpf::subsystem()
            .prog_load(
                edgine::kernel::functions::debug::ebpf::BpfProgType::SocketFilter,
                insns,
                license.to_vec(),
                [0u8; 16],
            )
            .expect("load uds filter prog")
    };
    let drop = load(vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let trunc2 = load(vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 2),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    let accept = load(vec![
        BpfInsn::new(opcode::LDX | opcode::W | opcode::MEM, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ]);
    unix::uds_reset_for_test();
    let (tx, rx) = unix::uds_socketpair(unix::UnixSockType::Dgram).expect("dgram pair");
    unix::uds_attach_bpf(rx, drop.clone()).expect("attach drop");
    assert_eq!(unix::uds_send_connected(tx, b"dropme"), Ok(6));
    let mut buf = [0u8; 16];
    assert_eq!(unix::uds_recvfrom(rx, &mut buf), Err(unix::UdsError::Again));
    unix::uds_attach_bpf(rx, trunc2).expect("replace trunc2");
    assert_eq!(unix::uds_send_connected(tx, b"abcdef"), Ok(6));
    assert_eq!(unix::uds_recvfrom(rx, &mut buf), Ok(2));
    assert_eq!(&buf[..2], b"ab");
    unix::uds_detach_bpf(rx).expect("detach");
    assert_eq!(unix::uds_send_connected(tx, b"xyz"), Ok(3));
    assert_eq!(unix::uds_recvfrom(rx, &mut buf), Ok(3));
    assert_eq!(&buf[..3], b"xyz");
    let (a, b) = unix::uds_socketpair(unix::UnixSockType::Stream).expect("stream pair");
    unix::uds_attach_bpf(b, drop).expect("attach stream drop");
    assert_eq!(unix::uds_send(a, b"drop-stream"), Ok(11));
    assert_eq!(unix::uds_recv(b, &mut buf), Err(unix::UdsError::Again));
    unix::uds_attach_bpf(b, accept).expect("attach stream accept");
    assert_eq!(unix::uds_send(a, b"hello"), Ok(5));
    assert_eq!(unix::uds_recv(b, &mut buf), Ok(5));
    assert_eq!(&buf[..5], b"hello");
    for idx in [tx, rx, a, b] {
        unix::uds_free(idx).expect("free uds slot");
    }
}

#[test]
fn socket_file_attaches_filters_and_filters_packets() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-socket-file");
    let license = b"GPL\0";

    let accept_prog = vec![
        BpfInsn::new(opcode::LDX | opcode::W | opcode::MEM, 0, 1, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let accept = ebpf::subsystem()
        .prog_load(
            edgine::kernel::functions::debug::ebpf::BpfProgType::SocketFilter,
            accept_prog,
            license.to_vec(),
            [0u8; 16],
        )
        .expect("load accept prog");
    let drop_prog = vec![
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let drop = ebpf::subsystem()
        .prog_load(
            edgine::kernel::functions::debug::ebpf::BpfProgType::SocketFilter,
            drop_prog,
            license.to_vec(),
            [0u8; 16],
        )
        .expect("load drop prog");

    let file = SocketFile::new(0);
    let packet = [9u8, 8, 7, 6, 5, 4, 3];
    assert_eq!(file.apply_bpf_filter(&packet), Ok(Some(packet.len())));
    assert!(!file.has_bpf_filter());

    file.attach_bpf(accept).expect("attach accept");
    assert!(file.has_bpf_filter());
    assert_eq!(file.apply_bpf_filter(&packet), Ok(Some(packet.len())));

    file.attach_bpf(drop).expect("replace with drop");
    assert_eq!(file.apply_bpf_filter(&packet), Ok(None));

    file.detach_bpf();
    file.detach_bpf();
    assert!(!file.has_bpf_filter());
    assert_eq!(file.apply_bpf_filter(&packet), Ok(Some(packet.len())));
}

#[test]
fn prog_load_writes_verifier_log_on_failure_and_success() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-prog-log");
    let license = b"GPL\0";

    // 验证失败：错误文案完整写入 log_buf，NUL 结尾且不越界覆盖哨兵字节.
    let bad = vec![BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0)];
    let fail_log = [0xAAu8; 128];
    let fail_attr = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &bad,
        license,
        abi::BPF_LOG_LEVEL1,
        128,
        ptr_u64(fail_log.as_ptr()),
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &fail_attr), -22);
    let fail_msg = log_cstr(&fail_log);
    assert_eq!(fail_msg, b"program must end with EXIT");
    assert!(fail_log[fail_msg.len() + 1..].iter().all(|&b| b == 0xAA));

    // 日志缓冲不足：截断到 size-1 字节并保证末字节 NUL，其余哨兵不变.
    let short_log = [0xAAu8; 16];
    let short_attr = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &bad,
        license,
        abi::BPF_LOG_LEVEL1,
        8,
        ptr_u64(short_log.as_ptr()),
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &short_attr), -22);
    assert_eq!(&short_log[..7], b"program");
    assert_eq!(short_log[7], 0);
    assert!(short_log[8..].iter().all(|&b| b == 0xAA));

    // 验证成功：写入确定性摘要日志并返回可用 fd.
    let good = valid_insns();
    let ok_log = [0u8; 64];
    let ok_attr = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &good,
        license,
        abi::BPF_LOG_LEVEL1,
        64,
        ptr_u64(ok_log.as_ptr()),
    );
    let fd = syscall(abi::BPF_PROG_LOAD, &ok_attr);
    assert!((3..=64).contains(&fd), "PROG_LOAD 应返回 fd, got {fd}");
    assert_eq!(log_cstr(&ok_log), b"verified: insns=2\n");
    assert_eq!(close_syscall(i32::try_from(fd).expect("prog fd")), Ok(0));

    // 非法用户日志指针必须 EFAULT，不得安装 fd 或静默吞掉日志写入失败.
    let bad_ptr_attr = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &good,
        license,
        abi::BPF_LOG_LEVEL1,
        64,
        0xffff_ffff_ffff_ffffu64,
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &bad_ptr_attr), -14);
}

#[test]
fn prog_load_log_request_fail_closed_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_bpf_once();
    let _proc = TestProc::new("bpf-prog-log-errors");
    let insns = valid_insns();
    let license = b"GPL\0";
    let log = [0u8; 64];
    let log_ptr = ptr_u64(log.as_ptr());

    // 未实现的 Linux 日志级别/标志位显式 EOPNOTSUPP.
    for level in [
        abi::BPF_LOG_LEVEL2,
        abi::BPF_LOG_STATS,
        abi::BPF_LOG_FIXED,
        abi::BPF_LOG_LEVEL1 | abi::BPF_LOG_FIXED,
    ] {
        let attr = prog_load_attr_logged(
            abi::BPF_PROG_TYPE_SOCKET_FILTER,
            &insns,
            license,
            level,
            u32::try_from(log.len()).expect("log len"),
            log_ptr,
        );
        assert_eq!(syscall(abi::BPF_PROG_LOAD, &attr), -95, "level={level}");
    }

    // log_level=0 却带日志缓冲字段、level1 缺 log_size/log_buf、未知位均 EINVAL.
    let inconsistent = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &insns,
        license,
        0,
        64,
        log_ptr,
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &inconsistent), -22);
    let missing_size = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &insns,
        license,
        1,
        0,
        log_ptr,
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &missing_size), -22);
    let missing_buf =
        prog_load_attr_logged(abi::BPF_PROG_TYPE_SOCKET_FILTER, &insns, license, 1, 64, 0);
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &missing_buf), -22);
    let unknown_bit = prog_load_attr_logged(
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
        &insns,
        license,
        0x10,
        64,
        log_ptr,
    );
    assert_eq!(syscall(abi::BPF_PROG_LOAD, &unknown_bit), -22);
}
