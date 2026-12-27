// GFX-4: UDS SCM_RIGHTS 跨进程 fd 传递 + memfd 共享页对象契约锁
//
// 验收:
//   1. memfd 不再挂 ANONYMOUS_FS/RamFsData, 改为名字校验 + 共享对象匿名 inode;
//   2. AnonymousInode 读取/写入/截断/映射都代理到同一个 Arc<AnonShared>;
//   3. SCM_RIGHTS 控制消息解析、fd 引用获取、截断/EMFILE 回收均无泄漏路径;
//   4. Stream 控制记录按流序号绑定, queue 容量/预算在写数据前检查;
//   5. 共享对象缺页越 EOF 返回 SIGBUS, mmap 按 base_offset 建立 VMA;
//   6. 探针包含成功标记、负控制与双进程跨 fd 共享断言.
//
// 注: 静态契约扫描, 不进内核态.

use std::fs;
use std::path::Path;

fn read(path: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(path);
    fs::read_to_string(&p).unwrap_or_else(|_| panic!("读 {path}"))
}

#[test]
fn test_memfd_uses_anonymous_shared_object_and_validates_name() {
    let src = read("src/kernel/functions/proc/memfd.rs");
    assert!(
        !src.contains("ANONYMOUS_FS"),
        "memfd 不得再依赖 ANONYMOUS_FS/RamFsData"
    );
    assert!(
        !src.contains("alloc_inode"),
        "memfd 不得走 ANONYMOUS_FS.alloc_inode"
    );
    assert!(
        src.contains("copy_string_from_user"),
        "memfd 必须校验用户传入名字的可读性与终止符"
    );
    assert!(src.contains("MFD_NAME_MAX"), "memfd 必须定义名字最大长度");
    assert!(
        src.contains("new_anonymous_inode()"),
        "memfd 必须直接创建共享对象匿名 inode"
    );
}

#[test]
fn test_anonymous_inode_holds_shared_object_arc() {
    let src = read("src/kernel/functions/fs/inode.rs");
    assert!(
        src.contains("pub struct MmapSharedObject"),
        "必须定义 MmapSharedObject 承载对象与文件内偏移"
    );
    assert!(
        src.contains("shared: Arc<crate::privileged::mm::AnonShared>"),
        "AnonymousInode 必须持有同一个 Arc<AnonShared>"
    );
    assert!(
        src.contains("u32::MAX"),
        "匿名 inode 必须用非真实挂载号避免 pcache 碰撞"
    );
    let body_start = src
        .find("pub fn new_anonymous_inode")
        .expect("new_anonymous_inode 必须存在");
    let body = &src[body_start..];
    assert!(
        body.contains("AnonymousInode::new()"),
        "new_anonymous_inode 必须构造共享对象匿名 inode"
    );
    // node_id 必须由全局计数器分配, 不能落回 0 或与真实 fs 节点碰撞.
    assert!(
        src.contains("NEXT_ANONYMOUS_INODE_ID") || src.contains("AtomicU32"),
        "匿名 inode node_id 必须由全局原子计数器分配"
    );
}

#[test]
fn test_anon_shared_file_byte_semantics_and_truncate() {
    let src = read("src/kernel/privileged/mm/anon_shared.rs");
    for needle in [
        "pub fn contains_offset",
        "pub fn read_into",
        "pub fn write_from",
        "pub fn truncate_file",
        "frame_dec",
        "release_frame",
    ] {
        assert!(src.contains(needle), "AnonShared 缺少 {needle}");
    }
    let start = src
        .find("pub fn truncate_file")
        .expect("truncate_file 必须存在");
    let after = &src[start..];
    let body = &after[..after.find("\n    pub fn ").unwrap_or(after.len())];
    assert!(
        body.contains("frame_dec"),
        "截断移除页时必须经 frame_dec 归还帧引用"
    );
    // 帧引用回收不能在 pages 锁内进行, 避免锁序反转.
    assert!(
        !src.contains("release_frame(phys);\n            }\n        })\n    }"),
        "帧引用归还必须位于页表锁外"
    );
}

