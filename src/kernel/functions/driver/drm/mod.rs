//! DRM/KMS legacy 字符设备控制面 — `/dev/dri/card0`.
//!
//! ## 范围
//!
//! 本模块实现 DECISION-003 方案 B 的 legacy DRM/KMS 子集：
//! - `/dev/dri/card0` 无 renderD/control 节点；每次 open 独立 DRM file 与
//!   per-fd dumb handle 表，master 绑定 current active VT 的显示权；
//! - `VERSION`/`GET_CAP`/`SET_MASTER`/`DROP_MASTER`、`GETRESOURCES`/
//!   `GETCRTC`/`SETCRTC`/`GETENCODER`/`GETCONNECTOR`、`CREATE_DUMB`/
//!   `MAP_DUMB`/`DESTROY_DUMB`、`ADDFB`/`ADDFB2`/`RMFB`、`PAGE_FLIP`、
//!   `WAIT_VBLANK`（支持相对/绝对等待与 `DRM_VBLANK_EVENT`，simpledrm 后端
//!   诚实返回 `EINVAL`）与 card fd 事件 `read`/`poll`；
//! - simpledrm 固定模式后端把 `SETCRTC`/`PAGE_FLIP` 落成受 GUI 显示权保护的
//!   CPU 拷贝；x86_64 Bochs/DISPI 后端提供三种 32bpp 模式、VRAM dumb buffer
//!   与 `Y_OFFSET` 硬件 page flip，vblank 由 VGA 输入状态寄存器轮询并有界兜底；
//! - `PAGE_FLIP | DRM_MODE_PAGE_FLIP_EVENT` 完成后向发起 file 的事件队列排入
//!   `DRM_EVENT_FLIP_COMPLETE` 并唤醒 `poll`/阻塞 `read`；`WAIT_VBLANK` 事件
//!   排入 `DRM_EVENT_VBLANK`；
//! - buffer/framebuffer 必须属于同一 DRM file；file 关闭自动销毁其
//!   handle/framebuffer 并在 master 关闭时释放显示权并恢复 VT 控制台.
//!
//! ## 锁序
//!
//! - `DRM_PRESENT`（可睡眠 `Mutex`）串行化 master 所有权变更与呈现事务；
//! - `DRM_CARD`（`IrqSpinLock`）只保护短状态操作：不做堆分配、不取
//!   `AnonShared.pages`（层级 1）、不调用 `GFX_CONSOLE` / `GLOBAL_FRAMEBUFFER`；
//! - 页快照 (`backend.prepare_frame`) 与落屏 (`backend.present`) 均在
//!   `DRM_CARD` 锁外执行；`present` 内部按 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER`
//!   固定序取同层驱动锁；VRAM 区间租约在 `DRM_CARD` 锁外析构，分配池锁
//!   `BOCHS_VRAM_POOL.state` 为独立叶锁，不与卡状态机嵌套；
//! - 被移除的 handle/fb/plan 以返回值移出 `DRM_CARD` 锁后再 drop，避免在
//!   驱动锁内释放 `Arc<AnonShared>`（其 `Drop` 会取层级 1 的页表锁）.
//!
//! ## 安全边界
//!
//! 本模块完全安全 Rust（`functions` 层，无 `unsafe`）：用户指针读写统一走
//! `privileged::syscall::api` 与 `privileged::mm::copy_user`；裸物理页只在
//! `privileged::console::display_gui_present` / `display_gui_present_kms`
//! 内部按快照拷贝或经 `IoMem` 写入 VRAM.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;

use edgine_abi::drm::{
    DRM_CAP_ASYNC_PAGE_FLIP, DRM_CAP_DUMB_BUFFER, DRM_CAP_DUMB_PREFER_SHADOW,
    DRM_CAP_DUMB_PREFERRED_DEPTH, DRM_CAP_PRIME, DRM_CAP_VBLANK_HIGH_CRTC, DRM_EVENT_VBLANK,
    DRM_EVENT_VBLANK_SIZE, DRM_IOCTL_DROP_MASTER, DRM_IOCTL_GET_CAP, DRM_IOCTL_MODE_ADDFB,
    DRM_IOCTL_MODE_ADDFB2, DRM_IOCTL_MODE_CREATE_DUMB, DRM_IOCTL_MODE_DESTROY_DUMB,
    DRM_IOCTL_MODE_GETCONNECTOR, DRM_IOCTL_MODE_GETCRTC, DRM_IOCTL_MODE_GETENCODER,
    DRM_IOCTL_MODE_GETRESOURCES, DRM_IOCTL_MODE_MAP_DUMB, DRM_IOCTL_MODE_PAGE_FLIP,
    DRM_IOCTL_MODE_RMFB, DRM_IOCTL_MODE_SETCRTC, DRM_IOCTL_SET_MASTER, DRM_IOCTL_VERSION,
    DRM_IOCTL_WAIT_VBLANK, DRM_MODE_PAGE_FLIP_EVENT, DRM_VBLANK_EVENT, DRM_VBLANK_RELATIVE,
    DrmEventVblank, DrmGetCap, DrmModeCardRes, DrmModeCreateDumb, DrmModeCrtc, DrmModeCrtcPageFlip,
    DrmModeDestroyDumb, DrmModeFbCmd, DrmModeFbCmd2, DrmModeGetConnector, DrmModeGetEncoder,
    DrmModeMapDumb, DrmModeModeinfo, DrmVersion, DrmWaitVblank,
};

use crate::functions::fs::devfs::{DevKind, register as devfs_register};
use crate::functions::fs::file::PollEvents;
use crate::functions::fs::inode::{Inode, MmapSharedObject};
use crate::functions::fs::{KernelError, KernelResult, VfsFileType, VfsSeekWhence, VfsStat};
use crate::privileged::sync::{IrqSpinLock, Mutex};

