# procfs VFS 挂载工程

> `procfs` 已有条目表与文本渲染实现，但缺 `FileSystem` 适配、注册和生命周期接线；本计划把它接成可真实 `mount("procfs")` 的 `/proc`，默认只读，仅 PF-7 白名单三个节点可写，不追求 Linux procfs 全量语义。

## 工程计划 PF: procfs VFS 只读挂载

### 背景

- **实现已存在但未接入 VFS**
  - 描述：`src/kernel/functions/fs/procfs_core.rs` 维护 `ProcfsData` 条目表与 `/proc` 文本渲染；`src/kernel/functions/fs/procfs.rs` 提供 `SafeProcFs` 安全代理、`init_global()` 与 `add_process()` / `remove_process()`。本条为 PF-0 基线：当时全仓没有 `impl FileSystem for ProcFs`，`FsType` 也没有 `ProcFs`，`install_filesystem_registry()` 只登记 7 个后端；PF-1 已补适配层并把 `procfs` 登记为第 8 个后端。
  - 方案：保留现有渲染函数与安全代理，新增 VFS 适配层，不把 procfs 逻辑重写一遍。
  - 状态：[X]

- **条目模型是扁平表**
  - 描述：`ProcfsData::mount()` 只填充 10 个条目，`read()` 支持的名字多于已登记条目；`sys/cpu` 等名字以带 `/` 的整串存储，`readdir()` 会把整串当成根目录的一项，而不是一棵树。PF-2 已把 `ProcfsEntry` 改为 `parent` + 单段 `name`，`readdir` 只返回直接子项；VFS 静态表同步补齐 20 项。
  - 方案：在 VFS 适配层建立父子关系，补齐已实现但未登记的条目；不改变现有文本格式。
  - 状态：[X]

- **进程条目没有生产生命周期**
  - 描述：`add_process()` / `remove_process()` 目前只有自身定义与代理层，没有 fork / exec / exit 生产调用；`read_process_entry()` 还要求名字以 `/` 开头，与 VFS 传入的无前导 `/` 相对路径不一致。
  - 方案：不把 PID 条目塞进固定静态表；改为按进程表动态生成 `/proc/<pid>`，并在进程退出后自然消失。
  - 状态：[X]

- **已知权限与真实性风险**
  - 描述：`fs` 子系统质量评估已指出 `/proc/[pid]/cmdline` 与 `/proc/[pid]/fd` 缺少权限校验，任意主体可读其他进程命令行与 fd 列表；当前 `ProcfsData::read` 也没有 `SubjectId` 参数。PF-2 已修 `read_sys_cpu` 小缓冲区、`read_process_cmdline` 零长度、`read_version` / `read_cpuinfo` / `read_mounts` / `read_uptime` / `read_stat` 写死机器信息与伪 0；仍余 `read_process_status` 固定 `State: R`、`Uid/Gid 0`，以及 `read_current` 固定 `PID: 0 / Name: kernel`。
  - 方案：在开放进程敏感条目之前先过权限门；把仍写死的进程状态/身份改为真实数据或明确裁剪。PF-3、PF-4 分别处理进程条目与权限门。
  - 状态：[X]

### 目标

- **G1：真实挂载**
  - 描述：`mount("procfs", "/proc", ...)` 返回 0，`/proc` 根目录可由 `ls` 枚举，`/proc/version` 等静态条目可由 `cat` 读取。
  - 方案：完成 `FileSystem` / `Inode` 适配、注册表与 init 挂载；挂载失败必须返回真实错误，不允许只写挂载表不绑后端。
  - 状态：[X]

- **G2：目录树正确**
  - 描述：`/proc`、`/proc/sys`、`/proc/fs`、`/proc/sys/klog` 的目录项、`d_type`、`d_ino` 与游标正确；目录读取不跳项、不重复。
  - 方案：复用当前 `(name, type, inode, next_offset)` 目录游标契约；静态树用固定节点号，动态 PID 条目用 `pid + 子项` 编码。
  - 状态：[X]

- **G3：只读语义与写白名单**
  - 描述：procfs 默认为只读；PF-7 起仅 `/proc/<pid>/comm`、`/proc/sys/kernel/hostname`、`/proc/sys/kernel/domainname` 三个有真实后端的节点可写，其余写入、创建、删除、重命名仍返回错误，不能静默成功。PF-8 起错误码按 Linux 对齐：无写后端返回 `EIO`，`chmod` / `chown` 返回 `EPERM`。
  - 方案：`FileSystem` 的非白名单写操作与 `Inode::write` 显式返回错误；无写 handler 的节点写与 truncate 用 `Io`，属性修改用 `PermissionDenied`；可写节点 `stat` 使用 0644，只读节点保持 0444；不实现 `mkdir` / `unlink` / `rename`。
  - 状态：[X]

- **G4：进程可观测面**
  - 描述：至少能看到 PID 1 与测试进程的 `/proc/<pid>/status`、`cmdline`、`stat`；`/proc/<pid>/fd` 只在权限门通过后暴露；PF-9 增加 `/proc/self` 与只读 `/proc/<pid>/limits`。
  - 方案：按进程表动态生成 PID 目录，不维护第二份 PID 注册表；先做只读文本，不承诺 Linux `fd` 的 `readlink` 语义。
  - 状态：[X]

- **G5：可验证**
  - 描述：宿主单测、双架构 QEMU 探针与负控制同时存在；不以“实现存在”代替“用户态可读”。
  - 方案：增加 `[PROCFS]` fail-closed 标记与 `ls` / `cat` 断言；补齐 `ENOENT`、`EROFS`、未初始化挂载等失败分支。
  - 状态：[X]

### 现状

- **PF-0：基线与节点模型**
  - 描述：冻结现有条目清单、读取函数、条目容量与错误码；确定静态节点号、父子关系和动态 PID 节点号规则；此批不改生产代码。
  - 方案：以源码逐分支核对为准，不采信注释里的“已验证”口径；节点号一经定下即作为 `d_ino` 与 `node_id` 的公共契约。
  - 状态：[X]

静态节点清单（节点号 1-37 固定，5-15 预留给未来目录）：

| 节点 | 路径 | 类型 | 父节点 | 读取函数 | 当前状态 |
|---:|---|---|---:|---|---|
| 1 | `/` | Dir | — | — | 根目录，未实现 |
| 2 | `/sys` | Dir | 1 | — | 新目录，未实现 |
| 3 | `/fs` | Dir | 1 | — | 新目录，未实现 |
| 4 | `/sys/klog` | Dir | 2 | — | 新目录，未实现 |
| 16 | `/current` | File | 1 | `read_current` | 已登记，`entry_type=2` |
| 17 | `/cpuinfo` | File | 1 | `read_cpuinfo` | 已登记，`entry_type=4` |
| 18 | `/meminfo` | File | 1 | `read_meminfo` | 已登记，`entry_type=4` |
| 19 | `/version` | File | 1 | `read_version` | 已登记，`entry_type=4` |
| 20 | `/uptime` | File | 1 | `read_uptime` | 已登记，`entry_type=4` |
| 21 | `/stat` | File | 1 | `read_stat` | 已登记，`entry_type=4` |
| 22 | `/mounts` | File | 1 | `read_mounts` | 已登记，`entry_type=4` |
| 23 | `/slabinfo` | File | 1 | `read_slabinfo` | 有读取分支，未登记 |
| 24 | `/sys/cpu` | File | 2 | `read_sys_cpu` | 已登记但误标为目录 |
| 25 | `/sys/memory` | File | 2 | `read_sys_memory` | 已登记但误标为目录 |
| 26 | `/sys/config` | File | 2 | `config::procfs::read_sys_config` | 已登记但误标为目录 |
| 27 | `/sys/config.json` | File | 2 | `read_sys_config_json` | 有读取分支，未登记 |
| 28 | `/sys/klog/sinks` | File | 4 | `klog` 文本渲染 | 有读取分支，未登记 |
| 29 | `/sys/klog/sinks.json` | File | 4 | `klog` JSON 渲染 | 有读取分支，未登记 |
| 30 | `/fs/dcache` | File | 3 | `read_dcache` | 有读取分支，未登记 |
| 31 | `/fs/egfs` | File | 3 | `read_egfs` | 有读取分支，未登记 |
| 32 | `/sys/kernel` | Dir | 2 | — | PF-7 新增，承载 hostname/domainname |
| 33 | `/sys/kernel/hostname` | File | 32 | `read_uts_name` / `write_uts_name` | PF-7 可读可写 |
| 34 | `/sys/kernel/domainname` | File | 32 | `read_uts_name` / `write_uts_name` | PF-7 可读可写 |
| 35 | `/self` | Symlink | 1 | `readlink` → 当前 PID | PF-9 新增，`self/<子项>` 解析到当前 PID |
| 36 | `/filesystems` | File | 1 | `read_filesystems` | PF-10 新增，运行时 FS 注册表 + `nodev` 判定 |
| 37 | `/cmdline` | File | 1 | `read_boot_cmdline` | PF-11 新增，boot 层持久化的引导器原始命令行 |

> 上表是 PF-0 基线快照。PF-1 已实现根、`/sys`、`/fs` 两个一级目录与根下 8 个静态文件；PF-2 已补齐全部 20 项（含 `/sys/klog`、`/sys/cpu`、`/sys/memory`、`/sys/config`、`config.json`、`/sys/klog/sinks`、`sinks.json`、`/fs/dcache`、`/fs/egfs`），节点号与父子关系按本表冻结。PF-7 增加节点 32–34（`/sys/kernel` 及 `hostname` / `domainname`）；PF-9 增加节点 35 `/self`；PF-10 增加节点 36 `/filesystems`；PF-11 增加节点 37 `/cmdline`，静态表共 26 项。PF-12 增加的是**动态 PID 子项**（`sub = 7` 的 `maps`），不占静态表 —— 静态表仍是 26 项、余量 6 项。

动态 PID 节点（不占静态表，节点号高位标记）：

| 节点号 | 路径 | 类型 | 读取函数 | 说明 |
|---|---|---|---|---|
| `0x8000_0000 \| (pid << 4) \| 0` | `/proc/<pid>` | Dir | — | PID 目录，按进程表存在性生成 |
| `0x8000_0000 \| (pid << 4) \| 1` | `/proc/<pid>/status` | File | `read_process_status` | 进程状态 |
| `0x8000_0000 \| (pid << 4) \| 2` | `/proc/<pid>/cmdline` | File | `read_process_cmdline` | 当前实现只输出进程名 NUL 串 |
| `0x8000_0000 \| (pid << 4) \| 3` | `/proc/<pid>/stat` | File | `read_process_stat` | 状态字符与 `PROCESS_TABLE` 对齐 |
| `0x8000_0000 \| (pid << 4) \| 4` | `/proc/<pid>/fd` | File | `read_process_fd` | 权限门通过后才列出 |
| `0x8000_0000 \| (pid << 4) \| 5` | `/proc/<pid>/comm` | File | `read_process_comm` | PF-7 可读可写，写限同主体/特权主体 |
| `0x8000_0000 \| (pid << 4) \| 6` | `/proc/<pid>/limits` | File | `read_process_limits` | PF-9 新增，真实 `RlimitTable` 渲染 |
| `0x8000_0000 \| (pid << 4) \| 7` | `/proc/<pid>/maps` | File | `read_process_maps` | PF-12 新增；PF-12b 起对任意 pid 采集（表锁内 `mm_retain` + 锁外快照），三种结局分开渲染；PF-12c 起 open 钉住 mm；PF-12d 起按 `offset` 流式窗口渲染（无总长上限，取消截断标记） |

- **PF-0：容量结论**
  - 描述：`PROCFS_MAX_ENTRIES = 32`、`PROCFS_MAX_NAME = 32`；PF-0 时静态树 20 项、静态表余量 12 项；PF-9 后静态树 24 项；PF-10 后静态树 25 项；PF-11 后静态树 26 项、余量 6 项。全内核 `MAX_PROCESSES = 256`，若 PID 条目进固定表，20 + 256 必然溢出。
  - 方案：静态表只存 20 个静态节点，PID 目录按进程表动态生成，不占表槽；`PROCFS_MAX_ENTRIES` 本工程不扩容，超过静态上限时 `mount` fail-closed。单节点名最长 `sinks.json`（10 字节），`PROCFS_MAX_NAME` 够用；不再存整条 `sys/klog/sinks` 路径。
  - 状态：[X]

