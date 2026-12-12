# procfs VFS 挂载工程

> `procfs` 已有条目表与文本渲染实现，但缺 `FileSystem` 适配、注册和生命周期接线；本计划把它接成可真实 `mount("procfs")` 的只读 `/proc`，不追求 Linux procfs 全量语义。

## 背景与现状

- **已有实现**
  - 描述：`src/kernel/functions/fs/procfs_core.rs` 维护 `ProcfsData` 条目表与 `/proc` 文本渲染；`src/kernel/functions/fs/procfs.rs` 提供 `SafeProcFs` 安全代理、`init_global()` 与 `add_process()` / `remove_process()`。
  - 方案：保留现有渲染函数与安全代理，新增 VFS 适配层，不把 procfs 逻辑重写一遍。
  - 状态：[]

- **挂载面缺失**
  - 描述：`procfs` 没有 `impl FileSystem for ...`，`FsType::from_name("procfs")` 仍返回 `Unknown`，`install_filesystem_registry()` 只登记 7 个后端；用户态 `mount("procfs")` 当前返回 `ENOTSUP`，测试 init 也没有生产 `/proc` 挂载。
  - 方案：补 `FileSystem` / `Inode` 适配，增加 `FsType::ProcFs`，把 procfs 登记为第 8 个文件系统，并在 init 生产路径挂载。
  - 状态：[]

- **条目模型与实际内容不一致**
  - 描述：`ProcfsData::mount()` 只填充 `current`、`cpuinfo`、`meminfo`、`version`、`uptime`、`stat`、`mounts`、`sys/cpu`、`sys/memory`、`sys/config` 共 10 项；`read()` 还支持 `slabinfo`、`fs/dcache`、`fs/egfs`、`sys/config.json`、`sys/klog/sinks` 等未登记条目。`sys/cpu` 等名称以扁平字符串存放，`readdir()` 会把带 `/` 的整串当成一个目录项。
  - 方案：在 VFS 适配层建立父子关系，补齐已实现但未登记的条目；不改变现有文本格式。
  - 状态：[]

- **进程条目没有生产注册者**
  - 描述：`add_process()` / `remove_process()` 目前只有自身定义与代理层，没有 fork / exec / exit 生产调用；`/proc/[pid]/status` 等读取函数存在，但没有任何 PID 条目会出现在目录枚举中。
  - 方案：把进程注册接到进程生命周期；先保证 PID 1 与测试进程可见，再做退出清理与 PID 复用防护。
  - 状态：[]

- **已知权限风险**
  - 描述：`fs` 子系统质量评估已指出 `/proc/[pid]/cmdline` 与 `/proc/[pid]/fd` 缺少权限校验，任意主体可读其他进程命令行与 fd 列表；当前 `ProcfsData::read` 也没有 `SubjectId` 参数。
  - 方案：在开放进程条目之前先过权限门；没有可靠的主体/凭证映射时，只暴露给内核或 root，不把“能读到”当成“应该读到”。
  - 状态：[]

## 目标

- **G1：真实挂载**
  - 描述：`mount("procfs", "/proc", ...)` 返回 0，`/proc` 根目录可由 `ls` 枚举，`/proc/version` 等静态条目可由 `cat` 读取。
  - 方案：完成 `FileSystem` / `Inode` 适配、注册表与 init 挂载；挂载失败必须返回真实错误，不允许只写挂载表不绑后端。
  - 状态：[]

- **G2：目录树正确**
  - 描述：`/proc`、`/proc/sys`、`/proc/fs` 的目录项、`d_type`、`d_ino` 与游标正确；目录读取不跳项、不重复。
  - 方案：复用当前 `(name, type, inode, next_offset)` 目录游标契约；静态树用稳定的节点号，动态 PID 条目用 `(pid, generation)` 或等价稳定标识。
  - 状态：[]

- **G3：只读语义**
  - 描述：procfs 文件不可写、不可创建、不可删除、不可重命名；写入返回 `ReadOnlyFilesystem` 或 `NotSupported`，不能静默成功。
  - 方案：`FileSystem` 的写操作与 `Inode::write` 显式返回错误；`stat` 使用只读权限位；不实现 `mkdir` / `unlink` / `rename`。
  - 状态：[]