pub(crate) mod backend;
pub(crate) mod card;

use crate::functions::driver::display::controller::{
    DisplayController, DumbGeometry, DumbObject, PresentAction,
};
use backend::ActiveBackend;
use card::{DrmCard, EventMeta, MAX_FBS};

/// `/dev/dri/card0` 的 devfs inode 编号（与 `DevFS` 设备类型编号错开）.
const DRM_CARD_NODE_ID: u32 = 0x1500;

const DRM_DRIVER_NAME: &[u8] = b"edgine\0";
const DRM_DRIVER_DATE: &[u8] = b"2026\0";
const DRM_DRIVER_DESC: &[u8] = b"Edgine legacy KMS\0";
/// 单次 `WAIT_VBLANK` 请求允许等待的最大帧数（防止用户态恶意大序列阻塞内核）.
const MAX_VBLANK_WAIT_FRAMES: u32 = 1000;

/// 串行化 master 所有权变更与呈现事务的可睡眠互斥锁.
static DRM_PRESENT: Mutex<()> = Mutex::new_const(());
/// 卡片状态机锁（短临界区，禁分配/禁取层级更低的锁）.
static DRM_CARD: IrqSpinLock<Option<DrmCard<ActiveBackend>>> =
    IrqSpinLock::named_lazy("DRM_CARD", None);

/// 初始化 `/dev/dri/card0` — 在 `privileged::driver::init_all()` 完成显示
/// 探测之后调用；无帧缓冲时不注册节点（随后 open 返回 `ENOENT`）.
pub fn init() {
    {
        let Some(guard) = crate::privileged::driver::get_framebuffer() else {
            crate::privileged::klog_warn!(Driver, "drm: 帧缓冲不可用, 跳过 /dev/dri/card0");
            return;
        };
        if guard.is_none() {
            crate::privileged::klog_warn!(Driver, "drm: 帧缓冲未初始化, 跳过 /dev/dri/card0");
            return;
        }
    }
    let Some(backend) = ActiveBackend::detect() else {
        crate::privileged::klog_warn!(Driver, "drm: 显示后端不可用, 跳过 /dev/dri/card0");
        return;
    };
    let backend_name = backend.name();
    let modes_count = backend.modes().len();
    let initial = backend
        .modes()
        .first()
        .copied()
        .map_or((0, 0), |mode| (mode.width, mode.height));
    let card = DrmCard::new(Arc::new(backend));
    {
        let mut guard = DRM_CARD.lock();
        if guard.is_some() {
            return;
        }
        *guard = Some(card);
    }
    if let Err(err) = devfs_register("dri", DevKind::DrmDir)
        && err != KernelError::AlreadyExists
    {
        crate::privileged::klog_warn!(Driver, "drm: /dev/dri 注册失败: {}", err.as_i32());
    }
    if let Err(err) = devfs_register("dri/card0", DevKind::Drm)
        && err != KernelError::AlreadyExists
    {
        crate::privileged::klog_warn!(Driver, "drm: /dev/dri/card0 注册失败: {}", err.as_i32());
    }
    crate::privileged::klog_info!(
        Driver,
        "drm: 已注册 /dev/dri/card0 backend={} modes={} preferred={}x{}",
        backend_name,
        modes_count,
        initial.0,
        initial.1
    );
}

/// 打开 `/dev/dri/card0` — 每次 open 分配独立 DRM file cookie.
///
/// 返回 `None` 表示 DRM 未初始化或 file 槽位已满（调用方按 `ENOENT`/`ENOMEM`
/// fail-closed，不共享他人 file 的 handle 表）.
#[must_use]
pub fn open_card_inode(mount_idx: u32) -> Option<Arc<dyn Inode>> {
    let file_id = {
        let mut guard = DRM_CARD.lock();
        let card = guard.as_mut()?;
        card.open_file()?
    };
    Some(Arc::new(DrmCardInode {
        file_id,
        mount_idx,
        token: drm_event_token(file_id),
    }))
}

/// `/dev/dri/card0` 的 stat 结果；DRM 未初始化返回 `None`.
#[must_use]
pub fn card_stat(_mount_idx: u32) -> Option<VfsStat> {
    let guard = DRM_CARD.lock();
    if guard.is_none() {
        return None;
    }
    Some(VfsStat {
        node_id: DRM_CARD_NODE_ID,
        mode: 0o20666,
        file_type: VfsFileType::Dev.as_u8(),
        perm: 0o666,
        ..VfsStat::default()
    })
}

fn drm_event_token(file_id: u64) -> u64 {
    0xD000_0000_0000_0000 | (file_id & 0x0FFF_FFFF_FFFF_FFFF)
}

/// 关闭 file 的收尾: 摘出状态并在锁外释放 GUI 与对象.
fn close_card_file(file_id: u64) {
    let Some((retired, backend)) = ({
        let mut guard = DRM_CARD.lock();
        guard.as_mut().map(|card| {
            let backend = card.backend();
            (card.close_file(file_id), backend)
        })
    }) else {
        return;
    };
    if retired.was_master {
        let _ = backend.release_gui(file_id);
    }
    drop(retired);
}

/// 单个打开的 DRM card file 的 Inode 视图.
struct DrmCardInode {
    file_id: u64,
    mount_idx: u32,
    token: u64,
}

