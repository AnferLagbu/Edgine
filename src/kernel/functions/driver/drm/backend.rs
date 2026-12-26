//! DRM 显示后端边界 — dumb buffer 对象、帧准备与显示后端接口.
//!
//! 后端只负责两件事:
//! 1. 以无锁、可睡眠的上下文把 dumb buffer 页快照成 [`PreparedFrame`];
//! 2. 按当前 GUI 显示权令牌把 [`PreparedFrame`] 落屏, 并把 GUI 认领/释放
//!    转交 `privileged::console` 的显示权仲裁.
//!
//! 状态机 ([`super::card::DrmCard`]) 通过本 trait 调后端, 自身不直接持有
//! scanout 或控制台锁; 这使 host 侧 mock 后端可以完整覆盖所有权与生命周期,
//! 而生产 `simpledrm` 后端只在真正落屏时进入 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER`.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::functions::fs::KernelError;
use crate::privileged::driver::PixelFormat;
use crate::privileged::mm::{AnonShared, PAGE_SIZE, PhysAddr};

/// dumb buffer 单边最大像素数.
pub(crate) const MAX_DUMB_DIM: u32 = 8192;
/// dumb buffer 最大字节数（含行距对齐）.
pub(crate) const MAX_DUMB_BYTES: u64 = 32 * 1024 * 1024;
/// dumb buffer 行距对齐粒度（字节）.
const DUMB_PITCH_ALIGN: u64 = 64;

/// 固定显示模式与扫描输出格式.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DrmModeSpec {
    /// 可见宽度（像素）.
    pub width: u32,
    /// 可见高度（像素）.
    pub height: u32,
    /// 扫描输出像素格式.
    pub pixel_format: PixelFormat,
}

/// 内核拥有的 dumb buffer 对象.
///
/// 页由 [`AnonShared`] 持有: 用户 `mmap` 的 VMA、framebuffer 对象和正在
/// 呈现的 [`PreparedFrame`] 都共享同一个 `Arc`，最后一个引用释放才归还页.
pub(crate) struct DumbObject {
    /// 创建时宽度（像素）.
    pub width: u32,
    /// 创建时高度（像素）.
    pub height: u32,
    /// 每像素位数（16/24/32）.
    pub bpp: u32,
    /// 行距（字节，已按 64 字节向上对齐）.
    pub pitch: u32,
    /// 逻辑字节数（`pitch * height`）.
    pub size: u64,
    /// 页对齐后的匿名共享存储.
    pub storage: Arc<AnonShared>,
    /// 页对齐后的字节数.
    pub aligned_len: usize,
}

impl DumbObject {
    /// 按 `CREATE_DUMB` 参数校验并创建对象.
    ///
    /// 在调用方持有的 `DRM_CARD` 锁**外**调用: 会分配 `Arc`/行距与对象，
    /// 仅分配页元数据（页本身在首次访问/呈现快照时按需分配）.
    ///
    /// # Errors
    /// 宽高越界、bpp 非法、字节数超上限或 `size` 转换失败时返回 `EINVAL`.
    pub fn create(width: u32, height: u32, bpp: u32) -> Result<Arc<Self>, KernelError> {
        if width == 0 || height == 0 || width > MAX_DUMB_DIM || height > MAX_DUMB_DIM {
            return Err(KernelError::InvalidArgument);
        }
        if !matches!(bpp, 16 | 24 | 32) {
            return Err(KernelError::InvalidArgument);
        }
        let row_bytes = u64::from(width)
            .checked_mul(u64::from(bpp))
            .ok_or(KernelError::InvalidArgument)?
            / 8;
        let pitch_u64 = row_bytes
            .checked_add(DUMB_PITCH_ALIGN - 1)
            .ok_or(KernelError::InvalidArgument)?
            & !(DUMB_PITCH_ALIGN - 1);
        let pitch = u32::try_from(pitch_u64).map_err(|_| KernelError::InvalidArgument)?;
        let size = u64::from(pitch)
            .checked_mul(u64::from(height))
            .ok_or(KernelError::InvalidArgument)?;
        if size > MAX_DUMB_BYTES {
            return Err(KernelError::InvalidArgument);
        }
        let page = usize::try_from(PAGE_SIZE).map_err(|_| KernelError::InvalidArgument)?;
        if page == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let size_usize = usize::try_from(size).map_err(|_| KernelError::InvalidArgument)?;
        let aligned_len = size_usize
            .checked_add(page - 1)
            .ok_or(KernelError::InvalidArgument)?
            & !(page - 1);
        Ok(Arc::new(Self {
            width,
            height,
            bpp,
            pitch,
            size,
            storage: Arc::new(AnonShared::new(aligned_len)),
            aligned_len,
        }))
    }
}