- **G4：进程可观测面**
  - 描述：至少能看到 PID 1 与测试进程的 `/proc/<pid>/status`、`cmdline`、`stat`；`/proc/<pid>/fd` 只在权限门通过后暴露。
  - 方案：接进程创建/退出钩子，维护 PID 条目；先做只读文本，不承诺 Linux `fd` 的 `readlink` 语义。
  - 状态：[]

- **G5：可验证**
  - 描述：宿主单测、双架构 QEMU 探针与负控制同时存在；不以“实现存在”代替“用户态可读”。
  - 方案：增加 `[PROCFS]` fail-closed 标记与 `ls` / `cat` 断言；补齐 `ENOENT`、`EROFS`、未初始化挂载等失败分支。
  - 状态：[]

## 非目标

- **不追求 Linux procfs 全量**
  - 描述：本工程不做 `/proc/<pid>/maps`、`smaps`、`mountinfo`、`cgroup`、`namespaces`、`sysctl` 写入、`/proc/sys` 可调参数等完整语义。
  - 方案：只实现当前已有渲染函数能支撑的只读条目；缺内容的条目宁可不登记，也不返回伪造数据。
  - 状态：[]

- **不引入 procfs 专用 syscall**
  - 描述：用户态只通过现有 `mount` / `open` / `read` / `getdents64` / `stat` 访问，不新增私有 ABI。
  - 方案：所有新增接口留在 `FileSystem` / `Inode` trait 内；ABI 面不变。
  - 状态：[]

- **不与 EGFS 改造捆绑**
  - 描述：EGFS 的目录模型与 `fs_readdir` 由 EGFS 工程单独处理；procfs 只依赖 VFS 公共契约。
  - 方案：本工程不修改 `egfs` 内部结构；若需要公共游标修订，按独立批次处理。
  - 状态：[]

## 实施批次

### PF-0：基线与节点模型

- **描述**：冻结现有条目清单、读取函数、条目容量与错误码；确定静态节点号、父子关系、动态 PID 节点号规则。
- **方案**：输出一张“路径 → 读取函数 → 类型 → 节点号 → 权限”的表；盘点 `PROCFS_MAX_ENTRIES = 32`、`PROCFS_MAX_NAME = 32` 是否够用；明确重复 `mount` 是幂等还是拒绝。此批不改生产代码。
- **状态**：[]
- **验收**：表中每个路径都能在 `procfs_core.rs` 找到真实读取实现；没有“计划新增但无渲染函数”的条目；节点号规则能区分静态条目与 PID 条目。

### PF-1：FileSystem 适配与静态根

- **描述**：新增 `ProcFs` 的 `FileSystem` 实现与 `ProcfsInode`，让 `/proc` 根、静态文件和一级目录可通过 VFS 打开、`stat`、`read`、`readdir`。
- **方案**：
  - `FsType` 增加 `ProcFs`，同步 `from_name` / `as_str` 与单元测试。
  - 在 `install_filesystem_registry()` 登记 `procfs`；当前注册表容量 8、已有 7 项，procfs 正好占第 8 项，不临时扩容。
  - `fs_init` 只做幂等初始化；`fs_mount` 调用 `ProcfsData::mount()` 并保留挂载点；重复挂载不得把已有条目表重置成半初始化状态。
  - `fs_open` 对根路径返回目录 Inode；对静态文件返回文件 Inode；未知路径返回 `FileNotFound`。
  - `ProcfsInode::read` 调用现有 `ProcfsData::read()` 渲染完整内容，再按 `offset` 切片；`offset` 超过内容长度返回 0。
  - `ProcfsInode::readdir` 返回 `(name, VfsFileType, inode, next_offset)`；静态文件 `inode` 使用稳定节点号，不使用数组下标当唯一标识。
  - `stat` 文件用 `0o100444`、目录用 `0o040555`；`size` 暂按 0 处理并在文档注明“动态内容不提供可靠 size”，不伪造长度。
  - 写、截断、创建、删除、重命名全部显式失败。