- **PF-0：挂载与错误码结论**
  - 描述：`VFS_MAX_MOUNTS = 8`，当前生产最多是根 ramfs、`/dev`、可选 `/disk`，加入 `/proc` 不会触顶；`FS_REGISTRY_MAX_ENTRIES = 8`，当前注册 7 个，procfs 正好第 8 个。`ProcfsData::mount()` 当前每次调用都会重置条目表；`ProcfsData::read()` 返回裸负 errno，`SafeProcFs::read()` 会折叠成 `Io`。
  - 方案：首次 `fs_mount` 初始化静态树，后续重复挂载返回成功但不清表；`fs_open` 在未初始化时返回 `NotInitialized`；新增保留 errno 的读取入口，至少保留 `ENOENT` / `EACCES` / `EROFS`。注册表满 8 项后不再新增 FS，扩容另立决策。
  - 状态：[X]

### 方案

- **PF-1：FileSystem 适配与静态根**
  - 描述：新增 `ProcFs` 的 `FileSystem` 实现与 `ProcfsInode`，让 `/proc` 根、静态文件和一级目录可通过 VFS 打开、`stat`、`read`、`readdir`。
  - 方案：
    - `FsType` 增加 `ProcFs`，同步 `from_name` / `as_str` 与单元测试；在 `install_filesystem_registry()` 登记 `procfs`，不扩容注册表。
    - `fs_init` 只做幂等标记；`fs_mount` 首次填充静态树，重复挂载不清表；`fs_open` 在未初始化时返回 `NotInitialized`。
    - 根路径 `"/"` 返回目录 Inode；静态文件返回文件 Inode；未知路径返回 `FileNotFound`。`fs_open` 捕获 `SubjectId` 存入 `ProcfsInode`，供后续进程敏感条目判定。
    - `ProcfsInode::read` 调用保留 errno 的读取入口，按 `offset` 切片；`offset` 超过内容长度返回 0。零长度缓冲区不得 panic。
    - `readdir` 按 `(name, type, inode, next_offset)` 返回直接子项；静态文件 `inode` 用上表固定节点号，不使用数组下标。目录 `d_type=Dir`，文件 `d_type=File`。
    - `stat` 文件用 `0o100444`、目录用 `0o040555`；动态内容 `size` 暂置 0 并在文档注明“不提供可靠 size”，不伪造长度。
    - `fs_write` / `Inode::write` / `truncate` 返回 `ReadOnlyFilesystem`；`fs_create` / `mkdir` / `unlink` / `rmdir` / `rename` 返回 `ReadOnlyFilesystem` 或 `NotSupported`；`fs_readdir` 作为 trait 必填项返回 `NotSupported`，真实目录枚举走 `Inode::readdir`。
  - 状态：[X]

- **PF-2：静态目录树与条目补全**
  - 描述：把扁平名称改成真实父子树，补齐已实现但未登记的只读条目。
  - 方案：
    - 根下建立 `sys/`、`fs/`；`sys/` 下建立 `klog/`；`sys/cpu`、`sys/memory`、`sys/config` 改为文件；`sys/config.json`、`sys/klog/sinks`、`sys/klog/sinks.json`、`fs/dcache`、`fs/egfs` 接入静态表。
    - `ProcfsEntry` 存 `parent` 与单段 `name`，不存带 `/` 的整串；`readdir` 只返回直接子项。静态表容量由编译期断言约束在 `PROCFS_MAX_ENTRIES` 内，超出即构建失败；动态进程条目走 `add_process`，表满返回 `-1`，不静默截断。
    - `read_mounts` 改为从 VFS 挂载表生成真实挂载行，至少不再声称 `/tmp` 或 `/proc` 已挂载；选项字段无法真实给出时只写已知部分，不复制伪 options。
    - `read_version` 去掉写死的 `rustc 1.78.0` 与日期，改用构建期版本；`read_cpuinfo` 去掉 aarch64 上不成立的 x86 字段；`read_stat` / `read_uptime` 的零值字段标注为未采集，不用 `btime 0` 冒充真实值。
    - `read_sys_cpu` 补缓冲区边界检查；`read_process_cmdline` 补零长度保护；所有 `read` 分支统一返回“写入字节数或负 errno”，不返回裸 `-1` 混淆 `EPERM` 与“无此进程”。
    - 同步更新 `host-tests/tests/procfs_test.rs` 等只检查字面量的测试，避免继续钉住写死机器信息。
  - 状态：[X]

- **PF-3：进程条目与生命周期**
  - 描述：让 `/proc/<pid>` 真正出现，并在进程退出后消失。
  - 方案：
    - 不接 fork / exec / exit 三处注册钩子；`readdir` 与 `fs_open` 直接按 `MAX_PROCESSES` 的进程表存在性生成 PID 节点，避免第二份 PID 表与 PID 复用清理问题。
    - 为目录枚举提供一次表锁的 PID 快照接口（例如 `proc_scan_pids(&mut [u32])`），不要把 `process_with(pid)` 循环 256 次当目录扫描；新接口只返回 PID，不泄露 `Process` 指针。
    - `read_process_entry` 统一接受无前导 `/` 的相对路径 `"<pid>/status"`；`status` / `stat` / `cmdline` 的“进程不存在”映射为 `NoSuchProcess` 或 `FileNotFound`，不返回 `PermissionDenied`。
    - `status` 的 `State` 按 `ProcessState` 真实编码映射，`Uid/Gid` 从 `subject::uid_of` / `gid_of` 取，不沿用固定 `R` 与四个 0；字段取不到时留空或标 `0`，不伪造“正在运行”。
    - PID 节点号按 PF-0 的高位编码；节点号本身不编码 generation，`ProcfsInode` 在打开时用 `proc_get_create_time(pid)` 捕获创建时间，之后每次 `read` / `readdir` / `stat` 都与当前值比对。PID 被复用或进程已退出时返回 `NoSuchProcess`，旧 fd 不会读到同号新进程。
    - 删除 `add_process` / `remove_process` 及其代理（已无生产调用者），避免留下“注册了但没人调用”的死接口；若保留，必须标为兼容层并说明不参与节点生成。
  - 状态：[X]

- **PF-4：权限门与只读边界**
  - 描述：在进程敏感条目开放前补主体校验，确保 procfs 不是跨用户信息泄露面。
  - 方案：
    - `ProcfsInode` 在 `fs_open` / `fs_stat` 时捕获 `SubjectId`；`cmdline` / `fd` 默认只允许同主体或 `is_system_privileged` 主体读取；判定不确定时返回 `PermissionDenied`，不回退到“全员可读”。
    - 不使用通用 `authorize::decide` 直接判 `FS_CAP_READ`：默认用户本就持有 `FS_CAP_READ`，这会把“所有用户可读”误当“允许”。敏感条目必须额外比较目标进程主体与当前主体。
    - PID 目录的 `readdir` 用打开目录时捕获的主体过滤 `fd`；无权限时不列出 `fd`，直接 `open` 也返回 `PermissionDenied`。
    - `fd` 先保持文本列表；若要做 Linux `readlink` 语义，另立批次，不在本工程里伪装成已完成。
    - `stat` 的 uid/gid 按 `subject::uid_of` / `gid_of` 填；`chmod` / `chown` 返回 `ReadOnlyFilesystem`。
  - 状态：[X]

- **PF-5：端到端、文档与门禁**
  - 描述：把 `/proc` 接入生产 init，形成双架构可重复证据。
  - 方案：
    - init 在 `/dev` 挂载之后、用户探针之前挂载 `/proc`；挂载失败打印固定失败行并使探针 fail-closed。
    - 新增 `procfs_probe()`：执行 `ls -1 /proc`、`cat /proc/version`、`cat /proc/cpuinfo`、`cat /proc/mounts`、`cat /proc/<pid>/status`（PID 用实际测试进程），断言关键字段与退出码。
    - 负控制：写 `/proc/version` 必须失败；不存在条目返回 `ENOENT`；未初始化时挂载返回 `NotInitialized`、跨主体读 `cmdline` / `fd` 返回 `PermissionDenied` 由 host 用例覆盖（启动期只有一个 bootstrap 主体，QEMU 内无法制造第二主体）。
    - 同步更新 `docs/explain/ref-naming.md`、`docs/plan/linux-compat-maintenance.md` 等“procfs 已验证”表述；只有 e2e 绿后才改口径。
    - 跑 `AGENTS.md` §2.3 七门槛；特别检查 `audit_unwired_pub_fn.py` 不新增 R2、`audit_comment_language.py` 与 rustdoc 不因新增公共 API 变红。
  - 状态：[X]

- **PF-9：读覆盖扩展（self 与 limits）**
  - 描述：在 PF-8 的错误码边界稳定后，补两类有真实数据源的读面：`/proc/self` 符号链接，以及 `/proc/<pid>/limits`。
  - 方案：
    - `/proc/self` 作为静态符号链接节点 35 进入根目录，`readlink` 每次解析为当前 PID；`self/<子项>` 在路径解析阶段替换为当前 PID，不复制 PID 目录。
    - `self` 只承诺路径别名与 `readlink` 语义；VFS 目前不自动跟随符号链接，直接 `open("/proc/self")` 得到链接 inode，`open("/proc/self/status")` 走别名解析。
    - `/proc/<pid>/limits` 为动态子项 `sub=6`，读取目标进程 `rlimit_table`，按 Linux 四列格式输出资源名、软限制、硬限制、单位；`RLIM_INFINITY` 写 `unlimited`，不伪造未采集值。
    - `limits` 不设为敏感条目：Linux 该文件默认可读，本批沿用 `status` / `stat` 的公开级别；`cmdline` / `fd` 的 PF-4 权限门不变。
    - 测试：内核 host 单测覆盖 limits 渲染与 PID 目录枚举；host-tests 新增 `procfs_vfs_pf9_test.rs` 2 例；`init-test` 探针在双架构 QEMU 中校验 `readlink("/proc/self")==getpid()`、`/proc/self/status` 的 PID 与 `/proc/self/limits` 的 NOFILE 行。
  - 状态：[X]

- **PF-10：文件系统读面（filesystems）**
  - 描述：补 `/proc/filesystems`，内容来自运行时 `FsRegistry`，不硬编码文件系统清单；输出按 Linux 形态带 `nodev` 前缀。
  - 方案：`FsRegistry` 增加只读名称快照 `registered_filesystem_names()`；`FsType::is_nodev()` 作为 `nodev` 判定单源（ramfs / devfs / tmpfs / overlay / procfs 为 nodev，EGFS / ext2 / exFAT 需要块设备）。procfs 增加静态节点 36，读取时遍历快照；注册表未安装时输出明确的未初始化说明，不伪造空表。
  - 测试：内核静态树与根目录断言同步到 25 项 / 12 个根子项；host-tests 新增 `procfs_vfs_pf10_test.rs`，逐行钉死 8 个注册项与 `nodev` 标记；`init-test` 探针增加 `/proc/filesystems` 的 `nodev\tprocfs` / `\tegfs` / `nodev\tramfs` 断言。
  - 状态：[X]

- **PF-11：引导器命令行读面（cmdline）**
  - 描述：补 `/proc/cmdline`，输出引导器真正给出的命令行原文；数据源必须是 boot 层同一次读取的结果，不从 `InitPath` 反推。
  - 方案：新增 `privileged::boot::cmdline`（`BootCmdline` 定长快照 + `OnceLock` 单写）；x86 MB1/MB2 把原文读取与 `rdinit=` 解析合并成一次读取（`BootCmdlineRead`），aarch64 由 `/chosen/bootargs` 同批留快照并经 entry 发布；procfs 增加静态节点 37。未捕获（`None`）与空命令行（`Some(EMPTY)`）必须区分，前者输出 `# boot cmdline not captured by loader`。
  - 测试：`cmdline` 内联单测 5 例（NUL 截止、空串、超限截断、恰好上限、`EMPTY` 常量）；MB2 内联用例改为同时钉原始字节与 `rdinit` 解析；host-tests 新增 `procfs_vfs_pf11_test.rs`，先在未发布状态读“未捕获”，再发布原文后逐字节比对；`init-test` 探针断言 `/proc/cmdline` 含 `rdinit=/bin/init-test` 且不含 `not captured`。
  - 状态：[X]