/// 一帧待呈现数据的快照.
///
/// `pages` 是对象全部页的物理地址快照（按页序），由 `Arc<DumbObject>` 在
/// 呈现期间保证页不被归还；后端在 `DRM_CARD`/`GFX_CONSOLE` 锁外构造并析构.
pub(crate) struct PreparedFrame {
    /// 宽度（像素）.
    pub width: u32,
    /// 高度（像素）.
    pub height: u32,
    /// 行距（字节）.
    pub pitch: u32,
    /// 像素格式.
    pub format: PixelFormat,
    /// 全页物理地址快照.
    pub pages: Vec<PhysAddr>,
}

/// DRM 显示后端接口.
pub(crate) trait DrmBackend: Send + Sync {
    /// 当前 GUI 显示权令牌.
    fn gui_owner(&self) -> Option<u64>;
    /// 认领 GUI 显示权.
    fn claim_gui(&self, cookie: u64) -> bool;
    /// 释放 GUI 显示权并恢复控制台.
    fn release_gui(&self, cookie: u64) -> bool;
    /// 在锁外准备一帧（页快照；失败返回 `None`）.
    fn prepare(&self, object: &DumbObject) -> Option<PreparedFrame>;
    /// 在锁外按令牌落屏.
    fn present(&self, cookie: u64, frame: &PreparedFrame) -> bool;
    /// 当前时间戳 `(tv_sec, tv_usec)`，用于完成事件.
    fn timestamp(&self) -> (u32, u32);
}

/// 生产 simpledrm 后端 — CPU 拷贝呈现.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SimpledrmBackend {
    mode: DrmModeSpec,
}

impl SimpledrmBackend {
    /// 由固定模式构造后端.
    pub const fn new(mode: DrmModeSpec) -> Self {
        Self { mode }
    }
}

impl DrmBackend for SimpledrmBackend {
    fn gui_owner(&self) -> Option<u64> {
        crate::privileged::console::display_gui_owner()
    }

    fn claim_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_claim(cookie)
    }

    fn release_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_release(cookie)
    }

    fn prepare(&self, object: &DumbObject) -> Option<PreparedFrame> {
        let row_bytes = u64::from(object.width)
            .checked_mul(u64::from(fourcc_bpp_for_format(self.mode.pixel_format)))?
            / 8;
        if object.width != self.mode.width
            || object.height != self.mode.height
            || u64::from(object.pitch) < row_bytes
        {
            return None;
        }
        let pages = object.storage.snapshot_pages()?;
        Some(PreparedFrame {
            width: object.width,
            height: object.height,
            pitch: object.pitch,
            format: self.mode.pixel_format,
            pages,
        })
    }

    fn present(&self, cookie: u64, frame: &PreparedFrame) -> bool {
        crate::privileged::console::display_gui_present(
            cookie,
            frame.width,
            frame.height,
            frame.pitch,
            frame.format,
            &frame.pages,
        )
    }

    fn timestamp(&self) -> (u32, u32) {
        let ms = crate::privileged::timer::get_uptime_ms();
        let sec = ms / 1000;
        let usec = (ms % 1000) * 1000;
        (
            u32::try_from(sec).unwrap_or(u32::MAX),
            u32::try_from(usec).unwrap_or(0),
        )
    }
}

/// 像素格式对应每像素位数（内部格式映射用）.
pub(crate) fn fourcc_bpp_for_format(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Rgb565 => 16,
        PixelFormat::Rgb888 | PixelFormat::Bgr888 => 24,
        PixelFormat::Argb8888
        | PixelFormat::Bgra8888
        | PixelFormat::Rgbx8888
        | PixelFormat::Xbgr8888 => 32,
    }
}

