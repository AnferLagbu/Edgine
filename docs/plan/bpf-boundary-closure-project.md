# BPF 边界收口工程（批次 1–3：bpffs 隔离/文件视图与 socket 接收过滤完整化）

> 本文册承接 [bpf-completion-project.md](./bpf-completion-project.md) 收口后的残留边界，按「先处理本子系统可根治的正确性/结构债，再按外部依赖挂账」推进。批次 1 收口 **B-25a：bpffs 每挂载 superblock 状态与挂载命名空间隔离**（编号 **BPF-9**）；批次 2 收口 **B-25 剩余普通文件视图、pin 元数据操作与 `BPF_F_RDONLY`/`BPF_F_WRONLY` 访问模式**（编号 **BPF-10**），B-25 随之关闭。`BPF_F_PATH_FD` 等未实现的 Linux bpffs 扩展与完整可写/链接语义不伪装成功，登记为 **B-26** 继续挂账；批次 3 收口 **B-18（inet `recvmsg`/`recvmmsg` 分散 iov 过滤）** 与 **B-19（UDS `SO_ATTACH_BPF` 与 `SCM_RIGHTS` 过滤先后语义）**，编号 **BPF-11**。

## 立项原因

BPF-8 的 bpffs 最小实现使用全局静态 `BPFFS_STATE` 目录/pin 表：

- 同一挂载命名空间内对同一路径多次 `mount("bpffs")` 会共享同一目录/pin 命名空间；
- 不同挂载命名空间即使重新挂载 bpffs，也会看到并改写彼此的 pin；
- 只有「当前挂载表无任何 bpffs 挂载」时再次挂载才清空全局状态，无法对应 Linux bpffs「每挂载独立 superblock、命名空间克隆共享同一挂载 superblock、全部挂载卸载后回收」的生命周期语义。

这属于 BPF-8 刚引入的结构性语义债，不是简单错误码缺口；按用户裁定作为独立工程批次做根治修复，不用「再挂一次清残留」之类的补丁掩盖。

## 目标与范围

- **BPF-9：bpffs 每挂载实例状态与挂载命名空间隔离（B-25a）**
  - 描述：把 bpffs 目录表与 pin 表从全局静态锁迁到 `BpfFs` 实例字段；VFS 挂载表支持静态注册后端与每挂载 `Arc<dyn FileSystem>` 实例两种绑定；`mount("bpffs")` 每次创建新 `BpfFs` 实例；挂载命名空间克隆复制 `Arc`（共享同一 superblock/状态），独立挂载互不共享；卸载释放本挂载表持有的 `Arc`，最后一个引用释放后 pin 表及其对象强引用随实例析构回收。
  - 范围：
    1. `functions/fs/vfs_types.rs` 新增 `MountFsRef::{Static, Owned}`、`BpfPinObject` 与 `FileSystem::{fs_bpf_pin, fs_bpf_get}` 扩展钩子；
    2. `functions/fs/vfs_manager.rs` 让 `VfsMount` 持有 `Option<MountFsRef>`（由 `Copy` 改为 `Clone`），新增 `mount_with_fs_instance_idx`，卸载清空绑定释放 `Arc`，挂载表快照/克隆命名空间复制绑定；
    3. `functions/fs/vfs_mount.rs` 的 `FsType::BpfFs` 分支创建独立 `Arc<BpfFs>` 并注册到挂载表，不再走静态注册模板；
    4. `functions/fs/bpffs.rs` 的目录/pin 表与锁改为 `BpfFs` 实例字段（`BPFFS_STATE.bpffs_state` 具名叶锁），删除全局静态状态与 `fs_init` 清残留逻辑；`BPF_OBJ_PIN`/`BPF_OBJ_GET` 经路径解析得到的挂载实例分派 `fs_bpf_pin`/`fs_bpf_get`；
    5. `functions/debug/ebpf.rs`、`functions/fs/{xattr,overlayfs,handle}.rs` 等调用点适配 `MountFsRef` 所有权绑定。
  - 状态：[X]
  - 非目标：
    - 不实现 `BPF_F_RDONLY`/`BPF_F_WRONLY` 对象文件 flags、普通文件 `open/read/write/readdir/rename` 视图或 chmod/chown 可写语义（BPF-9 当时继续登记 B-25，已由 BPF-10 收口）；
    - 不改变 bpffs 目录/pin 各 256 项配额、根不可操作、非目录父/冲突/缺失错误码等 BPF-8 语义；
    - 不引入 bind mount/挂载传播（shared/private/slave）或 user namespace 语义；
    - 不在本批实现 B-18/B-19/B-23 等其它边界。

