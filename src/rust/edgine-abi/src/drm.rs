//! Linux DRM/KMS legacy ioctl ABI 常量与结构布局.
//!
//! 值域基准: Linux `x86_64/aarch64` 通用 `<drm/drm.h>`、`<drm/drm_mode.h>`、
//! `<drm/drm_fourcc.h>`. 所有结构按 64 位 C ABI 布局（`usize`/指针 8 字节），
//! 模块底部用编译期断言锁定大小与关键偏移，防止 Rust 侧字段重排导致 ABI 漂移.
//!
//! 本模块只定义跨层共享的数值与布局，不含策略逻辑；内核 `functions/driver/drm`
//! 与用户态探针共用同一份定义.

/// `struct drm_event` 的字节长度.
pub const DRM_EVENT_SIZE: usize = 8;
/// `struct drm_event_vblank` 的字节长度.
pub const DRM_EVENT_VBLANK_SIZE: usize = 32;

/// 垂直消隐事件类型.
pub const DRM_EVENT_VBLANK: u32 = 0x01;
/// 页翻转完成事件类型.
pub const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

/// `DRM_IOCTL_VERSION` — 查询驱动版本与名称.
pub const DRM_IOCTL_VERSION: u32 = 0xc040_6400;
/// `DRM_IOCTL_GET_CAP` — 查询驱动能力位.
pub const DRM_IOCTL_GET_CAP: u32 = 0xc010_640c;
/// `DRM_IOCTL_SET_MASTER` — 认领 DRM master.
pub const DRM_IOCTL_SET_MASTER: u32 = 0x0000_641e;
/// `DRM_IOCTL_DROP_MASTER` — 释放 DRM master.
pub const DRM_IOCTL_DROP_MASTER: u32 = 0x0000_641f;
/// `DRM_IOCTL_WAIT_VBLANK` — 等待垂直消隐（Bochs KMS 支持；simpledrm 返回参数错误）.
pub const DRM_IOCTL_WAIT_VBLANK: u32 = 0xc018_643a;
/// `DRM_IOCTL_MODE_GETRESOURCES` — 查询 CRTC/连接器/编码器/FB 资源.
pub const DRM_IOCTL_MODE_GETRESOURCES: u32 = 0xc040_64a0;
/// `DRM_IOCTL_MODE_GETCRTC` — 查询 CRTC 状态.
pub const DRM_IOCTL_MODE_GETCRTC: u32 = 0xc068_64a1;
/// `DRM_IOCTL_MODE_SETCRTC` — 设置 CRTC 模式与扫描输出 FB.
pub const DRM_IOCTL_MODE_SETCRTC: u32 = 0xc068_64a2;
/// `DRM_IOCTL_MODE_GETENCODER` — 查询编码器.
pub const DRM_IOCTL_MODE_GETENCODER: u32 = 0xc014_64a6;
/// `DRM_IOCTL_MODE_GETCONNECTOR` — 查询连接器与模式列表.
pub const DRM_IOCTL_MODE_GETCONNECTOR: u32 = 0xc050_64a7;
/// `DRM_IOCTL_MODE_ADDFB` — 旧式添加 framebuffer.
pub const DRM_IOCTL_MODE_ADDFB: u32 = 0xc01c_64ae;
/// `DRM_IOCTL_MODE_RMFB` — 移除 framebuffer.
pub const DRM_IOCTL_MODE_RMFB: u32 = 0xc004_64af;
/// `DRM_IOCTL_MODE_PAGE_FLIP` — 请求页翻转.
pub const DRM_IOCTL_MODE_PAGE_FLIP: u32 = 0xc018_64b0;
/// `DRM_IOCTL_MODE_CREATE_DUMB` — 创建 dumb buffer.
pub const DRM_IOCTL_MODE_CREATE_DUMB: u32 = 0xc020_64b2;
/// `DRM_IOCTL_MODE_MAP_DUMB` — 获取 dumb buffer 的 mmap 偏移.
pub const DRM_IOCTL_MODE_MAP_DUMB: u32 = 0xc010_64b3;
/// `DRM_IOCTL_MODE_DESTROY_DUMB` — 销毁 dumb buffer.
pub const DRM_IOCTL_MODE_DESTROY_DUMB: u32 = 0xc004_64b4;
/// `DRM_IOCTL_MODE_ADDFB2` — 带 fourcc 的添加 framebuffer.
pub const DRM_IOCTL_MODE_ADDFB2: u32 = 0xc068_64b8;

