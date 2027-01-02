//! BPF-7..BPF-11 用户态探针：map/prog 创建与执行 → 日志 → `BPF_OBJ_PIN/GET` →
//! bpffs 挂载/unpin → UDS `SCM_RIGHTS` 跨进程共享与接收方权限门 →
//! BPF-10 bpffs 文件视图/访问模式 → BPF-11 UDS socket filter/分散 iov/`SCM_RIGHTS` 顺序.
//!
//! 只在 QEMU 测试腿注入 `bpf-probe` 标记时运行，输出 `[BPF] PASS` / `[BPF] FAIL`
//! 供门禁脚本判定；探针失败不 panic、不终止 init-test 后续回收流程.

use crate::{print, print_char, print_dec};
use userlib::sys::bpf::{self, bpf_syscall};
use userlib::sys::{
    Iovec, Msghdr, SO_ATTACH_BPF, SO_DETACH_BPF, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, UserDirEntry,
    auth_create, auth_login, fork, fs_close, fs_mkdir, fs_mount, fs_open, fs_read, fs_readdir,
    fs_rmdir, fs_unlink, fs_write, lseek, proc_exit, proc_get_pwm, recv, recvmsg, sched_yield,
    send, setsockopt, socketpair, wait_pid_status_nohang,
};
use userlib::{line, println};

const PROBE_MAP_KEY_SIZE: u32 = 4;
const PROBE_MAP_VALUE_SIZE: u32 = 8;
const PROBE_MAP_MAX_ENTRIES: u32 = 4;

/// 一字一条的 `struct bpf_insn`（8 字节，原生序）.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProbeInsn {
    op: u8,
    regs: u8,
    off: i16,
    imm: i32,
}

impl ProbeInsn {
    const fn new(op: u8, imm: i32) -> Self {
        Self {
            op,
            regs: 0,
            off: 0,
            imm,
        }
    }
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

fn cstr(buf: &[u8]) -> Option<&[u8]> {
    let end = buf.iter().position(|&b| b == 0)?;
    Some(&buf[..end])
}

fn cstr_contains(buf: &[u8], needle: &[u8]) -> bool {
    let Some(text) = cstr(buf) else {
        return false;
    };
    if needle.is_empty() {
        return true;
    }
    text.windows(needle.len()).any(|w| w == needle)
}

fn cstr_starts_with(buf: &[u8], prefix: &[u8]) -> bool {
    cstr(buf).is_some_and(|text| text.starts_with(prefix))
}

/// 填充一条 `BPF_PROG_LOAD` attr（72 字节：覆盖到 `expected_attach_type`），
/// 同时启用 `BPF_LOG_LEVEL1` 并把 `log` 作为用户日志缓冲挂上.
fn fill_prog_load_attr(attr: &mut [u8; 72], insns: &[ProbeInsn], name: &[u8], log: &mut [u8]) {
    attr.fill(0);
    put_u32(
        attr,
        bpf::BPF_PROG_LOAD_PROG_TYPE,
        bpf::BPF_PROG_TYPE_SOCKET_FILTER,
    );
    put_u32(
        attr,
        bpf::BPF_PROG_LOAD_INSN_CNT,
        u32::try_from(insns.len()).unwrap_or(0),
    );
    put_u64(attr, bpf::BPF_PROG_LOAD_INSNS, insns.as_ptr() as u64);
    let license = b"GPL\0";
    put_u64(attr, bpf::BPF_PROG_LOAD_LICENSE, license.as_ptr() as u64);
    put_u32(attr, bpf::BPF_PROG_LOAD_LOG_LEVEL, bpf::BPF_LOG_LEVEL1);
    put_u32(
        attr,
        bpf::BPF_PROG_LOAD_LOG_SIZE,
        u32::try_from(log.len()).unwrap_or(0),
    );
    put_u64(attr, bpf::BPF_PROG_LOAD_LOG_BUF, log.as_mut_ptr() as u64);
    let n = name.len().min(bpf::BPF_OBJ_NAME_LEN);
    attr[bpf::BPF_PROG_LOAD_PROG_NAME..bpf::BPF_PROG_LOAD_PROG_NAME + n]
        .copy_from_slice(&name[..n]);
}

fn map_roundtrip(map_fd: i32) -> Result<(), &'static str> {
    let key = 7u32;
    let value = 0x1122_3344_5566_7788u64;
    let mut update = [0u8; 32];
    put_u32(
        &mut update,
        bpf::BPF_MAP_ELEM_MAP_FD,
        map_fd.cast_unsigned(),
    );
    put_u64(
        &mut update,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut update,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_ref(&value) as u64,
    );
    put_u64(&mut update, bpf::BPF_MAP_ELEM_FLAGS, bpf::BPF_ANY);
    if bpf_syscall(bpf::BPF_MAP_UPDATE_ELEM, &mut update) != 0 {
        return Err("map_update");
    }

    let mut out = 0u64;
    let mut lookup = [0u8; 24];
    put_u32(
        &mut lookup,
        bpf::BPF_MAP_ELEM_MAP_FD,
        map_fd.cast_unsigned(),
    );
    put_u64(
        &mut lookup,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut lookup,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_mut(&mut out) as u64,
    );
    if bpf_syscall(bpf::BPF_MAP_LOOKUP_ELEM, &mut lookup) != 0 {
        return Err("map_lookup");
    }
    if out != value {
        return Err("map_lookup_value");
    }
    Ok(())
}

