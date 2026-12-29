//! PWM v5 能力定义 — privileged 层权威定义
//!
//! ## 归属记录
//!
//! 纯常量定义 (16 域能力位 + viable floor), 0 unsafe, 0 外部依赖.
//! T6-8 曾于 2026-06-16 提取到 functions; 第二十五批 (DECISION-K 项 5 sgeg
//! 判据: 持有类型/安全原语归 privileged) 反转归位本文件.
//! functions/sgeg/capability.rs 为 re-export 壳保持路径兼容.

#![deny(missing_docs)]

/// 全能力掩码 (全部 64 位有效), 仅用于 bootstrap 身份初始化
pub const SYS_CAP_ALL: u64 = 0xFFFF_FFFF_FFFF_FFFF;

/// 能力域 0: 系统管理 (挂载 / 命名空间 / 身份设置等)
pub const CAP_DOMAIN_SYSTEM: u16 = 0;
/// 能力域 1: 文件系统
pub const CAP_DOMAIN_FS: u16 = 1;
/// 能力域 2: 网络
pub const CAP_DOMAIN_NET: u16 = 2;
/// 能力域 3: 进程管理
pub const CAP_DOMAIN_PROC: u16 = 3;
/// 能力域 4: 设备访问 (MMIO / IRQ / DMA)
pub const CAP_DOMAIN_DEVICE: u16 = 4;
/// 能力域 5: 用户管理
pub const CAP_DOMAIN_USER_MGMT: u16 = 5;
/// 能力域 6: 进程间通信
pub const CAP_DOMAIN_IPC: u16 = 6;
/// 能力域 7: 内存管理
pub const CAP_DOMAIN_MEM: u16 = 7;
/// 能力域 8: 时间与定时器
pub const CAP_DOMAIN_TIME: u16 = 8;
/// 能力域 9: FREG 故障恢复
pub const CAP_DOMAIN_FREG: u16 = 9;
/// 能力域 10: 信号
pub const CAP_DOMAIN_SIGNAL: u16 = 10;
/// 能力域 11: 共享内存
pub const CAP_DOMAIN_SHM: u16 = 11;
/// 能力域 12: 信号量
pub const CAP_DOMAIN_SEM: u16 = 12;
/// 能力域 13: 消息队列
pub const CAP_DOMAIN_MSGQ: u16 = 13;
/// 能力域 14: DMA 传输
pub const CAP_DOMAIN_DMA: u16 = 14;
/// 能力域 15: 保留 (未分配语义)
pub const CAP_DOMAIN_RESERVED: u16 = 15;

/// SYSTEM 域 bit1 — 设置进程 PWM 身份 (B07-05, DECISION-078 新增专用位)
///
/// `pwm_set` 会改变进程身份, 无既有能力位可精确表达, 故新增专用位而非复用
/// SYSTEM 域 bit0 (mount/setns 等复用的 `CAP_SYS_ADMIN` 语义). 任意进程不可
/// 自行设置自身 PWM (防任意提权).
pub const SYSTEM_CAP_SET_PWM: u64 = 1 << 1;

/// SYSTEM 域 bit2 — 设置本进程域级行为门控标志 (`domain_flags_set`)
///
/// 分册 9 批次 4: 域标志可放宽既有 `SANDBOX`/`READONLY` 约束 (清位即解除限制),
/// 属身份安全关键操作, 仿 `SYSTEM_CAP_SET_PWM` (B07-05) 新增专用位。
/// 无此位 (且非 bootstrap PWM 0) 的身份不可修改自身标志, 防止被监管进程自行
/// 解除域限制。
pub const SYSTEM_CAP_SET_DOMAIN_FLAGS: u64 = 1 << 2;

/// SYSTEM 域 bit9 — 设置 UTS 主机名/域名 (`sethostname` / `setdomainname`)
///
/// T1 G7: 补命名常量以消除 `sethostname_syscall` 中的字面量 `9`, 并供同级
/// 的 `setdomainname_syscall` 复用 (语义与既有 sethostname 判定完全一致).
pub const SYSTEM_CAP_UTS_SETNAME: u64 = 1 << 9;