impl DrmCardInode {
    fn handle_ioctl(&self, cmd: u32, arg: usize) -> KernelResult<usize> {
        let user_addr = crate::functions::intcast::u64_from_usize(arg);
        match cmd {
            DRM_IOCTL_VERSION => Self::ioctl_version(user_addr),
            DRM_IOCTL_GET_CAP => Self::ioctl_get_cap(user_addr),
            DRM_IOCTL_SET_MASTER => self.ioctl_set_master(),
            DRM_IOCTL_DROP_MASTER => self.ioctl_drop_master(),
            DRM_IOCTL_MODE_GETRESOURCES => Self::ioctl_get_resources(user_addr),
            DRM_IOCTL_MODE_GETCRTC => Self::ioctl_get_crtc(user_addr),
            DRM_IOCTL_MODE_SETCRTC => self.ioctl_set_crtc(user_addr),
            DRM_IOCTL_MODE_GETENCODER => Self::ioctl_get_encoder(user_addr),
            DRM_IOCTL_MODE_GETCONNECTOR => Self::ioctl_get_connector(user_addr),
            DRM_IOCTL_MODE_ADDFB => self.ioctl_addfb(user_addr),
            DRM_IOCTL_MODE_ADDFB2 => self.ioctl_addfb2(user_addr),
            DRM_IOCTL_MODE_RMFB => self.ioctl_rmfb(user_addr),
            DRM_IOCTL_MODE_PAGE_FLIP => self.ioctl_page_flip(user_addr),
            DRM_IOCTL_MODE_CREATE_DUMB => self.ioctl_create_dumb(user_addr),
            DRM_IOCTL_MODE_MAP_DUMB => self.ioctl_map_dumb(user_addr),
            DRM_IOCTL_MODE_DESTROY_DUMB => self.ioctl_destroy_dumb(user_addr),
            DRM_IOCTL_WAIT_VBLANK => self.ioctl_wait_vblank(user_addr),
            _ => Err(KernelError::NotSupported),
        }
    }