fn reject_log_probe() -> Result<(), &'static str> {
    let bad_insns = [ProbeInsn::new(0xb7, 1)];
    let mut log = [0u8; 256];
    let mut attr = [0u8; 72];
    fill_prog_load_attr(&mut attr, &bad_insns, b"badprog", &mut log);
    let rc = bpf_syscall(bpf::BPF_PROG_LOAD, &mut attr);
    if rc != -22 {
        return Err("log_reject_errno");
    }
    if !cstr_contains(&log, b"EXIT") {
        return Err("log_reject_text");
    }
    Ok(())
}

fn load_prog_with_log(insns: &[ProbeInsn], name: &[u8]) -> Result<i32, &'static str> {
    let mut log = [0u8; 256];
    let mut attr = [0u8; 72];
    fill_prog_load_attr(&mut attr, insns, name, &mut log);
    let fd = bpf_syscall(bpf::BPF_PROG_LOAD, &mut attr);
    if fd < 3 {
        return Err("prog_load");
    }
    if !cstr_starts_with(&log, b"verified: insns=2\n") {
        return Err("log_success_text");
    }
    Ok(fd)
}

fn prog_info(fd: i32) -> Result<(), &'static str> {
    let mut info = [0u8; bpf::BPF_PROG_INFO_SIZE];
    let mut attr = [0u8; 24];
    put_u32(&mut attr, bpf::BPF_OBJ_GET_INFO_BPF_FD, fd.cast_unsigned());
    put_u32(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO_LEN,
        u32::try_from(info.len()).unwrap_or(0),
    );
    put_u64(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO,
        info.as_mut_ptr() as u64,
    );
    if bpf_syscall(bpf::BPF_OBJ_GET_INFO_BY_FD, &mut attr) != 0 {
        return Err("prog_info");
    }
    if get_u32(&info, bpf::BPF_PROG_INFO_TYPE) != bpf::BPF_PROG_TYPE_SOCKET_FILTER {
        return Err("prog_info_type");
    }
    let name_off = bpf::BPF_PROG_INFO_NAME;
    if &info[name_off..name_off + 7] != b"bpftest" {
        return Err("prog_info_name");
    }
    if !info[name_off + 7..name_off + bpf::BPF_OBJ_NAME_LEN]
        .iter()
        .all(|&b| b == 0)
    {
        return Err("prog_info_name_pad");
    }
    Ok(())
}

fn prog_info_after_close(fd: i32) -> bool {
    let mut info = [0u8; bpf::BPF_PROG_INFO_SIZE];
    let mut attr = [0u8; 24];
    put_u32(&mut attr, bpf::BPF_OBJ_GET_INFO_BPF_FD, fd.cast_unsigned());
    put_u32(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO_LEN,
        u32::try_from(info.len()).unwrap_or(0),
    );
    put_u64(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO,
        info.as_mut_ptr() as u64,
    );
    bpf_syscall(bpf::BPF_OBJ_GET_INFO_BY_FD, &mut attr) == -9
}

fn prog_test_run(fd: i32) -> Result<(), &'static str> {
    let packet = [0u8; 4];
    let mut attr = [0u8; 64];
    put_u32(
        &mut attr,
        bpf::BPF_PROG_TEST_RUN_PROG_FD,
        fd.cast_unsigned(),
    );
    put_u32(
        &mut attr,
        bpf::BPF_PROG_TEST_RUN_DATA_SIZE_IN,
        u32::try_from(packet.len()).unwrap_or(0),
    );
    put_u64(
        &mut attr,
        bpf::BPF_PROG_TEST_RUN_DATA_IN,
        packet.as_ptr() as u64,
    );
    if bpf_syscall(bpf::BPF_PROG_TEST_RUN, &mut attr) != 0 {
        return Err("prog_test_run");
    }
    if get_u32(&attr, bpf::BPF_PROG_TEST_RUN_RETVAL) != 1 {
        return Err("prog_test_run_retval");
    }
    Ok(())
}

fn run_inner(map_fd_slot: &mut i32, prog_fd_slot: &mut i32) -> Result<(), &'static str> {
    let mut map_attr = [0u8; 48];
    put_u32(
        &mut map_attr,
        bpf::BPF_MAP_CREATE_MAP_TYPE,
        bpf::BPF_MAP_TYPE_HASH,
    );
    put_u32(
        &mut map_attr,
        bpf::BPF_MAP_CREATE_KEY_SIZE,
        PROBE_MAP_KEY_SIZE,
    );
    put_u32(
        &mut map_attr,
        bpf::BPF_MAP_CREATE_VALUE_SIZE,
        PROBE_MAP_VALUE_SIZE,
    );
    put_u32(
        &mut map_attr,
        bpf::BPF_MAP_CREATE_MAX_ENTRIES,
        PROBE_MAP_MAX_ENTRIES,
    );
    let map_fd = bpf_syscall(bpf::BPF_MAP_CREATE, &mut map_attr);
    if map_fd < 3 {
        return Err("map_create");
    }
    *map_fd_slot = map_fd;
    map_roundtrip(map_fd)?;

    reject_log_probe()?;

    let good_insns = [ProbeInsn::new(0xb7, 1), ProbeInsn::new(0x95, 0)];
    let prog_fd = load_prog_with_log(&good_insns, b"bpftest")?;
    *prog_fd_slot = prog_fd;
    prog_info(prog_fd)?;
    prog_test_run(prog_fd)?;

    if fs_close(prog_fd) != 0 {
        return Err("prog_close");
    }
    *prog_fd_slot = -1;
    if !prog_info_after_close(prog_fd) {
        return Err("prog_info_after_close");
    }
    if fs_close(map_fd) != 0 {
        return Err("map_close");
    }
    *map_fd_slot = -1;
    Ok(())
}