- **PF-12：当前进程映射读面（maps）**
  - 描述：补 `/proc/<pid>/maps`，内容来自当前进程的真实 VMA 快照（`vma_snapshot_current()`），不编造行。**只对当前进程采集**：框架层没有 `pid → mm` 的入口，跨进程 mm 是 PF-12b 的范围；对其它 pid 输出一行显式范围说明，而不是空表（空表会被读成「该进程没有映射」）。
  - 方案：`VmaInfo` 快照从 3 字段扩到 7 字段（新增 `kind: u8` / `offset: u64` / `inode_id: Option<u32>` / `shared: bool`，仍是 POD、无裸指针无锁）；`procfs_vfs` 增加动态子项 `PID_SUB_MAPS = 7`；`procfs_core::read_process_maps` 逐行渲染。**列口径 = `start-end perms offset inode label` 五列真值**：Linux 的 `dev` 列与文件路径列本工程没有数据源（VMA 只存 inode 编号，无设备号、无路径），故不印 `00:00` 之类的占位，改用首行注释 `# ... (dev 与文件路径未采集)` 声明缺哪两列 —— 宁可少两列并说明，也不让读者按 7 列解析。`perms` 用 `PageFlags` 常量判 `r`/`w`/`x`（`x` = 无 `NX`），第四位 `p`/`s` 取 `MAP_SHARED`；`label` 只按 `VmaType` 标注（`[anon]` / `[file]` / `[stack]` / `[heap]` / `[vdso]` / `[vvar]` / `[guard]` / `[dev]`），不伪造文件名。
  - 测试：`mm::api` 内联单测 1 例（快照必须带上四个新字段，缺了就只能在上层编 offset/inode）；host-tests 新增 `procfs_vfs_pf12_test.rs` 2 例（PID 目录列出 `maps`、节点号 `0x8000_0000 | pid<<4 | 7`、只读 0444；非当前进程返回范围说明而不是伪造映射行）；`init-test` 探针增加 `/proc/self/maps` 段（首行口径声明存在、其后至少一行以 8 位十六进制地址 + `-` 开头、且不得出现范围说明行）。**渲染另抽成纯函数** `ProcfsData::write_maps_lines(vmas, buf)`（输入只有快照与缓冲区），并加两条内核单测逐字节钉死列宽与位映射 —— 地址补零、offset 补零、inode 右对齐 5 位、`x` 由「无 `NX`」推出、`p`/`s` 取 `shared`、label 取 `kind`，另一条钉「空快照写 0 字节」。理由：这几类缺陷（少一个零、少一个空格、`NX` 判反）在 QEMU 探针里都只表现为「像一行十六进制」，**结构上不可观测**，只能靠能逐字节比对的单测兜。负控制实测：inode 补位 5→4 红、`NX` 判反红，复原后 1647 passed。
  - 截断口径（**PF-12d 已改为流式窗口: 不再有总长上限, 也不再写截断标记**）：`maps` 是唯一长度随运行时状态增长的 procfs 节点（VMA 表是 `Vec`，无固定上限），而 `procfs_vfs::read` 的渲染 scratch 以 `PROCFS_READ_MAX = 64 KiB` 为上限 —— 超过它的部分此前是**静默丢弃**，读者看到的是「像 EOF」。现在超上限时在正文末尾写一行 `# 截断: 快照共 N 个 VMA / T 字节, 超出 procfs 单次读上限; 其后内容未采集`，两个数字都是第一遍量长度的真实读数。三条设计约束：①标记位置 = `上限 - 表头长度 - 标记长度`，**与调用方给的缓冲大小无关**（否则同一 `offset` 两次读到不同内容）；②按整行原子写入，任何一行要么整行写下、要么留给下一次读，不留半行；③`total ≤ 上限` 时不写标记 —— 小缓冲读到的短内容属正常部分读（`want` 随 `offset` 增长后自愈），不是截断。常量 `PROCFS_READ_MAX` 从 vfs 侧移到 core 侧并由 vfs 引用同一份，避免两处数字漂移。
  - 状态：[X]

- **PF-12b：跨进程映射读面（maps · 锁序与生命周期登记）**
  - 描述：让 `/proc/<pid>/maps` 对**其他**进程成立，替换 PF-12 的「仅当前进程」范围说明行。功能面只是取一份别人的 VMA 快照；真正的难点是拿到「别人的」`MmStruct` 既不制造 UAF、也不新增锁边。本条目先定口径与登记，再动代码。
  - 候选与判决：
    - 甲「表锁内直接快照」：`PROCESS_TABLE.processes`(7) → `MmStruct::vmas`(3) 是**降序**获取，`audit_deadlock_matrix` 的静态倒序检测必红，只能在 `exceptions` 里加第三条；且 `Vec` 分配落在进程表锁内。否决。
    - 乙「表锁内只 retain、锁外快照」：闭包内 `p.mm.load(Acquire)` + `mm_retain`（对称原子自增，不是取锁，不产生锁边），出锁后 `snapshot_mm(&*mm)`，末尾 `mm_release`。**零新增锁边、零新增锁类、零 `exceptions`**，且与现有 `get_current_mm` 的两段式同形（`vma.rs:1602` 已是「先在锁内取指针、锁外取 `vmas`」）。采纳。
    - 丙「只持 Process 引用」（复用 `functions/proc/process_vm.rs` 的 `ProcRef`：`process_try_inc_ref` / `process_dec_ref`）：PCB 存活**不蕴含**当前 mm 存活 —— `replace_user_space` 在 `mm.store` 之后对旧 mm 调 `mm_release`（`user_proc.rs:1178`），exec 换表会把旧 mm 释放，读者手里只剩已释放指针。否决。
    - 丁「`vmas.try_lock()` fail-closed」：读契约没有重试语义，撞锁返回短读会被上层读成 EOF。否决。
  - 前置改造（乙案成立的必要条件，必须与本批同做）：`replace_user_space` 的换表写**不在**进程表锁内（`user_proc.rs:322` 经 `UserProcRef` 直接写 `Process::mm`），于是「读者在锁内 load + retain」与「exec 写新 mm」并不互斥，读者仍可能 retain 到刚被 `mm_release` 掉的旧 mm。改法：只把这一处写收进 `PROCESS_TABLE.with_process_mut(pid, |p| p.mm.store(new_mm, Release))`；`mm_release(old_mm)`、`release_file_mappings`、`destroy_user_page_table` 全部留在锁外（进锁即成 7→3 降序）。锁内只有一次原子写，不分配、不取内层锁。
  - 时序论证（同时写进代码 `SAFETY` 注释，不只留在文档）：读者在表锁内 load 到的指针，其 mm 的持有引用此刻尚未注销 ⇒ `ref_count ≥ 1` ⇒ 同一锁内的 `mm_retain` 自增作用在有效对象上；此后 exec 的 `mm_release` 至多把计数减到「读者这一份」，`Process::drop` 路径同理（`drop(table)` 先于 `Box::from_raw`，读者拿不到已摘除槽位的指针）。故读者持有的 `MmStruct` 在其自身 `mm_release` 前恒定有效。读者可能读到**换表前**的 VMA 快照，这是可接受的观测竞态而非内存安全问题，渲染侧注释需写明「不保证与 exec 原子」。
  - 锁序登记（本批核心交付）：新增 2 个取锁点 —— 读侧 `vma_snapshot_pid` 取 `PROCESS_TABLE`(7) 一次后立即释放，锁内只有一次 load + 一次原子自增；写侧 `replace_user_space` 取同一把锁一次，锁内一次原子写。**新增锁边 0 条**（两处都不嵌套内层锁），`exceptions` 保持 2 条，`scripts/lock_class_order.json` 不改；`scripts/lock_order_static.baseline.json` 按新取锁点数量增量更新（属登记，不是放宽判据）。
  - mm 指针写点登记表（全量；新增必须同步）：`vma.rs:1593`（`vma_attach_mm` 挂载，创建者持第 1 份）、`process.rs:624`（fork 继承，写子槽位后 `mm_retain`，子进程尚未发布）、`user_proc.rs:322`（`UserProcRef::store_mm`，exec 换表，**本批改为锁内**）、`user_proc.rs:1178`（exec 注销旧 mm；换表写在 `1172`）、`proc_ops.rs:903`（临时进程清空槽位，所有权已移交当前 PID，只清不 release）、`process.rs` 的 `Drop`（`mm_release` 自有 mm）。配套棘轮：新增 `scripts/mm_swap_points.json`（文件 / 符号 / 是否在进程表锁内 / 理由）与一条审计腿做**双向对账** —— 源码出现未登记的 `mm.store(` / `mm_retain(` / `mm_release(` 即红，清单里的点在源码中消失也红，清单缺失即红（fail-closed）。理由：漏掉一处换表入锁这类缺陷，在功能测试上完全不可见，只能靠「写点全集被清单钉死」兜。
  - 读侧形态：`privileged::proc::proc_mm::vma_snapshot_pid(pid) -> PidSnapshot`；`with_process` 返回 `None`（槽位已摘除）、`mm` 为 null（内核线程 / 无用户地址空间）、有 mm 但 VMA 为空，三者必须区分——`read_process_maps` 分别渲染「进程已退出」/「该进程无用户地址空间」说明行，不伪造空表。**放在 proc 而非 mm 是硬约束**：`pid → mm` 的解析只能由进程表回答，写在 `mm` 侧会形成 `mm ↔ proc` 模块环（F3 耦合审计判红），故拆成 `proc` 侧查表 + `mm::api::vma_snapshot_of(mm)` 两段。pid 复用仍由 `ProcfsInode` 打开时捕获的 `proc_get_create_time` 兜住（PF-3 既有机制）。
  - 权限口径：现有 `/proc/<pid>/status`、`cmdline` 的跨进程读取**没有** ptrace 类门（`read_process_status` 直接 `process_with`），PF-12b 沿用同一口径，不为 `maps` 单独造门；把「`/proc/<pid>` 统一访问判据（Linux 对应 `PTRACE_MODE_READ_FSCREDS`）」登记为独立待办，避免同一目录下不同文件不同门。
  - 测试：内核单测——`vma_snapshot_pid` 对不存在 pid 返回 `None`、对当前 pid 与 `vma_snapshot_current()` 逐字段一致、retain/release 配平（判据取 `MmStruct::ref_count` 调用前后相等）；host-tests——非当前 pid 走真实快照而非范围说明行、已退出 pid 得 `NoSuchProcess` 而非空表；e2e——`init-test` fork 子进程后父读 `/proc/<child>/maps`，判据为「至少一行地址区间 + 无范围说明行 + 子进程退出后再读得说明行」。读者与目标 exec 的并发窗口在 QEMU 探针里无法稳定复现，**不假装能测**：以静态写点对账腿 + `SAFETY` 论证兜底，台账如实记这一点。
  - 明确不做：`/proc/<pid>/statm`（全树无 RSS 记账，只能编数）、`maps` 的文件路径列（VMA 只存 inode 编号，无路径反查）、`offset` 分块渲染（属 PF-12c，需改 `offset` 语义与稳定行边界）。
  - 实装：
    - 前置改造：`replace_user_space` 的换表写收进 `PROCESS_TABLE.with_process(pid, |p| p.mm.store(new_mm, Release))` —— 只这一处原子写入锁，`mm_release(old_mm)`、`release_file_mappings`、`destroy_user_page_table` 全部留在锁外（进锁即 7→3 降序）。形状锁 `mm_refcount_lifecycle_test` 同步改判「换表写必须在进程表锁内」，实测改前红、改后绿。
    - 读侧：`privileged::proc::proc_mm::vma_snapshot_pid(pid)` 返回 `PidSnapshot::{Gone, NoAddressSpace, Vmas}`；表锁闭包内 `load + mm_retain`，出锁后 `mm::api::vma_snapshot_of(mm)` 渲染再 `mm_release`，两段临界区不嵌套。位置按 F3 拆开：`pid → mm` 归 proc、`mm → VMA` 归 mm，避免 `mm` 反向引用进程表形成环（首版写在 `mm::api` 里，耦合审计当场判「基线外新增环」）。
    - 渲染：`read_process_maps` 三态分别渲染（「进程已退出」/「该进程无用户地址空间」/真实快照），删掉 PF-12 的「仅采集当前进程」说明行；`PID_SUB_MAPS = 7` 与 0444 不变。
    - 写点对账腿：新增 `scripts/mm_swap_points.json` + `scripts/audit_mm_swap_points.py`，接进 `AUDIT_REQUIRED_LEGS`（18 → 19）。判据是「文件 × 类别」计数的双向对账：未登记写点 / 计数漂移 / 理由为空 / 清单里的点消失 四种形态都红，清单缺失或扫描面为 0 走 fail-closed；`--update-baseline` 是唯一写入口，且只补空 reason，逼登记人写清「这个写点为什么安全」。首跑 18 处写点 / 扫描 733 个文件。
    - 测试：内核单测 3 条（表外 pid → `Gone`；有进程无 mm → `NoAddressSpace`；带真实 VMA 的 mock 进程 → `Vmas` 且 `ref_count` 调用前后相等）；host 3 条（节点号/权限不变、跨进程读到**目标进程自己的**区间、无 mm 走说明行而非空表）；e2e `init-test` 用管道握手 fork 子进程（子进程阻塞在读端，父进程读完 maps 才写一字节放行，避免「读到一半子进程恰好退出」把判据随机翻成 `NoSuchProcess`），判据为「列口径声明 + 首行地址区间」，回收后再 `open` 得 `ENOENT`（`/proc/<pid>` 目录随进程摘除；与 Linux `proc_pid_lookup` 同口径），`Gone` 分支属 open→read 之间的竞态、端到端不稳定复现，交由内核单测覆盖。
    - 负控制：①删掉配对 `mm_release` → `ref_count` 单测红；②把 `NoAddressSpace` 并成 `Gone` → 三态区分单测红；③说明行退化成空表 → host 用例红；④对账腿三形态（新增未登记写点 / 清单计数改错 / reason 清空）各自真红并各自点名。
  - 实装后记下的三条边界：
    - **「进程已退出仍能读最后一眼 maps」做不到**：单一 `ref_count` 归零即 `Box::from_raw`，没有 Linux 的 `mm_users` / `mm_count` 二分（Linux 靠它做到「先 `exit_mmap` 拆映射、结构留给 /proc 读者」）。要支持得先引入两段生命周期，属后续立项。
    - **fd 级钉住未做**：Linux 在 `proc_maps_open` 走 `proc_mem_open` 时就把 mm 钉住，同一 fd 全程面对同一个地址空间；我们每次 `read` 按 `offset` 全量重渲染（PF-12 口径），跨 exec 前后两次 read 可能来自不同 mm。对齐 Linux 不需要改架构，把 retain/release 挂到 `ProcfsInode`（open 取、close 放）即可 —— 记为 PF-12c 候选（**已由 PF-12c 关闭**）。
    - **per-task `mm_lock` 已否决**：Linux 的 `task_lock` 是 per-task 的，粒度比全局进程表细；Edgine 若给 `Process` 加一把 level-9 的 `mm_lock`，读侧要多取一次锁、`lock_class_order.json` 多一类、`lock_order_static` 多一个点，而 exec 本来就要碰进程表（`with_process_mut` 换信号表），省不下来这笔，按 §11.3 维持复用进程表锁。
  - 状态：[X]

