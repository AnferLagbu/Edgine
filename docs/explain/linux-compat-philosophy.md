# Edgine Linux 兼容设计理念

> 定义 Edgine 内核在 Linux 兼容性上的分层策略：对外 ABI 兼容，内部实现自主，借鉴但不盲从。

## 一、三层策略

### 1. 对外接口层 — 保持 Linux 兼容（目标口径）

对外暴露给用户态的接口以 Linux/POSIX 标准为目标；**0.1 只宣称证据链覆盖的子集**，完整语义与覆盖边界见 `docs/plan/v0.1-claim-ledger.md`：

- **syscall 编号**：Linux 标准调用直接使用 Linux x86_64 原始编号（0-299 起，实测延伸至该区间之外的真实 Linux 号，如 `name_to_handle_at=303`、`setns=308`）；**≥400 全为 Edgine 私有**，并按功能分区预留扩展空间。分区表的**唯一事实源**是 `src/kernel/privileged/syscall/types.rs` 的段注释，本文**不复抄**段表（复抄即制造第二个会漂移的事实源）
- **文件系统接口**：procfs/devfs 已有实现；`free/top/ps` 等用户态工具的直接运行未在 0.1 证据链中验证
- **ELF 格式**：支持 Linux ELF 二进制，PT_INTERP 检测并加载动态链接器；已验证 glibc/musl hello、pthread、dlopen 定向探针
- **信号语义**：核心路径已实现（kill/sigaction/sigaltstack）；完整 POSIX 语义矩阵未验证
- **socket 接口**：AF_INET 基本路径已通；AF_UNIX/AF_INET6 与边界语义未完整验证
- **文件锁**：flock/POSIX record locks 部分实现；完整锁语义未在 0.1 证据链中验收，0.1 不宣称完整一致

**理由**：ABI 兼容是获得生态的最低成本路径。syscall 编号是 ABI 约定，不是内核实现细节。

### 2. 内核内部层 — 使用 EG 自己的方式

内核内部实现保持 Rust 纯净，借鉴 Linux 但融入 EG 自己风格：

- **进程状态**：使用 7 状态模型（Created/Ready/Running/Blocked/Zombie/Terminated/Frozen），比 Linux 的 TASK_RUNNING/TASK_INTERRUPTIBLE/TASK_UNINTERRUPTIBLE 更简洁
- **COW 实现**：引用计数收敛到 PMM 的帧持有计数面（按 pfn 索引，块内逐页计数），不再有独立的 COW 计数表，也不引入 Linux 的 per-VMA anon_vma + rmap 反向映射
- **Page Cache**：固定大小哈希表（64 桶 x 16 条目），不引入 Linux 的 xarray/radix tree
- **Swap**：固定数组 LRU，不引入 Linux 的 zone-based multi-LRU
- **EEVDF 调度器**：保留 vruntime + BTreeSet/BTreeMap + 权重表核心机制，在 CFS 之上加合格前缀与虚拟截止期（`vd = vr + slice`），不引入 load_weight/load_avg 等复杂度
- **同步原语**：自研 SpinLock/Mutex/RwLock/RCU，不直接复制 Linux 的 locking 原语

**理由**：Linux 内部实现为大规模生产环境优化，复杂度极高。Edgine 作为学习/验证项目，应选择更简洁的实现，在保证功能正确的前提下降低维护成本。

### 3. 借鉴层 — Linux 验证过的最佳方式允许使用

Linux 验证过的成熟算法和设计模式可以在 Edgine 中使用：

- **EEVDF 调度算法**：在 CFS vruntime 公平调度之上增加合格前缀筛选与虚拟截止期（Linux 6.6 起用于替换 CFS），是经过验证的成熟方案
- **Tickless NO_HZ_IDLE**：空闲时停止 tick 是经过验证的省电技术
- **伙伴分配器**：经典的物理内存管理算法
- **Slab 分配器**：经典的内核对象缓存算法
- **ELF core dump 格式**：NT_PRSTATUS/NT_SIGINFO 是 ELF 标准，gdb/lldb 兼容