/// 运行 BPF-7 全链探针；仅在自测标记存在时调用.
pub fn run(enabled: bool) {
    if !enabled {
        return;
    }
    let mut map_fd = -1;
    let mut prog_fd = -1;
    let result = run_inner(&mut map_fd, &mut prog_fd);
    if prog_fd >= 0 {
        let _ = fs_close(prog_fd);
    }
    if map_fd >= 0 {
        let _ = fs_close(map_fd);
    }
    match result {
        Ok(()) => {
            println("[BPF] PASS: create_load_execute_close_chain");
            run_bpf8();
        }
        Err(step) => line(|w| {
            w.s("[BPF] FAIL: ").s(step);
        }),
    }
}

// ============================================================================
// BPF-8: BPF_OBJ_PIN / BPF_OBJ_GET + bpffs + SCM_RIGHTS 跨进程传递
// ============================================================================

const BPF8_KEY: u32 = 7;
const BPF8_INIT_VALUE: u64 = 0x1122_3344_5566_7788;
const BPF8_CHILD_VALUE: u64 = 0x0bad_f00d_cafe_1234;
const BPF8_AF_UNIX: i32 = 1;
const BPF8_PATH_MAP: &[u8] = b"/sys/fs/bpf/bpf8/m8\0";
const BPF8_PATH_PROG: &[u8] = b"/sys/fs/bpf/bpf8/p8\0";
const BPF8_SECOND_DIR: &[u8] = b"/sys/fs/bpf2/bpf8\0";
const BPF8_SECOND_MAP: &[u8] = b"/sys/fs/bpf2/bpf8/m8\0";

fn map_create_probe(name: &[u8]) -> Option<i32> {
    let mut attr = [0u8; 48];
    put_u32(
        &mut attr,
        bpf::BPF_MAP_CREATE_MAP_TYPE,
        bpf::BPF_MAP_TYPE_HASH,
    );
    put_u32(&mut attr, bpf::BPF_MAP_CREATE_KEY_SIZE, PROBE_MAP_KEY_SIZE);
    put_u32(
        &mut attr,
        bpf::BPF_MAP_CREATE_VALUE_SIZE,
        PROBE_MAP_VALUE_SIZE,
    );
    put_u32(
        &mut attr,
        bpf::BPF_MAP_CREATE_MAX_ENTRIES,
        PROBE_MAP_MAX_ENTRIES,
    );
    let n = name.len().min(bpf::BPF_OBJ_NAME_LEN);
    attr[bpf::BPF_MAP_CREATE_MAP_NAME..bpf::BPF_MAP_CREATE_MAP_NAME + n]
        .copy_from_slice(&name[..n]);
    let fd = bpf_syscall(bpf::BPF_MAP_CREATE, &mut attr);
    (fd >= 3).then_some(fd)
}

fn map_set_value(map_fd: i32, key: u32, value: u64) -> bool {
    let mut attr = [0u8; 32];
    put_u32(&mut attr, bpf::BPF_MAP_ELEM_MAP_FD, map_fd.cast_unsigned());
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_ref(&value) as u64,
    );
    put_u64(&mut attr, bpf::BPF_MAP_ELEM_FLAGS, bpf::BPF_ANY);
    bpf_syscall(bpf::BPF_MAP_UPDATE_ELEM, &mut attr) == 0
}

fn map_get_value(map_fd: i32, key: u32) -> Option<u64> {
    let mut out = 0u64;
    let mut attr = [0u8; 24];
    put_u32(&mut attr, bpf::BPF_MAP_ELEM_MAP_FD, map_fd.cast_unsigned());
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_mut(&mut out) as u64,
    );
    (bpf_syscall(bpf::BPF_MAP_LOOKUP_ELEM, &mut attr) == 0).then_some(out)
}

fn map_info_id(fd: i32) -> Option<u32> {
    let mut info = [0u8; bpf::BPF_MAP_INFO_SIZE];
    let mut attr = [0u8; 16];
    put_u32(&mut attr, bpf::BPF_OBJ_GET_INFO_BPF_FD, fd.cast_unsigned());
    put_u32(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO_LEN,
        u32::try_from(info.len()).ok()?,
    );
    put_u64(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO,
        info.as_mut_ptr() as u64,
    );
    if bpf_syscall(bpf::BPF_OBJ_GET_INFO_BY_FD, &mut attr) != 0 {
        return None;
    }
    Some(get_u32(&info, bpf::BPF_MAP_INFO_ID))
}

fn prog_info_id(fd: i32) -> Option<u32> {
    let mut info = [0u8; bpf::BPF_PROG_INFO_SIZE];
    let mut attr = [0u8; 16];
    put_u32(&mut attr, bpf::BPF_OBJ_GET_INFO_BPF_FD, fd.cast_unsigned());
    put_u32(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO_LEN,
        u32::try_from(info.len()).ok()?,
    );
    put_u64(
        &mut attr,
        bpf::BPF_OBJ_GET_INFO_INFO,
        info.as_mut_ptr() as u64,
    );
    if bpf_syscall(bpf::BPF_OBJ_GET_INFO_BY_FD, &mut attr) != 0 {
        return None;
    }
    if get_u32(&info, bpf::BPF_PROG_INFO_TYPE) != bpf::BPF_PROG_TYPE_SOCKET_FILTER {
        return None;
    }
    Some(get_u32(&info, bpf::BPF_PROG_INFO_ID))
}

