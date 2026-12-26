//! DRM 卡片状态机 — file/handle/framebuffer/CRTC/master 所有权与事件队列.
//!
//! 本模块是纯状态机: 所有方法在调用方持有 `DRM_CARD` 锁时执行, 不做堆分配、
//! 不取 `AnonShared.pages` / `GFX_CONSOLE` / `GLOBAL_FRAMEBUFFER` 锁, 也不
//! 析构 `Arc` 对象——被移除的 handle/fb/plan 以返回值交给调用方在锁外释放.
//! 需要落屏或页快照的路径由 `super::present_frame` 在锁外编排.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;

use edgine_abi::drm::{
    DRM_EVENT_FLIP_COMPLETE, DRM_EVENT_VBLANK_SIZE, DRM_MODE_CONNECTOR_VIRTUAL,
    DRM_MODE_ENCODER_VIRTUAL, DRM_MODE_FLAG_PHSYNC, DRM_MODE_FLAG_PVSYNC, DRM_MODE_TYPE_DRIVER,
    DRM_MODE_TYPE_PREFERRED, DrmEventVblank, DrmModeCardRes, DrmModeCrtc, DrmModeGetConnector,
    DrmModeGetEncoder, DrmModeModeinfo,
};

use super::backend::{fourcc_bpp, fourcc_compatible, legacy_fourcc_candidates};
use crate::functions::driver::display::controller::{DisplayController, DisplayMode, DumbObject};
use crate::functions::fs::KernelError;
use crate::privileged::driver::PixelFormat;
use crate::privileged::mm::{AnonShared, PAGE_SIZE};

/// 同时打开的最大 DRM file 数.
pub(crate) const MAX_FILES: usize = 8;
/// 单 file 最多可持有的 dumb handle 数.
pub(crate) const MAX_HANDLES: usize = 16;
/// 全局最多可注册的 framebuffer 数.
pub(crate) const MAX_FBS: usize = 16;
/// 单 file 待读事件队列深度（满则丢弃新事件）.
pub(crate) const MAX_EVENTS: usize = 8;
/// 单卡最多暴露的模式数（与 `DrmModeGetConnector.modes_ptr` 回填上限一致）.
pub(crate) const MAX_MODES: usize = 4;

/// 未初始化模式占位（后端 `modes()` 为空时保持 fail-closed）.
const EMPTY_MODE: DisplayMode = DisplayMode {
    width: 0,
    height: 0,
    refresh_rate: 0,
    pixel_format: PixelFormat::Rgb565,
    preferred: false,
};

/// 单条 dumb buffer handle 记录.
pub(crate) struct DrmHandle {
    /// 文件内唯一 handle 编号（非 0）.
    pub id: u32,
    /// 内核缓冲对象.
    pub object: Arc<DumbObject>,
}

/// 单条 framebuffer 对象记录.
pub(crate) struct DrmFb {
    /// 全局唯一 FB ID（非 0）.
    pub id: u32,
    /// 拥有该 FB 的 DRM file cookie.
    pub owner: u64,
    /// 引用的 dumb buffer 对象.
    pub object: Arc<DumbObject>,
    /// 宽度（像素）.
    pub width: u32,
    /// 高度（像素）.
    pub height: u32,
    /// 像素 fourcc.
    pub fourcc: u32,
    /// 对应扫描输出像素格式.
    pub pixel_format: PixelFormat,
}

/// 固定容量事件环.
#[derive(Clone, Copy)]
pub(crate) struct EventQueue {
    events: [DrmEventVblank; MAX_EVENTS],
    head: usize,
    len: usize,
    /// 队列满时丢弃的事件计数（调试/统计用）.
    pub dropped: u32,
}

impl EventQueue {
    fn new() -> Self {
        Self {
            events: [DrmEventVblank::default(); MAX_EVENTS],
            head: 0,
            len: 0,
            dropped: 0,
        }
    }

