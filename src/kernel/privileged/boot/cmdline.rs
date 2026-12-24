//! 引导器原始命令行持久化 (PF-11: `/proc/cmdline` 的真实数据源).
//!
//! MB1/MB2 与 aarch64 DTB `/chosen/bootargs` 在解析 `rdinit=` 时本来就要把原文
//! 读一遍, 但读到的字节随后被丢弃, 只留下 [`InitPath`]. 本模块在**同一次读取**
//! 顺带保存一份快照: `/proc/cmdline` 输出引导器真正给出的字节, 不从 `InitPath`
//! 反推, 也不写死.
//!
//! 保存上限 [`BOOT_CMDLINE_MAX`] 与既有 `CMDLINE_READ_MAX` 同值 (512 B). 超出
//! 上限时截断并置 `truncated`, 由读取方显式说明"被截断", 不假装拿到完整原文.
//!
//! [`InitPath`]: super::InitPath

use crate::privileged::sync::OnceLock;

/// 命令行保存上限 (字节, 不含结尾 NUL)
pub const BOOT_CMDLINE_MAX: usize = 512;

/// 引导器命令行快照
///
/// 定长数组 + 长度, 不含堆分配; `Copy` 便于跨层按值传递.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootCmdline {
    /// 命令行字节 (NUL 截止, 最多 [`BOOT_CMDLINE_MAX`] 字节)
    bytes: [u8; BOOT_CMDLINE_MAX],
    /// 有效字节数
    len: usize,
    /// 原文是否超过保存上限被截断
    truncated: bool,
}

impl BootCmdline {
    /// 空命令行 (引导器明确给出空串)
    pub const EMPTY: Self = Self {
        bytes: [0; BOOT_CMDLINE_MAX],
        len: 0,
        truncated: false,
    };

    /// 由原始字节构造: 遇 NUL 截止, 超过上限截断并标记.
    #[must_use]
    pub fn from_bytes(raw: &[u8]) -> Self {
        let mut bytes = [0u8; BOOT_CMDLINE_MAX];
        let mut len = 0usize;
        let mut truncated = false;
        for &byte in raw {
            if byte == 0 {
                break;
            }
            if len == BOOT_CMDLINE_MAX {
                truncated = true;
                break;
            }
            bytes[len] = byte;
            len += 1;
        }
        Self {
            bytes,
            len,
            truncated,
        }
    }

    /// 有效命令行字节 (不含结尾 NUL)
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    /// 有效字节数
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 是否为空命令行
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 原文是否超过保存上限被截断
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// 命令行中是否存在按 ASCII 空白分隔的完整 token.
    ///
    /// 用于内核启动开关（如 `egfs.memory=1`）的精确匹配；不做前缀匹配，
    /// 避免 `egfs.memory=1` 误命中 `egfs.memory=10`.
    #[must_use]
    pub fn contains_token(&self, token: &[u8]) -> bool {
        if token.is_empty() {
            return false;
        }
        let bytes = self.as_bytes();
        let mut start = 0usize;
        while start < bytes.len() {
            while start < bytes.len() && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
            let mut end = start;
            while end < bytes.len() && !bytes[end].is_ascii_whitespace() {
                end += 1;
            }
            if end > start && &bytes[start..end] == token {
                return true;
            }
            start = end;
        }
        false
    }
}

/// 引导器命令行 (启动期写一次)
static BOOT_CMDLINE: OnceLock<BootCmdline> = OnceLock::new();

/// 发布引导器命令行 (重复调用保留首值)
pub fn set(cmdline: &BootCmdline) {
    // 忽略理由：启动期一次性写入；重复写入保留首个引导器值。
    let _ = BOOT_CMDLINE.set(*cmdline);
}

/// 读取引导器命令行; 引导路径未捕获到命令行时返回 `None`.
///
/// `None` 与 `Some(EMPTY)` 语义不同: 前者表示"引导器没交出命令行 / 未走
/// 已知引导协议", 后者表示"引导器给了空串". 调用方必须区分, 不能用空文件
/// 同时冒充两种情况.
#[must_use]
pub fn get() -> Option<BootCmdline> {
    BOOT_CMDLINE.get().copied()
}

#[cfg(test)]
mod tests {
    use super::{BOOT_CMDLINE_MAX, BootCmdline};

    #[test]
    fn from_bytes_stops_at_nul_and_keeps_prefix() {
        let cmdline = BootCmdline::from_bytes(b"console=ttyS0 rdinit=/init\0garbage");
        assert_eq!(cmdline.as_bytes(), b"console=ttyS0 rdinit=/init");
        assert_eq!(cmdline.len(), 26);
        assert!(!cmdline.is_empty());
        assert!(!cmdline.is_truncated());
    }

    #[test]
    fn empty_input_is_empty_not_truncated() {
        let cmdline = BootCmdline::from_bytes(b"");
        assert!(cmdline.is_empty());
        assert!(!cmdline.is_truncated());
        assert!(cmdline.as_bytes().is_empty());
    }

    #[test]
    fn oversize_input_is_truncated_and_flagged() {
        let raw = vec![b'a'; BOOT_CMDLINE_MAX + 16];
        let cmdline = BootCmdline::from_bytes(&raw);
        assert_eq!(cmdline.len(), BOOT_CMDLINE_MAX);
        assert!(cmdline.is_truncated());
        assert_eq!(cmdline.as_bytes().first(), Some(&b'a'));
    }

    #[test]
    fn exact_limit_is_not_truncated() {
        let raw = vec![b'b'; BOOT_CMDLINE_MAX];
        let cmdline = BootCmdline::from_bytes(&raw);
        assert_eq!(cmdline.len(), BOOT_CMDLINE_MAX);
        assert!(!cmdline.is_truncated());
    }

    #[test]
    fn empty_constant_is_empty() {
        assert!(BootCmdline::EMPTY.is_empty());
        assert_eq!(BootCmdline::EMPTY.as_bytes(), b"");
    }

    #[test]
    fn contains_token_matches_exact_whitespace_separated_token() {
        let cmdline = BootCmdline::from_bytes(b"console=ttyS0  egfs.memory=1\trdinit=/init");
        assert!(cmdline.contains_token(b"egfs.memory=1"));
        assert!(cmdline.contains_token(b"rdinit=/init"));
        assert!(!cmdline.contains_token(b"egfs.memory"));
        assert!(!cmdline.contains_token(b"egfs.memory=10"));
        assert!(!cmdline.contains_token(b""));
    }
}