fn load_socket_filter_insns(name: &[u8], insns: &[ProbeInsn]) -> Option<i32> {
    let license = b"GPL\0";
    let mut attr = [0u8; 64];
    put_u32(
        &mut attr,
        bpf::BPF_PROG_LOAD_PROG_TYPE,
        bpf::BPF_PROG_TYPE_SOCKET_FILTER,
    );
    put_u32(
        &mut attr,
        bpf::BPF_PROG_LOAD_INSN_CNT,
        u32::try_from(insns.len()).ok()?,
    );
    put_u64(&mut attr, bpf::BPF_PROG_LOAD_INSNS, insns.as_ptr() as u64);
    put_u64(
        &mut attr,
        bpf::BPF_PROG_LOAD_LICENSE,
        license.as_ptr() as u64,
    );
    let n = name.len().min(bpf::BPF_OBJ_NAME_LEN);
    attr[bpf::BPF_PROG_LOAD_PROG_NAME..bpf::BPF_PROG_LOAD_PROG_NAME + n]
        .copy_from_slice(&name[..n]);
    let fd = bpf_syscall(bpf::BPF_PROG_LOAD, &mut attr);
    (fd >= 3).then_some(fd)
}

fn load_plain_socket_filter(name: &[u8]) -> Option<i32> {
    let insns = [ProbeInsn::new(0xb7, 1), ProbeInsn::new(0x95, 0)];
    load_socket_filter_insns(name, &insns)
}

fn load_verdict_socket_filter(name: &[u8], verdict: i32) -> Option<i32> {
    let insns = [ProbeInsn::new(0xb7, verdict), ProbeInsn::new(0x95, 0)];
    load_socket_filter_insns(name, &insns)
}

fn obj_pin_probe(path: &[u8], fd: i32) -> i32 {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, bpf::BPF_OBJ_PIN_PATHNAME, path.as_ptr() as u64);
    put_u32(&mut attr, bpf::BPF_OBJ_PIN_BPF_FD, fd.cast_unsigned());
    bpf_syscall(bpf::BPF_OBJ_PIN, &mut attr)
}

fn obj_get_probe(path: &[u8]) -> i32 {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, bpf::BPF_OBJ_GET_PATHNAME, path.as_ptr() as u64);
    bpf_syscall(bpf::BPF_OBJ_GET, &mut attr)
}

fn obj_get_probe_flags(path: &[u8], flags: u32) -> i32 {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, bpf::BPF_OBJ_GET_PATHNAME, path.as_ptr() as u64);
    put_u32(&mut attr, bpf::BPF_OBJ_GET_FILE_FLAGS, flags);
    bpf_syscall(bpf::BPF_OBJ_GET, &mut attr)
}

fn obj_pin_probe_flags(path: &[u8], fd: i32, flags: u32) -> i32 {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, bpf::BPF_OBJ_PIN_PATHNAME, path.as_ptr() as u64);
    put_u32(&mut attr, bpf::BPF_OBJ_PIN_BPF_FD, fd.cast_unsigned());
    put_u32(&mut attr, bpf::BPF_OBJ_PIN_FILE_FLAGS, flags);
    bpf_syscall(bpf::BPF_OBJ_PIN, &mut attr)
}

fn map_update_rc(map_fd: i32, key: u32, value: u64) -> i32 {
    let mut attr = [0u8; 32];
    put_u32(&mut attr, bpf::BPF_MAP_ELEM_MAP_FD, map_fd.cast_unsigned());
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_ref(&value) as u64,
    );
    put_u64(&mut attr, bpf::BPF_MAP_ELEM_FLAGS, bpf::BPF_ANY);
    bpf_syscall(bpf::BPF_MAP_UPDATE_ELEM, &mut attr)
}

fn map_lookup_rc(map_fd: i32, key: u32) -> i32 {
    let mut out = 0u64;
    let mut attr = [0u8; 24];
    put_u32(&mut attr, bpf::BPF_MAP_ELEM_MAP_FD, map_fd.cast_unsigned());
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_VALUE,
        core::ptr::from_mut(&mut out) as u64,
    );
    if bpf_syscall(bpf::BPF_MAP_LOOKUP_ELEM, &mut attr) != 0 {
        return -1;
    }
    0
}

fn map_delete_rc(map_fd: i32, key: u32) -> i32 {
    let mut attr = [0u8; 16];
    put_u32(&mut attr, bpf::BPF_MAP_ELEM_MAP_FD, map_fd.cast_unsigned());
    put_u64(
        &mut attr,
        bpf::BPF_MAP_ELEM_KEY,
        core::ptr::from_ref(&key) as u64,
    );
    bpf_syscall(bpf::BPF_MAP_DELETE_ELEM, &mut attr)
}

fn bytes_contain(buf: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && buf.windows(needle.len()).any(|w| w == needle)
}

