#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `procfs` 写后端（PF-7）— 只实现三个有真实后端的可写节点：
//!
//! - `/proc/<pid>/comm` → 目标进程的 `Process::name`（与 `PR_SET_NAME` 同一套
//!   15 字节折叠规则）；
//! - `/proc/sys/kernel/hostname` → 当前进程 UTS namespace 的 `nodename`；
//! - `/proc/sys/kernel/domainname` → 当前进程 UTS namespace 的 `domainname`。
//!
//! 本模块只做“校验 + 写后端”，节点是否可写、权限门在 VFS 适配层
//! [`super::vfs`] 判定；没有后端的节点不会走到这里，避免假可写。

use alloc::string::String;

use super::super::authorize;
use super::super::vfs_types::{KernelError, KernelResult, SubjectId};
use crate::functions::text::sanitize_comm;
use crate::privileged::proc::api::{process_get_pwm, user_proc_set_name};
use crate::privileged::proc::namespace::uts_current;

/// Linux `TASK_COMM_LEN - 1`：`comm` 单次写入的最大字节数（含可选的换行）。
pub const COMM_WRITE_MAX: usize = 15;

/// UTS 名称最大字节数（Linux `MAXHOSTNAMELEN`，不含结尾 NUL）。
pub const UTS_NAME_WRITE_MAX: usize = 64;

/// 去掉写入末尾的一个 `\n`（Linux procfs 的 `echo` 语义）；不处理 `\r`。
fn strip_trailing_newline(data: &[u8]) -> &[u8] {
    data.strip_suffix(b"\n").unwrap_or(data)
}

/// 能否写目标进程的 `comm`：同主体或系统特权主体。
///
/// 与 [`super::vfs`] 的 `cmdline` / `fd` 读取口径一致：目标主体取不到
/// 或双方都是未登记主体时拒绝，不回退到“全员可写”。
fn can_write_comm(pid: u32, subject: SubjectId) -> bool {
    if authorize::is_system_privileged(subject) {
        return true;
    }
    process_get_pwm(pid).is_some_and(|target| target != 0 && target == subject.raw())
}

/// 写 `/proc/<pid>/comm`.
///
/// Linux 语义：单次写入超过 15 字节（含换行）返回 `EINVAL`；末尾换行会被
/// 去掉；名字按 `comm` 规则折叠后写入 `Process::name`。返回原始写入字节数
/// （含换行），与 POSIX `write(2)` 一致。
///
/// # Errors
/// - 调用主体无权写该进程 → `PermissionDenied`
/// - 写入超过 15 字节 → `InvalidArgument`
/// - 目标进程已退出 → `NoSuchProcess`
pub fn write_comm(pid: u32, data: &[u8], subject: SubjectId) -> KernelResult<usize> {
    if data.len() > COMM_WRITE_MAX {
        return Err(KernelError::InvalidArgument);
    }
    if !can_write_comm(pid, subject) {
        return Err(KernelError::PermissionDenied);
    }
    let stripped = strip_trailing_newline(data);
    // `Process::name` 是 String：非 UTF-8 字节按替换字符折叠（与 exec 取
    // basename 的口径一致），不把半个码点写进去，也不静默截断成空串。
    let text = String::from_utf8_lossy(stripped);
    let comm = sanitize_comm(&text);
    if user_proc_set_name(pid, &comm) < 0 {
        return Err(KernelError::NoSuchProcess);
    }
    Ok(data.len())
}

/// `/proc/sys/kernel/` 下可写的 UTS 名称字段.
///
/// 存在的意义是让「键合法性」成为**只依赖 `key` 的纯判定**, 与进程上下文无关:
/// 旧形态把它和 `uts_current()` 混在同一个 `match` 后面, 于是同一个非法键在
/// 「有进程上下文」时返回 `NotSupported`、在 host 测试 (无上下文) 返回
/// `NoSuchProcess` —— 答案被无关的环境变量决定.
#[derive(Clone, Copy)]
enum UtsNameField {
    /// `/proc/sys/kernel/hostname`
    Hostname,
    /// `/proc/sys/kernel/domainname`
    Domainname,
}

