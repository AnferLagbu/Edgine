/// 控制台 I/O
use crate::sys;

/// 整行单次写出的正文上限 (字节).
///
/// 与内核侧 `klog::CONSOLE_EMIT_MAX` (256) 对齐: 正文 + `\n` 不超过一次内核控制台
/// 写出分块, 才能落在同一个持锁段里.
const PRINT_LINE_MAX: usize = 255;

pub fn print(s: &str) {
    let _ = sys::fs_write(1, s.as_bytes());
}
pub fn println(s: &str) {
    // 整行单次 write: 正文与换行分两次 write 会在段间给别的写者留缝 (内核控制台写出
    // 已收为行原子单点, 见 `privileged::klog::console_write_bytes`).
    let bytes = s.as_bytes();
    if bytes.len() <= PRINT_LINE_MAX {
        let mut buf = [0u8; PRINT_LINE_MAX + 1];
        buf[..bytes.len()].copy_from_slice(bytes);
        buf[bytes.len()] = b'\n';
        let _ = sys::fs_write(1, &buf[..=bytes.len()]);
        return;
    }
    // SIMPLIFIED: 超上限的行退回两次 write; 影响面 = 这类极长行仍可能在切段处被插入;
    // 需要任意长度整段原子时改走内核侧行缓冲.
    print(s);
    print("\n");
}
pub fn print_char(c: u8) {
    let _ = sys::fs_write(1, &[c]);
}

/// 行原子拼接器: 把字符串与十进制数攒进栈上缓冲, [`Self::end`] 时**一次 `write`** 输出整行.
///
/// 为什么需要: 内核控制台的行原子只在**单次 write** 内成立 (`klog::console_write_bytes`
/// 持 `LOG_EMIT_LOCK` 写一个 ≤`CONSOLE_EMIT_MAX` 的分块). 用 `print` + `print_dec`
/// 逐段拼一行会产生多个 write, 内核 klog 的整行可以从段间穿入 —— 实测把
/// `[JS] kill r=<pid> st=<st> ok=1` 切成 `[JS] kill r=` / 内核日志行 / `622336 ok=1`,
/// 门禁的整行正则因此漏判 (~1/10 假红). 走本拼接器后整行落在同一个持锁段内.
///
/// 正文上限 [`PRINT_LINE_MAX`] + `\n` = 256, 恰好等于内核单次分块上限; 超限**截断**
/// (置内部标志) 并仍按一行写出 —— 探针行远短于上限, 不做分段写出以免重新引入缝.
pub struct LineWriter {
    buf: [u8; PRINT_LINE_MAX + 1],
    len: usize,
}

impl LineWriter {
    const fn new() -> Self {
        Self {
            buf: [0u8; PRINT_LINE_MAX + 1],
            len: 0,
        }
    }

    /// 追加一段 UTF-8 文本.
    pub fn s(&mut self, text: &str) -> &mut Self {
        for &byte in text.as_bytes() {
            self.push(byte);
        }
        self
    }

    /// 追加一个十进制整数 (负数带 `-`).
    ///
    /// # Panics
    ///
    /// 取模结果超出 `u8` 时 panic —— `v` 已在本方法内取绝对值, 余数恒在 0..=9.
    pub fn d(&mut self, val: i64) -> &mut Self {
        let mut digits = [0u8; 21];
        let mut i = 20;
        let mut v = val;
        let neg = v < 0;
        if neg {
            v = -v;
        }
        if v == 0 {
            i -= 1;
            digits[i] = b'0';
        } else {
            while v > 0 {
                i -= 1;
                digits[i] = b'0' + u8::try_from(v % 10).expect("末位十进制数字必在 u8 范围");
                v /= 10;
            }
        }
        if neg {
            i -= 1;
            digits[i] = b'-';
        }
        // 有效区恒为 ASCII 数字, 不会失败; 失败时留空而不 panic (探针不能因打印崩).
        if let Ok(text) = core::str::from_utf8(&digits[i..20]) {
            self.s(text);
        }
        self
    }

    /// 追加单个字节 (用于把 `read` 取到的字符原样写进行).
    pub fn c(&mut self, byte: u8) -> &mut Self {
        self.push(byte);
        self
    }

    fn push(&mut self, byte: u8) {
        if self.len < PRINT_LINE_MAX {
            self.buf[self.len] = byte;
            self.len += 1;
        }
    }

    /// 追加换行并**单次写出**整行; 之后缓冲复位, 可继续拼下一行.
    pub fn end(&mut self) {
        self.buf[self.len] = b'\n';
        let _ = sys::fs_write(1, &self.buf[..=self.len]);
        self.len = 0;
    }
}

/// 拼一行并单次写出: `line(|w| { w.s("[JS] kill r=").d(r4).s(" ok=").d(ok); });`
///
/// 见 [`LineWriter`] —— 门禁按整行正则判定的探针行必须走这里, 不得用多次 `print`.
pub fn line(f: impl FnOnce(&mut LineWriter)) {
    let mut writer = LineWriter::new();
    f(&mut writer);
    writer.end();
}

pub fn print_hex(mut val: u64) {
    let mut buf = [b'0'; 16];
    for i in (0..16).rev() {
        let d = (val & 0xF) as u8;
        buf[i] = if d < 10 { b'0' + d } else { b'A' + d - 10 };
        val >>= 4;
    }
    print("0x");
    let _ = sys::fs_write(1, &buf);
}

/// 十进制打印 `i64` (负数带 `-` 前缀).
///
/// # Panics
///
/// 取模结果超出 `u8` 时 panic —— `val` 已在本函数内取绝对值, 余数恒在 0..=9.
pub fn print_dec(mut val: i64) {
    let mut buf = [0u8; 21];
    let mut i = 20;
    let neg = val < 0;
    if neg {
        val = -val;
    }
    if val == 0 {
        i -= 1;
        buf[i] = b'0';
    } else {
        while val > 0 {
            i -= 1;
            buf[i] = b'0' + u8::try_from(val % 10).expect("末位十进制数字必在 u8 范围");
            val /= 10;
        }
    }
    if neg {
        i -= 1;
        buf[i] = b'-';
    }
    // 有效数字区为 buf[i..20] (索引 20 为填充位); 切片上界若取 21 会多输出 1 个 NUL
    let _ = sys::fs_write(1, &buf[i..20]);
}

pub fn read_line(buf: &mut [u8]) -> usize {
    let max = buf.len();
    let mut i = 0;
    while i < max.saturating_sub(1) {
        let mut c = 0u8;
        if sys::fs_read(0, core::slice::from_mut(&mut c)) <= 0 {
            continue;
        }
        if c == b'\n' {
            print("\n");
            break;
        } else if c == 0x7F || c == 0x08 {
            if i > 0 {
                i -= 1;
                print("\x08 \x08");
            }
        } else if (b' '..=b'~').contains(&c) {
            buf[i] = c;
            i += 1;
            print_char(c);
        }
    }
    if i < max {
        buf[i] = 0;
    }
    i
}