    fn push(&mut self, event: DrmEventVblank) {
        if self.len == MAX_EVENTS {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let idx = (self.head + self.len) % MAX_EVENTS;
        self.events[idx] = event;
        self.len += 1;
    }

    fn pop(&mut self) -> Option<DrmEventVblank> {
        if self.len == 0 {
            return None;
        }
        let event = self.events[self.head];
        self.head = (self.head + 1) % MAX_EVENTS;
        self.len -= 1;
        Some(event)
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// 单个 DRM file 状态.
pub(crate) struct DrmFile {
    /// file cookie（也是 GUI 显示权令牌）.
    pub id: u64,
    next_handle: u32,
    handles: [Option<DrmHandle>; MAX_HANDLES],
    events: EventQueue,
}

impl DrmFile {
    fn new(id: u64) -> Self {
        Self {
            id,
            next_handle: 1,
            handles: [const { None }; MAX_HANDLES],
            events: EventQueue::new(),
        }
    }

    fn alloc_handle_id(&mut self) -> Option<u32> {
        for _ in 0..=MAX_HANDLES {
            let candidate = self.next_handle;
            self.next_handle = if candidate == u32::MAX {
                1
            } else {
                candidate + 1
            };
            if candidate != 0
                && !self
                    .handles
                    .iter()
                    .any(|h| h.as_ref().is_some_and(|h| h.id == candidate))
            {
                return Some(candidate);
            }
        }
        None
    }
}

/// CRTC 当前扫描输出状态.
#[derive(Clone, Copy, Default)]
struct CrtcState {
    fb_id: u32,
    mode_valid: bool,
    mode: Option<DisplayMode>,
}

/// 待提交的呈现计划（`Arc` 克隆在锁外释放）.
pub(crate) struct PresentPlan {
    /// framebuffer ID.
    pub fb_id: u32,
    /// 引用的 dumb buffer 对象.
    pub object: Arc<DumbObject>,
    /// 本次呈现对应的受支持显示模式.
    pub mode: DisplayMode,
}

/// 期望排入的页翻转完成事件元数据（时间戳在锁外取得）.
#[derive(Clone, Copy)]
pub(crate) struct EventMeta {
    /// 用户透传数据.
    pub user_data: u64,
    /// 时间戳秒.
    pub tv_sec: u32,
    /// 时间戳微秒.
    pub tv_usec: u32,
}

/// `close_file` 摘出的待析构对象（锁外 drop）.
pub(crate) struct CloseRetired {
    /// 被移除的 file 状态（含 handles）.
    pub file: Option<DrmFile>,
    /// 该 file 拥有的 framebuffer（含 object `Arc`）.
    pub fbs: [Option<DrmFb>; MAX_FBS],
    /// 已摘出的 FB 个数.
    pub fb_count: usize,
    /// 该 file 关闭前是否持有 master.
    pub was_master: bool,
}

impl CloseRetired {
    const fn new() -> Self {
        Self {
            file: None,
            fbs: [const { None }; MAX_FBS],
            fb_count: 0,
            was_master: false,
        }
    }
}

/// `GETRESOURCES` 的锁内快照.
pub(crate) struct ResourcesSnapshot {
    /// 当前活跃 FB ID 列表.
    pub fb_ids: [u32; MAX_FBS],
    /// 活跃 FB 数量.
    pub fb_count: usize,
    /// 支持模式的最小宽度.
    pub min_width: u32,
    /// 支持模式的最大宽度.
    pub max_width: u32,
    /// 支持模式的最小高度.
    pub min_height: u32,
    /// 支持模式的最大高度.
    pub max_height: u32,
}

/// `GETCONNECTOR` 的锁内快照.
pub(crate) struct ConnectorSnapshot {
    /// 连接器描述（counts 待用户容量回填）.
    pub connector: DrmModeGetConnector,
    /// 最多 `MAX_MODES` 个受支持模式（首项为首选/初始模式）.
    pub modes: [DrmModeModeinfo; MAX_MODES],
    /// 有效模式数量.
    pub mode_count: usize,
}

/// DRM 卡片状态机.
pub(crate) struct DrmCard<B: DisplayController> {
    /// 显示后端（Arc 克隆在锁外释放）.
    backend: Arc<B>,
    /// 受支持模式列表（首项为首选/初始模式）.
    modes: [DisplayMode; MAX_MODES],
    /// 有效模式数量（至少为 1，空列表时退化为零尺寸 fail-closed 模式）.
    mode_count: usize,
    next_file_id: u64,
    next_fb_id: u32,
    sequence: u32,
    master: Option<u64>,
    crtc: CrtcState,
    files: [Option<DrmFile>; MAX_FILES],
    fbs: [Option<DrmFb>; MAX_FBS],
}

impl<B: DisplayController> DrmCard<B> {
    /// 构造空卡片状态机（模式列表从后端契约读取，最多保留 `MAX_MODES` 项）.
    pub fn new(backend: Arc<B>) -> Self {
        let source = backend.modes();
        let mut modes = [EMPTY_MODE; MAX_MODES];
        let mut mode_count = 0usize;
        for (dst, src) in modes.iter_mut().zip(source.iter()) {
            *dst = *src;
            mode_count += 1;
        }
        if mode_count == 0 {
            mode_count = 1;
        }
        Self {
            backend,
            modes,
            mode_count,
            next_file_id: 1,
            next_fb_id: 1,
            sequence: 1,
            master: None,
            crtc: CrtcState::default(),
            files: [const { None }; MAX_FILES],
            fbs: [const { None }; MAX_FBS],
        }
    }

    /// 查找与 `(width, height)` 精确匹配的受支持模式.
    pub fn find_mode(&self, width: u32, height: u32) -> Option<DisplayMode> {
        self.modes[..self.mode_count]
            .iter()
            .copied()
            .find(|mode| mode.width == width && mode.height == height)
    }

    fn initial_mode(&self) -> DisplayMode {
        self.modes[0]
    }

    fn active_mode(&self) -> DisplayMode {
        self.crtc.mode.unwrap_or_else(|| self.initial_mode())
    }

    /// 显示后端句柄（克隆 `Arc`，调用方在锁外使用并析构）.
    pub fn backend(&self) -> Arc<B> {
        Arc::clone(&self.backend)
    }

    /// 为一次 open 分配独立 DRM file cookie；槽位满返回 `None`.
    pub fn open_file(&mut self) -> Option<u64> {
        let slot = self.files.iter().position(Option::is_none)?;
        let id = self.next_file_id;
        self.next_file_id = if id == u64::MAX { 1 } else { id + 1 };
        self.files[slot] = Some(DrmFile::new(id));
        Some(id)
    }

    /// 该 file cookie 是否仍存在.
    pub fn file_exists(&self, file_id: u64) -> bool {
        self.files
            .iter()
            .any(|f| f.as_ref().is_some_and(|f| f.id == file_id))
    }

    /// 关闭 file: 摘出 file 与其拥有的 FB, 若为 master 则清空 master/CRTC.
    pub fn close_file(&mut self, file_id: u64) -> CloseRetired {
        let mut retired = CloseRetired::new();
        if let Some(slot) = self
            .files
            .iter_mut()
            .find(|slot| slot.as_ref().is_some_and(|f| f.id == file_id))
        {
            retired.file = slot.take();
        }
        for slot in &mut self.fbs {
            if slot.as_ref().is_some_and(|fb| fb.owner == file_id) {
                let Some(fb) = slot.take() else {
                    continue;
                };
                if self.crtc.fb_id == fb.id {
                    self.crtc = CrtcState::default();
                }
                retired.fbs[retired.fb_count] = Some(fb);
                retired.fb_count += 1;
            }
        }
        if self.master == Some(file_id) {
            self.master = None;
            self.crtc = CrtcState::default();
            retired.was_master = true;
        }
        retired
    }

    /// `SET_MASTER` 准备阶段的结果.
    pub fn prepare_set_master(
        &mut self,
        file_id: u64,
        owner_cookie: Option<u64>,
    ) -> Result<SetMasterDecision, KernelError> {
        if !self.file_exists(file_id) {
            return Err(KernelError::InvalidArgument);
        }
        if let Some(owner) = owner_cookie {
            if owner != file_id {
                return Err(KernelError::AccessDenied);
            }
            if self.master == Some(file_id) {
                return Ok(SetMasterDecision::Already);
            }
        }
        // 无有效 GUI owner（首次取得或 VT 切换/panic 撤销后的陈旧状态）:
        // 清掉陈旧 master 与 CRTC, 由调用方在锁外 claim GUI 后提交.
        self.master = None;
        self.crtc = CrtcState::default();
        Ok(SetMasterDecision::NeedClaim)
    }

    /// GUI 认领成功后提交 master 状态（清空 CRTC 以要求重新 SETCRTC）.
    pub fn finish_set_master(&mut self, file_id: u64) -> Result<(), KernelError> {
        if !self.file_exists(file_id) {
            return Err(KernelError::InvalidArgument);
        }
        self.master = Some(file_id);
        self.crtc = CrtcState::default();
        Ok(())
    }

    /// `DROP_MASTER`: 仅当前记录的 master 可释放；返回其 `file_id` 供锁外释放 `GUI`.
    pub fn drop_master(&mut self, file_id: u64) -> Result<(), KernelError> {
        if self.master != Some(file_id) {
            return Err(KernelError::InvalidArgument);
        }
        self.master = None;
        self.crtc = CrtcState::default();
        Ok(())
    }

    /// 调用方是否为当前有效 master（状态与 GUI 令牌双匹配）.
    fn authorize_master(&self, file_id: u64, owner_cookie: Option<u64>) -> Result<(), KernelError> {
        if self.master == Some(file_id) && owner_cookie == Some(file_id) {
            Ok(())
        } else {
            Err(KernelError::AccessDenied)
        }
    }

    /// 插入已分配的 dumb buffer 并返回 `(handle, pitch, size)`.
    pub fn create_dumb(
        &mut self,
        file_id: u64,
        object: &Arc<DumbObject>,
    ) -> Result<(u32, u32, u64), KernelError> {
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| f.as_ref().is_some_and(|f| f.id == file_id))
            .and_then(Option::as_mut)
        else {
            return Err(KernelError::InvalidArgument);
        };
        let handle_id = file.alloc_handle_id().ok_or(KernelError::NoMemory)?;
        let Some(slot) = file.handles.iter_mut().find(|h| h.is_none()) else {
            return Err(KernelError::NoMemory);
        };
        *slot = Some(DrmHandle {
            id: handle_id,
            object: Arc::clone(object),
        });
        Ok((handle_id, object.pitch, object.size))
    }

    /// 销毁当前 file 的 dumb handle，返回移除记录供锁外析构.
    pub fn destroy_dumb(&mut self, file_id: u64, handle_id: u32) -> Result<DrmHandle, KernelError> {
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| f.as_ref().is_some_and(|f| f.id == file_id))
            .and_then(Option::as_mut)
        else {
            return Err(KernelError::InvalidArgument);
        };
        let Some(slot) = file
            .handles
            .iter_mut()
            .find(|h| h.as_ref().is_some_and(|h| h.id == handle_id))
        else {
            return Err(KernelError::InvalidArgument);
        };
        slot.take().ok_or(KernelError::InvalidArgument)
    }

    /// `MAP_DUMB`: 返回该 handle 的伪 mmap 偏移.
    pub fn map_dumb(&self, file_id: u64, handle_id: u32) -> Result<u64, KernelError> {
        self.find_handle(file_id, handle_id)?;
        u64::from(handle_id)
            .checked_mul(PAGE_SIZE)
            .ok_or(KernelError::InvalidArgument)
    }

    fn find_handle(&self, file_id: u64, handle_id: u32) -> Result<&DrmHandle, KernelError> {
        let Some(file) = self
            .files
            .iter()
            .find_map(|slot| slot.as_ref().filter(|f| f.id == file_id))
        else {
            return Err(KernelError::InvalidArgument);
        };
        file.handles
            .iter()
            .find_map(|h| h.as_ref().filter(|h| h.id == handle_id))
            .ok_or(KernelError::InvalidArgument)
    }

    /// 解析设备共享 mmap 请求；只允许把 dumb buffer 映射为共享对象.
    ///
    /// 返回 `Ok(None)` 表示偏移/长度不匹配（不映射 scanout、不静默退化为
    /// 页缓存映射）; 调用方按 `ENODEV`/`EINVAL` 处置.
    pub fn mmap_shared(&self, file_id: u64, offset: u64, len: usize) -> Option<Arc<AnonShared>> {
        if offset == 0 || !offset.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        let Ok(handle_id) = u32::try_from(offset / PAGE_SIZE) else {
            return None;
        };
        let Ok(handle) = self.find_handle(file_id, handle_id) else {
            return None;
        };
        let page = crate::functions::intcast::usize_from_u64(PAGE_SIZE);
        if len == 0 || !len.is_multiple_of(page) {
            return None;
        }
        if len > handle.object.aligned_len {
            return None;
        }
        Some(Arc::clone(&handle.object.storage))
    }

    fn alloc_fb_id(&mut self) -> Option<u32> {
        for _ in 0..=MAX_FBS {
            let candidate = self.next_fb_id;
            self.next_fb_id = if candidate == u32::MAX {
                1
            } else {
                candidate + 1
            };
            if candidate != 0
                && !self
                    .fbs
                    .iter()
                    .any(|fb| fb.as_ref().is_some_and(|fb| fb.id == candidate))
            {
                return Some(candidate);
            }
        }
        None
    }

    /// `ADDFB`: 旧式 bpp/depth 推断格式并注册 framebuffer.
    pub fn add_fb_legacy(
        &mut self,
        file_id: u64,
        cmd: &edgine_abi::drm::DrmModeFbCmd,
    ) -> Result<u32, KernelError> {
        let candidates = legacy_fourcc_candidates(cmd.bpp, cmd.depth);
        let initial_format = self.initial_mode().pixel_format;
        let Some(&fourcc) = candidates
            .iter()
            .find(|&&fourcc| fourcc_compatible(initial_format, fourcc))
        else {
            return Err(KernelError::InvalidArgument);
        };
        self.add_fb_common(
            file_id, cmd.handle, cmd.width, cmd.height, cmd.pitch, fourcc,
        )
    }

    /// 注册 framebuffer 并校验尺寸/行距/格式/对象容量.
    fn add_fb_common(
        &mut self,
        file_id: u64,
        handle_id: u32,
        width: u32,
        height: u32,
        pitch: u32,
        fourcc: u32,
    ) -> Result<u32, KernelError> {
        if !self.file_exists(file_id) {
            return Err(KernelError::InvalidArgument);
        }
        if width == 0 || height == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let bpp = fourcc_bpp(fourcc).ok_or(KernelError::InvalidArgument)?;
        let initial_format = self.initial_mode().pixel_format;
        if !fourcc_compatible(initial_format, fourcc) {
            return Err(KernelError::InvalidArgument);
        }
        let handle = self.find_handle(file_id, handle_id)?;
        let object = Arc::clone(&handle.object);
        if object.bpp != bpp {
            return Err(KernelError::InvalidArgument);
        }
        if width > object.width || height > object.height {
            return Err(KernelError::InvalidArgument);
        }
        let row_bytes = u64::from(width)
            .checked_mul(u64::from(bpp))
            .ok_or(KernelError::InvalidArgument)?
            / 8;
        if u64::from(pitch) < row_bytes || pitch != object.pitch {
            return Err(KernelError::InvalidArgument);
        }
        let needed = u64::from(pitch)
            .checked_mul(u64::from(height))
            .ok_or(KernelError::InvalidArgument)?;
        if needed > object.size {
            return Err(KernelError::InvalidArgument);
        }
        let Some(slot) = self.fbs.iter().position(Option::is_none) else {
            return Err(KernelError::NoMemory);
        };
        let fb_id = self.alloc_fb_id().ok_or(KernelError::NoMemory)?;
        self.fbs[slot] = Some(DrmFb {
            id: fb_id,
            owner: file_id,
            object,
            width,
            height,
            fourcc,
            pixel_format: initial_format,
        });
        Ok(fb_id)
    }

    /// `ADDFB2`: 校验单平面 fourcc 与布局并注册 framebuffer.
    pub fn add_fb2(
        &mut self,
        file_id: u64,
        cmd: &edgine_abi::drm::DrmModeFbCmd2,
    ) -> Result<u32, KernelError> {
        if cmd.flags != 0 {
            return Err(KernelError::InvalidArgument);
        }
        if cmd.handles[1..].iter().any(|&h| h != 0)
            || cmd.pitches[1..].iter().any(|&p| p != 0)
            || cmd.offsets[1..].iter().any(|&o| o != 0)
        {
            return Err(KernelError::InvalidArgument);
        }
        if cmd.offsets[0] != 0 {
            return Err(KernelError::InvalidArgument);
        }
        self.add_fb_common(
            file_id,
            cmd.handles[0],
            cmd.width,
            cmd.height,
            cmd.pitches[0],
            cmd.pixel_format,
        )
    }

    /// `RMFB`: 移除当前 file 拥有的 framebuffer, 若正在扫描输出则关 CRTC.
    pub fn rm_fb(&mut self, file_id: u64, fb_id: u32) -> Result<DrmFb, KernelError> {
        let Some(slot) = self.fbs.iter_mut().find(|slot| {
            slot.as_ref()
                .is_some_and(|fb| fb.id == fb_id && fb.owner == file_id)
        }) else {
            return Err(KernelError::InvalidArgument);
        };
        let Some(fb) = slot.take() else {
            return Err(KernelError::InvalidArgument);
        };
        if self.crtc.fb_id == fb_id {
            self.crtc = CrtcState::default();
        }
        Ok(fb)
    }

    /// 构造 `SETCRTC` 的呈现计划；`fb_id == 0` / 关闭 CRTC 走 [`Self::disable_crtc`].
    ///
    /// `requested_mode` 仅在 `mode_valid == 1` 时为 `Some((hdisplay, vdisplay))`；
    /// 必须精确命中后端支持的模式列表，且 `fb` 必须属于当前 `file_id`.
    pub fn plan_set_crtc(
        &self,
        file_id: u64,
        owner_cookie: Option<u64>,
        crtc_id: u32,
        fb_id: u32,
        requested_mode: Option<(u32, u32)>,
    ) -> Result<PresentPlan, KernelError> {
        self.authorize_master(file_id, owner_cookie)?;
        if crtc_id != 1 || fb_id == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let (width, height) = requested_mode.ok_or(KernelError::InvalidArgument)?;
        let mode = self
            .find_mode(width, height)
            .ok_or(KernelError::InvalidArgument)?;
        self.plan_for_mode(file_id, fb_id, mode)
    }

    /// 关闭指定 CRTC 的扫描输出.
    pub fn disable_crtc(
        &mut self,
        file_id: u64,
        owner_cookie: Option<u64>,
        crtc_id: u32,
    ) -> Result<(), KernelError> {
        self.authorize_master(file_id, owner_cookie)?;
        if crtc_id != 1 {
            return Err(KernelError::InvalidArgument);
        }
        self.crtc = CrtcState::default();
        Ok(())
    }

    /// `PAGE_FLIP` 的呈现计划: 要求 CRTC 已激活, 目标 FB 属于当前 file 且匹配活动模式.
    pub fn plan_page_flip(
        &self,
        file_id: u64,
        owner_cookie: Option<u64>,
        crtc_id: u32,
        fb_id: u32,
    ) -> Result<PresentPlan, KernelError> {
        self.authorize_master(file_id, owner_cookie)?;
        if crtc_id != 1 || fb_id == 0 || !self.crtc.mode_valid || self.crtc.fb_id == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let mode = self.crtc.mode.ok_or(KernelError::InvalidArgument)?;
        self.plan_for_mode(file_id, fb_id, mode)
    }

    fn plan_for_mode(
        &self,
        file_id: u64,
        fb_id: u32,
        mode: DisplayMode,
    ) -> Result<PresentPlan, KernelError> {
        let Some(fb) = self
            .fbs
            .iter()
            .find_map(|slot| slot.as_ref().filter(|fb| fb.id == fb_id))
        else {
            return Err(KernelError::InvalidArgument);
        };
        if fb.owner != file_id {
            return Err(KernelError::AccessDenied);
        }
        if fb.width != mode.width || fb.height != mode.height {
            return Err(KernelError::InvalidArgument);
        }
        if fb.pixel_format != mode.pixel_format || !fourcc_compatible(fb.pixel_format, fb.fourcc) {
            return Err(KernelError::InvalidArgument);
        }
        Ok(PresentPlan {
            fb_id: fb.id,
            object: Arc::clone(&fb.object),
            mode,
        })
    }

    /// 呈现成功后提交 CRTC 状态；可选排入页翻转完成事件.
    ///
    /// 返回 `Ok(true)` 表示事件已入队（调用方须在锁外唤醒 token）.
    pub fn commit_present(
        &mut self,
        file_id: u64,
        owner_cookie: Option<u64>,
        fb_id: u32,
        mode: DisplayMode,
        event: Option<EventMeta>,
    ) -> Result<bool, KernelError> {
        self.authorize_master(file_id, owner_cookie)?;
        if !self
            .find_mode(mode.width, mode.height)
            .is_some_and(|supported| supported.pixel_format == mode.pixel_format)
        {
            return Err(KernelError::InvalidArgument);
        }
        let Some(fb) = self.fbs.iter().find_map(|slot| {
            slot.as_ref()
                .filter(|fb| fb.id == fb_id && fb.owner == file_id)
        }) else {
            return Err(KernelError::InvalidArgument);
        };
        if fb.width != mode.width
            || fb.height != mode.height
            || fb.pixel_format != mode.pixel_format
        {
            return Err(KernelError::InvalidArgument);
        }
        self.crtc.fb_id = fb_id;
        self.crtc.mode_valid = true;
        self.crtc.mode = Some(mode);
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let Some(meta) = event else {
            return Ok(false);
        };
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| f.as_ref().is_some_and(|f| f.id == file_id))
            .and_then(Option::as_mut)
        else {
            return Ok(false);
        };
        file.events.push(DrmEventVblank {
            type_: DRM_EVENT_FLIP_COMPLETE,
            length: u32::try_from(DRM_EVENT_VBLANK_SIZE).unwrap_or(u32::MAX),
            user_data: meta.user_data,
            tv_sec: meta.tv_sec,
            tv_usec: meta.tv_usec,
            sequence,
            crtc_id: 1,
        });
        Ok(true)
    }

