#![deny(unsafe_code)]
//! EGFS 存储池与资源管理: ARC、块指针、校验压缩、分配器与事务组.

/// 自适应替换缓存 (ARC): 缓冲区、键值与缓存状态管理.
pub mod arc;
/// ARC 的缓存接口抽象, 统一替换策略的调用面.
pub mod arc_trait;
/// 多级块指针树: 文件数据与元数据流的 COW 间接块索引.
pub mod block_tree;
/// 块指针: DVA、校验/压缩类型与出生事务组.
pub mod bp;
/// 资源预算配置与运行时统计.
pub mod budget;
/// 校验和算法与统一的 `Checksum` 接口.
pub mod checksum;
/// 块压缩与解压的编解码实现.
pub mod compress;
/// 内容寻址 (CAS) 块去重.
pub mod dedup;
/// 数据虚拟地址 (vdev + 偏移 + 长度的表示与编解码.
pub mod dva;
/// 分配空间单元 (metaslab): 空闲管理与统计.
pub mod metaslab;
/// RAID-Z 级别的数据/校验分条布局与重建.
pub mod raidz;
/// 存储池抽象 (SPA): 配置、vdev 与事务组的聚合.
pub mod spa;
/// 持久化 spacemap: metaslab 空闲位图的双槽校验快照.
pub mod spacemap;
/// 事务组 (TXG): 写事务聚合与同步状态机.
pub mod txg;
/// 虚拟设备 (vdev): 底层设备状态与扇区读写.
pub mod vdev;
