// SPDX-License-Identifier: MPL-2.0
//! 回归: console/tty 的写路径按 Linux 归属分流.
//!
//! 本测试锁的是接线形状 (像素对不对由 QEMU 腿与真机看), 钉住四条:
//! - `/dev/console` = 系统控制台: 写走 `klog::console_write_bytes` (串口 + active VT 镜像);
//! - `/dev/tty` = 进程控制终端: 写只进 open 时绑定的 VT, 不镜像串口, 不跟随 active;
//! - 没有绑定信息 (legacy `DevFile` / handle 写) 时 `Tty` fail-closed, 不退回写 active;
//! - 后台 VT 的写路径形参里没有 `Framebuffer`, "不糊前台屏"由类型保证.

use std::fs;
use std::path::PathBuf;

const DEVFS: &str = "src/kernel/functions/fs/devfs.rs";
const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const VT: &str = "src/kernel/privileged/console/vt.rs";
const GFX: &str = "src/kernel/privileged/console/gfx_console.rs";
const KLOG: &str = "src/kernel/privileged/klog/mod.rs";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

fn has(hay: &str, needle: &str) -> bool {
    norm(hay).contains(&norm(needle))
}

fn before(hay: &str, first: &str, second: &str) -> bool {
    let hay = norm(hay);
    let (Some(f), Some(s)) = (hay.find(&norm(first)), hay.find(&norm(second))) else {
        return false;
    };
    f < s
}

/// 取 `from` 起、到 `to` 之前的一段 (用于隔离某个 match 分支).
fn slice_between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
    let start = src
        .find(from)
        .unwrap_or_else(|| panic!("找不到起点: {from}"));
    let rest = &src[start..];
    let end = rest.find(to).unwrap_or_else(|| panic!("找不到终点: {to}"));
    &rest[..end]
}

#[test]
fn devfs_write_signature_carries_bound_vt() {
    let src = code_only(&read_src(DEVFS));
    assert!(
        has(
            &src,
            "pub fn write(dev_type: u8, vt: Option<u8>, buf: &[u8]) -> i32"
        ),
        "DevfsData::write 必须显式接收 open 时绑定的 VT"
    );
}

#[test]
fn console_write_is_serial_plus_active_vt() {
    let src = code_only(&read_src(DEVFS));
    // 只为写函数取分支: read 里也有 `Console` 分支 (读 active VT), 不能从全文
    // 第一次出现处切.
    let write_fn = slice_between(&src, "pub fn write(dev_type", "Some(DevKind::Sgeg) =>");
    let arm = slice_between(
        write_fn,
        "Some(DevKind::Console) =>",
        "Some(DevKind::Tty) =>",
    );
    assert!(
        has(arm, "klog::console_write_bytes(buf)"),
        "/dev/console 写必须走系统控制台单点"
    );
    assert!(
        !has(arm, "vt_write"),
        "/dev/console 不能按单个 VT 绑定写 —— 它跟随 active"
    );
}

#[test]
fn tty_write_goes_to_bound_vt_only() {
    let src = code_only(&read_src(DEVFS));
    let arm = slice_between(
        &src,
        "Some(DevKind::Tty) => match vt {",
        "Some(DevKind::Sgeg) =>",
    );
    assert!(
        has(arm, "console::vt_write(vt, buf)"),
        "/dev/tty 写必须按绑定 VT 定向写"
    );
    assert!(
        !has(arm, "console_write_bytes"),
        "/dev/tty 不得镜像到串口 (那是 /dev/console 的语义)"
    );
    assert!(
        has(arm, "_ => -1"),
        "没有绑定信息时必须 fail-closed, 不能静默吞字节或退回写 active"
    );
}

#[test]
fn inode_write_passes_its_own_binding() {
    let src = code_only(&read_src(DEVFS));
    assert!(
        has(&src, "DevfsData::write(self.dev_type, self.vt_ref, buf)"),
        "DevFsInode::write 必须把自己 open 时绑定的 VT 传下去"
    );
}

#[test]
fn vt_write_dispatches_by_slot_not_active() {
    let src = code_only(&read_src(CONSOLE));
    assert!(
        has(&src, "pub fn vt_write(vt: u8, bytes: &[u8]) -> bool"),
        "console::vt_write 必须按编号写"
    );
    let body = slice_between(
        &src,
        "pub fn vt_write(vt: u8, bytes: &[u8]) -> bool",
        "fn with_console<",
    );
    assert!(
        has(body, "table.slot_console(vt)"),
        "必须按槽位取后端, 不能借 active_console 绕回去"
    );
    assert!(
        has(body, "if !console.is_active()")
            && before(body, "!console.is_active()", "write_bytes_deferred(bytes)"),
        "后台槽位必须先判 active, 再走不碰显存的分支"
    );
}

#[test]
fn slot_lookup_is_index_based() {
    let src = code_only(&read_src(VT));
    assert!(
        has(
            &src,
            "pub(crate) fn slot_console(&mut self, vt: u8) -> Option<&mut GfxConsole>"
        ),
        "VtTable 需要按编号取后端的入口"
    );
}

#[test]
fn deferred_write_has_no_framebuffer_parameter() {
    let src = code_only(&read_src(GFX));
    assert!(
        has(
            &src,
            "pub(crate) fn write_bytes_deferred(&mut self, bytes: &[u8])"
        ),
        "后台写路径的形参里不能有 Framebuffer"
    );
    let gate = slice_between(&src, "fn putchar_impl(", "fn putchar_core(");
    assert!(
        has(
            gate,
            "let backend = if self.active { Some(fb) } else { None };"
        ),
        "没有显示权时不得把帧缓冲交给绘制核心"
    );
}

#[test]
fn console_write_bytes_mirrors_after_serial_outside_emit_lock() {
    let src = code_only(&read_src(KLOG));
    let body = slice_between(
        &src,
        "pub fn console_write_bytes(",
        "fn console_emit_segment_len",
    );
    assert!(
        before(
            body,
            "serial_write_bytes(segment)",
            "console::mirror_line(segment)"
        ),
        "先串口后镜像: 镜像失败不影响串口这条命脉"
    );
    // 镜像必须在串口临界区之外: 控制台锁先于帧缓冲锁, 不能与日志锁嵌套.
    let serial_block = slice_between(
        body,
        "let _emit = LOG_EMIT_LOCK.lock();",
        "console::mirror_line(segment)",
    );
    assert!(
        serial_block.contains('}'),
        "镜像调用必须落在释放 LOG_EMIT_LOCK 之后"
    );
}