    /// 向指定 file 排入一条内核构造的事件（`WAIT_VBLANK` 事件用）.
    ///
    /// 返回 `true` 表示 file 存在并已处理（队列满时事件被丢弃，仍返回 `true`
    /// 让调用方一致地唤醒 poll/read）。
    pub fn queue_event(&mut self, file_id: u64, event: DrmEventVblank) -> bool {
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| f.as_ref().is_some_and(|f| f.id == file_id))
            .and_then(Option::as_mut)
        else {
            return false;
        };
        file.events.push(event);
        true
    }

    /// 当前 CRTC 状态快照 — 未启用时 `fb_id = 0`、`mode_valid = 0`，模式为首选模式.
    pub fn crtc_snapshot(&self) -> DrmModeCrtc {
        DrmModeCrtc {
            crtc_id: 1,
            fb_id: self.crtc.fb_id,
            mode_valid: u32::from(self.crtc.mode_valid),
            mode: Self::modeinfo_for(self.active_mode()),
            ..DrmModeCrtc::default()
        }
    }

    /// 当前扫描输出格式对应的 dumb buffer 首选每像素位数.
    ///
    /// `CREATE_DUMB`/`ADDFB` 要求缓冲 bpp 与扫描输出格式一致, 该值供
    /// `GET_CAP(DRM_CAP_DUMB_PREFERRED_DEPTH)` 诚实上报, 避免用户态按固定
    /// 32 位猜测在 24 位帧缓冲上必然失败.
    pub(crate) fn preferred_dumb_bpp(&self) -> u32 {
        super::backend::fourcc_bpp_for_format(self.initial_mode().pixel_format)
    }

    fn modeinfo_for(meta: DisplayMode) -> DrmModeModeinfo {
        let mut mode = DrmModeModeinfo {
            clock: 0,
            hdisplay: u16::try_from(meta.width).unwrap_or(u16::MAX),
            hsync_start: u16::try_from(meta.width).unwrap_or(u16::MAX),
            hsync_end: u16::try_from(meta.width).unwrap_or(u16::MAX),
            htotal: u16::try_from(meta.width).unwrap_or(u16::MAX),
            vdisplay: u16::try_from(meta.height).unwrap_or(u16::MAX),
            vsync_start: u16::try_from(meta.height).unwrap_or(u16::MAX),
            vsync_end: u16::try_from(meta.height).unwrap_or(u16::MAX),
            vtotal: u16::try_from(meta.height).unwrap_or(u16::MAX),
            vrefresh: meta.refresh_rate,
            flags: DRM_MODE_FLAG_PHSYNC | DRM_MODE_FLAG_PVSYNC,
            mode_type: DRM_MODE_TYPE_DRIVER
                | if meta.preferred {
                    DRM_MODE_TYPE_PREFERRED
                } else {
                    0
                },
            ..DrmModeModeinfo::default()
        };
        write_mode_name(&mut mode.name, meta.width, meta.height);
        mode
    }

    /// `GETENCODER`: 唯一虚拟编码器绑定唯一 CRTC；未知 ID 返回全零.
    pub fn encoder_snapshot(encoder_id: u32) -> DrmModeGetEncoder {
        if encoder_id == 0 || encoder_id == 1 {
            DrmModeGetEncoder {
                encoder_id: 1,
                encoder_type: DRM_MODE_ENCODER_VIRTUAL,
                crtc_id: 1,
                possible_crtcs: 1,
                possible_clones: 0,
            }
        } else {
            DrmModeGetEncoder::default()
        }
    }

    /// `GETCONNECTOR`: 唯一虚拟连接器，连接 1 个编码器、模式列表全部可枚举、无属性.
    pub fn connector_snapshot(&self, connector_id: u32) -> Result<ConnectorSnapshot, KernelError> {
        if connector_id != 0 && connector_id != 1 {
            return Err(KernelError::InvalidArgument);
        }
        let mut modes = [DrmModeModeinfo::default(); MAX_MODES];
        for (dst, src) in modes.iter_mut().zip(self.modes[..self.mode_count].iter()) {
            *dst = Self::modeinfo_for(*src);
        }
        Ok(ConnectorSnapshot {
            connector: DrmModeGetConnector {
                count_modes: u32::try_from(self.mode_count).unwrap_or(u32::MAX),
                count_props: 0,
                count_encoders: 1,
                encoder_id: 1,
                connector_id: 1,
                connector_type: DRM_MODE_CONNECTOR_VIRTUAL,
                connector_type_id: 1,
                connection: edgine_abi::drm::DRM_MODE_CONNECTED,
                ..DrmModeGetConnector::default()
            },
            modes,
            mode_count: self.mode_count,
        })
    }

    /// `GETRESOURCES` 锁内快照.
    pub fn resources_snapshot(&self) -> ResourcesSnapshot {
        let mut fb_ids = [0u32; MAX_FBS];
        let mut fb_count = 0;
        for fb in self.fbs.iter().flatten() {
            if fb_count < MAX_FBS {
                fb_ids[fb_count] = fb.id;
                fb_count += 1;
            }
        }
        let mut min_width = self.initial_mode().width;
        let mut max_width = min_width;
        let mut min_height = self.initial_mode().height;
        let mut max_height = min_height;
        for mode in &self.modes[..self.mode_count] {
            min_width = min_width.min(mode.width);
            max_width = max_width.max(mode.width);
            min_height = min_height.min(mode.height);
            max_height = max_height.max(mode.height);
        }
        ResourcesSnapshot {
            fb_ids,
            fb_count,
            min_width,
            max_width,
            min_height,
            max_height,
        }
    }

    /// 把活跃 FB ID 数组与模式范围写入 `DrmModeCardRes` 字段（在锁外调用）.
    pub fn fill_resources_output(snapshot: &ResourcesSnapshot, out: &mut DrmModeCardRes) {
        out.count_fbs = u32::try_from(snapshot.fb_count).unwrap_or(u32::MAX);
        out.min_width = snapshot.min_width;
        out.max_width = snapshot.max_width;
        out.min_height = snapshot.min_height;
        out.max_height = snapshot.max_height;
    }

    /// 读取并移除最多 `max_events` 条事件，序列化写入 `buf`.
    ///
    /// 返回写入字节数；队列为空返回 `WouldBlock`；`buf` 小于一条事件返回 `EINVAL`.
    pub fn read_events(&mut self, file_id: u64, buf: &mut [u8]) -> Result<usize, KernelError> {
        if buf.len() < DRM_EVENT_VBLANK_SIZE {
            return Err(KernelError::InvalidArgument);
        }
        let Some(file) = self
            .files
            .iter_mut()
            .find(|f| f.as_ref().is_some_and(|f| f.id == file_id))
            .and_then(Option::as_mut)
        else {
            return Err(KernelError::InvalidArgument);
        };
        let mut written = 0usize;
        while written + DRM_EVENT_VBLANK_SIZE <= buf.len() {
            let Some(event) = file.events.pop() else {
                break;
            };
            encode_event(&event, &mut buf[written..written + DRM_EVENT_VBLANK_SIZE]);
            written += DRM_EVENT_VBLANK_SIZE;
        }
        if written == 0 {
            return Err(KernelError::WouldBlock);
        }
        Ok(written)
    }

    /// 该 file 是否有待读事件.
    pub fn has_pending_event(&self, file_id: u64) -> bool {
        self.files
            .iter()
            .find_map(|slot| slot.as_ref().filter(|f| f.id == file_id))
            .is_some_and(|f| !f.events.is_empty())
    }

    /// 测试辅助: 当前 master 记录.
    #[cfg(test)]
    pub fn master_state_for_test(&self) -> Option<u64> {
        self.master
    }

    /// 测试辅助: 该 file 是否已排入事件（不消耗）.
    #[cfg(test)]
    pub fn pending_event_count(&self, file_id: u64) -> usize {
        self.files
            .iter()
            .find_map(|slot| slot.as_ref().filter(|f| f.id == file_id))
            .map_or(0, |f| f.events.len)
    }

    /// 该 file 的当前 master 判定（状态 + GUI token）.
    #[cfg(test)]
    pub fn is_effective_master(&self, file_id: u64, owner_cookie: Option<u64>) -> bool {
        self.master == Some(file_id) && owner_cookie == Some(file_id)
    }
}