- **PF-12c：fd 级钉住地址空间（maps · open 取 / close 放）**
  - 描述：对齐 Linux `proc_maps_open` → `proc_mem_open` 的语义——`open("/proc/<pid>/maps")` 时就把目标 `MmStruct` 钉住，同一个 fd 的每次 `read` 面对同一份地址空间。PF-12b 每次 `read` 按 pid 重新解析，目标 exec 换表后同一个 fd 会换到新 mm：这不是 Linux 口径，也让「读一半、目标 exec、接着读」拼出跨地址空间的假快照。
  - 方案：新增 `privileged::proc::proc_mm::{PinnedMm, MmPin, pin_mm}`。`pin_mm(pid)` 在 `PROCESS_TABLE` 锁内 `load + mm_retain`（与 PF-12b 同一互斥论证：exec 换表的 `store` 在同一把锁内），返回三态 `Gone` / `NoAddressSpace` / `Pinned`；`PinnedMm` 持一份引用，`snapshot()` 读 VMA，`Drop` 里 `mm_release` 注销，构造器只有 `pin_mm` 一处且不实现 `Clone`（保证唯一注销点）。`vma_snapshot_pid` 改为 `pin_mm` 的薄包装，单次快照与 fd 级钉住共用同一段取指针逻辑。`ProcfsInode` 新增 `maps_pin: Option<PinnedMm>`，只在 `PidFile{sub=7}` 上填；`read` 侧先看 `maps_pin`，有则渲染钉住的那一份，无则退回按 pid 重新解析的老路径。渲染口径抽成 `ProcfsData::render_process_maps(snapshot, buf)`，`read_process_maps(pid, buf)` 退化成「取快照 + 调它」——三态说明行、表头、截断标记仍只有一份实现。
  - 锁：**新增取锁点 0 个**。`pin_mm` 复用 PF-12b 在同一把表锁内的那次 load + 原子自增，闭包内不分配、不取内层锁，故 `scripts/lock_class_order.json` 与 `scripts/lock_order_static.baseline.json` 都不动。`mm` 写点对账腿因新增单测夹具从 18 处涨到 19 处（`store` 7 → 8），用 `--update-baseline` 重铸后人工改写该条 reason（原来只描述一条单测，现在是两条）。
  - 测试：内核单测 2 条（钉住期间 `ref_count` 必须 +1、释放后回到原值；钉住面与快照面三态一致）；host 1 条（打开 `maps` 后把目标 `Process::mm` 换成空 mm 并注销旧 mm 的进程侧引用，同一个 inode 再读仍必须看到旧区间）。
  - 负控制：把 `maps_pin` 临时改成 `None`（等于回到 PF-12b 口径），该 host 用例立刻红——换表后只剩表头、旧区间消失；恢复后绿。判别力来自「两侧都返回成功，只内容不同」，不靠 panic。
  - 边界：只钉 `maps`，其余 pid 节点仍按 pid 每次解析——钉住会把 `MmStruct` 的生命周期拉长到 fd 关闭，没必要为 `status` / `cmdline` 这点收益付代价。inode 号还原路径（`new_unattributed`）不钉：那条路径没有打开主体，也没有 fd 生命周期可挂。钉住期间目标被 exec 时，钉住的那份 mm 已 `exit_mmap` 拆空，读出来是「表头 + 零行」——这是该地址空间的真实读数，不是三态说明行。
  - 编号说明：PF-12 收尾时把「`offset` 分块渲染 + 稳定行边界」也写作「属 PF-12c」；本轮 PF-12c 取的是 PF-12b 末尾登记的 fd 级钉住，`offset` 语义改造另立 **PF-12d**（未开始）。
  - 状态：[X]

- **PF-12d：maps 的 offset 语义（流式窗口渲染）**
  - 描述：`maps` 的长度由目标进程的 VMA 数量决定，是全树唯一没有上限的 procfs 文档。此前 `read` 走的是「把整份文档渲染进 `PROCFS_READ_MAX = 64 KiB` 的 scratch，再按 `offset` 切片」——于是第 64 KiB 之后的内容不是「读得慢」而是**不可达**（上一版用一行截断标记顶替，读者拿到的是一份自称截断的读数）。本批改语义：`read(offset, buf)` 直接产出文档的 `[offset, offset+buf.len())` 字节窗口，文档多长都只占本次缓冲，不再有总长上限，也不再需要截断标记。
  - 方案：`write_maps_lines` 换成 `write_maps_window(vmas, offset, buf)`，配一个 `copy_window(src, skip, buf, pos) -> bool` 字节窗口原语（`skip` = 本段还要跳过的字节数，返回值 = 缓冲已写满）。`render_process_maps` 增加 `offset` 参数，**三态说明行也走同一原语**——否则 `read` 到 `offset > 0` 会把说明行反复吐出来，读者永远等不到 EOF。`ProcfsInode::read` 在 `PROCFS_READ_MAX` 检查**之前**分流：`maps_pin` 有值走钉住那份，否则 `maps_pid_of(node)` 命中就按 pid 重新解析一次，两者都直接调 `render_process_maps`，不经 scratch。`maps_pid_of` 同时被 `pin_maps` 复用——「哪个子项是 maps」只写一处。
  - offset 语义（本批契约）：文档是「表头 + 每行一条 VMA」的确定性字节流，`read(offset, buf)` 返回其中 `[offset, offset+len)`；落在行中间就从该行对应字节续写。**相邻两次读拼起来必须逐字节等于一次性渲染的全文**——不丢字节、不重复、不重排。这不是实现细节，是 `pread` 可用的前提（`dd bs=7` 这类非对齐读者也不能丢字节）。
  - 代价与不做：定位偏移只能逐行量长度（行宽随 label 与 inode 位数变化，没有定长格式），故单次读是 `O(offset 之前的行数 + 本次字节数)`。**不做**「inode 上缓存游标」：`Inode::read` 拿 `&self`，缓存要么加锁、要么改成 `&mut self`，与本项目「同一 fd 的两次读互不影响」的读契约冲突，也会让 `pread` 与顺序读共享可变状态。**不做**「按行跳转」语义（要求 `offset` 必为行首）：那会让 7 字节一读的读者永远读不到第二行。
  - 稳定行边界的真实含义：只要目标进程的 VMA 表不变，任意分块、任意顺序的读都拼出同一份文本。VMA 表在两次读之间增删仍会让 `offset` 错位（行数与行长都变了）——Linux 用「按 VMA 下标续读」规避字节错位，代价是 `pread` 不可用；本工程选字节流，把这条写成已知边界，不假装原子。
  - 测试：内核单测改写 6 条（列宽/位映射逐字节钉死不变；单行长度上限；**任意分块拼接等于全文**，块长 1/3/7/16/64/4096；**行中间续读**逐字节等于全文对应位置且不退回行首；**1600 条 VMA（约 72 KiB）整份可达**——总长 > 64 KiB、行数 = 表头 + 1600、末条地址在场、无截断标记；空正文任意 `offset` 返回 0）。host 新增 `maps_document_beyond_read_cap_is_fully_reachable`：1600 条映射的 mock 进程按 4 KiB 一块读完，断言 > 64 KiB、无 `# 截断`、行数 1601；再在 `offset = 70_000` 处读 128 字节，断言逐字节等于全文对应位置、同一 `offset` 两次读结果一致。
  - 负控制（实测红）：①把 `offset >= PROCFS_READ_MAX ⇒ 0` 移回 maps 分支之前（恢复旧口径）→ host 用例红，读数「实际 65536 字节」正是旧上限；②在 `write_maps_window` 里按 `PROCFS_READ_MAX` 截断正文 → 内核单测红，行数 `1458 ≠ 1601`。两处复原后 1656 passed。
  - 边界：不再有总长上限，但单次读仍受调用方缓冲限制（属正常部分读）；`stat` 的 size 仍是 0（procfs 不报文档长度，与 Linux 同形）；三态说明行各自是一份完整文档，`offset` 超过其长度返回 0；`PROCFS_READ_MAX` 现在只约束**定长文档**（status / cmdline / mounts 等），注释已同步。
  - 状态：[X]