/// BPF-10：bpffs 普通文件视图（目录 open/readdir、map 文件 read、写 fail-closed）.
fn bpffs_file_view_probe() -> Result<(), &'static str> {
    let dir_fd = fs_open(b"/sys/fs/bpf/bpf8\0", 0, 0);
    if dir_fd < 0 {
        return Err("bpf10_dir_open");
    }
    let mut seen_map = false;
    let mut seen_prog = false;
    loop {
        let mut entry = UserDirEntry {
            node: 0,
            file_type: 0,
            name: [0u8; 256],
        };
        let rc = fs_readdir(dir_fd, &mut entry);
        if rc <= 0 {
            break;
        }
        match cstr(&entry.name) {
            Some(b"m8") => seen_map = true,
            Some(b"p8") => seen_prog = true,
            _ => {}
        }
    }
    if fs_close(dir_fd) != 0 {
        return Err("bpf10_dir_close");
    }
    if !seen_map || !seen_prog {
        return Err("bpf10_readdir");
    }
    let view_fd = fs_open(BPF8_PATH_MAP, 0, 0);
    if view_fd < 0 {
        return Err("bpf10_view_open");
    }
    let mut buf = [0u8; 512];
    let n = fs_read(view_fd, &mut buf);
    if n <= 0 {
        return Err("bpf10_view_read");
    }
    let Ok(n) = usize::try_from(n) else {
        return Err("bpf10_view_len");
    };
    if !bytes_contain(&buf[..n], b"WARNING")
        || !bytes_contain(&buf[..n], b"key=07000000")
        || !bytes_contain(&buf[..n], b"value=8877665544332211")
    {
        return Err("bpf10_view_text");
    }
    if fs_write(view_fd, b"x") != -9 {
        return Err("bpf10_view_write_ebadf");
    }
    if lseek(view_fd, 0, 0) != 0 {
        return Err("bpf10_view_seek");
    }
    if fs_close(view_fd) != 0 {
        return Err("bpf10_view_close");
    }
    let write_fd = fs_open(BPF8_PATH_MAP, 1, 0);
    if write_fd < 0 {
        return Err("bpf10_write_open");
    }
    if fs_read(write_fd, &mut buf) != -9 || fs_write(write_fd, b"x") != -95 {
        return Err("bpf10_write_mode");
    }
    if fs_close(write_fd) != 0 {
        return Err("bpf10_write_close");
    }
    Ok(())
}

/// BPF-10：`BPF_OBJ_GET` 只读/只写访问模式与 `BPF_OBJ_PIN` flags fail-closed 语义.
fn bpf_obj_get_access_probe(map_fd: i32) -> Result<(), &'static str> {
    let ro_fd = obj_get_probe_flags(BPF8_PATH_MAP, bpf::BPF_F_RDONLY);
    if ro_fd < 3
        || map_get_value(ro_fd, BPF8_KEY) != Some(BPF8_INIT_VALUE)
        || map_update_rc(ro_fd, BPF8_KEY, BPF8_CHILD_VALUE) != -1
        || map_delete_rc(ro_fd, BPF8_KEY) != -1
    {
        return Err("bpf10_rdonly_fd");
    }
    if fs_close(ro_fd) != 0 {
        return Err("bpf10_rdonly_close");
    }
    let wo_fd = obj_get_probe_flags(BPF8_PATH_MAP, bpf::BPF_F_WRONLY);
    if wo_fd < 3
        || map_lookup_rc(wo_fd, BPF8_KEY) != -1
        || map_update_rc(wo_fd, BPF8_KEY, BPF8_INIT_VALUE) != 0
        || map_delete_rc(wo_fd, BPF8_KEY) != 0
    {
        return Err("bpf10_wronly_fd");
    }
    if fs_close(wo_fd) != 0 {
        return Err("bpf10_wronly_close");
    }
    if map_update_rc(map_fd, BPF8_KEY, BPF8_INIT_VALUE) != 0 {
        return Err("bpf10_restore");
    }
    let default_fd = obj_get_probe(BPF8_PATH_MAP);
    if default_fd < 3
        || map_get_value(default_fd, BPF8_KEY) != Some(BPF8_INIT_VALUE)
        || map_update_rc(default_fd, BPF8_KEY, BPF8_INIT_VALUE) != 0
    {
        return Err("bpf10_default_fd");
    }
    if fs_close(default_fd) != 0 {
        return Err("bpf10_default_close");
    }
    if obj_pin_probe_flags(BPF8_PATH_MAP, map_fd, bpf::BPF_F_RDONLY) != -22 {
        return Err("bpf10_pin_flags");
    }
    Ok(())
}

fn ensure_bpffs_probe_ready() -> Result<(), &'static str> {
    for (path, step) in [
        (&b"/sys\0"[..], "mkdir_sys"),
        (&b"/sys/fs\0"[..], "mkdir_sys_fs"),
        (&b"/sys/fs/bpf\0"[..], "mkdir_bpf"),
    ] {
        let rc = fs_mkdir(path);
        if rc != 0 && rc != -17 {
            return Err(step);
        }
    }
    if fs_mount(b"none\0", b"/sys/fs/bpf\0", b"bpffs\0", b"\0") != 0 {
        return Err("mount_bpffs");
    }
    let rc = fs_mkdir(b"/sys/fs/bpf/bpf8\0");
    if rc != 0 && rc != -17 {
        return Err("mkdir_bpf8");
    }
    Ok(())
}

/// 再挂一个独立 bpffs：用于验证每挂载独立 superblock 与目录/pin 表隔离.
fn ensure_second_bpffs_probe_ready() -> Result<(), &'static str> {
    let rc = fs_mkdir(b"/sys/fs/bpf2\0");
    if rc != 0 && rc != -17 {
        return Err("mkdir_bpf2");
    }
    if fs_mount(b"none\0", b"/sys/fs/bpf2\0", b"bpffs\0", b"\0") != 0 {
        return Err("mount_bpffs2");
    }
    let rc = fs_mkdir(BPF8_SECOND_DIR);
    if rc != 0 && rc != -17 {
        return Err("mkdir_bpf8_second");
    }
    Ok(())
}