- **BPF-10：bpffs 普通文件视图、pin 元数据操作与对象文件访问模式（B-25 剩余）**
  - 描述：在 BPF-9 每挂载实例基础上补齐 bpffs 普通文件视图（目录 `open`/`readdir`、pinned map 文件只读调试 `read`、pinned prog 普通 `open` 返回 `EIO`、写入/截断 fail-closed）、pin 文件元数据操作（`rename`/`chmod`/`chown`/`seek` 与属性属主记录），以及 `BPF_OBJ_GET` 的 `BPF_F_RDONLY`/`BPF_F_WRONLY` 访问模式对 map 元素操作（lookup/update/delete）的强制语义。
  - 范围：
    1. `functions/fs/vfs_types.rs` 新增 `BpfAccessMode::{ReadOnly, WriteOnly, ReadWrite}`（`can_read`/`can_write`）；`FileSystem::fs_bpf_pin` 增加 `SubjectId` 记录 pin 属主；新增默认放行钩子 `fs_bpf_authorize` 供 `BPF_OBJ_GET` 在取回对象前做访问判定；
    2. `functions/debug/ebpf.rs` 的 `BpfMapFile` 持有访问模式，`BPF_MAP_LOOKUP_ELEM` 对无读权限 fd 返回 `EPERM`，`BPF_MAP_UPDATE_ELEM`/`BPF_MAP_DELETE_ELEM` 对无写权限 fd 返回 `EPERM`；`BPF_OBJ_GET` 解析 `BPF_F_RDONLY`/`BPF_F_WRONLY`（同时置位或未知位 `EINVAL`）并先经 `fs_bpf_authorize` 再取对象；`BPF_OBJ_PIN` 只接受 `file_flags=0`（非零 `EINVAL`，`BPF_F_PATH_FD` 未实现）；
    3. `privileged/debug/ebpf.rs` 新增 `BpfMap::debug_dump()`：输出固定 debug 警告头、map 定义与 Hash/Array/PerCpuHash/PerCpuArray 条目，总长度上限 `BPF_MAP_DUMP_MAX_BYTES = 64 KiB`（含 `# truncated\n` 预留，超限截断），格式非稳定 ABI；
    4. `functions/fs/bpffs.rs` 重写为带共享 `Arc` 状态的实例 inode 视图：目录 `open(RDONLY)` + `readdir`、map pin 文件只读 `read`（`debug_dump` 偏移切片）/`seek(Set|Cur)`、`open(TRUNC|APPEND)` 显式 `NotSupported`、目录 `read`/`write`/`truncate`/`seek` 返回 `IsDirectory`、pinned prog 普通 `open` 返回 `EIO`、写/截断无权限 `BadFd`/有权限 `NotSupported`；新增每节点元数据（默认目录 `0755`、pin 文件 `0600`、属主记录）与 `rename`/`chmod`/`chown`；普通文件打开/读取按 SGEG `FS_CAP_READ`/`FS_CAP_WRITE` 判定，目录/pin 元数据变更仍要求 `SYSTEM_CAP_BPF`；
    5. `host-tests/tests/bpf_obj_pin_get_test.rs` 更新 BPF-8 边界期望并新增文件视图/访问模式回归；`src/user/init-test/src/bpf_probe.rs` 追加 QEMU 双架构普通文件视图与 GET 访问模式断言（仍输出既有 PASS 标记）。
  - 状态：[X]
  - 非目标：
    - 不实现 `BPF_F_PATH_FD` dirfd 形式的 pin 路径解析，也不把 bpffs 扩成通用可写文件系统；`BPF_OBJ_PIN` 任何非零 `file_flags` 保持 `EINVAL`，`BPF_F_PATH_FD` 与可写/链接等完整 Linux bpffs 语义登记 B-26；
    - 不支持硬链接、符号链接、设备节点与 xattr；旧句柄入口 `fs_close`/`fs_read`/`fs_write`/`fs_readdir`/`fs_seek` 保持 `NotSupported`（VFS 正常路径走 inode 句柄）；
    - 不改变 BPF-9 每挂载实例隔离、目录/pin 256 配额、根路径拒绝与 BPF-8 权限/错误码语义；不引入 bind mount/挂载传播/user namespace。