/// `prepare_set_master` 决策.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetMasterDecision {
    /// 已是有效 master（幂等成功）.
    Already,
    /// 需要调用方在锁外 claim GUI 显示权.
    NeedClaim,
}

fn write_mode_name(name: &mut [u8; 32], width: u32, height: u32) {
    let mut buf = [0u8; 32];
    let Some(mut len) = write_u32_ascii(&mut buf, 0, width) else {
        return;
    };
    if len >= buf.len() - 1 {
        return;
    }
    buf[len] = b'x';
    len += 1;
    let Some(len) = write_u32_ascii(&mut buf, len, height) else {
        return;
    };
    if len >= buf.len() {
        return;
    }
    name.copy_from_slice(&buf);
}

fn write_u32_ascii(buf: &mut [u8], mut off: usize, mut value: u32) -> Option<usize> {
    let mut digits = [0u8; 10];
    let mut n = 0usize;
    if value == 0 {
        *buf.get_mut(off)? = b'0';
        return Some(off + 1);
    }
    while value > 0 {
        digits[n] = b'0' + u8::try_from(value % 10).ok()?;
        value /= 10;
        n += 1;
    }
    while n > 0 {
        n -= 1;
        *buf.get_mut(off)? = digits[n];
        off += 1;
    }
    Some(off)
}