    fn ioctl_version(arg: u64) -> KernelResult<usize> {
        let req: DrmVersion = read_struct(arg)?;
        let mut out = DrmVersion {
            version_major: 0,
            version_minor: 1,
            version_patchlevel: 0,
            ..DrmVersion::default()
        };
        out.name_len = copy_version_field(req.name, req.name_len, DRM_DRIVER_NAME)?;
        out.date_len = copy_version_field(req.date, req.date_len, DRM_DRIVER_DATE)?;
        out.desc_len = copy_version_field(req.desc, req.desc_len, DRM_DRIVER_DESC)?;
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_get_cap(arg: u64) -> KernelResult<usize> {
        let req: DrmGetCap = read_struct(arg)?;
        let value: u64 = match req.capability {
            DRM_CAP_DUMB_BUFFER => 1,
            DRM_CAP_DUMB_PREFERRED_DEPTH => {
                let guard = DRM_CARD.lock();
                u64::from(guard.as_ref().map_or(32, DrmCard::preferred_dumb_bpp))
            }
            DRM_CAP_VBLANK_HIGH_CRTC
            | DRM_CAP_DUMB_PREFER_SHADOW
            | DRM_CAP_PRIME
            | DRM_CAP_ASYNC_PAGE_FLIP => 0,
            _ => return Err(KernelError::InvalidArgument),
        };
        let out = DrmGetCap {
            capability: req.capability,
            value,
        };
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_set_master(&self) -> KernelResult<usize> {
        let _present_guard = DRM_PRESENT.lock();
        let backend = with_card(|card| Ok(card.backend()))?;
        let owner = backend.gui_owner();
        let decision = with_card(|card| card.prepare_set_master(self.file_id, owner))?;
        if decision == card::SetMasterDecision::NeedClaim {
            if !backend.claim_gui(self.file_id) {
                return Err(KernelError::AccessDenied);
            }
            if let Err(err) = with_card(|card| card.finish_set_master(self.file_id)) {
                let _ = backend.release_gui(self.file_id);
                return Err(err);
            }
        }
        Ok(0)
    }

    fn ioctl_drop_master(&self) -> KernelResult<usize> {
        let _present_guard = DRM_PRESENT.lock();
        let backend = with_card(|card| Ok(card.backend()))?;
        with_card(|card| card.drop_master(self.file_id))?;
        let _ = backend.release_gui(self.file_id);
        Ok(0)
    }

    fn ioctl_get_resources(arg: u64) -> KernelResult<usize> {
        let req: DrmModeCardRes = read_struct(arg)?;
        let snapshot = with_card(|card| Ok(card.resources_snapshot()))?;
        let fbs_cap = usize::try_from(req.count_fbs).unwrap_or(usize::MAX);
        let crtcs_cap = usize::try_from(req.count_crtcs).unwrap_or(usize::MAX);
        let connectors_cap = usize::try_from(req.count_connectors).unwrap_or(usize::MAX);
        let encoders_cap = usize::try_from(req.count_encoders).unwrap_or(usize::MAX);
        copy_out_u32_array(req.fbs_ptr, fbs_cap, &snapshot.fb_ids[..snapshot.fb_count])?;
        copy_out_u32_array(req.crtcs_ptr, crtcs_cap, &[1])?;
        copy_out_u32_array(req.connectors_ptr, connectors_cap, &[1])?;
        copy_out_u32_array(req.encoders_ptr, encoders_cap, &[1])?;
        let mut out = req;
        DrmCard::<ActiveBackend>::fill_resources_output(&snapshot, &mut out);
        out.count_crtcs = 1;
        out.count_connectors = 1;
        out.count_encoders = 1;
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_get_crtc(arg: u64) -> KernelResult<usize> {
        let req: DrmModeCrtc = read_struct(arg)?;
        let snapshot = with_card(|card| Ok(card.crtc_snapshot()))?;
        let cap = usize::try_from(req.count_connectors).unwrap_or(usize::MAX);
        copy_out_u32_array(req.set_connectors_ptr, cap, &[1])?;
        let mut out = snapshot;
        out.set_connectors_ptr = req.set_connectors_ptr;
        out.count_connectors = 1;
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_set_crtc(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeCrtc = read_struct(arg)?;
        if req.fb_id == 0 {
            let _present_guard = DRM_PRESENT.lock();
            let backend = with_card(|card| Ok(card.backend()))?;
            let owner = backend.gui_owner();
            with_card(|card| card.disable_crtc(self.file_id, owner, req.crtc_id))?;
            return Ok(0);
        }
        let requested_mode = parse_crtc_mode(&req)?;
        let _present_guard = DRM_PRESENT.lock();
        let backend = with_card(|card| Ok(card.backend()))?;
        let owner = backend.gui_owner();
        let plan = with_card(|card| {
            card.plan_set_crtc(self.file_id, owner, req.crtc_id, req.fb_id, requested_mode)
        })?;
        let frame = backend
            .prepare_frame(&plan.object, plan.mode)
            .ok_or(KernelError::InvalidArgument)?;
        if !backend.present(self.file_id, plan.mode, &frame, PresentAction::SetCrtc) {
            return Err(KernelError::AccessDenied);
        }
        let owner_now = backend.gui_owner();
        let _ = with_card(|card| {
            card.commit_present(self.file_id, owner_now, plan.fb_id, plan.mode, None)
        })?;
        Ok(0)
    }

    fn ioctl_get_encoder(arg: u64) -> KernelResult<usize> {
        let req: DrmModeGetEncoder = read_struct(arg)?;
        let out = DrmCard::<ActiveBackend>::encoder_snapshot(req.encoder_id);
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_get_connector(arg: u64) -> KernelResult<usize> {
        let req: DrmModeGetConnector = read_struct(arg)?;
        let snapshot = with_card(|card| card.connector_snapshot(req.connector_id))?;
        let modes_cap = usize::try_from(req.count_modes).unwrap_or(usize::MAX);
        let encoders_cap = usize::try_from(req.count_encoders).unwrap_or(usize::MAX);
        if modes_cap > 0 {
            if req.modes_ptr == 0 {
                return Err(KernelError::Fault);
            }
            let write_n = modes_cap.min(snapshot.mode_count);
            for (idx, mode) in snapshot.modes.iter().enumerate().take(write_n) {
                let Some(off) = u64::try_from(idx)
                    .ok()
                    .and_then(|i| i.checked_mul(core::mem::size_of::<DrmModeModeinfo>() as u64))
                else {
                    return Err(KernelError::Fault);
                };
                let Some(ptr) = req.modes_ptr.checked_add(off) else {
                    return Err(KernelError::Fault);
                };
                if !crate::privileged::syscall::api::write_struct_to_user(ptr, mode) {
                    return Err(KernelError::Fault);
                }
            }
        }
        copy_out_u32_array(req.encoders_ptr, encoders_cap, &[1])?;
        let mut out = snapshot.connector;
        out.count_modes = u32::try_from(snapshot.mode_count).unwrap_or(u32::MAX);
        out.count_props = 0;
        out.count_encoders = 1;
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_addfb(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeFbCmd = read_struct(arg)?;
        let fb_id = with_card(|card| card.add_fb_legacy(self.file_id, &req))?;
        let mut out = req;
        out.fb_id = fb_id;
        if write_struct(arg, &out).is_err() {
            rollback_fb(self.file_id, fb_id);
            return Err(KernelError::Fault);
        }
        Ok(0)
    }

    fn ioctl_addfb2(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeFbCmd2 = read_struct(arg)?;
        let fb_id = with_card(|card| card.add_fb2(self.file_id, &req))?;
        let mut out = req;
        out.fb_id = fb_id;
        if write_struct(arg, &out).is_err() {
            rollback_fb(self.file_id, fb_id);
            return Err(KernelError::Fault);
        }
        Ok(0)
    }

    fn ioctl_rmfb(&self, arg: u64) -> KernelResult<usize> {
        let fb_id = read_u32(arg)?;
        let removed = with_card(|card| card.rm_fb(self.file_id, fb_id))?;
        drop(removed);
        Ok(0)
    }

    fn ioctl_page_flip(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeCrtcPageFlip = read_struct(arg)?;
        if req.reserved != 0 || (req.flags & !DRM_MODE_PAGE_FLIP_EVENT) != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let wants_event = (req.flags & DRM_MODE_PAGE_FLIP_EVENT) != 0;
        let _present_guard = DRM_PRESENT.lock();
        let backend = with_card(|card| Ok(card.backend()))?;
        let owner = backend.gui_owner();
        let plan =
            with_card(|card| card.plan_page_flip(self.file_id, owner, req.crtc_id, req.fb_id))?;
        let frame = backend
            .prepare_frame(&plan.object, plan.mode)
            .ok_or(KernelError::InvalidArgument)?;
        if !backend.present(self.file_id, plan.mode, &frame, PresentAction::Flip) {
            return Err(KernelError::AccessDenied);
        }
        let owner_now = backend.gui_owner();
        let event = if wants_event {
            let stamp = backend.timestamp();
            Some(EventMeta {
                user_data: req.user_data,
                tv_sec: stamp.0,
                tv_usec: stamp.1,
            })
        } else {
            None
        };
        let queued = with_card(|card| {
            card.commit_present(self.file_id, owner_now, plan.fb_id, plan.mode, event)
        })?;
        if queued {
            crate::privileged::syscall::poll_wait::wake_token(self.token);
        }
        Ok(0)
    }

    fn ioctl_create_dumb(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeCreateDumb = read_struct(arg)?;
        if req.flags != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let geometry = DumbGeometry::validate(req.width, req.height, req.bpp)?;
        let backend = with_card(|card| Ok(card.backend()))?;
        let vram = if backend.vram_size() > 0 {
            Some(
                backend
                    .allocate_vram(geometry.size, u64::from(geometry.pitch))
                    .ok_or(KernelError::NoMemory)?,
            )
        } else {
            None
        };
        let object = DumbObject::create_with_geometry(geometry, vram);
        let (handle, pitch, size) = with_card(|card| card.create_dumb(self.file_id, &object))?;
        drop(object);
        let out = DrmModeCreateDumb {
            handle,
            pitch,
            size,
            ..req
        };
        if write_struct(arg, &out).is_err() {
            let removed = with_card(|card| card.destroy_dumb(self.file_id, handle));
            if let Ok(removed) = removed {
                drop(removed);
            }
            return Err(KernelError::Fault);
        }
        Ok(0)
    }

    fn ioctl_wait_vblank(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmWaitVblank = read_struct(arg)?;
        let flags = req.type_;
        if (flags & !(DRM_VBLANK_RELATIVE | DRM_VBLANK_EVENT)) != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let relative = (flags & DRM_VBLANK_RELATIVE) != 0;
        let wants_event = (flags & DRM_VBLANK_EVENT) != 0;
        // 等待可能跨越多个 16ms 帧间隔并阻塞睡眠, 不持有 DRM_PRESENT 呈现串行令牌.
        let backend = with_card(|card| Ok(card.backend()))?;
        let current = backend
            .current_vblank()
            .ok_or(KernelError::InvalidArgument)?;
        if !relative && req.sequence == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let frames = if relative {
            req.sequence
        } else {
            req.sequence.saturating_sub(current)
        };
        if frames > MAX_VBLANK_WAIT_FRAMES {
            return Err(KernelError::InvalidArgument);
        }
        let mut sequence = current;
        for _ in 0..frames {
            sequence = backend.wait_vblank().ok_or(KernelError::InvalidArgument)?;
        }
        let stamp = backend.timestamp();
        let out = DrmWaitVblank {
            type_: if relative { DRM_VBLANK_RELATIVE } else { 0 },
            sequence,
            arg0: u64::from(stamp.0),
            arg1: u64::from(stamp.1),
        };
        write_struct(arg, &out)?;
        if wants_event {
            // SIMPLIFIED: `DRM_VBLANK_EVENT` 当前先同步等到目标帧再排队事件, 而非 Linux 式非阻塞预约;
            // 影响面 = 带 EVENT 的调用仍阻塞到目标帧且无法提前取消;
            // 何时扩展 = vblank 定时器/中断驱动事件队列落地时改为预约投递.
            let event = DrmEventVblank {
                type_: DRM_EVENT_VBLANK,
                length: u32::try_from(DRM_EVENT_VBLANK_SIZE).unwrap_or(u32::MAX),
                user_data: req.arg0,
                tv_sec: stamp.0,
                tv_usec: stamp.1,
                sequence,
                crtc_id: 1,
            };
            if with_card(|card| Ok(card.queue_event(self.file_id, event)))? {
                crate::privileged::syscall::poll_wait::wake_token(self.token);
            }
        }
        Ok(0)
    }

    fn ioctl_map_dumb(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeMapDumb = read_struct(arg)?;
        if req.pad != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let offset = with_card(|card| card.map_dumb(self.file_id, req.handle))?;
        let out = DrmModeMapDumb {
            handle: req.handle,
            pad: 0,
            offset,
        };
        write_struct(arg, &out)?;
        Ok(0)
    }

    fn ioctl_destroy_dumb(&self, arg: u64) -> KernelResult<usize> {
        let req: DrmModeDestroyDumb = read_struct(arg)?;
        let removed = with_card(|card| card.destroy_dumb(self.file_id, req.handle))?;
        drop(removed);
        Ok(0)
    }
}

impl Inode for DrmCardInode {
    fn read(&self, _offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        with_card(|card| card.read_events(self.file_id, buf))
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::InvalidArgument)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        card_stat(self.mount_idx).ok_or(KernelError::NoDevice)
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn seek(
        &self,
        _offset: i64,
        _whence: VfsSeekWhence,
        _current_offset: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::IllegalSeek)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn io_control(&self, cmd: u32, arg: usize, _pwm: u64) -> KernelResult<usize> {
        self.handle_ioctl(cmd, arg)
    }

    fn node_id(&self) -> u32 {
        DRM_CARD_NODE_ID
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn poll_events(&self, requested: PollEvents) -> PollEvents {
        if requested.contains(PollEvents::IN)
            && with_card(|card| Ok(card.has_pending_event(self.file_id))).unwrap_or(false)
        {
            PollEvents::IN
        } else {
            PollEvents::empty()
        }
    }

    fn wake_token(&self) -> u64 {
        self.token
    }

    fn mmap_shared_object(&self, offset: u64, len: usize) -> Option<MmapSharedObject> {
        with_card(|card| Ok(card.mmap_shared(self.file_id, offset, len)))
            .ok()
            .flatten()
            .map(|object| MmapSharedObject {
                object,
                base_offset: 0,
            })
    }
}

impl Drop for DrmCardInode {
    fn drop(&mut self) {
        close_card_file(self.file_id);
    }
}

fn with_card<R>(
    f: impl FnOnce(&mut DrmCard<ActiveBackend>) -> Result<R, KernelError>,
) -> Result<R, KernelError> {
    let mut guard = DRM_CARD.lock();
    let card = guard.as_mut().ok_or(KernelError::NoDevice)?;
    f(card)
}

fn rollback_fb(file_id: u64, fb_id: u32) {
    let removed = with_card(|card| card.rm_fb(file_id, fb_id));
    if let Ok(removed) = removed {
        drop(removed);
    }
}

fn parse_crtc_mode(req: &DrmModeCrtc) -> Result<Option<(u32, u32)>, KernelError> {
    if req.count_connectors != 0 {
        if req.count_connectors != 1 {
            return Err(KernelError::InvalidArgument);
        }
        let connector_id = read_u32(req.set_connectors_ptr)?;
        if connector_id != 1 {
            return Err(KernelError::InvalidArgument);
        }
    }
    if req.mode_valid == 0 {
        return Ok(None);
    }
    Ok(Some((
        u32::from(req.mode.hdisplay),
        u32::from(req.mode.vdisplay),
    )))
}

fn read_struct<T: Copy + Default>(arg: u64) -> KernelResult<T> {
    let mut value = T::default();
    if !crate::privileged::syscall::api::read_struct_from_user(arg, &mut value) {
        return Err(KernelError::Fault);
    }
    Ok(value)
}

fn write_struct<T: Copy>(arg: u64, value: &T) -> KernelResult<()> {
    if crate::privileged::syscall::api::write_struct_to_user(arg, value) {
        Ok(())
    } else {
        Err(KernelError::Fault)
    }
}

fn read_u32(ptr: u64) -> KernelResult<u32> {
    let mut bytes = [0u8; 4];
    let len = bytes.len();
    crate::privileged::mm::copy_user::copy_from_user(&mut bytes, ptr, len)?;
    Ok(u32::from_le_bytes(bytes))
}

fn copy_version_field(ptr: u64, capacity: usize, data: &[u8]) -> KernelResult<usize> {
    if capacity > 0 {
        if ptr == 0 {
            return Err(KernelError::Fault);
        }
        let n = capacity.min(data.len());
        crate::privileged::mm::copy_user::copy_to_user(ptr, &data[..n], n)?;
    }
    Ok(data.len())
}

fn copy_out_u32_array(ptr: u64, capacity: usize, values: &[u32]) -> KernelResult<()> {
    if capacity == 0 {
        return Ok(());
    }
    if ptr == 0 {
        return Err(KernelError::Fault);
    }
    if values.is_empty() {
        return Ok(());
    }
    let n = capacity.min(values.len()).min(MAX_FBS);
    let mut buf = [0u8; MAX_FBS * 4];
    for (idx, value) in values[..n].iter().enumerate() {
        let off = idx * 4;
        buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    crate::privileged::mm::copy_user::copy_to_user(ptr, &buf[..n * 4], n * 4)?;
    Ok(())
}

const _: () = assert!(DRM_EVENT_VBLANK_SIZE == 32);

#[cfg(test)]
mod tests {
    use super::*;
    use edgine_abi::drm::{
        DRM_CAP_DUMB_PREFERRED_DEPTH, DRM_FORMAT_XRGB8888, DRM_MODE_CONNECTOR_VIRTUAL,
        DRM_MODE_ENCODER_VIRTUAL, DrmModeModeinfo,
    };

    use crate::privileged::mm::PAGE_SIZE;

    const TEST_MODE: crate::functions::driver::display::controller::DisplayMode =
        crate::functions::driver::display::controller::DisplayMode {
            width: 8,
            height: 4,
            refresh_rate: 60,
            pixel_format: crate::privileged::driver::PixelFormat::Argb8888,
            preferred: true,
        };

    fn ptr<T>(value: *mut T) -> u64 {
        value as usize as u64
    }

    fn expect_err<T>(result: KernelResult<T>) -> KernelError {
        match result {
            Ok(_) => panic!("expected error"),
            Err(err) => err,
        }
    }

    use super::backend::SimpledrmBackend;

    fn install_test_card() {
        let backend = Arc::new(ActiveBackend::Simple(SimpledrmBackend::new(TEST_MODE)));
        *DRM_CARD.lock() = Some(DrmCard::new(backend));
    }

    #[test]
    fn ioctl_dispatch_and_user_pointer_semantics() {
        install_test_card();
        let inode = open_card_inode(0).expect("card inode");
        assert!(card_stat(0).is_some());

        // VERSION: 两段式名称拷贝 + 容量不足时按容量截断 + 坏指针 EFAULT.
        let mut name_buf = [0u8; 16];
        let mut date_buf = [0u8; 8];
        let mut desc_buf = [0u8; 48];
        let mut version = DrmVersion {
            name_len: name_buf.len(),
            name: ptr(name_buf.as_mut_ptr()),
            date_len: date_buf.len(),
            date: ptr(date_buf.as_mut_ptr()),
            desc_len: desc_buf.len(),
            desc: ptr(desc_buf.as_mut_ptr()),
            ..DrmVersion::default()
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_VERSION, ptr(&mut version) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(version.version_major, 0);
        assert_eq!(version.version_minor, 1);
        assert_eq!(version.name_len, DRM_DRIVER_NAME.len());
        assert_eq!(&name_buf[..DRM_DRIVER_NAME.len()], DRM_DRIVER_NAME);
        assert_eq!(version.date_len, DRM_DRIVER_DATE.len());
        assert_eq!(version.desc_len, DRM_DRIVER_DESC.len());
        let mut small = DrmVersion {
            name_len: 3,
            name: ptr(name_buf.as_mut_ptr()),
            date_len: 0,
            date: 0,
            desc_len: 0,
            desc: 0,
            ..DrmVersion::default()
        };
        name_buf.fill(0);
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_VERSION, ptr(&mut small) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(small.name_len, DRM_DRIVER_NAME.len());
        assert_eq!(&name_buf[..3], b"edg");
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_VERSION, 0, 0)),
            KernelError::Fault
        );
        let mut bad_name = DrmVersion {
            name_len: 4,
            name: 0,
            ..DrmVersion::default()
        };
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_VERSION, ptr(&mut bad_name) as usize, 0)),
            KernelError::Fault
        );

        // GET_CAP.
        let mut cap = DrmGetCap {
            capability: DRM_CAP_DUMB_BUFFER,
            value: 0,
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_GET_CAP, ptr(&mut cap) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(cap.value, 1);
        let mut dep = DrmGetCap {
            capability: DRM_CAP_DUMB_PREFERRED_DEPTH,
            value: 0,
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_GET_CAP, ptr(&mut dep) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(dep.value, 32);
        let mut unknown_cap = DrmGetCap {
            capability: 99,
            value: 0,
        };
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_GET_CAP, ptr(&mut unknown_cap) as usize, 0)),
            KernelError::InvalidArgument
        );
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_GET_CAP, 0, 0)),
            KernelError::Fault
        );