- **BPF-11：socket 接收路径过滤完整化（B-18 + B-19）**
  - 描述：在 BPF-6 socket filter 基础上补齐两条接收路径缺口：inet `recvmsg`/`recvmmsg` 的分散 iov 接收接入 socket filter（B-18）；UDS 支持 `SO_ATTACH_BPF`/`SO_DETACH_BPF`，并把过滤器接入 UDS 全部接收入口，明确与 `SCM_RIGHTS` 控制消息的过滤先后及丢弃释放语义（B-19）。
  - 范围：
    1. `functions/net/syscall.rs` 新增 `recvmsg_filtered`：把多段 iov 视为逻辑连续接收缓冲，容量上限 `min(iov 总容量, 4096)`；零长度 iov 跳过；过滤器输入为本次协议栈读出的连续报文前缀，verdict 0 丢弃并继续接收下一报文，正数按 `min(verdict, n)` 截断后按 iov 顺序 copy-out；`recvmmsg` 逐 entry 复用 `recvmsg_syscall` 过滤路径；
    2. `functions/net/unix.rs` 的 UDS 槽位增加过滤器槽（`UnixSocket.filter: Option<Arc<BpfProg>>`），新增 `uds_attach_bpf`/`uds_detach_bpf`；过滤器在 `UDS_STATE` 锁外执行，接收调用开始时快照一次；`SO_ATTACH_BPF`/`SO_DETACH_BPF` 在 `setsockopt_bpf_filter` 中同时支持 inet 与 UDS；
    3. UDS 所有接收路径（`read_at`/`recv`/`recvfrom`/`recvmsg`/`recvmmsg`）经统一策略函数 `uds_recv`/`uds_recvfrom`/`uds_recv_stream_with_fds`/`uds_recvfrom_with_fds` 自动过滤：dgram 每报一次过滤，verdict 0 丢弃并释放随报 `SCM_RIGHTS`、正数截断数据但随报凭据与 `SCM_RIGHTS` 随接受结果交付；stream 每次出队一段过滤，verdict 0 丢弃整段并释放其 `SCM_RIGHTS`、正数截断交付但整段已消费（过滤掉的尾部不重投），随段 `SCM_RIGHTS` 随接受结果交付；
    4. 过滤器先于控制消息安装：被丢弃的消息/流段不安装 fd 且释放句柄；过滤器运行失败 fail-closed 返回 `EINVAL` 并释放句柄；过滤器按槽位持有，`dup` 共享、`accept` 新槽位不继承、重复 attach 替换、detach 幂等；
    5. 更新 `host-tests/tests/bpf_uapi_abi_test.rs`（新增 UDS dgram/stream/detach 回归）、`host-tests/tests/bpf_verifier_types_shape_test.rs`（recvmsg 过滤与 UDS attach 源码契约）、`src/user/init-test/src/bpf_probe.rs`（QEMU 双架构 UDS dgram/stream/分散 iov/SCM_RIGHTS 过滤先后断言）与 `scripts/qemu_bpf_probe_test.sh` 三个 PASS 标记等待。
  - 状态：[X]
  - 非目标：
    - 不改变未挂过滤器时的 inet recvmsg/recvmmsg 与 UDS 接收既有行为；不改写 `msg_name`/`msg_flags`，不为过滤截断伪报 `MSG_TRUNC`（与既有 `sm_recvmsg` 现状一致，契约见 `DECISION-BPF-11`）；
    - 不实现 UDS `SO_ATTACH_REUSEPORT`/`SO_LOCK_FILTER`、非 `SocketFilter` 程序挂载、BPF_PROG_ATTACH/cgroup/LSM 挂载或 `PROG_ARRAY`/tail_call（B-23 及后续条目）；
    - 不改变 UDS `SCM_RIGHTS` 字节偏移归集、`MSG_CTRUNC` 截断、`SO_PASSCRED` 末尾 12 字节凭据格式与 `SYSTEM_CAP_BPF` 权限门。

## 语义契约（DECISION-BPF-09）

