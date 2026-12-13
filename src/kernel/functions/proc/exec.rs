#![deny(unsafe_code)]
//! execve 系统调用 — functions 层策略
//!
//! ## 职责拆分 (T2 批 1, syscall-followup)
//!
//! - functions (本文件): 指针校验策略 + argv/envp 扫描 + 可执行性判定 + SUID
//!   提权判定 + 委托进程替换
//! - privileged 机制: [`crate::privileged::proc::proc_exec_replace`] (进程替换/
//!   页表切换 + 新栈 argv/envp 落盘), `privileged::syscall::api::read_u64_from_user`
//!   (用户内存 safe 读取)
//!
//! 原 `privileged::syscall::execve::ExecveResult` 包装类型随回退分支迁移删除
//! (其唯一消费者是 privileged 回退分支), functions 直接返回精确 Errno
//! (`EFAULT` / `ENOENT` / `EACCES`), 语义与原 `from_ret` 映射一致.

use crate::privileged::syscall::Errno;

/// `AT_FDCWD` — 相对路径基于当前工作目录 (Linux ABI)
const AT_FDCWD: i32 = -100;
/// `execveat` 标志: 空 `pathname` 表示执行 `dirfd` 指向的文件自身
const AT_EMPTY_PATH: i32 = 0x1000;
/// `execveat` 标志: 不跟随 `pathname` 末尾的符号链接
const AT_SYMLINK_NOFOLLOW: i32 = 0x100;

/// ELF 可加载前缀预算 (1 MiB) — 阶段 4b 自 `privileged::proc::api` 下沉.
///
/// 这是「可加载前缀」的上限，不是文件大小上限：文件尾的非装载 section 不计入。
pub(crate) const ELF_MAX_SIZE: usize = 1024 * 1024;

/// ELF 头 / 程序头表探测窗口 (128 KiB).
///
/// 覆盖 `e_phoff + 128 * sizeof(Elf64Phdr)` (最大约 7 KiB) 的合法 phdr 表；
/// phdr 表落在此窗口之后的合法 ELF 会被 fail-closed 拒绝（已知取舍）。
pub const ELF_HEAD_PROBE_MAX: usize = 128 * 1024;

/// wasm 魔数探测长度 (`\0asm` 4 字节).
///
/// E-3: 判 wasm 只读文件头 4 字节，模块本体永远不进入内核缓冲；命中后再单独读
/// 用户态运行时 `/bin/wasmrun` 的 ELF 前缀。非 wasm 文件从 ELF 头重新走 E-2 两段读。
const WASM_MAGIC_LEN: usize = 4;

/// 用户态 WASM 运行时路径 — `execve` 识别 `\0asm` 后装载的用户态 wasmi 解释器.
///
/// 内核不再解释执行 wasm (P4 退役后), 一切 wasm 进程都由本运行时在用户态执行;
/// 模块路径随 `argv[0]` 交给它, 由它经 VFS 读取模块本体.
const WASM_RUNTIME_PATH: &str = "/bin/wasmrun";

/// WASM 魔数判定 (`\0asm`) — `execve` 单点派发的唯一分派依据.
fn is_wasm_image(image: &[u8]) -> bool {
    image.starts_with(b"\0asm")
}

/// 扫描用户空间 `NULL` 结尾的字符串指针数组, 返回条目数.
///
/// `base == 0` 视为空向量 (返回 0); 槽位本身或任一字符串指针未通过用户指针
/// 校验、或槽位不可读, 一律返回 `EFAULT` —— 与逐项读取 argv 的既有口径一致.
fn scan_user_strvec(base: u64) -> Result<u32, Errno> {
    use crate::privileged::syscall::api;

    if base == 0 {
        return Ok(0);
    }
    if !api::validate_user_ptr(base) {
        return Err(Errno::Efault);
    }

    let mut count: u32 = 0;
    let mut slot = base;
    loop {
        if !api::validate_user_ptr(slot) {
            return Err(Errno::Efault);
        }
        let Some(entry) = api::read_u64_from_user(slot) else {
            return Err(Errno::Efault);
        };
        if entry == 0 {
            return Ok(count);
        }
        if !api::validate_user_ptr(entry) {
            return Err(Errno::Efault);
        }
        count += 1;
        slot += 8;
    }
}