/// `SCM_RIGHTS` 发现路径负控制：非法 fd 发送失败不污染队列；控制缓冲截断时
/// BPF fd 不交付且原 fd 保持有效.
fn scm_negative_probe(map_fd: i32, expected_id: u32) -> Result<(), &'static str> {
    let mut sv = [0i32; 2];
    if socketpair(BPF8_AF_UNIX, SOCK_STREAM, 0, &mut sv) != 0 {
        return Err("scm_neg_socketpair");
    }
    if crate::gfx4_send_fd(sv[0], b'X', -1) != -9 {
        return Err("scm_neg_badfd");
    }
    if crate::gfx4_send_fd(sv[0], b'V', map_fd) != 1 {
        return Err("scm_neg_send");
    }
    let mut ctrl = [0u8; 20];
    let got = crate::gfx4_recv_fd(sv[1], &mut ctrl, 20, 0);
    if got.rc != 1 || got.byte != b'V' || got.ctrunc || got.control_len < 20 {
        return Err("scm_neg_recv");
    }
    let Some(rfd) = got.fd else {
        return Err("scm_neg_nofd");
    };
    if map_info_id(rfd) != Some(expected_id) {
        return Err("scm_neg_info");
    }
    if fs_close(rfd) != 0 {
        return Err("scm_neg_close");
    }
    let mut drain = [0u8; 1];
    if userlib::sys::recv(sv[1], drain.as_mut_ptr(), 1, 0) != -11 {
        return Err("scm_neg_dirty");
    }
    if crate::gfx4_send_fd(sv[0], b'T', map_fd) != 1 {
        return Err("scm_neg_trunc_send");
    }
    let mut small = [0u8; 8];
    let trunc = crate::gfx4_recv_fd(sv[1], &mut small, 8, 0);
    if trunc.rc != 1 || trunc.byte != b'T' || !trunc.ctrunc || trunc.fd.is_some() {
        return Err("scm_neg_trunc");
    }
    if map_info_id(map_fd) != Some(expected_id) {
        return Err("scm_neg_orig_fd");
    }
    let _ = fs_close(sv[0]);
    let _ = fs_close(sv[1]);
    Ok(())
}

/// 子进程：接收 BPF map fd，校验共享对象、写入新值，再把自身 PWM 改为无能力
/// 身份确认接收到的 fd 仍受 `SYSTEM_CAP_BPF` 权限门约束.
fn bpf8_scm_child(parent_sock: i32, sock: i32, expected_id: u32) -> i32 {
    let _ = fs_close(parent_sock);
    let mut ctrl = [0u8; 20];
    let mut spins = 0u32;
    let got = loop {
        let current = crate::gfx4_recv_fd(sock, &mut ctrl, 20, 0);
        if current.rc != -11 || spins > 100_000 {
            break current;
        }
        spins += 1;
        sched_yield();
    };
    if got.rc != 1 || got.byte != b'B' || got.ctrunc || got.control_len < 20 {
        return 11;
    }
    let Some(rfd) = got.fd else {
        return 12;
    };
    if rfd < 3 {
        return 13;
    }
    if map_info_id(rfd) != Some(expected_id) {
        return 14;
    }
    if map_get_value(rfd, BPF8_KEY) != Some(BPF8_INIT_VALUE) {
        return 15;
    }
    if !map_set_value(rfd, BPF8_KEY, BPF8_CHILD_VALUE) {
        return 16;
    }
    // 创建无 SYSTEM_CAP_BPF 的普通身份并登录：即使已收到 BPF fd，调用仍必须 EPERM.
    let created = auth_create(b"bpf8-pass\0", b"bpf8-user\0");
    if created <= 0 {
        return 17;
    }
    let logged = auth_login(b"bpf8-user\0", b"bpf8-pass\0");
    if logged != created || proc_get_pwm() != created.cast_unsigned() {
        return 18;
    }
    let mut probe = [0u8; 16];
    put_u32(
        &mut probe,
        bpf::BPF_OBJ_GET_INFO_BPF_FD,
        rfd.cast_unsigned(),
    );
    if bpf_syscall(bpf::BPF_OBJ_GET_INFO_BY_FD, &mut probe) != -1 {
        return 19;
    }
    if fs_close(rfd) != 0 {
        return 20;
    }
    let _ = fs_close(sock);
    0
}

/// 第二 bpffs 挂载实例独立：同路径尚不存在，且把同一 map 再 pin 到第二实例.
fn pin_map_to_second_bpffs(map_fd: i32) -> Result<(), &'static str> {
    if obj_get_probe(BPF8_SECOND_MAP) != -2 {
        return Err("bpf8_second_mount_leak");
    }
    if obj_pin_probe(BPF8_SECOND_MAP, map_fd) != 0 {
        return Err("bpf8_pin_second");
    }
    Ok(())
}

