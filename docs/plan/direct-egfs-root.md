# EGFS 直接根与启动拓扑根治

> 当前情况：审计核对 D5-e「引导根恒为 ramfs、EGFS 仅挂 `/disk`、首启二次解压、`pivot_root` 不搬 `put_old`、切根后不 `exec` 磁盘根 `/init`」后，按用户裁定从根因收口：有盘时 EGFS 直接作为 `/` 启动，ramfs/initramfs 只留给安装介质/无盘/救援场景；同时补完 `pivot_root` 的 `put_old` 搬移语义、退役用户态开机 `switch_root` 探针，并补齐 per-process mount namespace 与「空盘首次安装移出 boot 临界路径」两项遗留边界。

## 工程计划 DIR-ROOT: EGFS 直接根启动

### 背景

- **D5-e 旧拓扑的四个代价**
  - 描述：旧方案在任何带盘启动中都先以 ramfs 为引导根，再把 EGFS 挂 `/disk`；内核把同一份 cpio 二次安装到磁盘根，用户态 init 再 `pivot_root("/disk", "/disk/oldroot")` 切视图根。该方案带来：`/` 与 `/disk` 双根并存、首启 cpio 解压两次、`pivot_root` 未按 Linux `put_old` 语义搬移旧根、`switch_root_probe` 只改视图根前缀却不 `exec` 磁盘根 `/init`。
  - 方案：把「已安装 EGFS 直接作 `/`」定为唯一正常磁盘启动路径，删除 `/disk` 双树与旧内核安装函数；`pivot_root` 系统调用仍保留且按 `move_mount` 真搬旧根到 `put_old`，但开机不再依赖它切根。
  - 状态：[X]
  - 详情：`src/kernel/boot.rs` 的 `boot_rootfs_and_probes()` 在 `is_disk_mode()` 时直接 `vfs_mount_safe("/", "egfs")`；`src/kernel/functions/init.rs` 的 `launch_first_user_process()` 以 `vfs_is_mount_point_safe("/")` 分流——已挂根检查 `/init` 存在后直接装载；无盘/`egfs.memory=1` 继续 ramfs 解包。`VfsManager::move_mount` 与 `vfs_is_mount_point_safe` 落地，旧 `install_disk_root` / `switch_root_probe` 删除。后续已按遗留边界收口把空盘首次安装彻底移出内核 boot：`boot.rs` 改走 `init_existing_only()`，无有效 uberblock 时保持磁盘不动并回落 ramfs 救援，不再在 `load_init_from_egfs_root` 解包或回读安装。

### 实施条目

- **EGFS 对象号寻址与写回**
  - 描述：直接根要求可写；原 `EgfsData` 按 fd 寻址写回，`handle.rs::vfs_writeback_inode` 对 EGFS fail-closed，`SEEK_END` 后 MSYNC 写回失败。
  - 方案：新增 `stat_obj`/`read_obj_at`/`write_obj_at`/`finish_write(Option<u32>)` 按对象号寻址；`EgfsInode` 改持 `obj_id` 并 override `fs_pread_inode`；删除写回特判。
  - 状态：[X]
  - 详情：改动落在 `src/kernel/functions/fs/egfs/core/egfs_data/{file_ops,dir_ops}.rs`、`egfs_inode.rs`、`handle.rs`；磁盘根上 `[MSYNC] PASS` 双架构直根腿通过。

- **EGFS 用户态目录枚举（直根暴露面）**
  - 描述：直根后 `/tmp` 落在 EGFS；`EgfsInode` 未实现 `Inode::readdir`，`getdents64` 返回空，busybox `ls`/`find` 以 exit 0 读到空目录（QEMU selftest 腿 `[COMPAT] APP ls/find FAIL`）。
  - 方案：EGFS 平坦 ZAP 按 `parent/` 前缀过滤出直接子项，按名字排序后以排序下标为游标实现稳定 `readdir`。
  - 状态：[X]
  - 详情：新增 `EgfsData::list_dir_children` 与 `EgfsInode::readdir`；`host-tests/tests/egfs_disk_persist_test.rs` 增 `disk_root_readdir_lists_direct_children_sorted`（直接子项、排序、根不泄漏孙级）；x86 QEMU selftest 全量 `[COMPAT] APP` 恢复 PASS。

- **直根崩溃根因：用户内核栈 16 KiB 溢出**
  - 描述：x86 直根二启在 init-test `open("/opt/edgine-test/share/selftest")` 时 `vec=14 rip=0`；`[PTDBG]` 证明 16 KiB 用户内核栈在 VFS→EGFS→AHCI 块批量下发链中向下溢出到紧邻的页表页，把栈页 PTE 覆盖为栈上残留值，随即被栈扩展重映射为零页。旧布局下 selftest 文件读的是 ramfs，不触发该深链，因此被掩盖。
  - 方案：用户 TCB 内核栈容量与内核线程栈对齐为 64 KiB（`USER_KSTACK_SIZE = 65536`），保留现有单一常量分配/fork 拷贝面；不在无 guard 页的直射内存区做伪保护页。
  - 状态：[X]
  - 详情：`src/kernel/privileged/config/memory.rs` 调整常量并写明实测依据；新增 `host-tests/tests/kstack_size_contract_test.rs` 钉常量相等与四处分配/拷贝单源；x86 QEMU 二启 selftest 全量不再崩溃，`[COMPAT] APP` 全 PASS。

