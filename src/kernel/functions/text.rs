#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 通用文本处理单源 — 目前承载 Linux `comm` 的 15 字节折叠规则。
//!
//! 放在 `functions::text` 而不是 `functions::proc`，是为了让 `fs` 的 procfs
//! 写后端与 `proc` 的装载 / `PR_SET_NAME` 共用同一实现，同时避免引入
//! `fs → proc` 的新依赖边（`proc → fs` 已存在，反向会形成循环）。

/// Linux `TASK_COMM_LEN - 1`：`comm` 最长 15 字节。
pub const COMM_MAX: usize = 15;

/// 把任意名字折成 `comm`：遇到 NUL 截止，按 UTF-8 字符边界截到 15 字节。
///
/// 按字符而不是按字节切断，避免把一个多字节字符截成半个；这与内核按字节
/// 截断不完全等价，但保证输出始终是合法 UTF-8（本项目 `Process::name` 是
/// `String`，不能存半个码点）。
#[must_use]
pub fn sanitize_comm(name: &str) -> alloc::string::String {
    let mut out = alloc::string::String::new();
    for ch in name.chars() {
        if ch == '\0' {
            break;
        }
        if out.len() + ch.len_utf8() > COMM_MAX {
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{COMM_MAX, sanitize_comm};

    #[test]
    fn sanitize_comm_stops_at_nul_and_keeps_utf8_boundary() {
        assert_eq!(sanitize_comm("init-test\0tail"), "init-test");
        assert_eq!(sanitize_comm("abcdefghijklmnopq"), "abcdefghijklmno");
        // 5 个汉字 = 15 字节，恰好放下；第 6 个汉字放不下，整体不截半.
        assert_eq!(sanitize_comm("测试进程名称很长的程序"), "测试进程名");
    }

    #[test]
    fn comm_max_matches_linux_task_comm_len() {
        assert_eq!(COMM_MAX, 15);
    }
}