/// 能力位: 支持 dumb buffer.
pub const DRM_CAP_DUMB_BUFFER: u64 = 0x1;
/// 能力位: 高 CRTC 编号 vblank（本内核不支持，查询返回 0）.
pub const DRM_CAP_VBLANK_HIGH_CRTC: u64 = 0x2;
/// 能力位: dumb buffer 首选位深.
pub const DRM_CAP_DUMB_PREFERRED_DEPTH: u64 = 0x3;
/// 能力位: dumb buffer 偏好 shadow（查询返回 0）.
pub const DRM_CAP_DUMB_PREFER_SHADOW: u64 = 0x4;
/// 能力位: PRIME 共享能力位图（查询返回 0）.
pub const DRM_CAP_PRIME: u64 = 0x5;
/// 能力位: 异步页翻转（本后端不支持，查询返回 0）.
pub const DRM_CAP_ASYNC_PAGE_FLIP: u64 = 0x7;

/// 页翻转请求事件通知标志.
pub const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
/// 页翻转异步标志（本后端不支持）.
pub const DRM_MODE_PAGE_FLIP_ASYNC: u32 = 0x02;

/// 模式类型: 首选模式.
pub const DRM_MODE_TYPE_PREFERRED: u32 = 1 << 3;
/// 模式类型: 驱动生成模式.
pub const DRM_MODE_TYPE_DRIVER: u32 = 1 << 6;

/// 模式标志: 正水平同步.
pub const DRM_MODE_FLAG_PHSYNC: u32 = 1 << 0;
/// 模式标志: 负水平同步.
pub const DRM_MODE_FLAG_NHSYNC: u32 = 1 << 1;
/// 模式标志: 正垂直同步.
pub const DRM_MODE_FLAG_PVSYNC: u32 = 1 << 2;
/// 模式标志: 负垂直同步.
pub const DRM_MODE_FLAG_NVSYNC: u32 = 1 << 3;

/// 连接器类型: 虚拟连接器.
pub const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
/// 编码器类型: 虚拟编码器.
pub const DRM_MODE_ENCODER_VIRTUAL: u32 = 5;
/// 连接器状态: 已连接.
pub const DRM_MODE_CONNECTED: u32 = 1;

/// 像素格式 fourcc: `XR24`（小端 32 位内存布局 B,G,R,X）.
pub const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// 像素格式 fourcc: `AR24`（小端 32 位内存布局 B,G,R,A）.
pub const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// 像素格式 fourcc: `XB24`（小端 32 位内存布局 R,G,B,X）.
pub const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
/// 像素格式 fourcc: `AB24`（小端 32 位内存布局 R,G,B,A）.
pub const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
/// 像素格式 fourcc: `RX24`（小端 32 位内存布局 X,R,G,B）.
pub const DRM_FORMAT_RGBX8888: u32 = 0x3432_5852;
/// 像素格式 fourcc: `RA24`（小端 32 位内存布局 A,R,G,B）.
pub const DRM_FORMAT_RGBA8888: u32 = 0x3432_4152;
/// 像素格式 fourcc: `BX24`（小端 32 位内存布局 X,B,G,R）.
pub const DRM_FORMAT_BGRX8888: u32 = 0x3432_5842;
/// 像素格式 fourcc: `BA24`（小端 32 位内存布局 A,B,G,R）.
pub const DRM_FORMAT_BGRA8888: u32 = 0x3432_4142;
/// 像素格式 fourcc: 16 位 RGB565.
pub const DRM_FORMAT_RGB565: u32 = 0x3631_4752;
/// 像素格式 fourcc: 24 位 RGB888（小端内存 B,G,R）.
pub const DRM_FORMAT_RGB888: u32 = 0x3432_4752;
/// 像素格式 fourcc: 24 位 BGR888（小端内存 R,G,B）.
pub const DRM_FORMAT_BGR888: u32 = 0x3432_4742;