- **测试、脚本、文档与门槛**
  - 描述：三相启动腿与契约锁必须改判直根，否则旧 `/disk` 判据变成空判据或假红。
  - 方案：重写 aarch64 直根三相脚本与 x86 devmnt 断言；新增/改写宿主契约测试；同步 explain/design 文档与 audit 注释；七门槛全量复跑后提交。
  - 状态：[X]
  - 详情：`scripts/aarch64_egfs_disk_boot_test.sh` 三相直根实测全符合（首启 126 files / `/init read back 70408 bytes`，二启跳过安装且引导载体解包 0 次，无盘走 ramfs）；`scripts/x86_64_ahci_qd_boot_test.sh devmnt` 两启 PASS；`host-tests/tests/ci_aarch64_egfs_disk_leg_test.rs` 9 例、`pivot_root_switch_test.rs` 5 例、`egfs_disk_persist_test.rs` 12 例、`kstack_size_contract_test.rs` 2 例全通过。最终七门槛全绿：`./ci/build.sh all` 双架构 0 error/0 warning；`bash ci/audit.sh full` `AUDIT_RC=0`；`make test-host` 全通过；`./scripts/qemu_boot_test.sh all` `2/2` 通过且 P-62 feature 运行维 `4/4`；`make test-kernel-host` `794 passed; 0 failed`；双架构 rustdoc `PASS`。门槛复跑期间同步修复 `init-test` 的 `compat_epoll_leg` 计时起点竞态（起点前移至 `fork()` 前，上界放宽至 1000ms，避免宿主抢占把延迟事件误判成不足 5ms 的假红）与 `vfs_manager` 单测改用精确 `is_mount_point` 断言。

### 非目标与遗留边界

- **per-process mount namespace**
  - 描述：`pivot_root` 曾是全局视图根语义，没有 per-process mount namespace；本轮按要求补齐按进程隔离挂载表，并继续保留 `put_old` 搬移与退役开机切根依赖。
  - 方案：`MountNamespace` 初始 id=0 并记录 `parent_id`；`VfsManager` 以 `mount_tables` 按 mount namespace 分表，`unshare(CLONE_NEWNS)`/`setns`/`clone` 分别 clone/ensure 挂载表；`sync_mounted_filesystems` 遍历全部命名空间并按 `FileSystem` 指针去重同步。
  - 状态：[X]
  - 详情：改动落在 `src/kernel/functions/fs/vfs_manager.rs`、`src/kernel/privileged/proc/namespace.rs`、`src/kernel/privileged/proc/proc_ops.rs`、`src/kernel/functions/proc/{namespace,clone}.rs` 及 VFS/EGFS handler 适配点；新增 `host-tests/tests/mount_namespace_isolation_test.rs`（3 例）通过。已知边界：`mount_idx` 仍是当前命名空间挂载表槽位，跨 `setns` 的 fd 解析仍按当前进程命名空间表，未做 inode 级超级块绑定。

- **安装器 v2 与空盘内核安装分工**
  - 描述：正常安装器路径由用户态 `src/user/install` 写目标盘；内核 boot 不再对空盘格式化或安装，仅在存在有效 uberblock 时挂载已安装 EGFS 根，否则保持磁盘不动并回落 ramfs 救援/安装介质环境。
  - 方案：`EgfsService` 拆分 `init()`（旧 auto-format 语义）与 `init_existing_only()`（严格启动入口）；`boot.rs` 改调严格入口；`init.rs::load_init_from_egfs_root` 仅检查 `/init` 是否存在，缺失时返回失败并提示运行安装器，不再解包 cpio/vfs_sync/整文件回读。
  - 状态：[X]
  - 详情：新增 `host-tests/tests/direct_root_strict_boot_contract_test.rs`（4 例）、`ci_x86_64_ahci_qd_leg_test.rs`（3 例）与 `ci_installed_egfs_disk_leg_test.rs`（4 例），并同步 `ci_aarch64_egfs_disk_leg_test.rs`（9 例）与 `elf_no_whole_file_read_test.rs`；`scripts/aarch64_egfs_disk_boot_test.sh`、`scripts/x86_64_ahci_qd_boot_test.sh devmnt` 临时改为空盘不写盘 + ramfs 救援判据（含 SHA-256 未变与格式化/安装标记硬零），诊断腿改为需 `AHCI_QD_INSTALLED_IMG` 提供已安装盘；`ci/audit.sh` 注释/错误串同步。上述宿主测试随 `make test-host` 自动纳入临时 CI。空盘首次安装已完全移出内核 boot 临界路径。
  - 受控已安装盘直根腿（临时 CI）：`scripts/aarch64_egfs_disk_boot_test.sh`（设置 `AARCH64_EGFS_INSTALLED_IMG` 后切换为外部镜像两启）与 `scripts/x86_64_ahci_qd_boot_test.sh installed`（要求 `AHCI_QD_INSTALLED_IMG`）只消费用户态安装器产出的镜像，不在脚本内格式化/安装；`ci/audit.sh full` 步骤 4 通过 `EGFS_INSTALLED_IMG_AARCH64` / `EGFS_INSTALLED_IMG_X86_64` 接入并早停于 `[PROCFS]`，未提供时调用 `skip_leg` 记入未执行腿台账（不假绿）。已安装盘根为安装器部署的生产 `init`，判据为 `[DEVMNT]/[PROCFS] PASS` 与直根/零解包标记，不要求 `init-test` 专属的 `[MSYNC]` 探针。2026-12-25 已用安装器 v2 无人值守流程产出的 x86_64/aarch64 已安装盘镜像分别驱动两条 installed 两启腿实测通过。

### 关联

- 现状解释：[guide-hardware-boot.md](../explain/guide-hardware-boot.md)
- 设计立场：[boot-memory-layout-design.md](../design/boot-memory-layout-design.md)
- 前序记录：[non-egfs-fs-polish.md](./non-egfs-fs-polish.md)