#[test]
fn test_fd_table_has_free_count_for_recvmsg_precheck() {
    let src = read("src/kernel/privileged/proc/fd_table.rs");
    assert!(
        src.contains("pub fn free_count"),
        "FdTable 必须提供 free_count 用于接收前容量判断"
    );
    let start = src.find("pub fn free_count").unwrap();
    let after = &src[start..];
    let body = &after[..after.find("\n    /// ").unwrap_or(after.len())];
    assert!(
        body.contains("MAX_FDS_PER_PROCESS") && body.contains("current_nofile_limit"),
        "free_count 必须同时考虑进程 fd 上限与 NOFILE"
    );
}

#[test]
fn test_scm_rights_queue_and_lifecycle_release_outside_lock() {
    let src = read("src/kernel/functions/net/unix.rs");
    for needle in [
        "SCM_MAX_FDS",
        "SCM_MAX_QUEUED_FDS",
        "SCM_STREAM_QUEUE",
        "pub struct ScmRights",
        "pub fn release_scm_handles",
        "fn queue_stream_rights",
        "stream_seq",
    ] {
        assert!(src.contains(needle), "unix.rs 缺少 {needle}");
    }
    let q_start = src
        .find("fn queue_stream_rights")
        .expect("queue_stream_rights 必须存在");
    let q_body = &src[q_start..q_start + 700];
    assert!(
        q_body.contains("rights.is_empty()"),
        "无控制消息不应占用控制队列"
    );
    assert!(
        q_body.contains("SCM_MAX_QUEUED_FDS") && q_body.contains("SCM_STREAM_QUEUE"),
        "控制队列必须检查条数上限与在途 fd 总预算"
    );
    let send_start = src
        .find("pub fn uds_send_stream_with_rights")
        .expect("uds_send_stream_with_rights 必须存在");
    let send_after = &src[send_start..];
    let send_body = &send_after[..send_after.find("\n}\n").unwrap_or(send_after.len())];
    let q_call = send_body
        .find("queue_stream_rights")
        .expect("发送路径必须调用 queue_stream_rights");
    let copy_call = send_body
        .find("copy_from_slice")
        .expect("发送路径必须复制数据");
    assert!(q_call < copy_call, "控制队列/预算检查必须在写数据前完成");
    let free_start = src.find("pub fn uds_free").expect("uds_free 必须存在");
    let free_after = &src[free_start..];
    let free_body = &free_after[..free_after.find("\n}\n").unwrap_or(free_after.len())];
    assert!(
        free_body.contains("mem::replace"),
        "uds_free 必须先在锁内替换旧套接字, 再在锁外释放控制句柄"
    );
    assert!(
        free_body.contains("release_queued_rights(&old)"),
        "uds_free 必须回收在途 Stream/Dgram 控制句柄"
    );
}

