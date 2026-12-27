//! 模块 `drm` — Linux DRM/KMS legacy UAPI 的用户态薄封装.
//!
//! 全部常量与结构布局直接复用 `edgine-abi::drm`（单一权威源），本模块只负责
//! 组装 ioctl 请求、调用 syscall、搬运输出字段，不包含任何策略或窗口管理逻辑.
//! 「薄」的判据是每个函数只对应一个内核控制面动作或一组紧邻的 `mmap` 步骤；
//! 合成器、双缓冲策略与模式选择仍由用户态程序自行决定.

use super::{MAP_SHARED, O_RDWR, PROT_READ, PROT_WRITE, fs_close, fs_open, ioctl, mmap, read};
pub use edgine_abi::drm::*;

/// `/dev/dri/card0` — DRM primary node 路径（NUL 结尾）.
pub const DRM_CARD_PATH: &[u8] = b"/dev/dri/card0\0";

/// 用户态 mmap 的页对齐粒度（与内核 `PAGE_SIZE` 一致）.
const MMAP_ALIGN: u64 = 4096;

/// 将 dumb buffer 字节数向上对齐到页大小，供 `mmap` / `munmap` 使用.
#[must_use]
pub const fn aligned_map_size(size: u64) -> u64 {
    (size + (MMAP_ALIGN - 1)) & !(MMAP_ALIGN - 1)
}

/// 打开 `/dev/dri/card0`，返回 fd 或负 errno.
#[must_use]
pub fn open_card() -> i32 {
    fs_open(DRM_CARD_PATH, O_RDWR, 0)
}

/// 关闭 DRM card fd，返回 0 或负 errno.
#[must_use]
pub fn close_card(fd: i32) -> i32 {
    fs_close(fd)
}

