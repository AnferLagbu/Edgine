//! BPF-7 用户态最小探针：创建 map → 更新/查询 → 验证失败日志 → 带日志加载 →
//! `OBJ_GET_INFO_BY_FD` 元数据 → `PROG_TEST_RUN` 执行 → 关闭后回收.
//!
//! 只在 QEMU 测试腿注入 `bpf-probe` 标记时运行，输出 `[BPF] PASS` / `[BPF] FAIL`
//! 供门禁脚本判定；探针失败不 panic、不终止 init-test 后续回收流程.

use userlib::sys::bpf::{self, bpf_syscall};
use userlib::sys::fs_close;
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
        Ok(()) => println("[BPF] PASS: create_load_execute_close_chain"),
        Err(step) => line(|w| {
            w.s("[BPF] FAIL: ").s(step);
        }),
    }
}