#[test]
fn test_syscall_scm_rights_parsing_and_error_cleanup() {
    let src = read("src/kernel/functions/net/syscall.rs");
    for needle in [
        "fn parse_scm_rights_fds",
        "fn resolve_scm_rights",
        "vfs_get_fd_handle_ref",
        "MSG_CMSG_CLOEXEC_FLAG",
        "MSG_CTRUNC_FLAG",
        "free_count",
        "release_scm_handles",
        "uds_send_connected",
    ] {
        assert!(src.contains(needle), "syscall.rs 缺少 {needle}");
    }
    let parse_start = src
        .find("fn parse_scm_rights_fds")
        .expect("parse_scm_rights_fds 必须存在");
    let parse_after = &src[parse_start..];
    let parse_body = &parse_after[..parse_after.find("\nfn ").unwrap_or(parse_after.len())];
    assert!(
        parse_body.contains("is_multiple_of(4)"),
        "SCM_RIGHTS payload 必须校验 4 字节对齐"
    );
    assert!(
        parse_body.contains("SCM_MAX_FDS"),
        "SCM_RIGHTS 单消息/累计 fd 数必须受上限约束"
    );
    let resolve_start = src
        .find("fn resolve_scm_rights")
        .expect("resolve_scm_rights 必须存在");
    let resolve_after = &src[resolve_start..];
    let resolve_body = &resolve_after[..resolve_after.find("\nfn ").unwrap_or(resolve_after.len())];
    assert!(
        resolve_body.contains("OPEN_FILE_TABLE.close(handle)"),
        "非法 fd 路径必须归还此前取得的全部引用"
    );
    let recv_start = src
        .find("fn recvmsg_uds_entry_with_control")
        .expect("recvmsg_uds_entry_with_control 必须存在");
    let recv_after = &src[recv_start..];
    let recv_body = &recv_after[..recv_after
        .find("\npub fn recvmsg_syscall")
        .unwrap_or(recv_after.len())];
    assert!(
        recv_body.contains("MSG_CTRUNC_FLAG"),
        "控制缓冲不足必须置 MSG_CTRUNC"
    );
    let install_start = src
        .find("fn install_recv_rights")
        .expect("install_recv_rights 必须存在");
    let install_after = &src[install_start..];
    let install_body = &install_after[..install_after.find("\nfn ").unwrap_or(install_after.len())];
    assert!(
        install_body.contains("Errno::Emfile") && recv_body.contains("install_recv_rights"),
        "接收进程 fd 表满必须经 install_recv_rights 返回 EMFILE"
    );
    assert!(
        recv_body.contains("MSG_CMSG_CLOEXEC_FLAG"),
        "recvmsg 必须支持 MSG_CMSG_CLOEXEC"
    );
    // 已连接 UDS 的 send(fd, ..., dest=null) 不得再被当作缺少目标地址拒绝.
    assert!(
        src.contains("uds_send_connected(idx, &data)"),
        "sendto UDS 空目标地址必须走已连接发送路径"
    );
}

#[test]
fn test_shared_fault_beyond_eof_signals_bus_and_vma_uses_base_offset() {
    let pf = read("src/kernel/privileged/mm/page_fault.rs");
    assert!(
        pf.contains("contains_offset") && pf.contains("PfResult::SignalBus"),
        "共享对象缺页越过 EOF 必须返回 SIGBUS"
    );
    let mmap = read("src/kernel/functions/mm/mmap.rs");
    assert!(
        mmap.contains("base_offset") && mmap.contains("anon_shared_with_offset"),
        "mmap 必须按共享对象 base_offset 建立 VMA"
    );
    let vma = read("src/kernel/privileged/mm/vma.rs");
    assert!(
        vma.contains("pub fn anon_shared_with_offset"),
        "Vma 必须提供带基偏移的共享对象构造入口"
    );
    let start = vma
        .find("pub fn anon_shared_with_offset")
        .expect("anon_shared_with_offset 必须存在");
    let body = &vma[start..start + 900];
    assert!(body.contains("offset,"), "VMA 必须保留共享对象基偏移");
}

#[test]
fn test_probe_covers_two_process_rights_and_negative_lifecycle() {
    let src = read("src/user/init-test/src/main.rs");
    for needle in [
        "gfx4_probe_inner",
        "[GFX4] PASS: scm_rights+memfd_shared+negative_lifecycle",
        "gfx-shm",
        "send_bad_cmsg",
        "send_after_bad_cmsg",
        "recv_ctrunc",
        "send_badfd",
    ] {
        assert!(src.contains(needle), "init-test 探针缺少 {needle}");
    }
    let test_pack = read("scripts/make_initramfs_cpio.py");
    assert!(
        test_pack.contains("gfx-shm") && test_pack.contains("gfx-shm.flag"),
        "测试打包器必须把 gfx-shm 门控标记放进 cpio"
    );
    let qemu_script = read("scripts/qemu_gfx_shm_test.sh");
    assert!(
        qemu_script.contains("scm_rights+memfd_shared+negative_lifecycle"),
        "QEMU GFX-4 腿必须等待成功标记"
    );
    assert!(
        qemu_script.contains("GFX4\\] FAIL"),
        "QEMU GFX-4 腿必须在探针失败时立刻失败"
    );
}
