# 非 EGFS 文件系统打磨工程

> 当前情况：EGFS 已确认项目内 v0.1 基本可用后，对其它文件系统做一轮能力打磨：修复 ext2 读写链路、明确 exFAT 只读语义与写路径拒绝、动态化 ramfs/tmpfs 节点表并补齐记账。`exFAT` 完整写路径不在本轮范围内，登记为后续条目。

## 工程计划 FS-P: 非 EGFS 文件系统打磨

### 背景

- **ext2 旧实现不可用**
  - 描述：`read_inode`/`write_inode` 以 128 字节缓冲直接调用 512 字节扇区接口，触发 `egdf_blk_*` 长度校验失败；位图映射、间接块与目录操作也存在缺陷，旧实现无法完成真实读写。
  - 方案：统一按完整 512B 扇区窗口做 inode 读-改-写；修正块/inode 位图与空闲计数；补齐文件创建、间接块读写、稀疏读零、截断、硬链接、重命名、mkdir/rmdir、权限与符号链接，并同步超级块/BGD 计数。
  - 状态：[X]
  - 详情：改动落在 `src/kernel/functions/fs/ext2/{alloc,read,mount,inode}.rs`；`host-tests/build.rs` 生成可挂载的 64 KiB ext2 夹具；新增 `host-tests/tests/ext2_behavior_test.rs` 覆盖挂载、跨块读写、截断收缩/扩展、空洞读零、间接块回收、硬链接、目录操作、chmod/chown 与冷重挂载持久化。

- **exFAT 只读语义不诚实**
  - 描述：旧解析把流扩展字段当成文件项字段读取，`stat` 大小为零；写入/chmod/mkdir 等返回成功或直接改簇，目录链损坏时 FAT 成环可能死循环。0.1 只读挂载不走写路径，但接口语义必须 fail-closed。
  - 方案：按 exFAT 规范修正 Stream Extension 字段偏移与时间戳解码；`read_file` 按 DataLength 截断 EOF、支持任意簇偏移与空文件；所有 mutating 操作统一返回 `ReadOnlyFilesystem`；FAT 链读取增加簇数上限防环。
  - 状态：[X]
  - 详情：改动落在 `src/kernel/functions/fs/exfat/{dir,read,mount,fat}.rs`；`host-tests/build.rs` 生成 4 KiB exFAT 夹具；新增 `host-tests/tests/exfat_behavior_test.rs` 覆盖大小/时间戳、整文件与偏移读、EOF 截断、seek、子目录 readdir 及写操作 `EROFS`。

- **ramfs/tmpfs 节点表固定 256 上限**
  - 描述：`RAMFS_MAX_NODES=256` 限制节点总数；`node_bitmap` 与 `free_nodes` 在节点释放/回滚时不归还，导致计数下溢与槽位不可复用；空文件创建时预分配数据块并在零长度截断时泄漏。
  - 方案：节点表、位图、符号链接表从 `RAMFS_INITIAL_NODES=256` 起按 `RAMFS_NODE_GROW_STEP=64` 通过 `try_reserve` 成块扩容；统一 `node_set_used`/`node_set_free`/`release_node` 记账；非目录节点改为按需分配数据块，零长度截断走归零回收路径；statfs 报告当前节点表总容量；`is_dir` 按节点表当前长度判定。
  - 状态：[X]
  - 详情：改动落在 `src/kernel/functions/fs/ramfs/{mod.rs,tmpfs.rs}`、`core/mod.rs`、`core/ramfs_data/{mod,lifecycle,meta_ops,data_ops,tests}.rs` 与 `src/kernel/functions/fs/inode.rs`；新增内核单测 `test_dynamic_nodes_grow_beyond_initial_cap_and_reclaim` 覆盖超过 256 节点扩容、位图/空闲计数对账、全释放复用与目录块回收；`host-tests/tests/glibc_lc2c_test.rs` 的源码契约锁同步为“无固定节点上限 + 初始容量/扩容步长基线”。

### 待办

- **exFAT 完整写路径**
  - 描述：当前 exFAT 只读可用，写操作明确返回 `EROFS`；更新目录项、DataLength/ValidDataLength、SetChecksum 与分配位图尚未实现。
  - 方案：后续按“目录项更新 → 簇分配/释放 → 校验和重算 → 掉电一致性测试”的顺序单独立项，不在本轮伪装修复。
  - 状态：[ ]

### 决策记录

- **ext2 与 exFAT 的 0.1 能力边界**：ext2 以宿主行为测试证明读写与持久化闭环，不宣称 QEMU 真实盘挂载已验收；exFAT 明确只读，写路径返回 `EROFS` 而非静默成功。
- **ramfs/tmpfs 增长策略**：保持 `RAMFS_INITIAL_NODES=256` 作为初始堆置基线，按 64 槽扩容；不再保留任何固定 `RAMFS_MAX_NODES` 常量，也不因释放而收缩节点表（槽位优先复用）。

### 关联

- 现状解释：[guide-hardware-boot.md](../explain/guide-hardware-boot.md)、[ref-naming.md](../explain/ref-naming.md)
- EGFS 后置记录：[storage-stack-audit-remediation.md](./storage-stack-audit-remediation.md)