1. **挂载实例化**：每次 `mount("bpffs", target)` 创建全新 `BpfFs` 实例（空目录表 + 空 pin 表）；注册表里的 `BPFFS_FS` 只是注册模板，不承载挂载状态。
2. **独立挂载隔离**：同命名空间内在不同路径挂载两次 bpffs，目录表、pin 表、配额计数完全独立；同一对象可分别 pin 到两个实例，互不可见，单边 unpin 不影响另一边。
3. **命名空间克隆共享**：`clone_mount_namespace`/`unshare(CLONE_NEWNS)` 复制挂载表条目中的 `Arc<dyn FileSystem>`，克隆出的挂载共享同一 superblock 状态（与 Linux 挂载命名空间克隆共享挂载语义一致）。
4. **子命名空间卸载/重挂隔离**：子命名空间卸载 bpffs 只移除该命名空间的挂载引用，父命名空间仍持有的 pin 与目录状态保持有效；子命名空间在同一路径重新挂载 bpffs 创建新实例，不继承父实例同路径 pin。
5. **引用回收**：卸载时挂载槽位清空 `MountFsRef` 并释放 `Arc`；最后一个挂载引用（含克隆命名空间/挂载快照）释放后 `BpfFs` 析构，其 pin 表中 `Arc<BpfMap>`/`Arc<BpfProg>` 强引用随之释放，无需全局清理。
6. **权限与失败语义**：保持 BPF-8 的 `SYSTEM_CAP_BPF` 权限门、路径解析必须落在 `FsType::BpfFs` 挂载、错误码与 fail-closed 行为；卸载后原路径不再属于 bpffs，`BPF_OBJ_PIN/GET` 返回 `EINVAL`；新实例缺失路径返回 `ENOENT`。
7. **锁序**：每挂载实例的目录/pin 表锁为 `IrqSpinLock::named_lazy("BPFFS_STATE.bpffs_state", ...)`，登记为层级 11 具名叶锁；持锁只访问实例内 `BTreeMap`/`BTreeSet` 与克隆 `Arc`，不取其它锁。

## 语义契约（DECISION-BPF-10）

1. **普通文件视图**：目录只能按只读模式 `open` 并逐项 `readdir`（按名称排序，offset 为条目序号，越界返回 next_offset=0）；目录 `read`/`write`/`truncate`/`seek` 返回 `IsDirectory`。pinned map 文件普通 `open`/`read` 返回只读调试文本（`debug_dump`，固定两行 `WARNING` 头、`id/type/key_size/value_size/max_entries` 头及条目，非稳定 ABI，总长上限 64 KiB 并以 `# truncated` 标记截断）；pinned prog 普通 `open` 返回 `EIO`。`open` 带 `TRUNC`/`APPEND` 返回 `NotSupported`；map 文件无写权限时 `write`/`truncate` 返回 `BadFd`，有写权限仍返回 `NotSupported`；`seek` 支持 `Set`/`Cur`，`End` 返回 `NotSupported`。
2. **元数据与路径操作**：每实例 `BpfFsState` 记录目录/根节点与 pin 文件元数据（默认目录 `0755`、pin 文件 `0600`，根属主 0，新目录属主为创建者，pin 属主为 `BPF_OBJ_PIN` 主体）；`chmod`/`chown`/`rename` 均要求 `SYSTEM_CAP_BPF`。`rename` 支持 pin 文件（替换已有 pin；目标为目录返回 `IsDirectory`）和目录（目标为已有空目录可替换，非空 `NotEmpty`，目标为 pin `NotADirectory`，移入自身子树 `InvalidArgument`，并迁移后代路径且保留元数据）；根路径操作拒绝 `Busy`。
3. **访问控制与属主**：`BpfFs::check_access` 经 SGEG `authorize::decide` 以 `ObjectLabel { owner: SubjectId(owner_pwm), sensitivity: 0, acl: None }` 与 `FS_CAP_READ`/`FS_CAP_WRITE` 判定；目录/文件 `open` 与 `BPF_OBJ_GET` 分别按读取/写入需求检查，拒绝返回 `AccessDenied`。`BPF_OBJ_GET` 先调用 `fs_bpf_authorize`（缺失路径放行，由 `fs_bpf_get` 返回 `FileNotFound`）再取对象。
4. **对象文件 flags 与 map fd 访问模式**：`BPF_OBJ_GET` 的 `file_flags` 仅接受 `0`（读写）、`BPF_F_RDONLY`（只读）、`BPF_F_WRONLY`（只写），同时置位或未知位返回 `EINVAL`。只读 fd 的 `BPF_MAP_LOOKUP_ELEM` 允许、`UPDATE/DELETE` 返回 `EPERM`；只写 fd 的 `LOOKUP` 返回 `EPERM`、`UPDATE/DELETE` 允许；默认 fd 读写均允许；`BPF_OBJ_GET_INFO_BY_FD` 仍可用。`BPF_OBJ_PIN` 仅接受 `file_flags=0`（Linux `BPF_F_PATH_FD` 未实现，任何非零值 `EINVAL`）。
5. **fail-closed 与隔离保持**：写/截断/未支持 inode 操作、未知 flags、缺失路径、目录代替文件、pinned prog 普通 open 等均显式错误，不伪装成功；BPF-9 的每挂载 `MountFsRef::Owned`/`Arc<BpfFs>` 状态、克隆命名空间共享、卸载回收、目录/pin 256 配额与 BPF-8 权限/错误码语义保持不变，锁类仍为 `BPFFS_STATE.bpffs_state` 层级 11。
6. **边界登记**：`BPF_F_PATH_FD`、bpffs 通用可写/链接/xattr 等未实现扩展登记 B-26，当前全部保持显式拒绝，不在 BPF-10 中伪装为支持。