fn encode_event(event: &DrmEventVblank, dst: &mut [u8]) {
    dst[0..4].copy_from_slice(&event.type_.to_le_bytes());
    dst[4..8].copy_from_slice(&event.length.to_le_bytes());
    dst[8..16].copy_from_slice(&event.user_data.to_le_bytes());
    dst[16..20].copy_from_slice(&event.tv_sec.to_le_bytes());
    dst[20..24].copy_from_slice(&event.tv_usec.to_le_bytes());
    dst[24..28].copy_from_slice(&event.sequence.to_le_bytes());
    dst[28..32].copy_from_slice(&event.crtc_id.to_le_bytes());
}

const _: () = assert!(MAX_FILES <= u8::MAX as usize);
const _: () = assert!(MAX_EVENTS <= u8::MAX as usize);
#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::driver::display::controller::{
        DisplayController, DisplayMode, DumbGeometry, DumbObject, PreparedFrame, PresentAction,
    };
    use crate::privileged::driver::PixelFormat;
    use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

    trait ExpectErrClean<T> {
        fn expect_err_clean(self) -> KernelError;
    }

    impl<T> ExpectErrClean<T> for Result<T, KernelError> {
        fn expect_err_clean(self) -> KernelError {
            match self {
                Ok(_) => panic!("expected error"),
                Err(err) => err,
            }
        }
    }

    const TEST_MODE: DisplayMode = DisplayMode {
        width: 8,
        height: 4,
        refresh_rate: 60,
        pixel_format: PixelFormat::Argb8888,
        preferred: true,
    };
    const TEST_MODE_B: DisplayMode = DisplayMode {
        width: 16,
        height: 8,
        refresh_rate: 60,
        pixel_format: PixelFormat::Argb8888,
        preferred: false,
    };
    const TEST_MODES: [DisplayMode; 2] = [TEST_MODE, TEST_MODE_B];

    struct MockBackend {
        owner: AtomicU64,
        presents: AtomicU32,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                owner: AtomicU64::new(0),
                presents: AtomicU32::new(0),
            })
        }

        fn revoke(&self) {
            self.owner.store(0, Ordering::Release);
        }
    }

    impl DisplayController for MockBackend {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn modes(&self) -> &[DisplayMode] {
            &TEST_MODES
        }

        fn gui_owner(&self) -> Option<u64> {
            match self.owner.load(Ordering::Acquire) {
                0 => None,
                cookie => Some(cookie),
            }
        }

        fn claim_gui(&self, cookie: u64) -> bool {
            cookie != 0
                && self
                    .owner
                    .compare_exchange(0, cookie, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
        }

        fn release_gui(&self, cookie: u64) -> bool {
            cookie != 0
                && self
                    .owner
                    .compare_exchange(cookie, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
        }

        fn prepare_frame(&self, object: &DumbObject, mode: DisplayMode) -> Option<PreparedFrame> {
            if object.width != mode.width || object.height != mode.height {
                return None;
            }
            Some(PreparedFrame {
                width: object.width,
                height: object.height,
                pitch: object.pitch,
                format: mode.pixel_format,
                pages: alloc::vec::Vec::new(),
                vram_offset: 0,
            })
        }

        fn present(
            &self,
            cookie: u64,
            _mode: DisplayMode,
            _frame: &PreparedFrame,
            _action: PresentAction,
        ) -> bool {
            let ok = self.gui_owner() == Some(cookie);
            if ok {
                self.presents.fetch_add(1, Ordering::AcqRel);
            }
            ok
        }

        fn timestamp(&self) -> (u32, u32) {
            (12, 34)
        }
    }

    fn make_dumb_raw(width: u32, height: u32) -> Arc<DumbObject> {
        let geom = DumbGeometry::validate(width, height, 32).expect("geometry");
        DumbObject::create_with_geometry(geom, None)
    }

    fn new_card() -> (DrmCard<MockBackend>, Arc<MockBackend>) {
        let backend = MockBackend::new();
        let card = DrmCard::new(Arc::clone(&backend));
        (card, backend)
    }

    fn acquire_master(card: &mut DrmCard<MockBackend>, backend: &MockBackend, file: u64) {
        let owner = backend.gui_owner();
        let decision = card
            .prepare_set_master(file, owner)
            .expect("prepare master");
        if decision == SetMasterDecision::NeedClaim {
            assert!(backend.claim_gui(file));
            card.finish_set_master(file).expect("finish master");
        }
    }

    fn make_dumb(card: &mut DrmCard<MockBackend>, file_id: u64) -> (u32, Arc<DumbObject>) {
        let object = make_dumb_raw(8, 4);
        let (handle, pitch, size) = card.create_dumb(file_id, &object).expect("create dumb");
        assert_eq!(pitch, 64);
        assert_eq!(size, 256);
        (handle, object)
    }

    fn make_fb(card: &mut DrmCard<MockBackend>, file_id: u64) -> (u32, u32) {
        let (handle, _) = make_dumb(card, file_id);
        let cmd = edgine_abi::drm::DrmModeFbCmd {
            fb_id: 0,
            width: 8,
            height: 4,
            pitch: 64,
            bpp: 32,
            depth: 24,
            handle,
        };
        let fb_id = card.add_fb_legacy(file_id, &cmd).expect("addfb");
        (handle, fb_id)
    }

    #[test]
    fn master_ownership_conflict_and_drop() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().expect("f1");
        let f2 = card.open_file().expect("f2");
        assert_ne!(f1, f2);

        assert_eq!(
            card.prepare_set_master(f1, None).unwrap(),
            SetMasterDecision::NeedClaim
        );
        assert!(backend.claim_gui(f1));
        card.finish_set_master(f1).unwrap();
        assert!(card.is_effective_master(f1, Some(f1)));
        assert_eq!(
            card.prepare_set_master(f1, Some(f1)).unwrap(),
            SetMasterDecision::Already
        );
        assert_eq!(
            card.prepare_set_master(f2, Some(f1)).expect_err_clean(),
            KernelError::AccessDenied
        );

        let (_, fb) = make_fb(&mut card, f1);
        assert_eq!(
            card.plan_set_crtc(
                f2,
                Some(f1),
                1,
                fb,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::AccessDenied
        );
        assert_eq!(
            card.drop_master(f2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        card.drop_master(f1).unwrap();
        assert!(backend.release_gui(f1));
        assert_eq!(
            card.plan_set_crtc(f1, None, 1, fb, Some((TEST_MODE.width, TEST_MODE.height)))
                .expect_err_clean(),
            KernelError::AccessDenied
        );
        let _ = backend.presents.load(Ordering::Acquire);
    }

    #[test]
    fn vt_switch_revokes_master_and_requires_recommit() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        let f2 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);
        let (_, fb) = make_fb(&mut card, f1);
        let plan = card
            .plan_set_crtc(
                f1,
                Some(f1),
                1,
                fb,
                Some((TEST_MODE.width, TEST_MODE.height)),
            )
            .unwrap();
        assert_eq!(plan.fb_id, fb);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(card.crtc_snapshot().fb_id, fb);

        // 模拟 VT 切换: 显示权令牌被撤销, 但卡片状态里的 master 变陈旧.
        backend.revoke();
        assert_eq!(
            card.plan_set_crtc(f1, None, 1, fb, Some((TEST_MODE.width, TEST_MODE.height)))
                .expect_err_clean(),
            KernelError::AccessDenied
        );
        assert_eq!(
            card.plan_page_flip(f1, None, 1, fb).expect_err_clean(),
            KernelError::AccessDenied
        );
        // 切回后必须重新 SET_MASTER, 并清空旧 CRTC/旧 master.
        assert_eq!(
            card.prepare_set_master(f2, None).unwrap(),
            SetMasterDecision::NeedClaim
        );
        assert!(backend.claim_gui(f2));
        card.finish_set_master(f2).unwrap();
        assert_eq!(card.master_state_for_test(), Some(f2));
        assert_eq!(card.crtc_snapshot().fb_id, 0);
        let (_, fb_f2) = make_fb(&mut card, f2);
        assert_eq!(
            card.plan_page_flip(f2, Some(f2), 1, fb_f2)
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        // 不同 file 的 FB 不允许被当前 master 呈现.
        assert_eq!(
            card.plan_set_crtc(
                f2,
                Some(f2),
                1,
                fb,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::AccessDenied
        );
        let plan = card
            .plan_set_crtc(
                f2,
                Some(f2),
                1,
                fb_f2,
                Some((TEST_MODE.width, TEST_MODE.height)),
            )
            .unwrap();
        assert_eq!(plan.fb_id, fb_f2);
        assert!(
            !card
                .commit_present(f2, Some(f2), fb_f2, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(card.crtc_snapshot().fb_id, fb_f2);
    }

    #[test]
    fn close_file_cleanup_and_active_fb_disable() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        let f2 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);
        let (h1, fb1) = make_fb(&mut card, f1);
        let (h2, fb2) = make_fb(&mut card, f2);

        // buffer/fb 必须属于同一 DRM file: master 不能扫描其他 file 的 FB.
        assert_eq!(
            card.plan_set_crtc(
                f1,
                Some(f1),
                1,
                fb2,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::AccessDenied
        );
        let plan = card
            .plan_set_crtc(
                f1,
                Some(f1),
                1,
                fb1,
                Some((TEST_MODE.width, TEST_MODE.height)),
            )
            .unwrap();
        assert_eq!(plan.fb_id, fb1);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb1, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(card.crtc_snapshot().fb_id, fb1);

        // 非 master file 关闭: 其 FB 自动销毁, 不影响 master 的活跃 FB/CRTC.
        let retired2 = card.close_file(f2);
        assert!(!retired2.was_master);
        assert_eq!(retired2.fb_count, 1);
        assert!(!card.file_exists(f2));
        assert_eq!(card.crtc_snapshot().fb_id, fb1);
        assert_eq!(card.crtc_snapshot().mode_valid, 1);
        assert_eq!(
            card.rm_fb(f2, fb2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.destroy_dumb(f2, h2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        drop(retired2);
        let snapshot = card.resources_snapshot();
        assert_eq!(snapshot.fb_count, 1);
        assert_eq!(snapshot.fb_ids[0], fb1);

        // master file 关闭: 释放 master/CRTC 并销毁自己的 FB.
        let retired1 = card.close_file(f1);
        assert!(retired1.was_master);
        assert_eq!(retired1.fb_count, 1);
        assert_eq!(card.resources_snapshot().fb_count, 0);
        assert_eq!(
            card.rm_fb(f1, fb1).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.destroy_dumb(f1, h1).expect_err_clean(),
            KernelError::InvalidArgument
        );
        drop(retired1);
    }

    #[test]
    fn dumb_and_fb_validation() {
        assert_eq!(
            DumbGeometry::validate(0, 4, 32).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            DumbGeometry::validate(8, 0, 32).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            DumbGeometry::validate(8, 4, 7).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            DumbGeometry::validate(9000, 4, 32).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            DumbGeometry::validate(8192, 8192, 32).expect_err_clean(),
            KernelError::InvalidArgument
        );

        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        let f2 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);
        assert_eq!(
            card.create_dumb(999, &make_dumb_raw(8, 4))
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        let (h1, object) = make_dumb(&mut card, f1);
        let (h2, _) = make_dumb(&mut card, f1);
        assert_ne!(h1, h2);
        assert_eq!(
            card.map_dumb(f1, 999).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let page = usize::try_from(PAGE_SIZE).unwrap();
        let offset = card.map_dumb(f1, h1).unwrap();
        assert_eq!(offset, u64::from(h1) * PAGE_SIZE);
        assert!(card.mmap_shared(f1, 0, page).is_none());
        assert!(card.mmap_shared(f1, offset + 1, page).is_none());
        assert!(card.mmap_shared(f1, offset, 0).is_none());
        assert!(card.mmap_shared(f1, offset, page).is_some());
        assert!(
            card.mmap_shared(f1, offset, object.aligned_len + page)
                .is_none()
        );
        assert!(
            card.mmap_shared(f1, offset + PAGE_SIZE * 100, page)
                .is_none()
        );

        let bad_pitch = edgine_abi::drm::DrmModeFbCmd {
            fb_id: 0,
            width: 8,
            height: 4,
            pitch: 32,
            bpp: 32,
            depth: 24,
            handle: h1,
        };
        assert_eq!(
            card.add_fb_legacy(f1, &bad_pitch).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let bad_depth = edgine_abi::drm::DrmModeFbCmd {
            depth: 16,
            ..bad_pitch
        };
        assert_eq!(
            card.add_fb_legacy(f1, &bad_depth).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let bad_size = edgine_abi::drm::DrmModeFbCmd {
            width: 9,
            ..bad_pitch
        };
        assert_eq!(
            card.add_fb_legacy(f1, &bad_size).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let bad_height = edgine_abi::drm::DrmModeFbCmd {
            height: 5,
            ..bad_pitch
        };
        assert_eq!(
            card.add_fb_legacy(f1, &bad_height).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let good = edgine_abi::drm::DrmModeFbCmd {
            pitch: 64,
            ..bad_pitch
        };
        let fb1 = card.add_fb_legacy(f1, &good).unwrap();

        let mut bad2 = edgine_abi::drm::DrmModeFbCmd2 {
            fb_id: 0,
            width: 8,
            height: 4,
            pixel_format: edgine_abi::drm::DRM_FORMAT_XRGB8888,
            flags: 0,
            handles: [h1, 0, 0, 0],
            pitches: [64, 0, 0, 0],
            offsets: [0; 4],
            modifier: [0; 4],
        };
        bad2.flags = 1;
        assert_eq!(
            card.add_fb2(f1, &bad2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        bad2.flags = 0;
        bad2.handles[1] = 1;
        assert_eq!(
            card.add_fb2(f1, &bad2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        bad2.handles[1] = 0;
        bad2.offsets[0] = 4;
        assert_eq!(
            card.add_fb2(f1, &bad2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        bad2.offsets[0] = 0;
        bad2.pixel_format = edgine_abi::drm::DRM_FORMAT_RGB565;
        assert_eq!(
            card.add_fb2(f1, &bad2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        bad2.pixel_format = edgine_abi::drm::DRM_FORMAT_XRGB8888;
        let fb2 = card.add_fb2(f1, &bad2).unwrap();
        assert_ne!(fb1, fb2);

        // 非 master 可创建自己的 FB, 但不能 SETCRTC/PAGE_FLIP/disable.
        let (_, fb_f2) = make_fb(&mut card, f2);
        assert_eq!(
            card.plan_set_crtc(
                f2,
                Some(f1),
                1,
                fb_f2,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::AccessDenied
        );
        assert_eq!(
            card.disable_crtc(f2, Some(f1), 1).expect_err_clean(),
            KernelError::AccessDenied
        );
        assert_eq!(
            card.plan_set_crtc(
                f1,
                Some(f1),
                2,
                fb1,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.plan_set_crtc(
                f1,
                Some(f1),
                1,
                0,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.plan_set_crtc(f1, Some(f1), 1, fb1, None)
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.plan_set_crtc(
                f1,
                Some(f1),
                1,
                777,
                Some((TEST_MODE.width, TEST_MODE.height))
            )
            .expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.plan_page_flip(f1, Some(f1), 1, fb1).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let plan = card
            .plan_set_crtc(
                f1,
                Some(f1),
                1,
                fb1,
                Some((TEST_MODE.width, TEST_MODE.height)),
            )
            .unwrap();
        assert_eq!(plan.fb_id, fb1);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb1, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(
            card.commit_present(f1, None, fb1, TEST_MODE, None)
                .expect_err_clean(),
            KernelError::AccessDenied
        );
        card.disable_crtc(f1, Some(f1), 1).unwrap();
        assert_eq!(card.crtc_snapshot().fb_id, 0);
        assert_eq!(
            card.disable_crtc(f1, Some(f1), 2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        // 主控 file 只能移除自己拥有的 FB.
        assert_eq!(
            card.rm_fb(f1, fb_f2).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let plan = card
            .plan_set_crtc(
                f1,
                Some(f1),
                1,
                fb1,
                Some((TEST_MODE.width, TEST_MODE.height)),
            )
            .unwrap();
        assert!(
            !card
                .commit_present(f1, Some(f1), plan.fb_id, TEST_MODE, None)
                .unwrap()
        );
        card.rm_fb(f1, fb1).unwrap();
        assert_eq!(card.crtc_snapshot().fb_id, 0);
        card.destroy_dumb(f1, h1).unwrap();
        assert_eq!(
            card.map_dumb(f1, h1).expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert!(card.mmap_shared(f1, offset, page).is_none());
    }

    #[test]
    fn completion_events_queue_and_decode() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);
        let (_, fb) = make_fb(&mut card, f1);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb, TEST_MODE, None)
                .unwrap()
        );

        let meta = EventMeta {
            user_data: 0x1122_3344_5566_7788,
            tv_sec: 5,
            tv_usec: 6,
        };
        assert!(
            card.commit_present(f1, Some(f1), fb, TEST_MODE, Some(meta))
                .unwrap()
        );
        assert_eq!(card.pending_event_count(f1), 1);
        let mut small = [0u8; 31];
        assert_eq!(
            card.read_events(f1, &mut small).expect_err_clean(),
            KernelError::InvalidArgument
        );
        let mut buf = [0u8; 32];
        assert_eq!(card.read_events(f1, &mut buf).unwrap(), 32);
        let word =
            |off: usize| u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let qword = |off: usize| {
            u64::from_le_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
                buf[off + 6],
                buf[off + 7],
            ])
        };
        assert_eq!(word(0), DRM_EVENT_FLIP_COMPLETE);
        assert_eq!(word(4), 32);
        assert_eq!(qword(8), meta.user_data);
        assert_eq!(word(16), 5);
        assert_eq!(word(20), 6);
        assert_eq!(word(24), 2);
        assert_eq!(word(28), 1);
        assert_eq!(
            card.read_events(f1, &mut buf).expect_err_clean(),
            KernelError::WouldBlock
        );
        assert!(!card.has_pending_event(f1));

        // 队列满保护: MAX_EVENTS 之后的事件被丢弃, 不覆盖已有事件.
        for n in 0..(MAX_EVENTS + 2) {
            let event = EventMeta {
                user_data: n as u64,
                tv_sec: 0,
                tv_usec: 0,
            };
            assert!(
                card.commit_present(f1, Some(f1), fb, TEST_MODE, Some(event))
                    .unwrap()
            );
        }
        assert_eq!(card.pending_event_count(f1), MAX_EVENTS);
        let mut many = [0u8; DRM_EVENT_VBLANK_SIZE * MAX_EVENTS];
        assert_eq!(
            card.read_events(f1, &mut many).unwrap(),
            DRM_EVENT_VBLANK_SIZE * MAX_EVENTS
        );
        assert_eq!(card.pending_event_count(f1), 0);
    }

    #[test]
    fn multi_mode_setcrtc_flip_and_connector_snapshot() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);

        let snapshot = card.connector_snapshot(1).unwrap();
        assert_eq!(snapshot.connector.count_modes, 2);
        assert_eq!(snapshot.mode_count, 2);
        assert_eq!(snapshot.modes[0].hdisplay, 8);
        assert_eq!(snapshot.modes[0].vdisplay, 4);
        assert_eq!(snapshot.modes[1].hdisplay, 16);
        assert_eq!(snapshot.modes[1].vdisplay, 8);
        assert_eq!(
            snapshot.modes[0].mode_type & edgine_abi::drm::DRM_MODE_TYPE_PREFERRED,
            edgine_abi::drm::DRM_MODE_TYPE_PREFERRED
        );
        assert_eq!(
            snapshot.modes[1].mode_type & edgine_abi::drm::DRM_MODE_TYPE_PREFERRED,
            0
        );
        let res = card.resources_snapshot();
        assert_eq!((res.min_width, res.max_width), (8, 16));
        assert_eq!((res.min_height, res.max_height), (4, 8));

        let (_, fb_a) = make_fb(&mut card, f1);
        let geom_b = DumbGeometry::validate(16, 8, 32).expect("geom b");
        let obj_b = DumbObject::create_with_geometry(geom_b, None);
        let (handle_b, pitch_b, _) = card.create_dumb(f1, &obj_b).expect("dumb b");
        assert_eq!(pitch_b, 64);
        let cmd_b = edgine_abi::drm::DrmModeFbCmd {
            fb_id: 0,
            width: 16,
            height: 8,
            pitch: pitch_b,
            bpp: 32,
            depth: 24,
            handle: handle_b,
        };
        let fb_b = card.add_fb_legacy(f1, &cmd_b).expect("addfb b");

        // 模式必须精确匹配, 且 FB 几何必须匹配所选模式.
        assert_eq!(
            card.plan_set_crtc(f1, Some(f1), 1, fb_b, Some((8, 4)))
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            card.plan_set_crtc(f1, Some(f1), 1, fb_b, Some((10, 10)))
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        let plan_a = card
            .plan_set_crtc(f1, Some(f1), 1, fb_a, Some((8, 4)))
            .unwrap();
        assert_eq!(plan_a.mode, TEST_MODE);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb_a, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(card.crtc_snapshot().fb_id, fb_a);

        // 切到第二模式并提交, 活动 CRTC 模式应随 commit 更新.
        let plan_b = card
            .plan_set_crtc(f1, Some(f1), 1, fb_b, Some((16, 8)))
            .unwrap();
        assert_eq!(plan_b.mode, TEST_MODE_B);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb_b, TEST_MODE_B, None)
                .unwrap()
        );
        let crtc = card.crtc_snapshot();
        assert_eq!(crtc.fb_id, fb_b);
        assert_eq!((crtc.mode.hdisplay, crtc.mode.vdisplay), (16, 8));

        // PAGE_FLIP 必须匹配当前活动模式; 返回模式不同的 FB 被拒.
        assert_eq!(
            card.plan_page_flip(f1, Some(f1), 1, fb_a)
                .expect_err_clean(),
            KernelError::InvalidArgument
        );
        let flip = card.plan_page_flip(f1, Some(f1), 1, fb_b).unwrap();
        assert_eq!(flip.mode, TEST_MODE_B);
        let meta = EventMeta {
            user_data: 7,
            tv_sec: 8,
            tv_usec: 9,
        };
        assert!(
            card.commit_present(f1, Some(f1), fb_b, TEST_MODE_B, Some(meta))
                .unwrap()
        );
        assert_eq!(card.pending_event_count(f1), 1);
        let mut buf = [0u8; 32];
        assert_eq!(card.read_events(f1, &mut buf).unwrap(), 32);
        assert_eq!(
            u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            DRM_EVENT_FLIP_COMPLETE
        );

        // 切回首选模式, 确认模式回退同样受支持.
        let plan_back = card
            .plan_set_crtc(f1, Some(f1), 1, fb_a, Some((8, 4)))
            .unwrap();
        assert_eq!(plan_back.mode, TEST_MODE);
        assert!(
            !card
                .commit_present(f1, Some(f1), fb_a, TEST_MODE, None)
                .unwrap()
        );
        assert_eq!(
            (
                card.crtc_snapshot().mode.hdisplay,
                card.crtc_snapshot().mode.vdisplay
            ),
            (8, 4)
        );
    }

    #[test]
    fn vblank_event_queue_and_decode() {
        let (mut card, backend) = new_card();
        let f1 = card.open_file().unwrap();
        acquire_master(&mut card, &backend, f1);
        let event = DrmEventVblank {
            type_: edgine_abi::drm::DRM_EVENT_VBLANK,
            length: u32::try_from(DRM_EVENT_VBLANK_SIZE).unwrap(),
            user_data: 0xAABB_CCDD_EEFF_0011,
            tv_sec: 10,
            tv_usec: 20,
            sequence: 33,
            crtc_id: 1,
        };
        assert!(!card.queue_event(999, event));
        assert!(card.queue_event(f1, event));
        assert!(card.has_pending_event(f1));
        assert_eq!(card.pending_event_count(f1), 1);
        let mut buf = [0u8; 32];
        assert_eq!(card.read_events(f1, &mut buf).unwrap(), 32);
        let word =
            |off: usize| u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
        let qword = |off: usize| {
            u64::from_le_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
                buf[off + 6],
                buf[off + 7],
            ])
        };
        assert_eq!(word(0), edgine_abi::drm::DRM_EVENT_VBLANK);
        assert_eq!(word(4), 32);
        assert_eq!(qword(8), event.user_data);
        assert_eq!(word(16), 10);
        assert_eq!(word(20), 20);
        assert_eq!(word(24), 33);
        assert_eq!(word(28), 1);
        assert_eq!(
            card.read_events(f1, &mut buf).expect_err_clean(),
            KernelError::WouldBlock
        );
    }
}