- **PF-13：`/proc/<pid>` 统一访问判据（PTRACE_MODE_READ 的等价物）**
  - 描述：PF-4 是按「这条会不会泄露」逐项权衡，只把 `cmdline` / `fd` 上了门 —— `status` / `stat` / `comm` / `limits` / `maps` 谁都能读任意 pid。同一个 `/proc/<pid>` 目录下不同文件不同门，且被漏掉的那几项里 `maps` 恰恰泄露面最大（直接给出目标的地址空间布局，等于抹掉 ASLR 的收益）。本批改成**整目录一套门**，对齐 Linux 在 `proc_pid_permission` 里统一走 `ptrace_may_access(PTRACE_MODE_READ_FSCREDS)` 的形状。
  - 判据：`can_read_pid_entry(pid, reader) = is_system_privileged(reader) || (pwm(target) != 0 && pwm(target) == reader)`。三条理由：①本工程没有 ptrace、没有 `dumpable`、也没有 `CAP_SYS_PTRACE`，可选维度只有「主体相同」与「特权级」；②`pwm(target) != 0` 这条不能省——省掉它等于让所有未登记主体互相可读，门就没了；③不复用 `authorize::decide(FS_CAP_READ)`：默认用户本就持有该能力，会把跨主体读取误判为允许（PF-4 已量过这条）。
  - 接线：`is_sensitive_sub` 删除，`sensitive_denied` 改名 `pid_entry_denied`（判据不再看 `sub`），`can_read_sensitive` 改名 `can_read_pid_entry`。三个调用点自动跟随：`Inode::read`（句柄换主体时重新判，不能只判 open 一次）、`fs_open`（异主体连句柄都拿不到）、PID 目录 `readdir` 的 `fd` 可见性。`pread` 走 `read`，无需单独改。
  - 列表口径**不变**：PID 目录仍只对无权主体隐藏 `fd`，其余名字照列。名字是元数据（Linux 也整排列出），把「列表」和「读内容」混成一套判据会让 `ls /proc/<pid>` 变成空目录，读者会误判「这个进程什么都没有」，比 EPERM 更糟。`fd` 单独隐藏是 PF-4 的既有选择（数字索引暴露「开了几个文件」），本批不动。
  - `stat` 不受门约束：元数据（uid/gid/mode/节点号）与「能不能读内容」是两件事，Linux 的 `/proc/<pid>` 目录 stat 也是人人可看；`fs_stat` 保持原口径，只是 uid/gid 仍按目标主体解析。
  - 测试：新增 `host-tests/tests/procfs_vfs_pf13_test.rs` 4 例——①**矩阵**：七个子项 × 三类主体（异主体 EPERM / 同主体放行 / 特权放行）；②目标主体未登记（`pwm == 0`）时任意非 0 主体被拒、特权放行；③**特权主体开的句柄被异主体读**必须 EPERM（句柄换主体要重判，`maps` 单列）；④列表口径不变（异主体看到 6 个名字、看不到 `fd`，目录本身可开）。同步改 PF-4 三处旧断言（`status` / `stat` / `comm` 由「异主体可读」改为 EPERM）与 PF-7 一处（异主体写 `comm` 从「open 成功、write 才 EPERM」改为 open 即 EPERM；`write_comm` 自身那道检查保留为纵深防线，inode 号还原路径没有 open 阶段仍要靠它）。
  - 负控制（实测红）：把 `pid_entry_denied` 临时改回 PF-4 白名单（`!matches!(sub, CMDLINE | FD)` 直接放行），PF-13 矩阵三条红——`status：异主体必须 EPERM` 的读数是 `left: None / right: Some(PermissionDenied)`；列表口径那条**正确地仍绿**（它不该受判据收紧影响）。复原后 4/4 绿。
  - 边界：`pwm == 0` 既是「未登记」也是「特权级 0」，于是「同主体」在 `pwm == 0` 双方之间不可区分——这与现有 PWM 模型一致（`init` 就是以 `pwm = 0` 创建），不是本批引入的语义；真正的多用户主体（`pwm != 0`）走同主体或特权两条路。e2e 探针不受影响：`init-test` 的 `pidmaps` 读的是自己 fork 的子进程，子进程 `store_pwm(parent)` 继承同一主体。
  - 状态：[X]

- **PF-14：`decode_pid_node_id` 的子项边界（`maps` 的 inode 号还原失效）**
  - 描述：动态节点号 `0x8000_0000 | (pid << 4) | sub` 只有 `fs_resolve_path` 这一半是通的；反向的 `fs_resolve_inode` 走 `decode_pid_node_id`，其子项边界写成 `sub > PID_SUB_LIMITS`（`PID_SUB_LIMITS = 6`），而 `PID_SUB_MAPS = 7`。于是 `/proc/<pid>/maps` 的节点号**不能由 inode 号还原**——同一类缺陷 PF-4 已在 `sub = 0` 上修过一次（当时边界漏了目录本身），PF-12 加 `maps = 7` 时没有同步边界。
  - 实测（PF-13 期间探测，非测试用例）：`fs_resolve_inode(0x8000_0000 | pid<<4 | 7, 0)` 返回 `None`，`… | 1`（status）返回 `Some`。
  - 性质：**fail-closed**，不是权限门绕过——还原不出来就按不存在处理（`ENOENT`），不会读出错数据。但它意味着「句柄已开 → 记下 inode 号 → 事后按号还原」这条路对 `maps` 不通，`pread_inode` 一类按号访问拿不到 `maps`；同时也说明这张表在新增子项时没有定义性约束，容易再一次漏改。
  - 方案（实做）：新增 `PID_SUB_MAX = low_u8_from_usize(PID_SUB_NAMES.len())`（子项编号从 1 起、按表顺序一一对应，故上界就是表长；草稿里写的 `len() - 1` 是差一错误——`status` 的 sub 是 1 不是 0，0 留给 PID 目录本身；`TryFrom` 在 const 上下文未稳定，故走 `functions::intcast` 的位级助手而不是 `as u8`——后者会被 clippy pedantic `cast_possible_truncation` 拦下，首跑实测红），`decode_pid_node_id` 的边界从 `sub > PID_SUB_LIMITS`（= 6，`limits` 的子项号）改为 `sub > PID_SUB_MAX`（= 7）。`PID_SUB_LIMITS` 仍是 `limits` 的子项号（`pid_sub_for_name` 在用），不再兼职上界；`decode_pid_node_id` 的 doctext 把 `1..=6` 同步为 `1..=PID_SUB_MAX`。新增 `host-tests/tests/procfs_vfs_pf14_test.rs` 一条表驱动形状锁：条目名从 PID 目录真实 `readdir`（特权主体，含 `fd`）读取，逐个断言 `fs_resolve_path` 给出的节点号等于 `0x8000_0000 | pid << 4 | sub`（sub = 序号 + 1）、能由 `fs_resolve_inode` 还原且往返后节点号一致、`fs_pread_inode` 成功；目录本身（`sub = 0`）同样验一遍。新增子项时只要在表里加名，这条自动覆盖，不再依赖手抄子项清单。
  - 负控制（缺陷存在时实测红）：先写用例、代码未改时跑 → `2/maps: 路径解析出的节点号 0x80000027 必须能由 fs_resolve_inode 还原`，`1 failed`；只改边界后同一条 `1 passed`。
  - 边界：本批只修「节点号还原」这一处边界。`maps` 经 `fs_resolve_inode` 还原出的 inode 是 `new_unattributed`（`subject: None`、`maps_pin: None`）：读时按当前 `pwm` 走 PF-13 统一门，并按 pid 重新取快照（PF-12c 的「inode 号还原路径不钉」口径不变）。
  - 门槛读数：build 6/0；audit full 137 ✓ / 0 ✗（腿 19/19、未执行 0、QEMU 2/2、UEFI 90s 上限）；test-host 267 binary / 1920 passed（+1 binary / +1 用例）；test-kernel-host 1656 passed；rustdoc 双架构 exit 0；doc_paths OK（27 份）。
  - 状态：[X]

- **PF-15：`/proc/<pid>/maps` 退出后读最后一眼（已打开的 fd 自足，甲案）**
  - 描述：PF-12c 的 `PinnedMm` 已让 `MmStruct` 与 VMA 容器在目标回收后存活到 fd 关闭，但两条口子把读路径堵死：①`ProcfsInode::read` 开头统一 `ensure_alive()`，目标一从进程表摘除就返回 `NoSuchProcess`；②PF-13 的 `pid_entry_denied` 每次 `read` 按目标**当前** pwm 重判，回收后 `process_get_pwm(pid)` 拿不到主体，非特权读者一律 `PermissionDenied`。结果是「open 成功 → 目标回收 → 同一个 fd 再读」读回错误，钉住只保住了对象、没保住可读性。
  - 方案（甲案：只改读路径，不做 `mm_users`/`mm_count` 两段生命周期）：`PinnedMm` 在 `pin_mm` 的同一次进程表锁闭包里一并捕获目标主体 `owner_pwm`（`owner_pwm()` 访问器，零新增锁边）；`ProcfsInode::read` 对 `maps_pin` 有值的句柄跳过 `ensure_alive()`（pin 本身就是存活性依据），权限改由 `pinned_maps_denied` 判：目标仍在且 `generation_alive()`（`create_time` 一致）时沿用 PF-13 的 `can_read_pid_entry` 口径；目标已不在表或 PID 已被复用（代际不同）时按捕获的 `owner_pwm` 判——系统特权级放行，非特权要求 `captured_pwm != 0 && reader == captured_pwm`（目标未登记主体时不回落全员可读）。`ensure_alive` 拆出 `generation_alive` 复用，非 pinned 的 `maps` 与其余子项（status/cmdline/...）的读路径与错误码完全不变；`MmStruct`、`Process::drop`、锁序清单、`scripts/mm_swap_points.json` 均未动。
  - 测试：新增 `host-tests/tests/procfs_vfs_pf15_test.rs` 4 例——①回收后同一已打开 `maps` 句柄仍读打开时钉住的 VMA 区间、不出现三态说明行，且回收后新 open 返回 `FileNotFound`；②回收后按捕获主体重判：同主体可读、异主体 `PermissionDenied`、系统特权可读，捕获主体为 0 时非特权仍拒；③zombie 窗口（进程仍在表）的新 open 照旧可读；④非 `maps` 子项（`status`）已打开句柄在回收后仍 `NoSuchProcess`（不扩大放宽面）。
  - 负控制（实测红）：先写用例、读路径未改时跑 `procfs_vfs_pf15_test` → 3 failed / 1 passed——`pinned_maps_reads_last_snapshot_after_target_reaped` 读数 `NoSuchProcess`，`pinned_maps_after_reap_rechecks_against_captured_subject` 同主体读取被拒，`zombie_window_new_open_still_reads_maps` 收割后读失败，`non_maps_fd_still_fails_after_reap` 正确保持绿（它不该受放宽影响）。改后 4/4 绿。
  - 边界：①zombie 窗口新 open 照旧可读是刻意保留的调试窗口；「拒绝并连带收割僵尸」不做（收割权属父进程，会破坏 wait4/SIGCHLD 语义，读路径不得有副作用），僵尸长期挂 mm 的资源回收作为观察项登记台账；②`create_time == 0`（内核线程 / host 夹具）代际判定退化为「仍在表」，PID 复用识别只在有 `USER_PROC_MANAGER` 创建时间的用户进程上生效（沿用 PF-3 边界）；③只放宽已钉住 `maps` 的 `read`；`stat` 等其余操作仍按原代际门；inode 号还原路径（`new_unattributed`，无 pin）不享受，仍按当前 pwm 走 PF-13 门；④未改 e2e 探针：`init-test` 的 `pidmaps` 现有断言（fork 子进程读 maps、收割后新 open ENOENT）照旧，本轮不新增「同 fd 收割后再读」的 QEMU 探针（语义由 host 4 例覆盖）。
  - 门槛读数：build 6/0；audit full 137 ✓ / 0 ✗（腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、UEFI 90s 上限；首轮在 host-tests clippy 被 `redundant_closure_for_method_calls` 拦下，改方法引用后整轮重跑）；test-host 268 binary / 1924 passed（+1 binary / +4 用例）；test-kernel-host 1656 passed；rustdoc 双架构 exit 0；doc_paths OK（27 份）。
  - 状态：[X]

### 待办

- **PF-1 收口记录**
  - 描述：新增 `src/kernel/functions/fs/procfs_vfs.rs`，实现 `ProcFs` / `ProcfsInode` 与 11 项 PF-1 静态节点表；`FsType` 增加 `ProcFs`，注册表登记为第 8 个后端。PF-1 的 `/sys`、`/fs` 只到一级空目录，子项与 `sys/cpu` 等条目留 PF-2；PID 条目留 PF-3。
  - 方案：`fs_mount` 首次填遗留条目表并置幂等标记，重复挂载不清表；`fs_open` / `fs_stat` 未挂载返回 `NotInitialized`；`Inode::read` 按 `offset` 切片，零长度直接返回 0；`stat` 使用固定节点号与只读权限位。新增内核单测、host-tests 适配层测试与真实 `vfs_mount_safe` 挂载链测试；七门槛全绿。
  - 状态：[X]