/// `DRM_IOCTL_VERSION` — 查询驱动版本并填充名称/日期/描述缓冲区.
///
/// `req` 的版本字段在返回后有效，缓冲区对应长度字段更新为实际写入长度（含 NUL）.
#[must_use]
pub fn drm_version(
    fd: i32,
    req: &mut DrmVersion,
    name: &mut [u8],
    date: &mut [u8],
    desc: &mut [u8],
) -> i32 {
    req.name_len = name.len();
    req.name = core::ptr::from_mut(name).cast::<u8>() as u64;
    req.date_len = date.len();
    req.date = core::ptr::from_mut(date).cast::<u8>() as u64;
    req.desc_len = desc.len();
    req.desc = core::ptr::from_mut(desc).cast::<u8>() as u64;
    ioctl(
        fd,
        u64::from(DRM_IOCTL_VERSION),
        core::ptr::from_mut(req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_GET_CAP` — 查询驱动能力；成功时把值写入 `value`.
#[must_use]
pub fn get_cap(fd: i32, capability: u64, value: &mut u64) -> i32 {
    let mut req = DrmGetCap {
        capability,
        value: 0,
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_GET_CAP),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    );
    if rc == 0 {
        *value = req.value;
    }
    rc
}

/// `DRM_IOCTL_SET_MASTER` — 认领 DRM master 与显示所有权.
#[must_use]
pub fn set_master(fd: i32) -> i32 {
    ioctl(fd, u64::from(DRM_IOCTL_SET_MASTER), 0)
}

/// `DRM_IOCTL_DROP_MASTER` — 释放 DRM master 并让内核恢复文本控制台.
#[must_use]
pub fn drop_master(fd: i32) -> i32 {
    ioctl(fd, u64::from(DRM_IOCTL_DROP_MASTER), 0)
}

/// `DRM_IOCTL_MODE_GETRESOURCES` — 查询 FB/CRTC/连接器/编码器资源.
///
/// 各输出数组按传入切片容量填写；`req` 返回后保留总数与实际复制数量.
#[must_use]
pub fn get_resources(
    fd: i32,
    req: &mut DrmModeCardRes,
    fbs: &mut [u32],
    crtcs: &mut [u32],
    connectors: &mut [u32],
    encoders: &mut [u32],
) -> i32 {
    req.fbs_ptr = core::ptr::from_mut(fbs).cast::<u32>() as u64;
    req.crtcs_ptr = core::ptr::from_mut(crtcs).cast::<u32>() as u64;
    req.connectors_ptr = core::ptr::from_mut(connectors).cast::<u32>() as u64;
    req.encoders_ptr = core::ptr::from_mut(encoders).cast::<u32>() as u64;
    req.count_fbs = u32::try_from(fbs.len()).unwrap_or(u32::MAX);
    req.count_crtcs = u32::try_from(crtcs.len()).unwrap_or(u32::MAX);
    req.count_connectors = u32::try_from(connectors.len()).unwrap_or(u32::MAX);
    req.count_encoders = u32::try_from(encoders.len()).unwrap_or(u32::MAX);
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_GETRESOURCES),
        core::ptr::from_mut(req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_MODE_GETCONNECTOR` — 查询连接器状态与模式列表.
#[must_use]
pub fn get_connector(
    fd: i32,
    req: &mut DrmModeGetConnector,
    modes: &mut [DrmModeModeinfo],
    props: &mut [u32],
    prop_values: &mut [u64],
    encoders: &mut [u32],
) -> i32 {
    req.encoders_ptr = core::ptr::from_mut(encoders).cast::<u32>() as u64;
    req.modes_ptr = core::ptr::from_mut(modes).cast::<DrmModeModeinfo>() as u64;
    req.props_ptr = core::ptr::from_mut(props).cast::<u32>() as u64;
    req.prop_values_ptr = core::ptr::from_mut(prop_values).cast::<u64>() as u64;
    req.count_modes = u32::try_from(modes.len()).unwrap_or(u32::MAX);
    req.count_props = u32::try_from(props.len()).unwrap_or(u32::MAX);
    req.count_encoders = u32::try_from(encoders.len()).unwrap_or(u32::MAX);
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_GETCONNECTOR),
        core::ptr::from_mut(req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_MODE_CREATE_DUMB` — 创建 `width × height × bpp` dumb buffer.
#[must_use]
pub fn create_dumb(fd: i32, width: u32, height: u32, bpp: u32, out: &mut DrmModeCreateDumb) -> i32 {
    let mut req = DrmModeCreateDumb {
        width,
        height,
        bpp,
        flags: 0,
        handle: 0,
        pitch: 0,
        size: 0,
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_CREATE_DUMB),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    );
    if rc == 0 {
        *out = req;
    }
    rc
}

/// `DRM_IOCTL_MODE_MAP_DUMB` + `mmap(MAP_SHARED)` — 返回 dumb buffer 的用户态地址.
///
/// 长度按页向上对齐；成功返回正地址，失败返回负 errno. 调用方用
/// [`aligned_map_size`] 对同一 `size` 取长度后调用 `munmap` 解除映射.
#[must_use]
pub fn map_dumb(fd: i32, handle: u32, size: u64) -> i64 {
    let mut req = DrmModeMapDumb {
        handle,
        pad: 0,
        offset: 0,
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_MAP_DUMB),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    );
    if rc < 0 {
        return i64::from(rc);
    }
    let Ok(offset) = i64::try_from(req.offset) else {
        return -22; // EINVAL: 伪偏移超出 i64 可表达的 mmap 参数范围.
    };
    mmap(
        0,
        aligned_map_size(size),
        PROT_READ | PROT_WRITE,
        MAP_SHARED,
        fd,
        offset,
    )
}

/// `DRM_IOCTL_MODE_DESTROY_DUMB` — 销毁 dumb buffer handle.
#[must_use]
pub fn destroy_dumb(fd: i32, handle: u32) -> i32 {
    let mut req = DrmModeDestroyDumb { handle };
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_DESTROY_DUMB),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_MODE_ADDFB2` 的单平面 dumb buffer 输入参数.
#[derive(Clone, Copy)]
pub struct Addfb2 {
    /// 帧缓冲宽度（像素）.
    pub width: u32,
    /// 帧缓冲高度（像素）.
    pub height: u32,
    /// fourcc 像素格式.
    pub pixel_format: u32,
    /// dumb buffer 句柄.
    pub handle: u32,
    /// 行距（字节）.
    pub pitch: u32,
    /// 平面内偏移（字节）.
    pub offset: u32,
}

/// `DRM_IOCTL_MODE_ADDFB2` — 用单个 dumb plane 创建 FB 对象并返回 `fb_id`.
#[must_use]
pub fn addfb2(fd: i32, args: Addfb2, fb_id: &mut u32) -> i32 {
    let mut req = DrmModeFbCmd2 {
        fb_id: 0,
        width: args.width,
        height: args.height,
        pixel_format: args.pixel_format,
        flags: 0,
        handles: [args.handle, 0, 0, 0],
        pitches: [args.pitch, 0, 0, 0],
        offsets: [args.offset, 0, 0, 0],
        modifier: [DRM_FORMAT_MOD_LINEAR; 4],
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_ADDFB2),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    );
    if rc == 0 {
        *fb_id = req.fb_id;
    }
    rc
}

/// `DRM_IOCTL_MODE_RMFB` — 移除 FB 对象.
#[must_use]
pub fn rmfb(fd: i32, fb_id: u32) -> i32 {
    let mut req = fb_id;
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_RMFB),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_MODE_SETCRTC` — 把 `fb_id` 与模式绑定到 CRTC（`mode=None` 关闭模式）.
#[must_use]
pub fn set_crtc(
    fd: i32,
    crtc_id: u32,
    fb_id: u32,
    connectors: &[u32],
    mode: Option<&DrmModeModeinfo>,
) -> i32 {
    let mut req = DrmModeCrtc {
        set_connectors_ptr: connectors.as_ptr() as u64,
        count_connectors: u32::try_from(connectors.len()).unwrap_or(u32::MAX),
        crtc_id,
        fb_id,
        x: 0,
        y: 0,
        gamma_size: 0,
        mode_valid: u32::from(mode.is_some()),
        mode: mode.copied().unwrap_or_default(),
    };
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_SETCRTC),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_MODE_PAGE_FLIP` — 请求把 `fb_id` 翻页到前台.
#[must_use]
pub fn page_flip(fd: i32, crtc_id: u32, fb_id: u32, flags: u32, user_data: u64) -> i32 {
    let mut req = DrmModeCrtcPageFlip {
        crtc_id,
        fb_id,
        flags,
        reserved: 0,
        user_data,
    };
    ioctl(
        fd,
        u64::from(DRM_IOCTL_MODE_PAGE_FLIP),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    )
}

/// `DRM_IOCTL_WAIT_VBLANK` — 等待 vblank；`sequence` 输入为请求序列，返回后为应答序列.
#[must_use]
pub fn wait_vblank(fd: i32, flags: u32, sequence: &mut u32, user_data: u64) -> i32 {
    let mut req = DrmWaitVblank {
        type_: flags,
        sequence: *sequence,
        arg0: user_data,
        arg1: 0,
    };
    let rc = ioctl(
        fd,
        u64::from(DRM_IOCTL_WAIT_VBLANK),
        core::ptr::from_mut(&mut req).cast::<u8>() as u64,
    );
    if rc == 0 {
        *sequence = req.sequence;
    }
    rc
}

/// 读取一条 DRM event 原始字节；返回读取字节数或负 errno.
///
/// 内核按 `struct drm_event_vblank`（32 字节）完整写入，调用方提供至少 32 字节缓冲，
/// 再用 [`decode_vblank_event`] 解析.
#[must_use]
pub fn read_event(fd: i32, buf: &mut [u8]) -> i32 {
    read(fd, buf)
}

/// 解码 `struct drm_event_vblank`（小端字段布局，32 字节）；长度不足返回 `None`.
#[must_use]
pub fn decode_vblank_event(raw: &[u8]) -> Option<DrmEventVblank> {
    if raw.len() < DRM_EVENT_VBLANK_SIZE {
        return None;
    }
    Some(DrmEventVblank {
        type_: u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
        length: u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]),
        user_data: u64::from_le_bytes([
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]),
        tv_sec: u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]),
        tv_usec: u32::from_le_bytes([raw[20], raw[21], raw[22], raw[23]]),
        sequence: u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]),
        crtc_id: u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]),
    })
}