        // GETRESOURCES: 容量查询、数组拷贝、坏数组指针 EFAULT 且不写回结构.
        let mut res = DrmModeCardRes::default();
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETRESOURCES, ptr(&mut res) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(res.count_fbs, 0);
        assert_eq!(res.count_crtcs, 1);
        assert_eq!(res.count_connectors, 1);
        assert_eq!(res.count_encoders, 1);
        assert_eq!(res.min_width, 8);
        assert_eq!(res.max_height, 4);
        let mut fbs = [0u32; 2];
        let mut crtcs = [0u32; 2];
        let mut connectors = [0u32; 2];
        let mut encoders = [0u32; 2];
        let mut res_arrays = DrmModeCardRes {
            fbs_ptr: ptr(fbs.as_mut_ptr()),
            crtcs_ptr: ptr(crtcs.as_mut_ptr()),
            connectors_ptr: ptr(connectors.as_mut_ptr()),
            encoders_ptr: ptr(encoders.as_mut_ptr()),
            count_fbs: 2,
            count_crtcs: 2,
            count_connectors: 2,
            count_encoders: 2,
            ..DrmModeCardRes::default()
        };
        assert_eq!(
            inode
                .io_control(
                    DRM_IOCTL_MODE_GETRESOURCES,
                    ptr(&mut res_arrays) as usize,
                    0
                )
                .unwrap(),
            0
        );
        assert_eq!(crtcs[0], 1);
        assert_eq!(connectors[0], 1);
        assert_eq!(encoders[0], 1);
        let mut bad_res = DrmModeCardRes {
            fbs_ptr: 0,
            count_fbs: 1,
            ..DrmModeCardRes::default()
        };
        assert_eq!(
            expect_err(inode.io_control(
                DRM_IOCTL_MODE_GETRESOURCES,
                ptr(&mut bad_res) as usize,
                0
            )),
            KernelError::Fault
        );

