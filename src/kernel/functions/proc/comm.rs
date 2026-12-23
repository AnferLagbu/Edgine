#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! 进程 `comm`（`/proc/<pid>/status` 的 `Name`）折叠规则的 proc 侧入口。
//!
//! Linux 的 `comm` 由三处共同决定，本文件给出同一套折叠口径：
//! - 装载 / `execve`：取被装载可执行文件的 basename；
//! - `prctl(PR_SET_NAME)`：覆盖为调用方给出的字符串；
//! - 三者都按 `TASK_COMM_LEN - 1`（15 字节）截断。
//!
//! 纯折叠实现单源在 [`crate::functions::text`]：procfs 写 `comm` 也需要同一
//! 规则，放这里会让 `fs` 反向依赖 `proc`（`proc → fs` 已存在，会成环）。
//!
//! 本模块只做纯字符串折叠，不接触进程表；写进程表由
//! `privileged::proc::api::user_proc_set_name` 完成。

pub use crate::functions::text::{COMM_MAX, sanitize_comm};

/// 从可执行路径取 basename 并折成 `comm`。
///
/// 空路径或只有 `/` 时返回空串；路径按字节处理，非 UTF-8 片段以替换字符
/// 表示，不 panic。
#[must_use]
pub fn comm_from_path(path: &[u8]) -> alloc::string::String {
    let base = path.rsplit(|byte| *byte == b'/').next().unwrap_or(path);
    let text = alloc::string::String::from_utf8_lossy(base);
    sanitize_comm(&text)
}

#[cfg(test)]
mod tests {
    use super::{COMM_MAX, comm_from_path, sanitize_comm};

    #[test]
    fn comm_from_path_takes_basename() {
        assert_eq!(
            comm_from_path(b"/opt/edgine-test/bin/init-test"),
            "init-test"
        );
        assert_eq!(comm_from_path(b"/bin/init"), "init");
        assert_eq!(comm_from_path(b"init"), "init");
        assert_eq!(comm_from_path(b""), "");
        assert_eq!(comm_from_path(b"/"), "");
    }

    #[test]
    fn comm_from_path_truncates_to_task_comm_len() {
        assert_eq!(
            comm_from_path(b"/bin/abcdefghijklmnopq"),
            "abcdefghijklmno",
            "basename 必须按 15 字节截断"
        );
        assert_eq!(COMM_MAX, 15);
    }

    #[test]
    fn sanitize_comm_stops_at_nul_and_keeps_utf8_boundary() {
        assert_eq!(sanitize_comm("init-test\0tail"), "init-test");
        assert_eq!(sanitize_comm("abcdefghijklmnopq"), "abcdefghijklmno");
        // 5 个汉字 = 15 字节，恰好放下；第 6 个汉字放不下，整体不截半.
        assert_eq!(sanitize_comm("测试进程名称很长的程序"), "测试进程名");
    }
}