- **状态**：[]
- **验收**：宿主测试覆盖根目录、静态文件、未知路径、写入拒绝；QEMU 中 `mount("procfs")` 返回 0，`ls /proc` 至少看到 `version`、`cpuinfo`、`sys`。

### PF-2：静态目录树与条目补全

- **描述**：把扁平名称改成真实父子树，补齐已实现但未登记的只读条目。
- **方案**：
  - 根目录下建立 `sys/`、`fs/` 两个目录节点；`sys/cpu`、`sys/memory`、`sys/config` 归入 `/proc/sys`；`slabinfo`、`fs/dcache`、`fs/egfs` 归入对应目录。
  - 登记 `sys/config.json`、`sys/klog/sinks`、`sys/klog/sinks.json`，并核对 `read()` 的名称与 VFS 相对路径完全一致。
  - `ProcfsEntry` 增加父节点/子节点关系时优先使用固定索引或显式父子表，不把路径字符串反复切分当树结构；容量仍受 32 项上限约束，超出时 fail-closed 并记录。
  - `readdir` 只返回当前目录的直接子项，不把 `sys/cpu` 整串当根目录项。
- **状态**：[]
- **验收**：`ls /proc`、`ls /proc/sys`、`ls /proc/fs` 的条目与读取函数一一对应；`cat /proc/sys/config`、`cat /proc/fs/dcache` 返回真实内容；不存在的子项返回 `ENOENT`。

### PF-3：进程条目与生命周期

- **描述**：让 `/proc/<pid>` 真正出现，并在进程退出时清理。
- **方案**：
  - 在进程创建/exec 后注册 PID 条目，在退出路径移除；注册失败不能阻断进程创建，但必须留下可观测的失败计数或日志。
  - `/proc/<pid>` 作为动态目录，子项至少包含 `status`、`cmdline`、`stat`；`fd` 等敏感项按 PF-4 的权限门决定是否暴露。
  - PID 条目节点号使用 `(pid, generation)` 派生的稳定值或独立的动态节点表，避免 PID 复用后旧 `d_ino` 指向新进程。
  - `PROCFS_MAX_ENTRIES = 32` 先按真实并发进程数验证；不足时先记录上限行为，不在本批直接扩成无界表。
- **状态**：[]
- **验收**：PID 1 与测试子进程的 `/proc/<pid>/status` 可读；子进程退出后目录项消失；PID 复用负控制不返回旧进程内容。

### PF-4：权限门与只读边界

- **描述**：在进程敏感条目开放前补主体校验，确保 procfs 不是跨用户信息泄露面。
- **方案**：
  - 为 procfs 读取增加带 `SubjectId` 的入口；由 `functions::fs::subject` / `authorize` 的现有主体解析取得调用者身份，不新建第二套凭证解释。
  - `/proc/<pid>/cmdline`、`/proc/<pid>/fd` 默认只允许同主体或具备系统管理能力的主体读取；无法可靠判定时返回 `PermissionDenied`，不回退到“全员可读”。
  - `fd` 先保持文本列表；若要做 Linux `readlink` 语义，另立批次，不在本工程里伪装成已完成。
  - `stat` 的 uid/gid 与权限位按只读伪文件设置；`chmod` / `chown` 返回 `ReadOnlyFilesystem`。
- **状态**：[]
- **验收**：允许/拒绝两条路径都有宿主测试；跨主体读取敏感条目返回 `EACCES`；写入与元数据修改返回 `EROFS` 或 `NotSupported`，不得返回 0。

### PF-5：端到端、文档与门禁

- **描述**：把 `/proc` 接入生产 init，形成双架构可重复证据。
- **方案**：
  - init 在 `/dev` 挂载之后、用户探针之前挂载 `/proc`；挂载失败打印固定失败行并使探针 fail-closed。
  - 新增 `procfs_probe()`：执行 `ls -1 /proc`、`cat /proc/version`、`cat /proc/cpuinfo`、`cat /proc/<pid>/status`（PID 用实际测试进程），断言关键字段与退出码。
  - 负控制：写 `/proc/version` 必须失败；不存在条目返回 `ENOENT`；未初始化时挂载返回 `NotInitialized`，不得假成功。
  - 同步更新 `docs/explain/ref-naming.md`、`docs/plan/v0.1-claim-ledger.md` 等“procfs 已验证”表述；只有 e2e 绿后才改口径。
  - 跑 `AGENTS.md` §2.3 七门槛；特别检查 `audit_unwired_pub_fn.py` 不新增 R2、`audit_comment_language.py` 与 rustdoc 不因新增公共 API 变红。