**理由**：不重复造轮子。Linux 社区投入了大量工程精力验证的算法，直接借鉴比从零实现更可靠。

## 二、具体判断规则

### 数据结构 — 允许简化借鉴，融入 EG 风格

| 类型 | 决策 | 示例 |
|------|------|------|
| 对外 ABI 兼容的数据结构 | ✅ 保持 Linux 布局 | PrStatus（core dump）、sigaction、sockaddr |
| 内核内部数据结构 | ⚠️ 借鉴核心思想，简化实现 | VMA（保留标志位但简化字段）、页表（保留四级结构但简化遍历） |
| Linux 高级数据结构 | ❌ 不引入 | xarray、radix tree、per-VMA anon_vma |

### 算法 — 允许简化借鉴，融入 EG 风格

| 类型 | 决策 | 示例 |
|------|------|------|
| 经典算法 | ✅ 直接借鉴核心思想 | EEVDF（继承 CFS vruntime + 权重表）、伙伴分配、Slab、COW |
| Linux 高级优化 | ❌ 不引入 | load_weight、rmap 反向映射、zone-based LRU |
| 硬件相关算法 | ⚠️ 借鉴但简化 | IOMMU 映射（保留核心，简化 cache flush） |

### Linux 特有功能 — 移除未实现项

| 类型 | 决策 | 示例 |
|------|------|------|
| 已实现的 Linux 功能 | ✅ 保留 | EEVDF、futex；epoll 基本路径与超时（R1-2）；namespace 未验证 |
| 定义但未实现的标志位 | ❌ 移除 | MADV_COLD、MADV_SOFT_OFFLINE、MADV_MERGEABLE |
| 定义但未实现的接口 | ❌ 移除或返回 EINVAL | MADV_DONTFORK、MADV_POPULATE_READ/WRITE |

### Debug 标记 — 保留经典标记

| 类型 | 决策 | 示例 |
|------|------|------|
| 堆 magic | ✅ 保留 0xDEADBEEF | kmalloc 检测 |
| 栈 canary | ✅ 保留经典值 | 进程栈保护 |
| 哈希常量 | ✅ 保留通用值 | 黄金比例、Murmur3 常量 |

### 代码风格 — 避免 Linux 命名

| 类型 | 决策 | 示例 |
|------|------|------|
| 对外接口命名 | ✅ 使用 Linux 命名 | SYS_open、EPOLLIN、AF_UNIX |
| 内核内部命名 | ❌ 避免 Linux 命名 | 用 Blocked 而非 TASK_INTERRUPTIBLE，用 EG 前缀常量 |
| 魔数 | ⚠️ 具名常量优先 | PR_SET_SECCOMP = 22 而非直接写 22 |

## 三、新功能决策流程

遇到新功能实现时，按以下步骤决策：

```
1. 先按 EG 需求设计 → 明确功能目标和接口
2. 检查是否涉及对外 ABI → 如果是，保持 Linux 兼容
3. 检查是否涉及内核内部 → 如果是，优先用 EG 自己的方式
4. 如果 EG 方案不确定 → 再参考 Linux 实现，简化后融入
5. 检查是否引入 Linux 特有复杂度 → 如果是，评估是否真正需要
```

**原则**：先设计再参考，而非先查 Linux 再简化。

## 四、与 ref-naming.md 的关系

- `ref-naming.md`：定义 ABI 层面的兼容策略（syscall 编号/路径/libc/工具链）
- 本文档：定义内核实现层面的兼容策略（内部实现/算法借鉴/复杂度控制）

两者共同构成 Edgine 的 Linux 兼容性完整立场。

## 五、交叉引用

- [ref-naming.md](./ref-naming.md) — 命名与 ABI 兼容立场
- [explain-framekernel.md](./explain-framekernel.md) — 框内核架构（privileged/functions 分层）
- [linux-compat-maintenance.md](../plan/linux-compat-maintenance.md) — Linux 兼容性维护工程
