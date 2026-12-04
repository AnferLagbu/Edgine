//! Multiboot2 帧缓冲信息解析
//!
//! 解析 Multiboot2 `FRAMEBUFFER_INFO` tag (type=8)，
//! 提取物理帧缓冲地址、分辨率、像素格式等信息。
//!
//! # Safety
//! `FB_INFO` 使用 `spin::Once` 确保启动早期写入一次，之后只读。
//! `FRAMEBUFFER_TAG_TYPE` = 8 对应 Multiboot2 spec 3.6.12。

use crate::privileged::sync::OnceLock;
/// Multiboot2 帧缓冲信息 tag 的类型编号 (spec 3.6.12)
pub const MULTIBOOT2_TAG_FRAMEBUFFER: u32 = 8;

/// Multiboot2 帧缓冲信息 (物理地址 / 行距 / 分辨率 / 位深 / 通道掩码)
#[derive(Debug, Clone, Copy)]
pub struct FramebufferInfo {
    /// 帧缓冲物理起始地址
    pub addr: u64,
    /// 每行字节数 (含填充)
    pub pitch: u32,
    /// 水平像素数
    pub width: u32,
    /// 垂直像素数
    pub height: u32,
    /// 每像素位深
    pub bpp: u8,
    /// 帧缓冲类型 (0 = 索引色, 1 = RGB, 2 = 文本)
    pub fb_type: u8,
    /// 红色通道起始位
    pub red_field_position: u8,
    /// 红色通道位宽
    pub red_mask_size: u8,
    /// 绿色通道起始位
    pub green_field_position: u8,
    /// 绿色通道位宽
    pub green_mask_size: u8,
    /// 蓝色通道起始位
    pub blue_field_position: u8,
    /// 蓝色通道位宽
    pub blue_mask_size: u8,
}

impl Default for FramebufferInfo {
    fn default() -> Self {
        Self::new()
    }
}

impl FramebufferInfo {
    /// 构造全零初值 (尚未解析 tag 时的占位)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            addr: 0,
            pitch: 0,
            width: 0,
            height: 0,
            bpp: 0,
            fb_type: 0,
            red_field_position: 0,
            red_mask_size: 0,
            green_field_position: 0,
            green_mask_size: 0,
            blue_field_position: 0,
            blue_mask_size: 0,
        }
    }

    /// 判定帧缓冲信息是否有效 (地址非零且分辨率与位深均大于零)
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.addr != 0 && self.width > 0 && self.height > 0 && self.bpp > 0
    }

    /// 实际扫描区字节数 (`pitch * height`); 溢出或无效时返回 `None`
    #[must_use]
    pub fn size(&self) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        u64::from(self.pitch).checked_mul(u64::from(self.height))
    }
}

static FB_INFO: OnceLock<FramebufferInfo> = OnceLock::new();

/// 获取已解析的帧缓冲信息; 若 Multiboot2 tag 尚未解析则返回 `None`
pub fn get_framebuffer_info() -> Option<&'static FramebufferInfo> {
    FB_INFO.get()
}

/// 从 Multiboot2 tag 中解析帧缓冲信息
///
/// `tag_data` 指向 tag 的 payload 起始位置 (tag 头部的 type/size 之后)
/// `tag_size` 是整个 tag 的大小 (包含 type/size 头部)
///
/// tag type=8 的 layout (Multiboot2 spec 3.6.12):
///   u32  type = 8
///   u32  size
///   u64  `framebuffer_addr`
///   u32  `framebuffer_pitch`
///   u32  `framebuffer_width`
///   u32  `framebuffer_height`
///   u8   `framebuffer_bpp`
///   u8   `framebuffer_type`    (0=索引色, 1=RGB, 2=文本)
///   u16  reserved
///   — 若 type==1 (RGB):
///   u8   `red_field_position`
///   u8   `red_mask_size`
///   u8   `green_field_position`
///   u8   `green_mask_size`
///   u8   `blue_field_position`
///   u8   `blue_mask_size`
///
/// # Safety
/// `tag_data` 必须指向多引导信息中有效的 framebuffer 标签载荷, 且至少覆盖
/// 偏移 0..=29 的字节 (type==1 时读取到偏移 29)。
pub unsafe fn parse_framebuffer_tag(tag_data: *const u8, _tag_size: u32) {
    // SAFETY: 本函数 `# Safety` 要求 `tag_data` 指向有效 framebuffer 标签载荷且覆盖
    // 偏移 0..=29 字节. 下列读取 (u64@0 / u32@8,12,16 / u8@20,21, type==1 时
    // u8@24..=29) 全部落在该范围内; 多字节值用 `read_unaligned` 取值, 不构造引用.
    unsafe {
        let addr = tag_data.cast::<u64>().read_unaligned();
        let pitch = tag_data.add(8).cast::<u32>().read_unaligned();
        let width = tag_data.add(12).cast::<u32>().read_unaligned();
        let height = tag_data.add(16).cast::<u32>().read_unaligned();
        let bpp = *(tag_data.add(20));
        let fb_type = *(tag_data.add(21));

        let mut fb = FramebufferInfo {
            addr,
            pitch,
            width,
            height,
            bpp,
            fb_type,
            ..FramebufferInfo::new()
        };

        if fb_type == 1 {
            fb.red_field_position = *(tag_data.add(24));
            fb.red_mask_size = *(tag_data.add(25));
            fb.green_field_position = *(tag_data.add(26));
            fb.green_mask_size = *(tag_data.add(27));
            fb.blue_field_position = *(tag_data.add(28));
            fb.blue_mask_size = *(tag_data.add(29));
        }

        FB_INFO.get_or_init(|slot| {
            slot.write(fb);
        });
    }
}
