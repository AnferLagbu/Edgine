#![deny(unsafe_code)]
//! 网卡报文过滤回调槽 — privileged 机制层
//!
//! ## 归属
//!
//! `EGDFNetDevice` 的收/发帧路径属于 privileged 机制面（裸驱动指针、smoltcp
//! `Device` trait），不能直接调用 functions 策略。本模块只持有一个无捕获函数
//! 指针槽：functions netfilter 在 `net::init()` 注册判决回调，设备路径在
//! 每帧进出时调用。策略（规则、CIDR、端口、IPv6）全部留在 functions。
//!
//! ## 契约
//!
//! - 回调必须无捕获、`Send + Sync` 隐含（`fn` 指针），不得阻塞、不得取
//!   `NET_STATE`（设备路径在 `NET_STATE` 内运行），不得 panic。
//! - 返回 [`PacketVerdict::Drop`] 表示该帧在设备层被丢弃；`Stolen`/`Queue`
//!   在 0.1 无对应数据面，统一按丢弃处理，由 functions 侧显式折算。
//! - 未注册时所有帧放行（fail-open），保持无 netfilter 时的原行为。

#[cfg(not(feature = "kernel_test"))]
use core::sync::atomic::{AtomicU64, Ordering};

use crate::privileged::sync::OnceLock;

/// 报文方向（相对本机）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketDirection {
    /// 从网卡进入内核。
    Inbound,
    /// 从内核发往网卡。
    Outbound,
}

/// 设备层判决。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketVerdict {
    /// 放行。
    Accept,
    /// 丢弃。
    Drop,
}

/// 过滤回调类型：方向 + 完整以太网帧（含 L2 头）。
pub type PacketFilterFn = fn(PacketDirection, &[u8]) -> PacketVerdict;

static PACKET_FILTER: OnceLock<PacketFilterFn> = OnceLock::new();

/// 设备层丢弃计数（入向/出向分开，供诊断与测试取证）。
#[cfg(not(feature = "kernel_test"))]
static RX_DROPPED: AtomicU64 = AtomicU64::new(0);
#[cfg(not(feature = "kernel_test"))]
static TX_DROPPED: AtomicU64 = AtomicU64::new(0);

/// 注册报文过滤回调（启动期单次；重复注册返回 `Err`）。
///
/// # Errors
///
/// 槽位已被占用时返回传入的回调指针，调用方据此判断重复注册。
pub fn register_packet_filter(filter: PacketFilterFn) -> Result<(), PacketFilterFn> {
    PACKET_FILTER.set(filter)
}

/// 执行设备层判决；未注册时放行。
#[cfg(not(feature = "kernel_test"))]
#[inline]
pub(crate) fn run(direction: PacketDirection, frame: &[u8]) -> PacketVerdict {
    let Some(filter) = PACKET_FILTER.get() else {
        return PacketVerdict::Accept;
    };
    let verdict = filter(direction, frame);
    if verdict == PacketVerdict::Drop {
        match direction {
            PacketDirection::Inbound => {
                RX_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
            PacketDirection::Outbound => {
                TX_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    verdict
}