## 语义契约（DECISION-BPF-11）

1. **inet recvmsg/recvmmsg 分散 iov 过滤**：挂载 `SocketFilter` 的 inet socket 在 `recvmsg`/`recvmmsg` 接收时，将 `msg_iov` 的多个非零长度段按顺序视为一个连续逻辑缓冲，总容量取 `min(iov 总容量, 4096)`；零长度 iov 不占容量并跳过；超过上限的剩余 iov 保留给后续调用。过滤器输入为本次接收到的连续报文前缀（长度 `n`）；verdict 0 丢弃该报文并继续接收下一报文（无数据时按原路径返回 EOF/EAGAIN），verdict > 0 按 `accepted = min(verdict, n)` 截断，并依 iov 顺序把 `accepted` 字节 copy-out；被截断丢弃的尾部不再投递。`recvmmsg` 的每个 entry 复用 `recvmsg_syscall` 同一过滤路径，并照常回写 `msg_len`。保持既有未过滤 `recvmsg` 不回写 `msg_name`/`msg_flags` 的行为，不产生 `MSG_TRUNC`；过滤截断视为过滤后报文长度，不视为调用方缓冲截断。过滤器运行错误 fail-closed 返回对应 `Errno`。
2. **UDS 过滤器挂载模型**：`setsockopt(SO_ATTACH_BPF)`/`setsockopt(SO_DETACH_BPF)` 同时支持 inet 与 UDS socket；`SO_ATTACH_BPF` 需要 `SYSTEM_CAP_BPF`，optval 为 4 字节 prog fd 且程序类型必须为 `SocketFilter`，否则返回既有 `EPERM`/`EBADF`/`EINVAL`；重复 attach 替换当前过滤器，`SO_DETACH_BPF` 幂等卸载。过滤器存放在 UDS 槽位（按 socket 槽位共享：`dup` 共享同一过滤器，`accept` 新槽位不继承监听端过滤器，槽位回收时随对象释放）；每次接收调用开始时快照过滤器并在 `UDS_STATE` 锁外执行，运行失败 fail-closed 返回 `EINVAL`。
3. **UDS DGRAM 过滤与 SCM_RIGHTS 顺序**：每个在途数据报作为一次过滤输入（载荷不含 `SO_PASSCRED` 尾部 12 字节凭据）；`n` 为本次用户容量截断后可读的载荷长度。verdict 0 丢弃整个数据报并释放其队列中的 `SCM_RIGHTS`，不安装任何 fd，继续等待下一数据报或返回 `EAGAIN`；verdict > 0 交付 `min(verdict, n)` 字节载荷，但随报凭据与 `SCM_RIGHTS` 仍随该已接受数据报交付。过滤器先于控制消息安装，被丢弃消息的句柄只释放不泄露。
4. **UDS STREAM 过滤与 SCM_RIGHTS 顺序**：每次从接收缓冲出队一段（最多用户缓冲容量）作为过滤输入；verdict 0 消费并丢弃该段、释放该段字节范围内的 `SCM_RIGHTS`，继续下一段（空且对端已关闭时返回 EOF）；verdict > 0 交付 `min(verdict, n)` 字节，但整段 `n` 字节均被消费（被截断尾部不重投），该消费区间归集的 `SCM_RIGHTS` 随接受结果交付。`read`/`recv`/`recvfrom`/`recvmmsg` 等无控制缓冲通道对随行 `SCM_RIGHTS` 维持既有丢弃并释放语义；`recvmsg` 仅在过滤接受后安装 fd。
5. **锁序与边界保持**：不新增具名锁类；过滤器槽由既有 `UDS_STATE` 状态锁保护，BPF 执行在锁外进行，避免 `UDS_STATE` 与 BPF map 锁嵌套；BPF-10 bpffs 实例隔离、BPF-9 挂载命名空间语义、BPF-8 权限门与错误码、`SocketFile` 既有 inet 过滤路径均保持不变。B-18/B-19 由 `[]` 转为 `[X]`，B-20/B-23/B-26 等其它边界继续挂账。