/// 线性格式修饰符.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// 非法格式修饰符.
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// 等待 vblank 标志: 相对序列.
pub const DRM_VBLANK_RELATIVE: u32 = 0x1;
/// 等待 vblank 标志: 事件通知.
pub const DRM_VBLANK_EVENT: u32 = 0x400_0000;

/// `DRM_IOCTL_VERSION` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmVersion {
    /// 主版本号（输出）.
    pub version_major: i32,
    /// 次版本号（输出）.
    pub version_minor: i32,
    /// 补丁版本号（输出）.
    pub version_patchlevel: i32,
    /// 驱动名字节数（输入容量/输出实际长度，含结尾 NUL）.
    pub name_len: usize,
    /// 驱动名用户缓冲区地址.
    pub name: u64,
    /// 驱动日期字节数（输入容量/输出实际长度，含结尾 NUL）.
    pub date_len: usize,
    /// 驱动日期用户缓冲区地址.
    pub date: u64,
    /// 驱动描述字节数（输入容量/输出实际长度，含结尾 NUL）.
    pub desc_len: usize,
    /// 驱动描述用户缓冲区地址.
    pub desc: u64,
}

/// `DRM_IOCTL_GET_CAP` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmGetCap {
    /// 能力编号（输入）.
    pub capability: u64,
    /// 能力值（输出）.
    pub value: u64,
}

/// `DRM_IOCTL_MODE_GETRESOURCES` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeCardRes {
    /// FB 对象 ID 数组用户地址.
    pub fbs_ptr: u64,
    /// CRTC 对象 ID 数组用户地址.
    pub crtcs_ptr: u64,
    /// 连接器对象 ID 数组用户地址.
    pub connectors_ptr: u64,
    /// 编码器对象 ID 数组用户地址.
    pub encoders_ptr: u64,
    /// 输出：FB 总数；输入：FB 数组容量.
    pub count_fbs: u32,
    /// 输出：CRTC 总数；输入：CRTC 数组容量.
    pub count_crtcs: u32,
    /// 输出：连接器总数；输入：连接器数组容量.
    pub count_connectors: u32,
    /// 输出：编码器总数；输入：编码器数组容量.
    pub count_encoders: u32,
    /// 支持的最小宽度.
    pub min_width: u32,
    /// 支持的最大宽度.
    pub max_width: u32,
    /// 支持的最小高度.
    pub min_height: u32,
    /// 支持的最大高度.
    pub max_height: u32,
}

/// `struct drm_mode_modeinfo` — 显示模式描述.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeModeinfo {
    /// 像素时钟（kHz）.
    pub clock: u32,
    /// 水平可见宽度.
    pub hdisplay: u16,
    /// 水平同步起始.
    pub hsync_start: u16,
    /// 水平同步结束.
    pub hsync_end: u16,
    /// 水平总周期.
    pub htotal: u16,
    /// 水平 skew.
    pub hskew: u16,
    /// 垂直可见高度.
    pub vdisplay: u16,
    /// 垂直同步起始.
    pub vsync_start: u16,
    /// 垂直同步结束.
    pub vsync_end: u16,
    /// 垂直总周期.
    pub vtotal: u16,
    /// 垂直扫描宽度.
    pub vscan: u16,
    /// 刷新率（Hz）.
    pub vrefresh: u32,
    /// `DRM_MODE_FLAG_*` 标志.
    pub flags: u32,
    /// `DRM_MODE_TYPE_*` 类型.
    pub mode_type: u32,
    /// 模式名（NUL 结尾）.
    pub name: [u8; 32],
}

/// `DRM_IOCTL_MODE_GETCRTC` / `SETCRTC` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeCrtc {
    /// 连接器 ID 数组用户地址.
    pub set_connectors_ptr: u64,
    /// 连接器 ID 数组元素数.
    pub count_connectors: u32,
    /// CRTC 对象 ID.
    pub crtc_id: u32,
    /// 当前扫描输出 FB ID（0 表示关闭）.
    pub fb_id: u32,
    /// 源区域左上角 X.
    pub x: u32,
    /// 源区域左上角 Y.
    pub y: u32,
    /// Gamma 表大小.
    pub gamma_size: u32,
    /// 模式有效标志.
    pub mode_valid: u32,
    /// 当前/目标显示模式.
    pub mode: DrmModeModeinfo,
}