/// SYSTEM 域 bit10 — 设置任意进程的资源限制 (`setrlimit` / `prlimit64`)
///
/// 与 `SYSTEM_CAP_SET_PWM` 分离: 修改 rlimit 是可影响他进程资源占用的
/// 进程管理操作, 不复用身份设置能力位. 无此位仍可降低自身 soft/hard limit,
/// 但提高 hard limit 或修改其他 pid 的 rlimit 返回 `EPERM`; bootstrap
/// PWM 0 经 `engine::check` 恒全权.
pub const SYSTEM_CAP_SET_RLIMIT: u64 = 1 << 10;

/// SYSTEM 域 bit11 — 使用 `bpf(2)` 与 BPF 对象 (`BPF_MAP_CREATE` / `BPF_PROG_LOAD` 等).
///
/// 与 `CAP_SYS_ADMIN` (bit0) 分离: BPF 程序可访问内核探针与网络路径, 需要
/// 独立授权; 无此位时 `bpf_syscall` 统一返回 `EPERM`. bootstrap PWM 0 经
/// `engine::check` 恒有全部能力.
pub const SYSTEM_CAP_BPF: u64 = 1 << 11;

/// FS 域: 读取文件内容与元数据
pub const FS_CAP_READ: u64 = 1 << 0;
/// FS 域: 写入文件内容
pub const FS_CAP_WRITE: u64 = 1 << 1;
/// FS 域: 执行文件
pub const FS_CAP_EXECUTE: u64 = 1 << 2;
/// FS 域: 创建文件或目录
pub const FS_CAP_CREATE: u64 = 1 << 3;
/// FS 域: 删除文件或目录
pub const FS_CAP_DELETE: u64 = 1 << 4;
/// FS 域: 修改文件属主
pub const FS_CAP_CHOWN: u64 = 1 << 5;
/// FS 域: 修改文件权限位
pub const FS_CAP_CHMOD: u64 = 1 << 6;

/// NET 域: 发送数据
pub const NET_CAP_SEND: u64 = 1 << 0;
/// NET 域: 接收数据
pub const NET_CAP_RECV: u64 = 1 << 1;
/// NET 域: 发起连接
pub const NET_CAP_CONNECT: u64 = 1 << 2;
/// NET 域: 监听端口
pub const NET_CAP_LISTEN: u64 = 1 << 3;
/// NET 域: 绑定本地地址
pub const NET_CAP_BIND: u64 = 1 << 4;

/// PROC 域: 创建子进程
pub const PROC_CAP_FORK: u64 = 1 << 0;
/// PROC 域: 加载并执行新映像
pub const PROC_CAP_EXEC: u64 = 1 << 1;
/// PROC 域: 向其它进程发信号
pub const PROC_CAP_KILL: u64 = 1 << 2;
/// PROC 域: 等待子进程结束
pub const PROC_CAP_WAIT: u64 = 1 << 3;
/// PROC 域: 创建独立进程
pub const PROC_CAP_CREATE: u64 = 1 << 4;

/// `USER_MGMT` 域: 枚举用户
pub const USER_MGMT_CAP_LIST: u64 = 1 << 0;
/// `USER_MGMT` 域: 创建用户
pub const USER_MGMT_CAP_CREATE: u64 = 1 << 1;
/// `USER_MGMT` 域: 删除用户
pub const USER_MGMT_CAP_DELETE: u64 = 1 << 2;
/// `USER_MGMT` 域: 修改用户属性
pub const USER_MGMT_CAP_MODIFY: u64 = 1 << 3;

/// DEVICE 域: 访问设备 MMIO 区域
pub const DEVICE_CAP_MMIO: u64 = 1 << 0;
/// DEVICE 域: 注册设备中断
pub const DEVICE_CAP_IRQ: u64 = 1 << 1;
/// DEVICE 域: 发起 DMA 传输
pub const DEVICE_CAP_DMA: u64 = 1 << 2;
/// DEVICE 域: 绑定设备驱动
pub const DEVICE_CAP_BIND: u64 = 1 << 3;

/// 各能力域的最小可用能力下限 (revoke / capset 不得跌破)
pub const VIABLE_FLOOR: [u64; 16] = {
    let mut f = [0u64; 16];
    f[CAP_DOMAIN_FS as usize] = FS_CAP_READ | FS_CAP_EXECUTE;
    f[CAP_DOMAIN_PROC as usize] = PROC_CAP_FORK | PROC_CAP_EXEC;
    f[CAP_DOMAIN_DEVICE as usize] = 0;
    f
};
