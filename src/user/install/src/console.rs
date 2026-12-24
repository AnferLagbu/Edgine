//! 串口/控制台交互辅助：行输入、严格确认、数值提示。

use userlib::{print, println, read_line};

/// 显示提示并读取一行，返回不含 NUL 的有效字节数。
pub fn read_prompt(prompt: &str, buf: &mut [u8]) -> usize {
    print(prompt);
    let len = read_line(buf);
    let mut end = len.min(buf.len());
    while end > 0 && (buf[end - 1] == b'\r' || buf[end - 1] == b'\n') {
        end -= 1;
    }
    end
}

/// 要求逐字输入确认词（不区分大小写）；空行视为取消。
#[must_use]
pub fn confirm_word(word: &str) -> bool {
    let mut buf = [0u8; 32];
    let n = read_prompt("Type 'YES' to continue: ", &mut buf);
    if n == 0 {
        return false;
    }
    let got = &buf[..n];
    got.eq_ignore_ascii_case(word.as_bytes())
}

/// 严格解析十进制 `u32`，拒绝空串、符号、尾随垃圾和溢出。
#[must_use]
pub fn parse_u32(input: &[u8]) -> Option<u32> {
    if input.is_empty() {
        return None;
    }
    let mut value = 0u32;
    for &b in input {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
    }
    Some(value)
}

/// 主机名校验：1..=63 字节，仅小写字母、数字与连字符，首尾不能为连字符。
#[must_use]
pub fn valid_hostname(name: &[u8]) -> bool {
    if name.is_empty() || name.len() > 63 {
        return false;
    }
    if name[0] == b'-' || name[name.len() - 1] == b'-' {
        return false;
    }
    name.iter()
        .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// 把扇区数（512 字节/扇区）打印为约整数 MiB 提示。
pub fn print_disk_size(sectors: u32) {
    let mib = u64::from(sectors) / 2048;
    userlib::line(|w| {
        w.s("").d(i64::try_from(mib).unwrap_or(i64::MAX)).s(" MiB");
    });
}

/// 简单打印带错误码的行。
pub fn print_error(prefix: &str, message: &str, code: Option<i64>) {
    print(prefix);
    if let Some(c) = code {
        userlib::line(|w| {
            w.s("").s(message).s(" (error ").d(c).s(")");
        });
    } else {
        println(message);
    }
}