        // CRTC / 编码器 / 连接器查询.
        let mut crtc = DrmModeCrtc::default();
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETCRTC, ptr(&mut crtc) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(crtc.crtc_id, 1);
        assert_eq!(crtc.fb_id, 0);
        assert_eq!(crtc.count_connectors, 1);
        let mut crtc_conn = [0u32; 1];
        let mut crtc2 = DrmModeCrtc {
            set_connectors_ptr: ptr(crtc_conn.as_mut_ptr()),
            count_connectors: 1,
            ..DrmModeCrtc::default()
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETCRTC, ptr(&mut crtc2) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(crtc_conn[0], 1);
        let mut bad_crtc = DrmModeCrtc {
            set_connectors_ptr: 0,
            count_connectors: 1,
            ..DrmModeCrtc::default()
        };
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_GETCRTC, ptr(&mut bad_crtc) as usize, 0)),
            KernelError::Fault
        );
        let mut enc = DrmModeGetEncoder::default();
        enc.encoder_id = 1;
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETENCODER, ptr(&mut enc) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(enc.encoder_id, 1);
        assert_eq!(enc.encoder_type, DRM_MODE_ENCODER_VIRTUAL);
        assert_eq!(enc.crtc_id, 1);
        assert_eq!(enc.possible_crtcs, 1);
        let mut mode = DrmModeModeinfo::default();
        let mut conn_enc = [0u32; 1];
        let mut conn = DrmModeGetConnector {
            modes_ptr: ptr(&mut mode),
            encoders_ptr: ptr(conn_enc.as_mut_ptr()),
            count_modes: 1,
            count_encoders: 1,
            connector_id: 1,
            ..DrmModeGetConnector::default()
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETCONNECTOR, ptr(&mut conn) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(conn.connector_type, DRM_MODE_CONNECTOR_VIRTUAL);
        assert_eq!(conn.connection, edgine_abi::drm::DRM_MODE_CONNECTED);
        assert_eq!(conn.count_modes, 1);
        assert_eq!(conn.count_encoders, 1);
        assert_eq!(conn_enc[0], 1);
        assert_eq!(u32::from(mode.hdisplay), 8);
        assert_eq!(u32::from(mode.vdisplay), 4);
        assert_eq!(&mode.name[..3], b"8x4");
        let mut bad_conn = DrmModeGetConnector {
            connector_id: 2,
            ..DrmModeGetConnector::default()
        };
        assert_eq!(
            expect_err(inode.io_control(
                DRM_IOCTL_MODE_GETCONNECTOR,
                ptr(&mut bad_conn) as usize,
                0
            )),
            KernelError::InvalidArgument
        );
        let mut bad_conn_ptr = DrmModeGetConnector {
            connector_id: 1,
            count_modes: 1,
            modes_ptr: 0,
            ..DrmModeGetConnector::default()
        };
        assert_eq!(
            expect_err(inode.io_control(
                DRM_IOCTL_MODE_GETCONNECTOR,
                ptr(&mut bad_conn_ptr) as usize,
                0
            )),
            KernelError::Fault
        );

        // 缓冲创建 / 映射 / 帧缓冲注册删除 / 销毁.
        let mut dumb = DrmModeCreateDumb {
            height: 4,
            width: 8,
            bpp: 32,
            flags: 0,
            ..DrmModeCreateDumb::default()
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_CREATE_DUMB, ptr(&mut dumb) as usize, 0)
                .unwrap(),
            0
        );
        assert_ne!(dumb.handle, 0);
        assert_eq!(dumb.pitch, 64);
        assert_eq!(dumb.size, 256);
        let handle = dumb.handle;
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_CREATE_DUMB, 0, 0)),
            KernelError::Fault
        );
        let mut bad_bpp = DrmModeCreateDumb {
            height: 4,
            width: 8,
            bpp: 7,
            flags: 0,
            ..DrmModeCreateDumb::default()
        };
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_CREATE_DUMB, ptr(&mut bad_bpp) as usize, 0)),
            KernelError::InvalidArgument
        );
        let mut map = DrmModeMapDumb {
            handle,
            pad: 0,
            offset: 0,
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_MAP_DUMB, ptr(&mut map) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(map.offset, u64::from(handle) * PAGE_SIZE);
        let mut map_pad = DrmModeMapDumb {
            handle,
            pad: 1,
            offset: 0,
        };
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_MAP_DUMB, ptr(&mut map_pad) as usize, 0)),
            KernelError::InvalidArgument
        );
        let mut map_unknown = DrmModeMapDumb {
            handle: 999,
            pad: 0,
            offset: 0,
        };
        assert_eq!(
            expect_err(inode.io_control(
                DRM_IOCTL_MODE_MAP_DUMB,
                ptr(&mut map_unknown) as usize,
                0
            )),
            KernelError::InvalidArgument
        );
        let mut fb_cmd = DrmModeFbCmd {
            fb_id: 0,
            width: 8,
            height: 4,
            pitch: 64,
            bpp: 32,
            depth: 24,
            handle,
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_ADDFB, ptr(&mut fb_cmd) as usize, 0)
                .unwrap(),
            0
        );
        assert_ne!(fb_cmd.fb_id, 0);
        let fb1 = fb_cmd.fb_id;
        let mut fb2_cmd = DrmModeFbCmd2 {
            fb_id: 0,
            width: 8,
            height: 4,
            pixel_format: DRM_FORMAT_XRGB8888,
            flags: 0,
            handles: [handle, 0, 0, 0],
            pitches: [64, 0, 0, 0],
            offsets: [0; 4],
            modifier: [0; 4],
        };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_ADDFB2, ptr(&mut fb2_cmd) as usize, 0)
                .unwrap(),
            0
        );
        let fb2 = fb2_cmd.fb_id;
        assert_ne!(fb2, 0);
        let mut res2 = DrmModeCardRes::default();
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETRESOURCES, ptr(&mut res2) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(res2.count_fbs, 2);
        let mut rm = fb1;
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_RMFB, ptr(&mut rm) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_RMFB, ptr(&mut rm) as usize, 0)),
            KernelError::InvalidArgument
        );
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_RMFB, 0, 0)),
            KernelError::Fault
        );
        let mut rm2 = fb2;
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_RMFB, ptr(&mut rm2) as usize, 0)
                .unwrap(),
            0
        );
        let mut destroy = DrmModeDestroyDumb { handle };
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_DESTROY_DUMB, ptr(&mut destroy) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(
            expect_err(inode.io_control(
                DRM_IOCTL_MODE_DESTROY_DUMB,
                ptr(&mut destroy) as usize,
                0
            )),
            KernelError::InvalidArgument
        );
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_MODE_MAP_DUMB, ptr(&mut map) as usize, 0)),
            KernelError::InvalidArgument
        );

        // 未实现/不支持 ioctl 返回稳定错误, 不破坏资源.
        let mut vblank = edgine_abi::drm::DrmWaitVblank::default();
        assert_eq!(
            expect_err(inode.io_control(DRM_IOCTL_WAIT_VBLANK, ptr(&mut vblank) as usize, 0)),
            KernelError::InvalidArgument
        );
        assert_eq!(
            expect_err(inode.io_control(0x1234_5678, 0, 0)),
            KernelError::NotSupported
        );
        let mut res3 = DrmModeCardRes::default();
        assert_eq!(
            inode
                .io_control(DRM_IOCTL_MODE_GETRESOURCES, ptr(&mut res3) as usize, 0)
                .unwrap(),
            0
        );
        assert_eq!(res3.count_fbs, 0);

        // 事件接口: 无事件时 read 返回 WouldBlock, poll 不就绪.
        let mut event_buf = [0u8; DRM_EVENT_VBLANK_SIZE];
        assert_eq!(
            expect_err(inode.read(0, &mut event_buf, 0)),
            KernelError::WouldBlock
        );
        assert_eq!(inode.poll_events(PollEvents::IN), PollEvents::empty());
        assert_ne!(inode.wake_token(), 0);

        // 关闭 file 后状态清理; 重复关闭安全.
        drop(inode);
        assert!(card_stat(0).is_some());
        *DRM_CARD.lock() = None;
        assert!(card_stat(0).is_none());
    }
}