- **PF-2 收口记录**
  - 描述：`STATIC_NODES` 从 11 项扩到 20 项，补齐 `/sys/klog`、`/sys/cpu`、`/sys/memory`、`/sys/config`、`/sys/config.json`、`/sys/klog/sinks`、`/sys/klog/sinks.json`、`/fs/dcache`、`/fs/egfs`；`ProcfsEntry` 增加 `parent`，条目名改为单段，`ProcfsData::readdir(parent, index)` 只枚举直接子项。静态表容量用编译期断言约束在 `PROCFS_MAX_ENTRIES` 内。
  - 方案：`read_mounts` 改为遍历 `VFS_MANAGER.mounts`；`VfsMount` 未建模 options 时写 `-`，不复制 Linux 默认 `rw,nosuid,...`。`read_version` 使用构建期 `CARGO_PKG_VERSION` 与目标架构，不再写死 rustc/日期；`read_cpuinfo` 按目标架构分栏，删除 family/model/stepping/flags 等硬编码；`read_uptime` 只输出已采集的 uptime 并标注 idle 未采集；`read_stat` 删除整排伪 0，RTC 可用时输出真实 btime，否则标注未采集；`read_sys_cpu` 的 fallback 去掉 x86_64 硬编码；进程读取的裸 `-1` 改为 `NoSuchProcess`。新增 2 个 `procfs_core` 单测（父子树、挂载表渲染）与 `procfs_vfs_pf2_test.rs` 的 7 个 host 用例；更新 PF-1 的 `/sys` 预期和 `procfs_test.rs` 的真实渲染断言。`read_mounts` 在 `procfs_core` 新增 1 个 VFS 挂载表取锁点，已按 `audit_deadlock_matrix` 要求登记到 `scripts/lock_order_static.baseline.json`；PF-5 又在该路径前读取当前进程根快照（`current_root_string`），两次取锁先后独立、不嵌套，`audit full` 重跑未新增未登记锁边。七门槛全绿，PF-5 的生产 `/proc` 挂载与用户态 e2e 仍未开始。
  - 状态：[X]

- **PF-3 收口记录**
  - 描述：`ProcfsNodeRef` 引入动态节点（`PidDir` / `PidFile`），`/proc/<pid>` 与 `status` / `cmdline` / `stat` / `fd` 按进程表实时生成，进程退出后从根目录消失；`ProcfsInode` 增加 `create_time`，打开时捕获代际，后续 `read` / `readdir` / `stat` 与当前值比对，进程退出或 PID 复用返回 `NoSuchProcess`；根目录 `readdir` 先返回当前静态子项（PF-11 后 13 项），再追加一次 `proc_scan_pids` 快照；删除 `add_process` / `remove_process` 及代理。
  - 方案：`proc_ops::proc_scan_pids` 用一次 `ProcessTable::scan_into` 取有界 PID 快照，不按 PID 循环取表锁、不泄露 `Process` 指针；动态节点号沿用 `0x8000_0000 | (pid << 4) | sub`；`status` 的 State / Uid / Gid / Tgid / PPid / Groups 与 `current` 的 PID / 进程名真实化，`status` 与 `stat` 共用 `process_state_label` 同一状态口径；`create_time == 0` 的内核线程 / host 夹具退化为存在性检查，PID 复用识别只覆盖有 `USER_PROC_MANAGER` 创建时间的用户进程，已在代码与计划中标注边界。新增 `host-tests/tests/procfs_vfs_pf3_test.rs` 3 个用例与内核单测 `dynamic_generation_mismatch_is_rejected`；`console_tty_stop_state_test.rs` 状态字符形状锁改锚定 `process_state_label`。`procfs_core::read_current` 新增 1 个进程名取锁点，已登记死锁基线（未分类 888 / 已分类 530 / 取锁点 1418，`procfs_core.rs::name: 4`）。七门槛：双架构构建 6/6、host 测试 1890 通过 0 失败、内核 host 单测 842 + 771 通过 0 失败、`audit full` `AUDIT_RC=0`（含 QEMU 2/2 与 VT/P1 腿）、双架构 rustdoc 通过。`Vm*` / `FDSize` / `SigQ` 等字段仍为写死值，权限门留 PF-4。
  - 状态：[X]

- **PF-4 收口记录**
  - 描述：`ProcfsInode` 保存打开主体，`cmdline` / `fd` 在 `fs_open`、`Inode::read`、`fs_pread_inode` 三个入口做“同主体或系统特权”判定，异主体返回 `PermissionDenied`；PID 目录 `readdir` 对无权主体不列出 `fd`；经 inode 号还原的 inode 拿不到打开主体，按 `None` 失败关闭；`stat` 的动态节点 `owner_pwm` / uid / gid 取目标进程主体，静态节点保持内核所有；`chmod` / `chown` 统一 `ReadOnlyFilesystem`。
  - 方案：复用 `authorize::is_system_privileged` 与 `subject::uid_of` / `gid_of`，不调用 `authorize::decide(FS_CAP_READ)`（默认用户持有该能力，会把跨主体读取误判为允许）；目标主体经 `process_get_pwm` 读取，取不到或双方都是未登记主体时拒绝，不回落“全员可读”。顺带修复 `decode_pid_node_id` 不接受 `sub=0` 的缺陷：此前 `/proc/<pid>` 目录节点号能由 `fs_resolve_path` 返回，却无法由 `fs_resolve_inode` 还原。新增 `host-tests/tests/procfs_vfs_pf4_test.rs` 4 个用例，并在 PF-3 解析用例补目录 inode 还原断言。七门槛：双架构构建 6/6、host 测试 1894 通过 0 失败、内核 host 单测 842 + 771 通过 0 失败、`audit full` `AUDIT2_RC=0`、独立 QEMU 2/2、双架构 rustdoc 通过。UEFI 腿在本机默认 40s 等待上限下两次超时（用户态探针尚未跑到 `[SCHED] SNAP END`），最终以 `UEFI_BOOT_TIMEOUT=90` 重跑完整审计通过；只放宽等待上限，判据未改。
  - 状态：[X]
  - 后续：本条的 `cmdline` / `fd` 白名单口径已被 **PF-13** 取代（`/proc/<pid>/*` 统一判据），上面「只门这两项、`status` / `stat` / `comm` 公开」的描述是当时状态，勿据本条推断当前权限面；`stat` 不受门约束、`fd` 在列表里单独隐藏这两点仍沿用。

- **PF-5 收口记录**
  - 描述：`init-common` 新增生产 `proc_mount()`，在 `switch_root_probe()` / `dev_mount()` 之后 `mkdir("/proc")`、`mount("procfs","/proc")` 并自证打开 `/proc/version`，失败打印固定 `[PROCFS] FAIL` 后继续；生产 `init` 与 `init-test` 都在 `/dev` 之后、标准流安装之前调用它。`init-test` 在 `install_stdio()` 之后新增无条件 `procfs_probe()`：直接经 `fs_open`/`fs_readdir`/`fs_read` 枚举 `/proc`，读取 `version` / `cpuinfo` / `mounts`，读取当前 PID 的 `status`（校验 `Name:`/`State:`/`Tgid:`/`Uid:`/`Gid:` 字段与真实 `Pid:`）、`cmdline`（校验 NUL 结尾）与 `fd`（校验 0/1/2），并做写 `version` 得 EROFS、打开不存在条目得 ENOENT 两条负控制。
  - 方案：`procfs_probe()` 不依赖 busybox，只用 `userlib` syscall 封装；结果行走 `LineWriter` 单次写，固定 `[PROCFS] PASS` / `[PROCFS] FAIL` 前缀。`scripts/qemu_boot_test.sh` 双架构把“挂载自证 PASS + 探针 PASS + 无 FAIL”纳入 fail-closed，避免只启动不验证；`x86_64_ahci_qd_boot_test.sh devmnt` 与 `aarch64_egfs_disk_boot_test.sh` 把生产 init 的 `[PROCFS] PASS` 纳入首启/二启/无盘三相判据。e2e 同时抓到并修掉一个真实语义问题：切根后挂载表按真实路径登记（`/disk/proc`），`/proc/mounts` 原样输出会把宿主根路径泄露给用户；`read_mounts` 现按当前进程根前缀归一为视图路径（`/proc`），并新增 `render_mounts_strips_current_root_prefix` 单测。e2e 实测启动期 bootstrap 进程由 ELF 装载器创建、`name` 为空（PF-3 只真实化有创建时间的用户进程），PF-5 收口时探针只校验 `Name:` 字段形状与真实 PID；该边界已由 PF-6 的 comm 生命周期补齐，探针现钉 `Name:\tinit-test`。七门槛：双架构构建 6/6、host 测试 1894 通过 0 失败、内核 host 单测 843 + 771 通过 0 失败、独立 QEMU 2/2（双架构 `[PROCFS] PASS` 均纳入 fail-closed）、`audit full` `AUDIT4_RC=0`（UEFI 等待上限 90s，判据未改；含 x86_64 生产腿与 aarch64 EGFS 三相生产腿）、双架构 rustdoc 通过。
  - 状态：[X]

- **PF-6 收口记录（comm 生命周期）**
  - 描述：进程 `comm` 此前只在 `prctl(PR_SET_NAME)` 时写入；ELF 装载器创建进程时 `Process::name` 恒为空，`execve` 成功后也不更新，导致 `/proc/<pid>/status` 的 `Name:` 为空、`cmdline` 只剩一个 NUL。本批按 Linux 语义补齐 comm 生命周期：装载与 exec 取可执行路径 basename，`PR_SET_NAME` 覆盖，三处共用 15 字节折叠规则。
  - 方案：新增 `functions/proc/comm.rs`（纯字符串折叠单源）：`sanitize_comm` 遇 NUL 截止、按 UTF-8 字符边界截到 15 字节；`comm_from_path` 取最后一个 `/` 后的 basename。`privileged::proc::api::user_proc_set_name` 只做进程表写入。`load_init_elf` 在进入用户态前按装载路径设置 PID1 的 comm；`execve` 成功返回后按实际装载文件设置当前 PID 的 comm（wasm 取 `/bin/wasmrun` 而非模块路径）；`PR_SET_NAME` 改用同一折叠函数，不再把 NUL 存进 `Process::name`。`user_proc_set_name` 在进程表→`name` 上新增 1 个取锁点，已按 `audit_deadlock_matrix` 登记到 `scripts/lock_order_static.baseline.json`；该路径只取进程表后取单个字段锁，不嵌套其他锁。新增 `comm` 单测 3 例；`init-test` 的 `/proc/<pid>/status` 探针从“只验字段形状”升级为钉 `Name:\tinit-test`。七门槛：双架构构建 6/6、host 测试 1894 通过 0 失败、内核 host 单测 12 + 846 + 771 通过 0 失败、独立 QEMU 2/2（双架构 `[PROCFS]` 探针含 `Name:\tinit-test` 钉值）、`audit full` `AUDIT3_RC=0`、双架构 rustdoc 通过。
  - 状态：[X]

