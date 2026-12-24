//! 标准 IEEE CRC-32（多项式 `0xEDB88320`），用于安装载荷完整性校验。

/// 增量计算 CRC-32。
#[derive(Clone, Copy)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    /// 新建初始状态。
    #[must_use]
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// 追加一段字节。
    pub fn update(&mut self, data: &[u8]) {
        for &byte in data {
            self.state ^= u32::from(byte);
            for _ in 0..8 {
                let mask = 0u32.wrapping_sub(self.state & 1);
                self.state = (self.state >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    /// 返回最终校验值。
    #[must_use]
    pub const fn finish(self) -> u32 {
        !self.state
    }
}