/// execve(path, argv, envp) 系统调用策略
///
/// `path` / `argv` / `envp` 均为用户空间指针 (u64 形式). argv 与 envp 以
/// `NULL` 结尾, 逐项校验后计数, 字符串内容由 privileged 在旧地址空间存活期间
/// 复制进新进程栈 (K-07b 批2).
///
/// # Errors
/// - `path` 为空或未通过用户指针校验 → `EFAULT`
/// - `argv` / `envp` 数组遍历中任一指针 (槽位或条目) 非法 → `EFAULT`
/// - 目标不存在或不可 stat → `ENOENT`
/// - 目标非常规文件, 或常规文件无任一执行位 (Linux 语义, root 亦然) → `EACCES`
/// - 进程替换失败 → `ENOENT` (与原 privileged 实现语义一致)
pub fn execve_syscall(path: u64, argv: u64, envp: u64) -> Result<usize, Errno> {
    use crate::privileged::syscall::api;

    if path == 0 || !api::validate_user_ptr(path) {
        return Err(Errno::Efault);
    }
    // 用户路径在边界复制为内核 C 串; 后续 VFS 调用不再扫描用户 VA.
    let path_buf = crate::functions::fs::api::copy_user_cstr(path)?;

    let arg_count = scan_user_strvec(argv)?;
    let env_count = scan_user_strvec(envp)?;

    // 可执行性判定 + SUID 处理: 常规文件须至少一位执行位 (Linux 对 root 也不放宽)
    // —— 该判据同时钉住 initramfs 解包是否保留归档 mode 位: 未保留时归档里的
    // 0755 被默认 0644 覆盖, 一切 execve 都会在此 EACCES.
    let current_pwm = crate::privileged::sgeg::get_current_pwm();
    let Some(st) = crate::functions::fs::api::vfs_stat_safe(path_buf.as_ptr(), current_pwm) else {
        return Err(Errno::Enoent);
    };
    if st.file_type != crate::functions::fs::VfsFileType::File.as_u8() || (st.perm & 0o111) == 0 {
        return Err(Errno::Eacces);
    }
    if (st.perm & 0o4000) != 0 && st.owner_pwm != 0 {
        crate::privileged::sgeg::elevate_for_suid(st.owner_pwm);
    }

    // E-3: 先只读 4 字节魔数；wasm 模块无论多大都不进入内核缓冲。非 wasm 再
    // 从 ELF 头重读 128 KiB 探测窗口，只补 `loadable_prefix_len` 算出的前缀。
    let Some(magic) = crate::functions::fs::api::read_file_prefix_to_vec(
        path_buf.as_ptr(),
        current_pwm,
        WASM_MAGIC_LEN,
    ) else {
        return Err(Errno::Enoent);
    };

    // §3 丙 裁定: 单点按 magic 的 match, 不抽 ImageLoader trait.
    // - ELF: 主映像前缀 + 可选解释器前缀交 privileged；
    // - wasm (`\0asm`): 从 VFS 读用户态 wasmi 运行时 `WASM_RUNTIME_PATH`
    //   (D4 严格零嵌入, 不编译期嵌入), 模块路径随 argv[0] 交给该运行时进程.
    let wasm_runtime = if is_wasm_image(&magic) {
        let Ok(bytes) = crate::functions::proc::elf::read_elf_prefix_kernel(WASM_RUNTIME_PATH, 0)
        else {
            return Err(Errno::Enoexec);
        };
        Some(bytes)
    } else {
        None
    };

    let image = if wasm_runtime.is_some() {
        magic
    } else {
        match crate::functions::proc::elf::read_elf_prefix_to_vec(path_buf.as_ptr(), current_pwm) {
            Ok(bytes) => bytes,
            Err(crate::functions::proc::elf::ElfPrefixError::ReadFailed) => {
                return Err(Errno::Enoent);
            }
            Err(crate::functions::proc::elf::ElfPrefixError::Malformed) => {
                return Err(Errno::Enoexec);
            }
        }
    };

    let interp = if wasm_runtime.is_some() {
        None
    } else {
        match crate::privileged::proc::elf::interp_path(&image) {
            Ok(Some(path)) => {
                match crate::functions::proc::elf::read_elf_prefix_kernel(path, current_pwm) {
                    Ok(bytes) => Some(bytes),
                    Err(crate::functions::proc::elf::ElfPrefixError::ReadFailed) => {
                        return Err(Errno::Enoent);
                    }
                    Err(crate::functions::proc::elf::ElfPrefixError::Malformed) => {
                        return Err(Errno::Enoexec);
                    }
                }
            }
            Ok(None) => None,
            // PT_INTERP 存在但内容畸形 ⇒ Linux `execve` 的 ENOEXEC；不能静默
            // 退化成静态装载，否则会把动态程序送进没有解释器的入口.
            Err(_) => return Err(Errno::Enoexec),
        }
    };
    let (image_ptr, image_len) = if let Some(runtime) = &wasm_runtime {
        (runtime.as_ptr() as u64, runtime.len() as u64)
    } else {
        (image.as_ptr() as u64, image.len() as u64)
    };
    let (interp_ptr, interp_len) = interp
        .as_ref()
        .map_or((0, 0), |bytes| (bytes.as_ptr() as u64, bytes.len() as u64));

    // 进程替换 (privileged 机制: ELF 加载 + 地址空间切换 + 新栈 argv/envp)
    let result = crate::privileged::proc::proc_exec_replace_with_interp(
        image_ptr, image_len, interp_ptr, interp_len, argv, arg_count, envp, env_count,
    );
    if result < 0 {
        Err(Errno::Enoent)
    } else {
        // Linux execve 语义: 成功后 comm 重置为「被装载的可执行文件」basename.
        // wasm 模块实际装载的是 `/bin/wasmrun`, 模块路径只作为 argv[0] 交接,
        // 因此 comm 取运行时路径而不是模块路径.
        let exec_path: &[u8] = if wasm_runtime.is_some() {
            WASM_RUNTIME_PATH.as_bytes()
        } else {
            &path_buf
        };
        let comm = crate::functions::proc::comm::comm_from_path(exec_path);
        let _ = crate::privileged::proc::api::user_proc_set_name(
            crate::privileged::proc::process_get_current_pid(),
            &comm,
        );
        Ok(0)
    }
}