- **状态**：[]
- **验收**：双架构 QEMU 均出现 `[PROCFS] PASS`；无 `[PROCFS] FAIL`；`ls`/`cat` 输出与宿主测试一致；七门槛全绿。

## 验收总表

| 判据 | 目标 | 失败处理 |
|---|---|---|
| 挂载 | `mount("procfs", "/proc")` 返回 0，挂载表有 procfs | 返回真实 `ENOTSUP` / `ENODEV` / `EIO`，不写幻影挂载 |
| 根目录 | `ls /proc` 可见静态条目与 `sys`、`fs` | 目录 Inode 缺失即阻断 |
| 静态读取 | `cat /proc/version` 等返回真实内容 | 读取函数缺失则不登记该条目 |
| 目录游标 | `getdents64` 不跳项、不重复，`d_ino` 稳定 | 游标错误按 `ENOENT`/`EIO` 上报，不静默跳过 |
| 进程条目 | PID 1 与测试进程可见，退出后消失 | 注册失败记录并可观测，不阻断进程生命周期 |
| 权限 | 敏感条目跨主体读取返回 `EACCES` | 判定不确定时拒绝，不放行 |
| 只读 | 写、创建、删除、重命名全部失败 | 禁止 `Ok(())` 静默成功 |
| 双架构 | x86_64 与 aarch64 均通过 | 任一架构失败即阻断 |

## 风险与开放决策

- **条目容量**
  - 描述：`PROCFS_MAX_ENTRIES = 32` 同时承载静态条目与动态 PID，进程数上升后会满。
  - 方案：PF-0 先测量真实上限；PF-3 只做有界失败，不在未验证前扩成无界分配。若必须扩容，单独改常量并补容量边界测试。
  - 状态：[]

- **重复挂载**
  - 描述：`ProcfsData::mount()` 会重置固定条目；重复 `mount("procfs")` 可能把已注册 PID 条目清空。
  - 方案：PF-1 明确幂等语义：已挂载时返回成功但不清表，或返回 `Busy`；两者择一并以测试钉住，不允许“第二次挂载悄悄清空”。
  - 状态：[]

- **错误码折叠**
  - 描述：`ProcfsData::read()` 返回裸负 errno，适配层若统一转成 `Io` 会丢失 `ENOENT`。
  - 方案：按 `KernelError::from_i32` 或等价映射保留 `ENOENT` / `EACCES` / `ENOTSUP`；只在无法识别时落 `Io`。
  - 状态：[]

- **进程生命周期耦合**
  - 描述：注册/移除挂在 fork/exec/exit 上会碰 `proc` 所有权面，和 FREG/SGEG 后续改动可能冲突。
  - 方案：PF-3 只加最小钩子，不改调度与凭证模型；钩子失败只记日志，不影响进程状态转换。
  - 状态：[]

- **“已验证”口径**
  - 描述：现有文档把 procfs 写成“已验证”，但用户态实际不可挂载。
  - 方案：PF-5 统一改口径；在 e2e 绿之前不把本工程状态标成 `[X]`，也不在发布说明里宣称 `/proc` 可用。
  - 状态：[]

## 依赖与顺序

- **前置**：当前 VFS 目录游标契约 `(name, type, inode, next_offset)`、`FsRegistry` 注册表与 `FileSystem` trait 已存在；PF-1 直接复用，不另造 ABI。
- **独立于 EGFS**：EGFS 的根目录/子目录模型由 EGFS 工程处理；procfs 不修改 EGFS 内部实现。
- **建议顺序**：PF-0 → PF-1 → PF-2 → PF-3 → PF-4 → PF-5。PF-2 可与 PF-3 并行，但 PF-4 必须先于 PF-3 的敏感条目开放。
- **提交粒度**：每批一个提交，按 AGENTS §2.3 跑七门槛；PF-0 只提交文档与清单。
