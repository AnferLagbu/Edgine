//! DRM 显示后端实现 — simpledrm 固定模式与 Bochs/DISPI 最小 KMS 后端.
//!
//! 后端契约定义在 [`crate::functions::driver::display::controller`] 的
//! [`DisplayController`]（与 `controller.rs` 的最小 KMS 核心类型同源）:
//! 本模块只提供具体后端（simpledrm 固定模式 / Bochs VRAM + 硬件 page flip）、
//! 像素 fourcc 布局辅助与运行时后端选择，不承载所有权状态机.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;

use super::super::display::controller::{
    DisplayController, DisplayMode, DumbObject, PreparedFrame, PresentAction, VramFreePool,
    VramRegion,
};
use crate::privileged::driver::PixelFormat;
use crate::privileged::driver::display::bochs::{self, BochsKmsInfo};
use crate::privileged::sync::IrqSpinLock;

/// Bochs VRAM 分配池最大同时存活区间数（含所有 file 的 dumb buffer）.
pub(crate) const MAX_VRAM_ALLOCS: usize = 64;
/// Bochs KMS 支持的模式（`800x600` / `1024x768` / `1280x720`，32 位 XRGB）.
const BOCHS_MODES: [DisplayMode; 3] = [
    DisplayMode {
        width: 800,
        height: 600,
        refresh_rate: 60,
        pixel_format: PixelFormat::Argb8888,
        preferred: true,
    },
    DisplayMode {
        width: 1024,
        height: 768,
        refresh_rate: 60,
        pixel_format: PixelFormat::Argb8888,
        preferred: false,
    },
    DisplayMode {
        width: 1280,
        height: 720,
        refresh_rate: 60,
        pixel_format: PixelFormat::Argb8888,
        preferred: false,
    },
];

/// Bochs VRAM 空闲区间状态（受 `BOCHS_VRAM_POOL.state` 锁保护）.
struct VramPoolState {
    /// VRAM 总字节数.
    total: u64,
    /// 已分配区间 `(offset, size)`.
    allocs: [(u64, u64); MAX_VRAM_ALLOCS],
    /// 已分配区间数量.
    count: usize,
}

impl VramPoolState {
    const fn new(total: u64) -> Self {
        Self {
            total,
            allocs: [(0, 0); MAX_VRAM_ALLOCS],
            count: 0,
        }
    }
}

/// Bochs VRAM 分配池（first-fit + 显式回收，供 [`VramRegion`] `Drop` 归还）.
struct BochsVramPool {
    state: IrqSpinLock<VramPoolState>,
}

impl BochsVramPool {
    fn new(total: u64) -> Arc<Self> {
        Arc::new(Self {
            state: IrqSpinLock::named_lazy("BOCHS_VRAM_POOL.state", VramPoolState::new(total)),
        })
    }

    fn allocate(&self, size: u64, align: u64) -> Option<u64> {
        if size == 0 || align == 0 {
            return None;
        }
        let mut state = self.state.lock();
        if state.count >= MAX_VRAM_ALLOCS {
            return None;
        }
        let mut cursor = 0u64;
        loop {
            let rem = cursor % align;
            if rem != 0 {
                cursor = cursor.checked_add(align - rem)?;
            }
            let end = cursor.checked_add(size)?;
            if end > state.total {
                return None;
            }
            let mut conflict_end: Option<u64> = None;
            for &(base, len) in &state.allocs[..state.count] {
                let alloc_end = base.checked_add(len)?;
                if cursor < alloc_end && end > base {
                    conflict_end = Some(match conflict_end {
                        Some(current) => current.max(alloc_end),
                        None => alloc_end,
                    });
                }
            }
            if let Some(next) = conflict_end {
                cursor = next;
                continue;
            }
            let slot = state.count;
            state.allocs[slot] = (cursor, size);
            state.count = slot + 1;
            return Some(cursor);
        }
    }
}

impl VramFreePool for BochsVramPool {
    fn free(&self, offset: u64, size: u64) {
        let mut state = self.state.lock();
        for idx in 0..state.count {
            let (base, len) = state.allocs[idx];
            if base == offset && len == size {
                for dst in idx..state.count.saturating_sub(1) {
                    state.allocs[dst] = state.allocs[dst + 1];
                }
                let next_count = state.count.saturating_sub(1);
                state.count = next_count;
                state.allocs[next_count] = (0, 0);
                return;
            }
        }
    }
}

/// 生产 simpledrm 后端 — 启动固定模式 CPU 拷贝呈现.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SimpledrmBackend {
    mode: DisplayMode,
}

impl SimpledrmBackend {
    /// 由固定模式构造后端.
    pub const fn new(mode: DisplayMode) -> Self {
        Self { mode }
    }
}