/// `DRM_IOCTL_MODE_GETENCODER` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeGetEncoder {
    /// 编码器对象 ID.
    pub encoder_id: u32,
    /// `DRM_MODE_ENCODER_*` 类型.
    pub encoder_type: u32,
    /// 绑定的 CRTC ID（0 表示未绑定）.
    pub crtc_id: u32,
    /// 可连接的 CRTC 位图.
    pub possible_crtcs: u32,
    /// 可克隆的编码器位图.
    pub possible_clones: u32,
}

/// `DRM_IOCTL_MODE_GETCONNECTOR` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeGetConnector {
    /// 编码器 ID 数组用户地址.
    pub encoders_ptr: u64,
    /// 模式数组用户地址.
    pub modes_ptr: u64,
    /// 属性 ID 数组用户地址.
    pub props_ptr: u64,
    /// 属性值数组用户地址.
    pub prop_values_ptr: u64,
    /// 输出：模式总数；输入：模式数组容量.
    pub count_modes: u32,
    /// 输出：属性总数；输入：属性数组容量.
    pub count_props: u32,
    /// 输出：编码器总数；输入：编码器数组容量.
    pub count_encoders: u32,
    /// 当前绑定编码器 ID.
    pub encoder_id: u32,
    /// 连接器对象 ID.
    pub connector_id: u32,
    /// `DRM_MODE_CONNECTOR_*` 类型.
    pub connector_type: u32,
    /// 同类型连接器编号.
    pub connector_type_id: u32,
    /// `DRM_MODE_CONNECTED` 等连接状态.
    pub connection: u32,
    /// 物理宽度（毫米）.
    pub mm_width: u32,
    /// 物理高度（毫米）.
    pub mm_height: u32,
    /// 子像素排列.
    pub subpixel: u32,
    /// 对齐保留字段.
    pub pad: u32,
}

/// `DRM_IOCTL_MODE_ADDFB` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeFbCmd {
    /// 输出：FB 对象 ID.
    pub fb_id: u32,
    /// 输入：FB 宽度.
    pub width: u32,
    /// 输入：FB 高度.
    pub height: u32,
    /// 输入：行距（字节）.
    pub pitch: u32,
    /// 输入：每像素位数.
    pub bpp: u32,
    /// 输入：颜色深度.
    pub depth: u32,
    /// 输入：dumb buffer handle.
    pub handle: u32,
}

/// `DRM_IOCTL_MODE_ADDFB2` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeFbCmd2 {
    /// 输出：FB 对象 ID.
    pub fb_id: u32,
    /// 输入：FB 宽度.
    pub width: u32,
    /// 输入：FB 高度.
    pub height: u32,
    /// 输入：fourcc 像素格式.
    pub pixel_format: u32,
    /// 输入：`DRM_MODE_FB_*` 标志.
    pub flags: u32,
    /// 输入：每平面 dumb handle.
    pub handles: [u32; 4],
    /// 输入：每平面行距（字节）.
    pub pitches: [u32; 4],
    /// 输入：每平面偏移（字节）.
    pub offsets: [u32; 4],
    /// 输入：每平面格式修饰符.
    pub modifier: [u64; 4],
}

/// `DRM_IOCTL_MODE_CREATE_DUMB` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeCreateDumb {
    /// 输入：高度（像素）.
    pub height: u32,
    /// 输入：宽度（像素）.
    pub width: u32,
    /// 输入：每像素位数.
    pub bpp: u32,
    /// 输入：标志（必须为 0）.
    pub flags: u32,
    /// 输出：dumb buffer handle.
    pub handle: u32,
    /// 输出：行距（字节）.
    pub pitch: u32,
    /// 输出：缓冲字节数.
    pub size: u64,
}

/// `DRM_IOCTL_MODE_MAP_DUMB` 请求/应答结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeMapDumb {
    /// 输入：dumb buffer handle.
    pub handle: u32,
    /// 保留字段（必须为 0）.
    pub pad: u32,
    /// 输出：供 mmap 使用的伪偏移.
    pub offset: u64,
}

/// `DRM_IOCTL_MODE_DESTROY_DUMB` 请求结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeDestroyDumb {
    /// 输入：dumb buffer handle.
    pub handle: u32,
}