/// 判断 fourcc 是否与扫描输出像素格式内存布局兼容.
pub(crate) fn fourcc_compatible(format: PixelFormat, fourcc: u32) -> bool {
    match format {
        PixelFormat::Rgb565 => fourcc == edgine_abi::drm::DRM_FORMAT_RGB565,
        PixelFormat::Rgb888 => fourcc == edgine_abi::drm::DRM_FORMAT_BGR888,
        PixelFormat::Bgr888 => fourcc == edgine_abi::drm::DRM_FORMAT_RGB888,
        PixelFormat::Argb8888 => {
            fourcc == edgine_abi::drm::DRM_FORMAT_XRGB8888
                || fourcc == edgine_abi::drm::DRM_FORMAT_ARGB8888
        }
        PixelFormat::Rgbx8888 => {
            fourcc == edgine_abi::drm::DRM_FORMAT_XBGR8888
                || fourcc == edgine_abi::drm::DRM_FORMAT_ABGR8888
        }
        PixelFormat::Xbgr8888 => {
            fourcc == edgine_abi::drm::DRM_FORMAT_RGBX8888
                || fourcc == edgine_abi::drm::DRM_FORMAT_RGBA8888
        }
        PixelFormat::Bgra8888 => {
            fourcc == edgine_abi::drm::DRM_FORMAT_BGRX8888
                || fourcc == edgine_abi::drm::DRM_FORMAT_BGRA8888
        }
    }
}

/// fourcc 对应的每像素位数；未知或非本内核支持格式返回 `None`.
pub(crate) fn fourcc_bpp(fourcc: u32) -> Option<u32> {
    use edgine_abi::drm::{
        DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGR888, DRM_FORMAT_BGRA8888,
        DRM_FORMAT_BGRX8888, DRM_FORMAT_RGB565, DRM_FORMAT_RGB888, DRM_FORMAT_RGBA8888,
        DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };
    match fourcc {
        DRM_FORMAT_RGB565 => Some(16),
        DRM_FORMAT_RGB888 | DRM_FORMAT_BGR888 => Some(24),
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 | DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888
        | DRM_FORMAT_RGBX8888 | DRM_FORMAT_RGBA8888 | DRM_FORMAT_BGRX8888 | DRM_FORMAT_BGRA8888 => {
            Some(32)
        }
        _ => None,
    }
}

/// 旧式 `ADDFB` 的 `(bpp, depth)` → 候选 fourcc 列表；首项匹配后端格式即选中.
pub(crate) fn legacy_fourcc_candidates(bpp: u32, depth: u32) -> &'static [u32] {
    use edgine_abi::drm::{
        DRM_FORMAT_ABGR8888, DRM_FORMAT_ARGB8888, DRM_FORMAT_BGR888, DRM_FORMAT_BGRA8888,
        DRM_FORMAT_BGRX8888, DRM_FORMAT_RGB565, DRM_FORMAT_RGB888, DRM_FORMAT_RGBA8888,
        DRM_FORMAT_RGBX8888, DRM_FORMAT_XBGR8888, DRM_FORMAT_XRGB8888,
    };
    match (bpp, depth) {
        (16, 16) => &[DRM_FORMAT_RGB565],
        (24, 24) => &[DRM_FORMAT_RGB888, DRM_FORMAT_BGR888],
        (32, 24) => &[
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_XBGR8888,
            DRM_FORMAT_RGBX8888,
            DRM_FORMAT_BGRX8888,
        ],
        (32, 32) => &[
            DRM_FORMAT_ARGB8888,
            DRM_FORMAT_ABGR8888,
            DRM_FORMAT_RGBA8888,
            DRM_FORMAT_BGRA8888,
            DRM_FORMAT_XRGB8888,
            DRM_FORMAT_XBGR8888,
            DRM_FORMAT_RGBX8888,
            DRM_FORMAT_BGRX8888,
        ],
        _ => &[],
    }
}