/// 第一实例 unpin 不影响第二实例 pin；第二实例按自己的路径重建 fd 并验证回收.
fn verify_and_cleanup_second_bpffs(map_identifier: u32) -> Result<(), &'static str> {
    let got_second = obj_get_probe(BPF8_SECOND_MAP);
    if got_second < 3 {
        return Err("bpf8_get_second");
    }
    if map_info_id(got_second) != Some(map_identifier) {
        return Err("bpf8_get_second_id");
    }
    if fs_close(got_second) != 0 {
        return Err("bpf8_close_second");
    }
    if fs_unlink(BPF8_SECOND_MAP) != 0 {
        return Err("bpf8_unlink_second");
    }
    if obj_get_probe(BPF8_SECOND_MAP) != -2 {
        return Err("bpf8_get_second_after_unlink");
    }
    Ok(())
}

fn bpf8_run_inner() -> Result<(), &'static str> {
    ensure_bpffs_probe_ready()?;
    ensure_second_bpffs_probe_ready()?;

    let map_fd = map_create_probe(b"pin8_map").ok_or("bpf8_map_create")?;
    let map_identifier = map_info_id(map_fd).ok_or("bpf8_map_info")?;
    if !map_set_value(map_fd, BPF8_KEY, BPF8_INIT_VALUE) {
        return Err("bpf8_map_init");
    }
    let prog_fd = load_plain_socket_filter(b"pin8_prog").ok_or("bpf8_prog_load")?;
    let prog_identifier = prog_info_id(prog_fd).ok_or("bpf8_prog_info")?;

    if obj_pin_probe(BPF8_PATH_MAP, map_fd) != 0 {
        return Err("bpf8_pin_map");
    }
    if obj_pin_probe(BPF8_PATH_MAP, map_fd) != -17 {
        return Err("bpf8_pin_eexist");
    }
    if obj_pin_probe(BPF8_PATH_PROG, prog_fd) != 0 {
        return Err("bpf8_pin_prog");
    }
    if fs_close(prog_fd) != 0 {
        return Err("bpf8_close_prog");
    }
    bpffs_file_view_probe()?;
    bpf_obj_get_access_probe(map_fd)?;
    pin_map_to_second_bpffs(map_fd)?;

    scm_negative_probe(map_fd, map_identifier)?;

    let mut sv = [0i32; 2];
    if socketpair(BPF8_AF_UNIX, SOCK_STREAM, 0, &mut sv) != 0 {
        return Err("bpf8_socketpair");
    }
    if crate::gfx4_send_fd(sv[0], b'B', map_fd) != 1 {
        return Err("bpf8_send_fd");
    }
    if fs_close(map_fd) != 0 {
        return Err("bpf8_close_parent_map");
    }
    let child = fork();
    if child == 0 {
        let rc = bpf8_scm_child(sv[0], sv[1], map_identifier);
        if rc != 0 {
            print("[BPF8] child rc=");
            print_dec(i64::from(rc));
            print_char(b'\n');
        }
        proc_exit(if rc == 0 { 0 } else { rc });
    }
    let child_pid = i32::try_from(child).map_err(|_| "bpf8_fork_conv")?;
    let _ = fs_close(sv[1]);
    let mut status = -1i32;
    let mut waited = 0u64;
    loop {
        let w = wait_pid_status_nohang(child_pid, &mut status);
        if w == i64::from(child_pid) {
            break;
        }
        if w < 0 {
            return Err("bpf8_wait_child");
        }
        waited += 1;
        if waited > 2_000_000 {
            return Err("bpf8_wait_timeout");
        }
        sched_yield();
    }
    if status != 0 {
        return Err("bpf8_child_status");
    }
    let _ = fs_close(sv[0]);

    // 父端原 map fd 已关闭；从 bpffs 重新 GET，必须看到子进程写入的共享新值.
    let got_map = obj_get_probe(BPF8_PATH_MAP);
    if got_map < 3 {
        return Err("bpf8_get_map");
    }
    if map_info_id(got_map) != Some(map_identifier) {
        return Err("bpf8_get_map_id");
    }
    if map_get_value(got_map, BPF8_KEY) != Some(BPF8_CHILD_VALUE) {
        return Err("bpf8_shared_value");
    }

    let got_prog = obj_get_probe(BPF8_PATH_PROG);
    if got_prog < 3 {
        return Err("bpf8_get_prog");
    }
    if prog_info_id(got_prog) != Some(prog_identifier) {
        return Err("bpf8_get_prog_id");
    }
    prog_test_run(got_prog).map_err(|_| "bpf8_get_prog_run")?;

    if fs_close(got_map) != 0 || fs_close(got_prog) != 0 {
        return Err("bpf8_close_got");
    }
    if fs_unlink(BPF8_PATH_MAP) != 0 || fs_unlink(BPF8_PATH_PROG) != 0 {
        return Err("bpf8_unlink");
    }
    if obj_get_probe(BPF8_PATH_MAP) != -2 || obj_get_probe(BPF8_PATH_PROG) != -2 {
        return Err("bpf8_get_after_unlink");
    }
    // 第一实例 unpin 不影响第二实例 pin；第二实例按自己的路径重建 fd.
    verify_and_cleanup_second_bpffs(map_identifier)?;
    if fs_rmdir(b"/sys/fs/bpf/bpf8\0") != 0 || fs_rmdir(BPF8_SECOND_DIR) != 0 {
        return Err("bpf8_rmdir");
    }
    Ok(())
}

/// 运行 BPF-8 探针；仅在 BPF-7 链路成功后调用.
fn run_bpf8() {
    match bpf8_run_inner() {
        Ok(()) => {
            println("[BPF] PASS: obj_pin_get_scm_rights");
            run_bpf11();
        }
        Err(step) => line(|w| {
            w.s("[BPF] FAIL: ").s(step);
        }),
    }
}