/// `execveat(dirfd, pathname, argv, envp, flags)` — `execve` 的目录 fd 相对版本
///
/// 仅支持 `dirfd == AT_FDCWD` (与 `utimensat` / `fchownat` 的 AT_FDCWD-only
/// 现状一致); 参数与执行语义委托 [`execve_syscall`].
///
/// # Errors
///
/// - `flags` 含 `AT_EMPTY_PATH` / `AT_SYMLINK_NOFOLLOW` 之外的位 → `EINVAL`
/// - `dirfd` 非 `AT_FDCWD` → `ENOTSUP`
/// - `AT_EMPTY_PATH` 置位且 `pathname` 为空串 → `ENOTSUP`
/// - 其余错误与 [`execve_syscall`] 一致 (`EFAULT` / `ENOENT`)
///
/// SIMPLIFIED: 不支持目录 fd 相对路径解析与空路径执行 (`fexecve` 语义);
/// 影响面: 依赖 `AT_EMPTY_PATH` 的程序 (部分动态加载器 / 容器运行时) 不可用;
/// 何时需扩展: VFS 提供"目录 fd + 相对路径"解析机制后按 Linux 语义补齐.
pub fn execveat_syscall(
    dirfd: i32,
    pathname: u64,
    argv: u64,
    envp: u64,
    flags: i32,
) -> Result<usize, Errno> {
    if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
        return Err(Errno::Einval);
    }
    if dirfd != AT_FDCWD {
        return Err(Errno::Enotsup);
    }

    // AT_EMPTY_PATH: 空 pathname 表示执行 dirfd 指向的文件自身 (本实装不支持)
    if flags & AT_EMPTY_PATH != 0 {
        let mut first_byte = 0u8;
        if !crate::privileged::syscall::api::read_struct_from_user(pathname, &mut first_byte) {
            return Err(Errno::Efault);
        }
        if first_byte == 0 {
            return Err(Errno::Enotsup);
        }
    }

    execve_syscall(pathname, argv, envp)
}

#[cfg(test)]
mod tests {
    use super::{WASM_MAGIC_LEN, is_wasm_image};

    #[test]
    fn wasm_magic_probe_is_exactly_four_bytes_and_exclusive() {
        assert_eq!(WASM_MAGIC_LEN, 4, "E-3 只允许读 4 字节魔数");
        assert!(is_wasm_image(b"\0asm"), "标准 wasm 魔数应命中");
        assert!(!is_wasm_image(b"\0as"), "短读不得误判为 wasm");
        assert!(!is_wasm_image(b""), "空文件不得误判为 wasm");
        assert!(!is_wasm_image(b"\x7fELF"), "ELF 魔数不得误判为 wasm");
        assert!(!is_wasm_image(b"\0ASM"), "魔数区分大小写");
    }
}