impl DisplayController for SimpledrmBackend {
    fn name(&self) -> &'static str {
        "simpledrm"
    }

    fn modes(&self) -> &[DisplayMode] {
        core::slice::from_ref(&self.mode)
    }

    fn gui_owner(&self) -> Option<u64> {
        crate::privileged::console::display_gui_owner()
    }

    fn claim_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_claim(cookie)
    }

    fn release_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_release(cookie)
    }

    fn prepare_frame(&self, object: &DumbObject, mode: DisplayMode) -> Option<PreparedFrame> {
        if mode.width != self.mode.width
            || mode.height != self.mode.height
            || mode.pixel_format != self.mode.pixel_format
        {
            return None;
        }
        let row_bytes = u64::from(object.width)
            .checked_mul(u64::from(fourcc_bpp_for_format(mode.pixel_format)))?
            / 8;
        if object.width != mode.width
            || object.height != mode.height
            || u64::from(object.pitch) < row_bytes
        {
            return None;
        }
        let pages = object.storage.snapshot_pages()?;
        Some(PreparedFrame {
            width: mode.width,
            height: mode.height,
            pitch: object.pitch,
            format: mode.pixel_format,
            pages,
            vram_offset: 0,
        })
    }

    fn present(
        &self,
        cookie: u64,
        mode: DisplayMode,
        frame: &PreparedFrame,
        _action: PresentAction,
    ) -> bool {
        if mode.width != self.mode.width
            || mode.height != self.mode.height
            || mode.pixel_format != self.mode.pixel_format
        {
            return false;
        }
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
        current_timestamp()
    }
}

/// 生产 Bochs/DISPI 最小 KMS 后端 — VRAM dumb buffer + 硬件 page flip.
pub(crate) struct BochsBackend {
    modes: [DisplayMode; 3],
    pool: Arc<BochsVramPool>,
    vram_size: u64,
}

impl BochsBackend {
    /// 由 privileged 探测结果构造 Bochs 后端.
    pub fn new(info: BochsKmsInfo) -> Self {
        Self {
            modes: BOCHS_MODES,
            pool: BochsVramPool::new(info.vram_size),
            vram_size: info.vram_size,
        }
    }
}

impl DisplayController for BochsBackend {
    fn name(&self) -> &'static str {
        "bochs-kms"
    }

    fn modes(&self) -> &[DisplayMode] {
        &self.modes
    }

    fn vram_size(&self) -> u64 {
        self.vram_size
    }

    fn allocate_vram(&self, size: u64, align: u64) -> Option<VramRegion> {
        let offset = self.pool.allocate(size, align)?;
        let pool: Arc<dyn VramFreePool> = self.pool.clone();
        Some(VramRegion::new(offset, size, pool))
    }

    fn gui_owner(&self) -> Option<u64> {
        crate::privileged::console::display_gui_owner()
    }

    fn claim_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_claim(cookie)
    }

    fn release_gui(&self, cookie: u64) -> bool {
        crate::privileged::console::display_gui_release(cookie)
    }

    fn prepare_frame(&self, object: &DumbObject, mode: DisplayMode) -> Option<PreparedFrame> {
        if mode.pixel_format != PixelFormat::Argb8888 {
            return None;
        }
        if object.width != mode.width || object.height != mode.height {
            return None;
        }
        let row_bytes = u64::from(mode.width)
            .checked_mul(u64::from(fourcc_bpp_for_format(mode.pixel_format)))?
            / 8;
        if u64::from(object.pitch) != row_bytes {
            return None;
        }
        let offset = object.vram_offset()?;
        let end = offset.checked_add(object.size)?;
        if end > self.vram_size || !offset.is_multiple_of(u64::from(object.pitch)) {
            return None;
        }
        let pages = object.storage.snapshot_pages()?;
        Some(PreparedFrame {
            width: mode.width,
            height: mode.height,
            pitch: object.pitch,
            format: mode.pixel_format,
            pages,
            vram_offset: offset,
        })
    }

    fn present(
        &self,
        cookie: u64,
        mode: DisplayMode,
        frame: &PreparedFrame,
        action: PresentAction,
    ) -> bool {
        crate::privileged::console::display_gui_present_kms(
            cookie,
            (mode.width, mode.height, frame.pitch),
            frame.format,
            frame.vram_offset,
            &frame.pages,
            action == PresentAction::SetCrtc,
        )
    }

    fn current_vblank(&self) -> Option<u32> {
        bochs::current_vblank()
    }

    fn wait_vblank(&self) -> Option<u32> {
        bochs::wait_vblank()
    }

    fn timestamp(&self) -> (u32, u32) {
        current_timestamp()
    }
}

/// 运行时选中的生产显示后端.
pub(crate) enum ActiveBackend {
    /// 固定模式 simpledrm（无 Bochs 设备或 aarch64 首轮）.
    Simple(SimpledrmBackend),
    /// Bochs/DISPI 最小 KMS.
    Bochs(BochsBackend),
}