/// BPF-11: UDS socket filter 接收路径与 `SCM_RIGHTS` 过滤先后语义.
fn attach_filter_prog(sock: i32, optname: i32, prog: i32) -> i32 {
    let val = prog;
    setsockopt(sock, SOL_SOCKET, optname, (&raw const val).cast::<u8>(), 4)
}

fn recvmsg_two_iov_expect_ab(sock: i32) -> Result<(), &'static str> {
    let mut first = [0u8; 1];
    let mut second = [0u8; 4];
    let mut iov = [
        Iovec {
            iov_base: first.as_mut_ptr(),
            iov_len: first.len(),
        },
        Iovec {
            iov_base: core::ptr::null_mut(),
            iov_len: 0,
        },
        Iovec {
            iov_base: second.as_mut_ptr(),
            iov_len: second.len(),
        },
    ];
    let mut msg = Msghdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        msg_iov: iov.as_mut_ptr(),
        msg_iovlen: iov.len(),
        msg_control: core::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: 0,
    };
    let rc = recvmsg(sock, &raw mut msg, 0);
    if rc != 2 || first[0] != b'a' || second[0] != b'b' {
        return Err("uds_filter_recvmsg_iov");
    }
    Ok(())
}

fn uds_filter_dgram_probe(drop: i32, trunc2: i32) -> Result<(), &'static str> {
    let mut sv = [0i32; 2];
    if socketpair(1, SOCK_DGRAM, 0, &mut sv) != 0 {
        return Err("uds_filter_dgram_socketpair");
    }
    if attach_filter_prog(sv[1], SO_ATTACH_BPF, drop) != 0 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_attach_drop");
    }
    if send(sv[0], b"dropme".as_ptr(), 6, 0) != 6 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_drop_send");
    }
    let mut buf = [0u8; 16];
    if recv(sv[1], buf.as_mut_ptr(), buf.len(), 0) != -11 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_drop_recv");
    }
    if attach_filter_prog(sv[1], SO_ATTACH_BPF, trunc2) != 0 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_attach_trunc2");
    }
    if send(sv[0], b"abcdef".as_ptr(), 6, 0) != 6 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_trunc_send");
    }
    if recvmsg_two_iov_expect_ab(sv[1]).is_err() {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_recvmsg_iov");
    }
    if attach_filter_prog(sv[1], SO_DETACH_BPF, 0) != 0 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_detach");
    }
    if send(sv[0], b"xyz".as_ptr(), 3, 0) != 3 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_detach_send");
    }
    let n = recv(sv[1], buf.as_mut_ptr(), buf.len(), 0);
    let _ = fs_close(sv[0]);
    let _ = fs_close(sv[1]);
    if n != 3 || &buf[..3] != b"xyz" {
        return Err("uds_filter_detach_recv");
    }
    Ok(())
}

fn uds_filter_scm_probe(drop: i32, accept: i32) -> Result<(), &'static str> {
    let mut sv = [0i32; 2];
    if socketpair(1, SOCK_STREAM, 0, &mut sv) != 0 {
        return Err("uds_filter_scm_socketpair");
    }
    if attach_filter_prog(sv[1], SO_ATTACH_BPF, drop) != 0 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_scm_attach_drop");
    }
    if crate::gfx4_send_fd(sv[0], b'F', accept) != 1 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_scm_send_drop");
    }
    let mut ctrl = [0u8; 20];
    let ctrl_cap = ctrl.len();
    let dropped = crate::gfx4_recv_fd(sv[1], &mut ctrl, ctrl_cap, 0);
    if dropped.rc != -11 || dropped.fd.is_some() {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_scm_drop");
    }
    if attach_filter_prog(sv[1], SO_DETACH_BPF, 0) != 0 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_scm_detach");
    }
    if crate::gfx4_send_fd(sv[0], b'G', accept) != 1 {
        let _ = fs_close(sv[0]);
        let _ = fs_close(sv[1]);
        return Err("uds_filter_scm_send_accept");
    }
    let got = crate::gfx4_recv_fd(sv[1], &mut ctrl, ctrl_cap, 0);
    let _ = fs_close(sv[0]);
    let _ = fs_close(sv[1]);
    let Some(got_fd) = got.fd else {
        return Err("uds_filter_scm_accept_fd");
    };
    let _ = fs_close(got_fd);
    if got.rc != 1 || got.byte != b'G' {
        return Err("uds_filter_scm_accept");
    }
    Ok(())
}

fn bpf11_run_inner() -> Result<(), &'static str> {
    let drop = load_verdict_socket_filter(b"uds_drop", 0).ok_or("uds_filter_drop_load")?;
    let trunc2 = load_verdict_socket_filter(b"uds_trunc2", 2).ok_or("uds_filter_trunc_load")?;
    let accept = load_verdict_socket_filter(b"uds_accept", 8).ok_or("uds_filter_accept_load")?;
    let dgram = uds_filter_dgram_probe(drop, trunc2);
    let scm = uds_filter_scm_probe(drop, accept);
    for fd in [drop, trunc2, accept] {
        let _ = fs_close(fd);
    }
    dgram?;
    scm?;
    Ok(())
}

fn run_bpf11() {
    match bpf11_run_inner() {
        Ok(()) => println("[BPF] PASS: uds_socket_filter_recvmsg_scm"),
        Err(step) => line(|w| {
            w.s("[BPF] FAIL: ").s(step);
        }),
    }
}