impl UtsNameField {
    /// 键 → 字段; `None` 表示不是本后端可写的键 (返回 `NotSupported`).
    #[must_use]
    fn parse(key: &str) -> Option<Self> {
        match key {
            "sys/kernel/hostname" => Some(Self::Hostname),
            "sys/kernel/domainname" => Some(Self::Domainname),
            _ => None,
        }
    }
}

/// 写 `/proc/sys/kernel/hostname` 或 `/proc/sys/kernel/domainname`.
///
/// 需要 `SYSTEM_CAP_UTS_SETNAME` 能力（与 `sethostname` / `setdomainname`
/// 同一门）；末尾一个 `\n` 会被去掉；去换行后超过 64 字节返回 `EINVAL`。
/// 返回原始写入字节数。
///
/// # Errors
/// 判定顺序 = 能力 → 长度 → **键合法性** → 进程上下文, 与 `write_comm` 的
/// 「长度检查先于目标查询」同序: 参数校验不依赖环境, 不能因为「当前没有进程」
/// 就把「这个键不支持」遮成 `ESRCH`.
/// - 无 UTS 设置能力 → `PermissionDenied`
/// - 去换行后超过 64 字节 → `InvalidArgument`
/// - `key` 不是两个 UTS 名称之一 → `NotSupported`
/// - 当前无进程上下文 → `NoSuchProcess`
pub fn write_uts_name(key: &str, data: &[u8], pwm: u64) -> KernelResult<usize> {
    authorize::require_uts_setname(SubjectId::new(pwm))?;
    let stripped = strip_trailing_newline(data);
    if stripped.len() > UTS_NAME_WRITE_MAX {
        return Err(KernelError::InvalidArgument);
    }
    let field = UtsNameField::parse(key).ok_or(KernelError::NotSupported)?;
    let uts = uts_current().ok_or(KernelError::NoSuchProcess)?;
    match field {
        UtsNameField::Hostname => uts.set_nodename(stripped),
        UtsNameField::Domainname => uts.set_domainname(stripped),
    }
    Ok(data.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_exactly_one_trailing_newline() {
        assert_eq!(strip_trailing_newline(b"abc\n"), b"abc");
        assert_eq!(strip_trailing_newline(b"abc\n\n"), b"abc\n");
        assert_eq!(strip_trailing_newline(b"abc"), b"abc");
        assert_eq!(strip_trailing_newline(b"\n"), b"");
    }

    #[test]
    fn comm_write_rejects_overlong_before_touching_process() {
        // 不安装进程：长度检查先于目标查询，超过 15 字节直接 EINVAL.
        let err = write_comm(1, b"abcdefghijklmnop", SubjectId::new(0)).unwrap_err();
        assert_eq!(err, KernelError::InvalidArgument);
    }

    #[test]
    fn comm_write_updates_process_name() {
        let proc =
            crate::privileged::proc::TempProcess::install("pf7-before").expect("临时进程安装失败");
        assert_eq!(
            write_comm(proc.pid(), b"pf7-after\n", SubjectId::new(0)).unwrap(),
            10,
            "返回值应包含被去掉的换行"
        );
        let name =
            crate::privileged::proc::api::process_with(proc.pid(), |p| p.name.lock().clone())
                .expect("进程应仍在表内");
        assert_eq!(name, "pf7-after");
    }

    #[test]
    fn uts_write_rejects_overlong_after_stripping_newline() {
        // pwm=0 是 bootstrap 身份，能力检查恒通过；长度检查随后生效.
        let long = [b'x'; 65];
        let err = write_uts_name("sys/kernel/hostname", &long, 0).unwrap_err();
        assert_eq!(err, KernelError::InvalidArgument);
    }

    #[test]
    fn uts_write_rejects_unknown_key() {
        // 不安装进程: 键合法性判定先于上下文查询, 故单跑 (没有同进程其他用例
        // `Scheduler::set_current` 的副作用) 也必须拿到 NotSupported 而非 ESRCH.
        // 历史: 该断言曾依赖别的用例临时设上的 current, 整包绿 / 单跑红.
        let err = write_uts_name("sys/kernel/other", b"x", 0).unwrap_err();
        assert_eq!(err, KernelError::NotSupported);
    }
}