impl ActiveBackend {
    /// 按 privileged 探测结果选择 KMS 或 simpledrm 后端.
    pub fn detect() -> Option<Self> {
        if let Some(info) = bochs::kms_info() {
            return Some(Self::Bochs(BochsBackend::new(info)));
        }
        let guard = crate::privileged::driver::get_framebuffer()?;
        let fb = guard.as_ref()?;
        let mode = DisplayMode {
            width: fb.width(),
            height: fb.height(),
            refresh_rate: 60,
            pixel_format: fb.format(),
            preferred: true,
        };
        Some(Self::Simple(SimpledrmBackend::new(mode)))
    }
}

impl DisplayController for ActiveBackend {
    fn name(&self) -> &'static str {
        match self {
            Self::Simple(backend) => backend.name(),
            Self::Bochs(backend) => backend.name(),
        }
    }

    fn modes(&self) -> &[DisplayMode] {
        match self {
            Self::Simple(backend) => backend.modes(),
            Self::Bochs(backend) => backend.modes(),
        }
    }

    fn vram_size(&self) -> u64 {
        match self {
            Self::Simple(backend) => backend.vram_size(),
            Self::Bochs(backend) => backend.vram_size(),
        }
    }

    fn allocate_vram(&self, size: u64, align: u64) -> Option<VramRegion> {
        match self {
            Self::Simple(backend) => backend.allocate_vram(size, align),
            Self::Bochs(backend) => backend.allocate_vram(size, align),
        }
    }

    fn gui_owner(&self) -> Option<u64> {
        match self {
            Self::Simple(backend) => backend.gui_owner(),
            Self::Bochs(backend) => backend.gui_owner(),
        }
    }

    fn claim_gui(&self, cookie: u64) -> bool {
        match self {
            Self::Simple(backend) => backend.claim_gui(cookie),
            Self::Bochs(backend) => backend.claim_gui(cookie),
        }
    }

    fn release_gui(&self, cookie: u64) -> bool {
        match self {
            Self::Simple(backend) => backend.release_gui(cookie),
            Self::Bochs(backend) => backend.release_gui(cookie),
        }
    }

    fn prepare_frame(&self, object: &DumbObject, mode: DisplayMode) -> Option<PreparedFrame> {
        match self {
            Self::Simple(backend) => backend.prepare_frame(object, mode),
            Self::Bochs(backend) => backend.prepare_frame(object, mode),
        }
    }

    fn present(
        &self,
        cookie: u64,
        mode: DisplayMode,
        frame: &PreparedFrame,
        action: PresentAction,
    ) -> bool {
        match self {
            Self::Simple(backend) => backend.present(cookie, mode, frame, action),
            Self::Bochs(backend) => backend.present(cookie, mode, frame, action),
        }
    }

    fn current_vblank(&self) -> Option<u32> {
        match self {
            Self::Simple(backend) => backend.current_vblank(),
            Self::Bochs(backend) => backend.current_vblank(),
        }
    }

    fn wait_vblank(&self) -> Option<u32> {
        match self {
            Self::Simple(backend) => backend.wait_vblank(),
            Self::Bochs(backend) => backend.wait_vblank(),
        }
    }

    fn timestamp(&self) -> (u32, u32) {
        match self {
            Self::Simple(backend) => backend.timestamp(),
            Self::Bochs(backend) => backend.timestamp(),
        }
    }
}

/// 当前单调时间戳 `(tv_sec, tv_usec)`（源自内核 uptime）.
fn current_timestamp() -> (u32, u32) {
    let secs = crate::privileged::timer::get_uptime_s();
    let ms = crate::privileged::timer::get_uptime_ms() % 1000;
    let sec_u32 = u32::try_from(secs.min(u64::from(u32::MAX))).unwrap_or(u32::MAX);
    let usec_u32 = u32::try_from(ms.saturating_mul(1000)).unwrap_or(0);
    (sec_u32, usec_u32)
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

#[cfg(test)]
mod tests {
    use super::{BochsVramPool, VramFreePool};

    #[test]
    fn vram_pool_first_fit_reuse_and_exhaustion() {
        let pool = BochsVramPool::new(10_000);
        let a = pool.allocate(3_000, 64).expect("a");
        let b = pool.allocate(3_000, 64).expect("b");
        let c = pool.allocate(3_984, 64).expect("c");
        assert_eq!((a, b, c), (0, 3_008, 6_016));
        assert_eq!(pool.allocate(16, 64), None);
        // 释放中间区块后 first-fit 应复用该空洞.
        pool.free(b, 3_000);
        let d = pool.allocate(2_000, 64).expect("d");
        assert_eq!(d, 3_008);
        // 空洞剩余 1008 字节; 对齐到 64 后仅能容纳 960 字节.
        assert_eq!(pool.allocate(961, 64), None);
        let e = pool.allocate(960, 64).expect("e");
        assert_eq!(e, 5_056);
        pool.free(a, 3_000);
        pool.free(d, 2_000);
        pool.free(e, 960);
        pool.free(c, 3_984);
        assert_eq!(pool.allocate(5_000, 64), Some(0));
        assert_eq!(pool.allocate(1_000, 64), Some(5_056));
        assert_eq!(pool.allocate(1, 1), Some(5_000));
    }
}