/// `DRM_IOCTL_MODE_PAGE_FLIP` 请求结构.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmModeCrtcPageFlip {
    /// 目标 CRTC ID.
    pub crtc_id: u32,
    /// 目标 FB ID.
    pub fb_id: u32,
    /// `DRM_MODE_PAGE_FLIP_*` 标志.
    pub flags: u32,
    /// 保留字段（必须为 0）.
    pub reserved: u32,
    /// 用户透传数据，原样进入完成事件.
    pub user_data: u64,
}

/// `union drm_wait_vblank` 的线性化布局（24 字节）.
///
/// Linux 侧是 union：请求 `{u32 type, u32 sequence, u64 signal}` 与应答
/// `{u32 type, u32 sequence, i64 tval_sec, i64 tval_usec}` 共用 24 字节空间。
/// 本内核不支持硬件 vblank，仅需按此布局接收并返回参数错误.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmWaitVblank {
    /// 请求类型/标志或应答类型.
    pub type_: u32,
    /// 请求序列号或应答序列号.
    pub sequence: u32,
    /// 请求信号地址或应答 `tv_sec`.
    pub arg0: u64,
    /// 保留/应答 `tv_usec`.
    pub arg1: u64,
}

/// `struct drm_event` — 事件头.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmEvent {
    /// 事件类型（`DRM_EVENT_*`）.
    pub type_: u32,
    /// 事件总字节数.
    pub length: u32,
}

/// `struct drm_event_vblank` — 页翻转完成/vblank 事件.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DrmEventVblank {
    /// 事件类型（`DRM_EVENT_*`）.
    pub type_: u32,
    /// 事件总字节数（固定 32）.
    pub length: u32,
    /// 页翻转请求携带的 `user_data`.
    pub user_data: u64,
    /// 事件时间戳秒.
    pub tv_sec: u32,
    /// 事件时间戳微秒.
    pub tv_usec: u32,
    /// 递增的呈现序号.
    pub sequence: u32,
    /// 对应 CRTC ID.
    pub crtc_id: u32,
}

const _: () = assert!(core::mem::size_of::<DrmVersion>() == 64);
const _: () = assert!(core::mem::size_of::<DrmGetCap>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeCardRes>() == 64);
const _: () = assert!(core::mem::size_of::<DrmModeModeinfo>() == 68);
const _: () = assert!(core::mem::size_of::<DrmModeCrtc>() == 104);
const _: () = assert!(core::mem::size_of::<DrmModeGetEncoder>() == 20);
const _: () = assert!(core::mem::size_of::<DrmModeGetConnector>() == 80);
const _: () = assert!(core::mem::size_of::<DrmModeFbCmd>() == 28);
const _: () = assert!(core::mem::size_of::<DrmModeFbCmd2>() == 104);
const _: () = assert!(core::mem::size_of::<DrmModeCreateDumb>() == 32);
const _: () = assert!(core::mem::size_of::<DrmModeMapDumb>() == 16);
const _: () = assert!(core::mem::size_of::<DrmModeDestroyDumb>() == 4);
const _: () = assert!(core::mem::size_of::<DrmModeCrtcPageFlip>() == 24);
const _: () = assert!(core::mem::size_of::<DrmWaitVblank>() == 24);
const _: () = assert!(core::mem::size_of::<DrmEvent>() == 8);
const _: () = assert!(core::mem::size_of::<DrmEventVblank>() == 32);

const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, crtc_id) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, fb_id) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, mode_valid) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeCrtc, mode) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_modes) == 32);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_props) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, count_encoders) == 40);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connector_id) == 48);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connector_type) == 52);
const _: () = assert!(core::mem::offset_of!(DrmModeGetConnector, connection) == 60);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, pixel_format) == 12);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, flags) == 16);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, handles) == 20);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, pitches) == 36);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, offsets) == 52);
const _: () = assert!(core::mem::offset_of!(DrmModeFbCmd2, modifier) == 72);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, user_data) == 8);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, tv_sec) == 16);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, tv_usec) == 20);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, sequence) == 24);
const _: () = assert!(core::mem::offset_of!(DrmEventVblank, crtc_id) == 28);