## 回归锁与验证

- 宿主测试：
  - `host-tests/tests/bpf_obj_pin_get_test.rs`（9 例）：BPF-9 原有挂载实例/ABI/pin/get/SCM_RIGHTS/权限门/源码契约保持；BPF-10 更新 flags 期望并新增 `bpffs_file_view_readdir_and_metadata_contracts`、`obj_get_access_modes_enforce_map_ops`；
  - `host-tests/tests/bpf_bpffs_isolation_test.rs`（2 例）：独立双挂载目录/pin 隔离与生命周期隔离；克隆挂载命名空间共享实例、子命名空间卸载/重挂隔离、同路径不同对象 ID 验证；
  - `host-tests/tests/bpf_uapi_abi_test.rs`（20 例）：新增 `uds_socket_filter_applies_to_dgram_stream_and_detach`，验证 UDS dgram drop/truncate/detach 与 stream drop/accept；
  - `host-tests/tests/bpf_verifier_types_shape_test.rs`（8 例）：源码契约改为断言 `recvmsg_filtered` 与 `uds::uds_attach_bpf`，移除 B-18 fail-closed 占位期望。
- 用户态探针：`src/user/init-test/src/bpf_probe.rs` 的 BPF-8 链保留第二 bpffs 挂载 `/sys/fs/bpf2` 隔离断言，并追加 BPF-10 普通文件视图与 BPF-11 UDS 过滤断言（dgram drop/trunc2/零长度 iov 多段 recvmsg/detach 恢复；stream SCM_RIGHTS 过滤丢弃不交付 fd、detach 后接受并交付 fd）；双架构 QEMU 输出 `[BPF] PASS: create_load_execute_close_chain`、`[BPF] PASS: obj_pin_get_scm_rights` 与 `[BPF] PASS: uds_socket_filter_recvmsg_scm`。
- 门禁：按 [AGENTS.md](../../AGENTS.md) §2.3 走完整七门槛；BPF-9/BPF-10/BPF-11 门禁读数分别见 [progress-active-tasks.md](./progress-active-tasks.md) 对应收口块。

## 后续批次（不在本批）

- B-26：bpffs `BPF_F_PATH_FD` dirfd pin、通用可写/硬链接/符号链接/xattr 等完整 Linux bpffs 扩展（当前显式拒绝）；
- B-20：`BPF_PROG_TEST_RUN` repeat/batch 与更多 prog type 上下文；
- B-23：`PROG_ARRAY`/`bpf_tail_call`；
- B-21/B-22/B-24 等依赖探针、cgroup/LSM、perf/ringbuf 子系统的条目继续挂账。

## 关联

- BPF 完整化计划：[bpf-completion-project.md](./bpf-completion-project.md)
- 台账：[unimplemented-unwired-register.md](./unimplemented-unwired-register.md)（B-18/B-19/B-25 已关闭，B-26 登记完整 Linux bpffs 扩展边界）
- 进度：[progress-active-tasks.md](./progress-active-tasks.md)
- 锁序表：[docs/explain/ref-lock-order.md](../explain/ref-lock-order.md) 与 `scripts/lock_class_order.json`
- 宿主回归锁：[bpf_bpffs_isolation_test.rs](../../host-tests/tests/bpf_bpffs_isolation_test.rs)、[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)
- 用户态探针：[bpf_probe.rs](../../src/user/init-test/src/bpf_probe.rs)