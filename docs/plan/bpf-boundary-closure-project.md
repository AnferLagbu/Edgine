# BPF 边界收口工程（批次 1：bpffs 每挂载实例与命名空间隔离）

> 本文册承接 [bpf-completion-project.md](./bpf-completion-project.md) 收口后的残留边界，按「先处理本子系统可根治的正确性/结构债，再按外部依赖挂账」推进。批次 1 只收口 **B-25a：bpffs 每挂载 superblock 状态与挂载命名空间隔离**，编号 **BPF-9**；B-25 的剩余部分（对象文件 `BPF_F_RDONLY`/`BPF_F_WRONLY` 语义与普通文件视图）继续按 B-25 记账，不在本批混做。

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
    - 不实现 `BPF_F_RDONLY`/`BPF_F_WRONLY` 对象文件 flags、普通文件 `open/read/write/readdir/rename` 视图或 chmod/chown 可写语义（仍登记 B-25）；
    - 不改变 bpffs 目录/pin 各 256 项配额、根不可操作、非目录父/冲突/缺失错误码等 BPF-8 语义；
    - 不引入 bind mount/挂载传播（shared/private/slave）或 user namespace 语义；
    - 不在本批实现 B-18/B-19/B-23 等其它边界。

## 语义契约（DECISION-BPF-09）

1. **挂载实例化**：每次 `mount("bpffs", target)` 创建全新 `BpfFs` 实例（空目录表 + 空 pin 表）；注册表里的 `BPFFS_FS` 只是注册模板，不承载挂载状态。
2. **独立挂载隔离**：同命名空间内在不同路径挂载两次 bpffs，目录表、pin 表、配额计数完全独立；同一对象可分别 pin 到两个实例，互不可见，单边 unpin 不影响另一边。
3. **命名空间克隆共享**：`clone_mount_namespace`/`unshare(CLONE_NEWNS)` 复制挂载表条目中的 `Arc<dyn FileSystem>`，克隆出的挂载共享同一 superblock 状态（与 Linux 挂载命名空间克隆共享挂载语义一致）。
4. **子命名空间卸载/重挂隔离**：子命名空间卸载 bpffs 只移除该命名空间的挂载引用，父命名空间仍持有的 pin 与目录状态保持有效；子命名空间在同一路径重新挂载 bpffs 创建新实例，不继承父实例同路径 pin。
5. **引用回收**：卸载时挂载槽位清空 `MountFsRef` 并释放 `Arc`；最后一个挂载引用（含克隆命名空间/挂载快照）释放后 `BpfFs` 析构，其 pin 表中 `Arc<BpfMap>`/`Arc<BpfProg>` 强引用随之释放，无需全局清理。
6. **权限与失败语义**：保持 BPF-8 的 `SYSTEM_CAP_BPF` 权限门、路径解析必须落在 `FsType::BpfFs` 挂载、错误码与 fail-closed 行为；卸载后原路径不再属于 bpffs，`BPF_OBJ_PIN/GET` 返回 `EINVAL`；新实例缺失路径返回 `ENOENT`。
7. **锁序**：每挂载实例的目录/pin 表锁为 `IrqSpinLock::named_lazy("BPFFS_STATE.bpffs_state", ...)`，登记为层级 11 具名叶锁；持锁只访问实例内 `BTreeMap`/`BTreeSet` 与克隆 `Arc`，不取其它锁。

## 回归锁与验证

- 宿主测试：
  - `host-tests/tests/bpf_obj_pin_get_test.rs`（7 例）更新为从挂载表解析 bpffs 实例后操作，覆盖既有 ABI/pin/get/SCM_RIGHTS/权限门/源码契约；
  - 新增 `host-tests/tests/bpf_bpffs_isolation_test.rs`（2 例）：独立双挂载目录/pin 隔离与生命周期隔离；克隆挂载命名空间共享实例、子命名空间卸载/重挂隔离、同路径不同对象 ID 验证。
- 用户态探针：`src/user/init-test/src/bpf_probe.rs` 的 BPF-8 链追加第二 bpffs 挂载 `/sys/fs/bpf2`：验证第一实例路径在第二实例为 `ENOENT`、同一 map 可 pin 到第二实例、第一实例 unpin 后第二实例仍可 GET 且对象 ID 一致，双架构 QEMU 输出仍为 `[BPF] PASS: obj_pin_get_scm_rights`。
- 门禁：按 [AGENTS.md](../../AGENTS.md) §2.3 跑完整七门槛；读数见 [progress-active-tasks.md](./progress-active-tasks.md) 的 BPF-9 收口块。

## 后续批次（不在本批）

- B-25 剩余：bpffs 对象文件 flags（`BPF_F_RDONLY`/`BPF_F_WRONLY`）与普通文件读取/写入/目录枚举视图、权限模型；
- B-18：`recvmsg`/`recvmmsg` 分散 iov 过滤；
- B-19：UDS `SO_ATTACH_BPF` 与 `SCM_RIGHTS` 顺序语义；
- B-23：`PROG_ARRAY`/`bpf_tail_call`；
- B-21/B-22/B-24 等依赖探针、cgroup/LSM、perf/ringbuf 子系统的条目继续挂账。

## 关联

- BPF 完整化计划：[bpf-completion-project.md](./bpf-completion-project.md)
- 台账：[unimplemented-unwired-register.md](./unimplemented-unwired-register.md)（B-25）
- 进度：[progress-active-tasks.md](./progress-active-tasks.md)
- 锁序表：[docs/explain/ref-lock-order.md](../explain/ref-lock-order.md) 与 `scripts/lock_class_order.json`
- 宿主回归锁：[bpf_bpffs_isolation_test.rs](../../host-tests/tests/bpf_bpffs_isolation_test.rs)、[bpf_obj_pin_get_test.rs](../../host-tests/tests/bpf_obj_pin_get_test.rs)
- 用户态探针：[bpf_probe.rs](../../src/user/init-test/src/bpf_probe.rs)