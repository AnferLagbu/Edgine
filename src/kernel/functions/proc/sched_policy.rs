#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。纯 re-export。
//! EEVDF 调度兼容壳 — functions 侧过渡 re-export（非策略实现）
//!
//! ## 归属登记
//!
//! 权威实现与运行队列状态在 `privileged/proc/eevdf.rs`。EEVDF/DL 运行队列与
//! 进程表/调度器共享锁，按 `AGENTS.md` §4 与 `docs/explain/explain-framekernel.md`
//! 的本地化判据登记为“债务同址”；本文件只是保持 `functions::proc::sched_policy`
//! 旧路径可用的过渡兼容壳，不代表 functions 已持有调度策略。
//!
//! 所有者：functions/proc 子系统；移除条件：调用方迁至 privileged 公开 API
//! （或调度器重构后新契约落地）且兼容路径无消费者时删除。

pub use crate::privileged::proc::eevdf::*;