- **PF-7 收口记录（写模型白名单）**
  - 描述：procfs 从“整体只读”收敛为“默认只读 + 节点级写白名单”。本批只开三个有真实后端的节点：`/proc/<pid>/comm` 写目标进程 `Process::name`，`/proc/sys/kernel/hostname` / `domainname` 写当前进程 UTS namespace。`/sys/kernel` 目录（节点号 32）与两个 0644 文件（33/34）加入静态树，静态表从 20 项扩到 23 项；`comm` 为动态子项 `sub=5`，PID 目录枚举会列出它，但 `fd` 仍只对有权限主体可见。
  - 方案：不给 `ProcfsNode` 增加 `writable` 字段，改用 `WRITABLE_STATIC_KEYS` 按 `read_key` 匹配，避免 20 多个 `node(...)` 构造点逐个改动且漏改。新增 `functions/fs/procfs_write.rs`：`write_comm` 按 Linux 语义“单次写入含换行最多 15 字节、去掉末尾一个 `\n`、同主体或系统特权”，超长返回 `EINVAL`；`write_uts_name` 复用 `authorize::require_uts_setname` 的 SYSTEM 域 `CAP_UTS_SETNAME` 门，去换行后最多 64 字节，经 `uts_current()` 写 `set_nodename` / `set_domainname`。`Inode::write` 按节点分发，`fs_open` 仅对白名单节点放行写意图（`O_TRUNC` 对可写节点按空操作放行，兼容 shell `>`）；`stat` 把可写节点暴露为 0644。读侧新增 `comm` 与两个 UTS 名称（值 + `\n`）。
  - 依赖边界：`comm` 15 字节折叠单源移到 `functions/text.rs`，`proc/comm.rs` 只 re-export，避免 `fs → proc` 与既有的 `proc → fs` 成环；`audit_functions_boundary.py` 登记 `fs → text` / `proc → text` 两条合理边。`procfs_write` 的 `name` 与 `procfs_core` 的 `comm` 读共新增 2 个取锁点，锁基线更新为未分类 891 / 分类 530 / 取锁点 1421；只取目标进程 `name` 字段锁，不嵌套其他锁。
  - 测试：内核 host 新增 9 例（`text` 2、`procfs_write` 5、`procfs_vfs` 2），覆盖折叠、超长、权限、`O_TRUNC`、写回读与 readdir；host-tests 新增 `procfs_vfs_pf7_test.rs` 2 例，并同步 PF-2 / PF-3 / PF-4 的静态树、子项与权限门期望。`init-test` 的 `procfs_probe` 增加真实读写：写 `comm` 后校验 `/status` 的 `Name` 同步并恢复 `init-test`；写 hostname / domainname 后读回并恢复原值，避免污染后续 `uname` / 网络探针。
  - 七门槛（最终代码）：双架构构建 6/6；host 测试 1896 通过 0 失败；内核 host 单测 12 + 855 + 771 = 1638 通过 0 失败；独立 QEMU 2/2，双架构 `[PROCFS] PASS: ...+writable` 且无 `[PROCFS] FAIL`；`audit full` 退出码 0（UEFI 等待上限 90s，判据未改）；双架构 rustdoc 0 错误。
  - 边界：本批卡住时非白名单节点写、`fs_write` 句柄级入口与显式 `truncate` 仍为 `EROFS`；PF-8 已把“无写 handler”的 errno 从 `EROFS` 对齐到 `EIO`，见下方 PF-8 记录。`sethostname` 系统调用当前仍按 `len > 63` 拒绝，procfs 按 Linux `MAXHOSTNAMELEN` 允许 64，两者待后续对齐（本批未改 syscall 语义）。`Process::name` 是 UTF-8 `String`，非 UTF-8 的 `comm` 写入按替换字符折叠，不保证与 Linux 原始字节完全一致。
  - 状态：[X]

- **PF-8 收口记录（errno 对齐）**
  - 描述：procfs 没有写后端的节点此前统一返回 `EROFS`，把“未实现”误说成只读挂载；`chmod` / `chown` 也误用 `EROFS`。Linux procfs 对无写 handler 的写/截断返回 `EIO`，对 mode/属主修改返回 `EPERM`。本批把这些错误面拆开。
  - 方案：`Inode::write` 对非白名单节点与未知分发返回 `Io`；`Inode::truncate` 对目录先返回 `EISDIR`，对文件（含可写节点）返回 `Io`；`Inode::chmod` / `chown` 返回 `PermissionDenied`。`FileSystem::fs_write` / `fs_truncate` 返回 `Io`，`fs_chmod` / `fs_chown` 返回 `PermissionDenied`。创建、删除、重命名仍保持 `ReadOnlyFilesystem`，不在本批扩大。
  - 测试：内核 host 单测扩展 `read_only_and_error_paths`（Inode 写/truncate EIO、目录 truncate EISDIR、chmod/chown EPERM、fs 级 EIO/EPERM）与 PF-7 可写节点 truncate EIO；新增 `host-tests/tests/procfs_vfs_pf8_test.rs` 2 例，锁住写/截断 EIO 与属性修改 EPERM。PF-1 / PF-4 的旧 `EROFS` 断言同步改为新 errno。
  - 七门槛（最终代码）：双架构构建 `Passed: 6 / Failed: 0`；host 测试 261 个 test binary、累计 1898 通过 0 失败；内核 host 单测 3 个 crate、累计 1638 通过 0 失败；独立 QEMU 2/2；`audit full` `AUDIT_PF8_RC=0`（UEFI 等待上限 90s，判据未改）；双架构 rustdoc 0 错误。
  - 边界：`fs_open` 的写意图仍按 PF-7 口径返回 `EROFS`；Linux 对 0444 节点的 `O_WRONLY` 在普通用户下是 `EACCES`、系统特权主体放行后写入才得 `EIO`。VFS 目前没有按 mode/能力做 open 写判定，另立批次处理，不在本批用 `EIO` 冒充。`ftruncate` syscall 仍把所有负结果折叠成 `EIO`，用户态无法区分具体内核 errno。
  - 状态：[X]

- **PF-9 收口记录（self 与 limits 读覆盖）**
  - 描述：静态树从 23 项扩到 24 项，新增 `/proc/self`（节点号 35，`VfsFileType::Symlink`，权限 `0o120777`）。`readlink("/proc/self")` 返回当前 PID 的十进制文本；`/proc/self/<子项>` 由 `parse_self_path` 在解析阶段替换为当前 PID，复用同一套动态节点检查（含 `create_time` 代际校验）。PID 目录新增 `limits`（`sub=6`），读取目标进程真实 `RlimitTable` 的 16 个资源限制，按 Linux 四列格式输出；`RLIM_INFINITY` 渲染为 `unlimited`。
  - 方案：`ProcfsNodeKind` 增加 `Symlink`；`stat_for` 对符号链接使用 `0o120777`；`Inode::readlink` 与 `FileSystem::fs_readlink` 共用 `current_pid_link`，后者先把 `vfs_readlink` 传入的挂载完整路径经 `VFS_MANAGER.get_relative_path` 归一，再判断 `self`。`read_process_limits` 只取目标进程 `rlimit_table`，不新增第二份限制表；`limits` 不设敏感门，保持 `status` / `stat` 的公开级别。
  - 依赖边界：`fs_readlink` 经 `VFS_MANAGER` 归一挂载路径，未改 VFS 全局 readlink 分发；`/proc/self` 不承诺 VFS 自动跟随符号链接，`open("/proc/self")` 返回链接 inode（对链接 inode 的 `read` 返回 `EISDIR`），常规用法 `open("/proc/self/status")` 由别名解析完成。`/proc/<pid>/limits` 的 16 项按表内真实值输出，但 `RlimitTable` 未建模的语义（如 `RLIMIT_RSS` 的实际 enforcement）仍不冒充已实现。
  - 测试：内核 host 新增 1 例（`pf9_pid_limits_are_rendered_from_real_table`），静态树与根目录断言同步；host-tests 新增 `procfs_vfs_pf9_test.rs` 2 例（self 链接形状、limits 默认表字段）；`init-test` 探针新增 `readlink("/proc/self")==getpid()`、`/proc/self/status` PID、`/proc/self/limits` 的 `Max open files`/`32`/`unlimited` 断言。
  - 七门槛（最终代码）：双架构构建 `Passed: 6 / Failed: 0`；host 测试 262 个 test binary、累计 1900 通过 0 失败；内核 host 单测 12 + 856 + 771 = 1639 通过 0 失败；独立 QEMU 2/2、双架构 `[PROCFS] PASS`；`audit full` 0 失败、因环境缺失未执行腿数 0；双架构 rustdoc 0 link 错误（`make -f Makefile.ci ci-rustdoc`）。
  - 状态：[X]

- **PF-10 收口记录（filesystems 读面）**
  - 描述：静态树从 24 项扩到 25 项，新增 `/proc/filesystems`（节点号 36，只读文件，权限 `0o100444`）。输出直接遍历运行时 `FsRegistry` 的 8 个注册项：ramfs / egfs / devfs / tmpfs / overlay / ext2 / exfat / procfs；`nodev` 标记由 `FsType::is_nodev()` 判定。
  - 方案：`FsRegistry` 增加 `registered_filesystem_names()`，返回固定长度名称快照，不向 procfs 暴露注册表内部锁；`FsType::is_nodev()` 作为 nodev 单源：ramfs / devfs / tmpfs / overlay / procfs 为 true，EGFS / ext2 / exFAT 与 `Unknown` 为 false。`read_filesystems` 不另建名单；注册表未安装时输出 `# filesystem registry not initialized`，不用空文件冒充。
  - 边界：本批只接 `/proc/filesystems`。`/proc/cmdline` 仍缺 boot 层 raw cmdline 持久化（x86 MB1/MB2 与 aarch64 DTB 解析后丢弃原文），`/proc/<pid>/maps` 仍缺目标 PID 的 mm 快照与 `VmaInfo` 路径字段，`/proc/<pid>/statm` 仍缺 shared/text/lib/data/dt 的真实分解；三项均未在本批用 0 或硬编码填充。
  - 测试：host-tests 新增 `procfs_vfs_pf10_test.rs` 1 例，按注册顺序逐行钉死 8 行与 nodev 标记；PF-1 / PF-2 / 内核 `root_readdir_reports_static_children_once` 同步到 25 项 / 12 个根子项；`init-test` 双架构探针增加 `/proc/filesystems` 的 `nodev\tprocfs`、`\tegfs`、`nodev\tramfs` 断言，PASS 行加入 `filesystems`。
  - 七门槛（最终代码）：双架构构建 `Passed: 6 / Failed: 0`；`audit full` `AUDIT_PF10_RC=0`、未执行腿 0，死锁矩阵取锁点 1422 / 已分类 531 / 未分类 891、棘轮与基线持平、违规 0，未接线 R2 0 / R1 0，文档路径 27 份无漂移；host-tests 263 个 test binary、累计 1901 通过 0 失败；内核 host 单测 12 + 856 + 771 = 1639 通过 0 失败；QEMU 双架构 2/2，双架构 `[PROCFS] PASS` 均含 `filesystems`；双架构 rustdoc 0 link 错误。
  - 状态：[X]


- **PF-11 收口记录（引导器命令行读面）**
  - 描述：静态树从 25 项扩到 26 项，新增 `/proc/cmdline`（节点号 37，只读文件，权限 `0o100444`）。内容是引导器真正给出的命令行原文 + 行尾换行，不是从 `InitPath` 反推的字符串。
  - 方案：新增 `src/kernel/privileged/boot/cmdline.rs` —— `BootCmdline` 定长 512 B 快照（NUL 截止、超限截断并置位）+ `OnceLock` 单写发布 + `get()` 区分「未捕获」（`None`）与「空命令行」（`Some(EMPTY)`）。x86 侧把原来的「读一遍只为找 `rdinit=`」改成一次读取同时产出原文与解析结果（`BootCmdlineRead`），MB1 与 MB2 共用；aarch64 侧在 `/chosen/bootargs` 解析处同批留快照，由 `entry` 发布。procfs 的 `read_boot_cmdline` 只消费快照，未捕获时输出 `# boot cmdline not captured by loader`，超限时追加截断说明。
  - 边界：保存上限 512 B 与既有 `CMDLINE_READ_MAX` 同值；超长命令行只保留前缀并显式标注截断，不假装完整。MB2 出现多个 cmdline 标签时，原文取首个标签、`rdinit=` 仍取第一个可解析值（与改动前选择行为一致）。引导路径没有命令行（host 夹具、无 MB 信息、DTB 无 `bootargs`）时 `/proc/cmdline` 明确报告未捕获。
  - 测试：`cmdline` 内联单测 5 例；MB2 内联用例改为同时钉原始字节与 `rdinit` 解析结果，无 `rdinit` 用例钉原文仍完整；host-tests 新增 `procfs_vfs_pf11_test.rs` 1 例（未捕获文案 + 发布后逐字节输出）；PF-1 / PF-2 / 内核 `root_readdir_reports_static_children_once` 同步到 26 项 / 13 个根子项；`init-test` 探针新增 `/proc/cmdline` 断言（含 `rdinit=/bin/init-test`、不含 `not captured`），PASS 行加入 `bootcmdline`。
  - 七门槛（最终代码）：双架构构建 `Passed: 6 / Failed: 0`；`audit full` 20 条腿全过、未执行腿 0，死锁矩阵取锁点 1422 / 已分类 531 / 未分类 891、棘轮与基线持平、违规 0，未接线 R2 0 / R1 0，文档路径 27 份无漂移；host-tests 264 个 test binary、累计 1902 通过 0 失败；内核 host 单测 12 + 856 + 776 = 1644 通过 0 失败；QEMU 双架构 2/2，双架构 `[PROCFS] PASS` 均含 `bootcmdline`，`[BOOT] Boot cmdline` x86_64 21 字节 / aarch64 49 字节；双架构 rustdoc 0 link 错误。
  - 状态：[X]

### 决策记录

- **DECISION-PF-001：静态表与动态 PID 分离**
  - 描述：`PROCFS_MAX_ENTRIES` 只承载静态节点，PID 节点不占表。
  - 方案：静态 26 项（PF-2 时 20 项，PF-7 增 `/sys/kernel` 三项，PF-9 增 `/self` 一项，PF-10 增 `/filesystems` 一项，PF-11 增 `/cmdline` 一项），余量 6；PID 节点按进程表动态生成。这样不把 `MAX_PROCESSES=256` 引入固定表，也不需要在 exit 时清理表槽。
  - 状态：[X]

- **DECISION-PF-002：节点号编码**
  - 描述：静态节点使用 1–37 固定号，动态 PID 节点使用 `0x8000_0000 | (pid << 4) | sub`。
  - 方案：静态节点 1–37 固定号（PF-7 起用到 32–34，PF-9 增加 35 `/self`，PF-10 增加 36 `/filesystems`，PF-11 增加 37 `/cmdline`）；动态编码 `sub=0` 为 PID 目录，`1..=6` 分别为 `status` / `cmdline` / `stat` / `fd` / `comm` / `limits`；PID 上限由 `MAX_PROCESSES=256` 约束，编码不溢出。`node_id` 同时作为 `d_ino`，不随表顺序变化；PID 复用由打开时捕获的 `create_time` 防止旧 fd 串到新进程。
  - 状态：[X]

- **DECISION-PF-003：重复挂载幂等**
  - 描述：`ProcfsData` 是全局单例，重复 `mount("procfs")` 不能重置静态表或影响已打开目录。
  - 方案：首次 `fs_mount` 初始化，后续返回成功但不清表；未初始化时 `fs_open` 返回 `NotInitialized`。是否允许多个 `/proc` 挂载点由 VFS 挂载槽位决定，procfs 不另设限制。
  - 状态：[X]

- **DECISION-PF-004：错误码与只读**
  - 描述：静态读取与进程读取必须保留语义，不能把 `ENOENT` 折叠成 `EIO`；只读操作不能静默成功。
  - 方案：新增保留 errno 的读取入口；非白名单写与无写 handler 的 truncate 用 `Io`（EIO），`chmod` / `chown` 用 `PermissionDenied`（EPERM），创建、删除、重命名仍 `ReadOnlyFilesystem`；白名单节点由 `procfs_write` 返回真实成功或 `EINVAL` / `PermissionDenied`；进程不存在用 `NoSuchProcess` / `FileNotFound`，权限不足用 `PermissionDenied`。
  - 状态：[X]

- **DECISION-PF-005：真实性优先于 Linux 外观**
  - 描述：`/proc/mounts` 的 options、`/proc/stat` 的 CPU 时间/ctxt、`/proc/uptime` 的 idle 在当前内核都没有真实来源。
  - 方案：`VfsMount` 未建模 options 时写 `-`；`/proc/stat` 删除整排伪 0，仅在 RTC 可用时写真实 `btime`；`/proc/uptime` 只写已采集的 uptime 并用注释标注 idle 未采集；不复制 Linux 默认挂载选项或写死机器字段。以后补齐对应采集源时再逐项替换。
  - 状态：[X]

- **DECISION-PF-006：`/proc/self` 的符号链接与路径别名**
  - 描述：Linux `/proc/self` 是动态符号链接；本内核 VFS 尚未实现“打开路径自动跟随符号链接”，如果只做普通目录别名，`readlink` 与 `ls -l` 的类型会与 Linux 不一致。
  - 方案：`/proc/self` 作为静态 `Symlink` 节点进入根目录，`readlink` 每次返回当前 PID；`self/<子项>` 在 procfs 路径解析时替换为当前 PID，不维护第二份 PID 目录。直接 `open("/proc/self")` 得到链接 inode（VFS 不自动跟随，对链接 inode 的 `read` 返回 `EISDIR`），常规 `open("/proc/self/status")` 走别名。该边界写入模块文档与 PF-9 收口记录，不在本批伪造 VFS 全局 symlink 跟随。
  - 状态：[X]

### 变更历史

> 本册只记录计划与决策，不把 `[X]` 当发布证据；PF-5 的双架构 e2e 与七门槛已完成，读数见下方收口记录。

- 2026-12-16：PF-15 收口（`/proc/<pid>/maps` 退出后读最后一眼，甲案）。`PinnedMm` 在 `pin_mm` 的同一次进程表锁闭包里捕获目标主体 `owner_pwm`；`ProcfsInode::read` 对已钉住的 `maps` 句柄跳过 `ensure_alive`，权限按「目标仍在且同代际 → PF-13 原判据；目标消失/代际变化 → 捕获的 `owner_pwm`（系统特权或同主体）」重判；非 pinned 的 maps、其它子项与 `stat` 不变，zombie 窗口新 open 照旧可读。新增 `procfs_vfs_pf15_test.rs` 4 例；负控制为先写用例未改读路径时 3 红 1 绿，改后 4/4 绿。七门槛全绿（见 PF-15 条目）。

- 2026-12-16：PF-14 收口（`decode_pid_node_id` 子项边界）。边界由手写的 `PID_SUB_LIMITS`（= 6）改为表长派生的 `PID_SUB_MAX = PID_SUB_NAMES.len()`（= 7），`/proc/<pid>/maps` 的节点号可由 `fs_resolve_inode` 还原；新增 `procfs_vfs_pf14_test.rs` 表驱动形状锁（名字取自真实 readdir，覆盖路径解析→节点号→inode 还原→按号 pread 的往返）。七门槛全绿（audit full 137 ✓ / 0 ✗，UEFI 90s 上限）；同行实测缺陷存在时用例真红（`0x80000027` 不能还原）。

- 2026-12-15：PF-13 收口（`/proc/<pid>` 统一访问判据）。删除 PF-4 的白名单式门（`is_sensitive_sub` / `can_read_sensitive` / `sensitive_denied`），改为整目录一套判据 `can_read_pid_entry`（同主体或系统特权级），`fs_open` / `Inode::read` / PID 目录 `readdir` 三处跟随；PID 目录列表口径刻意不收（只隐藏 `fd`）、`stat` 不受门约束。新增 `procfs_vfs_pf13_test.rs` 4 例（七子项 × 三类主体矩阵、`pwm == 0` 目标、句柄换主体、列表口径），PF-4 三处与 PF-7 一处旧断言语义迁移；负控制实测三红一绿（列表那条正确地仍绿）。七门槛全绿（`audit full` 137 ✓ / 0 ✗，首轮 UEFI 腿按本机慢启动以 `UEFI_BOOT_TIMEOUT=90` 重跑，判据未改）。同批实测登记 PF-14：`decode_pid_node_id` 边界仍为 `PID_SUB_LIMITS = 6`，`maps`（`sub = 7`）的 inode 号还原不通（fail-closed，未修）。

- 2026-12-13：PF-2 收口。静态树补齐 20 项，`ProcfsEntry` 改为父子模型；`/proc/mounts` 接真实 VFS 挂载表；`version` / `cpuinfo` / `uptime` / `stat` / `sys/cpu` 去除写死机器信息；新增 PF-2 host 用例；七门槛全绿。
- 2026-12-13：PF-3 收口。`/proc/<pid>` 目录与 `status` / `cmdline` / `stat` / `fd` 按进程表动态生成，退出后消失；`ProcfsInode` 捕获 `create_time` 防 PID 复用串读；删除 `add_process` / `remove_process` 死接口；新增 PF-3 host 3 例与代际失配内核单测；七门槛全绿。
- 2026-12-13：PF-4 收口。`cmdline` / `fd` 只允许同主体或系统特权读取，异主体 `PermissionDenied`；PID 目录对无权主体隐藏 `fd`；`stat` 动态节点按目标进程主体填 uid/gid；`chmod` / `chown` 统一 EROFS；修复 PID 目录节点号无法还原的 `sub=0` 解码缺陷；新增 PF-4 host 4 例；七门槛全绿（UEFI 等待上限按本机慢启动放宽到 90s，判据未改）。
- 2026-12-14：PF-9 收口（读覆盖扩展）。新增 `/proc/self` 符号链接（节点 35，`readlink` 返回当前 PID，`self/<子项>` 解析到当前 PID）与 `/proc/<pid>/limits`（`sub=6`，真实 `RlimitTable` 四列渲染）；静态表扩到 24 项；`init-test` 双架构探针增加 self/status/limits 断言；新增内核单测 1 例与 `procfs_vfs_pf9_test.rs` 2 例；七门槛全绿。
- 2026-12-14：PF-10 收口（filesystems 读面）。新增 `/proc/filesystems`（节点 36），内容来自运行时 `FsRegistry`，`nodev` 标记由 `FsType::is_nodev()` 单源判定；`FsRegistry` 增加只读名称快照；静态表扩到 25 项；host-tests 新增 `procfs_vfs_pf10_test.rs` 1 例，`init-test` 双架构探针增加 filesystems 断言；七门槛全绿。
- 2026-12-14：PF-11 收口（引导器命令行读面）。新增 `/proc/cmdline`（节点 37），内容来自 boot 层同一次读取的原始命令行；新增 `privileged::boot::cmdline` 定长快照与单写发布，x86 MB1/MB2 与 aarch64 `/chosen/bootargs` 三入口共用；静态表扩到 26 项；host-tests 新增 `procfs_vfs_pf11_test.rs` 1 例，`init-test` 双架构探针增加 bootcmdline 断言；七门槛全绿。
- 2026-12-14：PF-8 收口（errno 对齐）。非白名单写与无写 handler 的 truncate 从 `EROFS` 改为 `EIO`；`chmod` / `chown`（Inode 与 FileSystem 两入口）从 `EROFS` 改为 `EPERM`；目录 truncate 保留 `EISDIR`。新增 PF-8 host 2 例，PF-1 / PF-4 / PF-7 断言同步；七门槛全绿。
- 2026-12-14：PF-7 收口（写模型白名单）。静态树扩到 23 项，新增 `/sys/kernel/{hostname,domainname}`（0644）与动态 `comm`（`sub=5`）；新增 `functions/fs/procfs_write.rs` 三个真实写后端，`fs_open` 仅对白名单放行写意图且 `O_TRUNC` 兼容 shell `>`；`comm` 折叠单源移到 `functions/text.rs`，避免 `fs ↔ proc` 循环依赖；`init-test` 探针真实写入并恢复 comm / hostname / domainname。七门槛全绿。
- 2026-12-14：PF-6 收口（comm 生命周期）。新增 `functions/proc/comm.rs` 统一 15 字节折叠；装载按路径 basename 设置 PID1 comm，`execve` 成功后重置当前 PID comm，`PR_SET_NAME` 复用同一折叠；`init-test` 探针对 `Name:` 从形状校验升级为钉值；顺带修复 `cmdline` 只剩一个 NUL 的渲染结果。
- 2026-12-13：PF-5 收口。生产 `init` 在 `/dev` 之后挂载 `/proc` 并自证 `/proc/version`；`init-test` 新增无条件 `procfs_probe()` 覆盖目录枚举、静态文本、当前进程 `status`/`cmdline`/`fd` 与 EROFS/ENOENT 负控制；`qemu_boot_test.sh` 双架构把 `[PROCFS]` 标记纳入 fail-closed；同步修正切根后 `/proc/mounts` 的视图路径，并把生产 init 的 `/proc` 挂载纳入 x86_64 AHCI 与 aarch64 EGFS 生产启动腿；更新 `ref-naming`、`linux-compat-maintenance`、`console-tty` 与工程线依赖状态；七门槛全绿。
