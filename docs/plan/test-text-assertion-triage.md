# R3-4 测试文本断言分诊
日期：2026-12-09（2026-12-11 更新）
## 口径
本表只统计 **host-tests 直接读取 `src/kernel` 源码** 的断言点：`read_to_string` / `include_str!` 调用点前后窗口内出现 `src/kernel`、`../../src` 或 `../src/kernel`。CI/构建脚本源码读取另属门禁结构锁，不在本表。按此口径当前为 **79 文件 / 138 处**（DP-5 三批共 11 文件行为化后；原 80/139 见下方“DP-5 行为化进展”）；里程碑报告中的 91/146 含更宽的文件面（脚本、构建与用户态源码），二者不是同一集合。
- 总文件：**79**，总读取点：**138**
- 混合（同文件另有 `edgine::` 运行时行为用例）：**29**
- 纯结构锁（无运行时内核调用，靠源码形状/符号存在）：**50**
- 本轮补 `R3-4 结构锁` 用途标记：**35** 个此前未在头部说明用途的文件；其余 45 个已有“结构锁/静态契约/源码文本”等等价说明。
- DP-5 行为化：**11** 个文件，**28** 条行为用例；保留 **69** 条结构锁（用途与替代证据见下节）。
## 判据
- **结构锁保留**：防实现被悄悄删除、改名或接线被拆；断言对象是源码形状，不承担逻辑正确性。
- **混合文件**：结构锁之外另有调用真实内核 API 的行为用例，结构锁只补“接线未断”。
- **不搞全量转换**：host 不可调用的路径（页错误处理器、信号投递、架构汇编、QEMU 启动时序）保留结构锁，行为证据由 QEMU/内核单测承担。
## 逐文件分诊
| 文件 | 读取点 | `#[test]` | 分类 |
|---|---:|---:|---|
| `user_ptr_validation_r2_test.rs` | 7 | 8 | 混合（结构锁+行为） |
| `memory_pressure_extraction_test.rs` | 6 | 14 | 混合（结构锁+行为） |
| `elf_verify_unification_test.rs` | 4 | 16 | 混合（结构锁+行为） |
| `epoll_wait_lc0_test.rs` | 4 | 10 | 混合（结构锁+行为） |
| `fs_permissions_regression_test.rs` | 3 | 9 | 混合（结构锁+行为） |
| `select_pselect_lc0_test.rs` | 3 | 8 | 混合（结构锁+行为） |
| `td22_sigill_delivery_test.rs` | 3 | 6 | 混合（结构锁+行为） |
| `user_va_lower_bound_test.rs` | 3 | 10 | 混合（结构锁+行为） |
| `ahci_port_hotplug_contract_test.rs` | 2 | 3 | 混合（结构锁+行为） |
| `ext2_test.rs` | 2 | 8 | 混合（结构锁+行为） |
| `poll_wait_lc0_test.rs` | 2 | 9 | 混合（结构锁+行为） |
| `egfs_disk_persist_test.rs` | 1 | 12 | 混合（结构锁+行为） |
| `fd_object_model_test.rs` | 1 | 44 | 混合（结构锁+行为） |
| `kmalloc_irq_save_test.rs` | 1 | 5 | 混合（结构锁+行为） |
| `mmap_msync_contract_test.rs` | 1 | 3 | 混合（结构锁+行为） |
| `pivot_root_switch_test.rs` | 1 | 5 | 混合（结构锁+行为） |
| `sched_observability_k07b_test.rs` | 1 | 11 | 混合（结构锁+行为） |
| `td10_utime_stime_test.rs` | 1 | 8 | 混合（结构锁+行为） |
| `virtio_vring_layout_contract_test.rs` | 1 | 10 | 混合（结构锁+行为） |
| `elf_dual_image_wiring_test.rs` | 6 | 5 | 结构锁 |
| `a10_signal_delivery_test.rs` | 4 | 5 | 混合（结构锁+行为） |
| `privileged_spinlock_migration_test.rs` | 4 | 6 | 结构锁 |
| `sigaltstack_test.rs` | 4 | 2 | 结构锁 |
| `test_runner_init_test.rs` | 4 | 4 | 结构锁 |
| `arch_isr_debug_removed_test.rs` | 3 | 8 | 结构锁 |
| `egfs_trait_abstract_test.rs` | 3 | 3 | 结构锁 |
| `fd_table_extraction_test.rs` | 3 | 9 | 混合（结构锁+行为） |
| `page_fault_vma_flags_test.rs` | 3 | 3 | 结构锁 |
| `feature_attr_minimal_test.rs` | 2 | 3 | 结构锁 |
| `lockdep_low_overhead_test.rs` | 2 | 8 | 结构锁 |
| `nic_probe_arch_neutral_test.rs` | 2 | 2 | 结构锁 |
| `sigreturn_trampoline_shape_test.rs` | 2 | 3 | 混合（结构锁+行为） |
| `td08_kernel_error_test.rs` | 2 | 7 | 混合（结构锁+行为） |
| `uaccess_pin_contract_test.rs` | 2 | 5 | 结构锁 |
| `a16_current_mm_task_source_test.rs` | 1 | 4 | 结构锁 |
| `aarch64_boot_page_table_zeroing_test.rs` | 1 | 2 | 结构锁 |
| `aarch64_cow_fault_wiring_test.rs` | 1 | 10 | 结构锁 |
| `aarch64_el0_frame_symmetry_test.rs` | 1 | 3 | 结构锁 |
| `aarch64_el0_irq_reachable_test.rs` | 1 | 6 | 结构锁 |
| `aarch64_el1_view_minimal_test.rs` | 1 | 2 | 结构锁 |
| `aarch64_eret_window_mask_test.rs` | 1 | 3 | 结构锁 |
| `aarch64_low_identity_retirement_test.rs` | 1 | 3 | 结构锁 |
| `aarch64_low_identity_split_test.rs` | 1 | 3 | 结构锁 |
| `aarch64_pa_va_conversion_unify_test.rs` | 1 | 7 | 结构锁 |
| `ci_uefi_boot_leg_test.rs` | 1 | 6 | 结构锁 |
| `dhcp_fallback_const_test.rs` | 1 | 4 | 混合（结构锁+行为） |
| `dhcp_policy_test.rs` | 1 | 15 | 混合（结构锁+行为） |
| `dns_dual_stack_test.rs` | 1 | 5 | 结构锁 |
| `eevdf_btreemap_bench_test.rs` | 1 | 3 | 结构锁 |
| `elf_loader_racy_cell_test.rs` | 1 | 6 | 结构锁 |
| `i43_block_bridge_test.rs` | 1 | 4 | 结构锁 |
| `kpti_x86_user_table_test.rs` | 1 | 13 | 结构锁 |
| `mm_refcount_lifecycle_test.rs` | 1 | 7 | 结构锁 |
| `mmap_no_mm_fail_closed_test.rs` | 1 | 2 | 结构锁 |
| `net_dual_stack_socket_test.rs` | 1 | 6 | 混合（结构锁+行为） |
| `net_snapshot_test.rs` | 1 | 11 | 混合（结构锁+行为） |
| `net_sockaddr_in6_test.rs` | 1 | 6 | 结构锁 |
| `net_tx_drop_observability_test.rs` | 1 | 4 | 结构锁 |
| `numa_alloc_wiring_test.rs` | 1 | 3 | 结构锁 |
| `nvme_ahci_activation_test.rs` | 1 | 7 | 结构锁 |
| `nx_ifetch_fault_shape_test.rs` | 1 | 2 | 结构锁 |
| `p24_neighbor_rate_limit_test.rs` | 1 | 5 | 结构锁 |
| `p78_boot_entry_barrier_test.rs` | 1 | 3 | 结构锁 |
| `p78_wait_reap_blocking_test.rs` | 1 | 2 | 结构锁 |
| `plan_b_inode_test.rs` | 1 | 30 | 结构锁 |
| `safety_boilerplate_test.rs` | 1 | 2 | 结构锁 |
| `sched_current_type_consistency_test.rs` | 1 | 2 | 结构锁 |
| `session_per_process_test.rs` | 1 | 9 | 结构锁 |
| `smoltcp_integration_runtime_test.rs` | 1 | 9 | 结构锁 |
| `smoltcp_vendored_test.rs` | 1 | 3 | 结构锁 |
| `socket_multicast_membership_test.rs` | 1 | 13 | 结构锁 |
| `socket_wait_queue_test.rs` | 1 | 23 | 混合（结构锁+行为） |
| `td09_log_sink_test.rs` | 1 | 11 | 结构锁 |
| `td11_12_13_klog_cleanup_test.rs` | 1 | 7 | 结构锁 |
| `td15_fd_numeric_space_retired_test.rs` | 1 | 3 | 结构锁 |
| `user_proc_reclaim_contract_test.rs` | 1 | 8 | 结构锁 |
| `usermode_ring3_test.rs` | 1 | 7 | 结构锁 |
| `userptr_copy_contract_test.rs` | 1 | 8 | 混合（结构锁+行为） |
| `virtio_net_arch_unify_test.rs` | 1 | 2 | 结构锁 |

## DP-5 行为化进展（2026-12-11）

首批复核推翻了“未发现 host 可执行高价值遗漏”的旧结论：以下 6 个文件的结构锁可直接调用真实内核 API，不需要块设备、裸机异常入口或 QEMU 时序。已改为行为断言，共 **22 条行为用例 / 37 条保留结构锁**。

| 文件 | 行为化前 | 行为化后 | 保留结构锁的用途与替代证据 |
|---|---|---|---|
| `net_ipv6_addr_test.rs` | 7 条纯源码断言 | 6 条行为用例，读取点 1→0 | 无保留；类型存在由编译期导入保证，构造/判定/CIDR/端点均由行为覆盖 |
| `socket_wait_queue_test.rs` | 22 条中 4 条纯源码行为契约 | 23 条，6 条行为 / 17 条结构锁 | 保留：模块注册、`poll_network` 的 `try_wake` 与锁内 collect/锁外 unblock 顺序、`sm_fi` 阻塞循环、deadline sweep、sockopt ABI；替代证据：`wait_queue.rs` 内联单测 + QEMU 网络 e2e |
| `net_snapshot_test.rs` | 13 条纯源码 | 11 条，4 条行为 / 7 条结构锁 | 保留：`save` 模块注册、`net_save`/`net_restore` 接线、`NET_SNAPSHOT_LOCK` 独立锁、`SNAPSHOT_FD_COUNT` 与 `MAX_SM_FD` 单一来源；替代证据：QEMU 快照/恢复集成路径 |
| `fd_table_extraction_test.rs` | 7 条纯源码 | 9 条，4 条行为 / 5 条结构锁 | 保留：`FdTable` 归属 privileged、`#![deny(unsafe_code)]`、functions 纯 re-export、process 本地引用、IrqSpinLock 依赖；替代证据：编译期模块边界 + `ci/audit.sh full` 的 0 unsafe 检查 |
| `dhcp_fallback_const_test.rs` | 5 条纯源码 | 4 条，1 条行为 / 3 条结构锁 | 保留：`net/init.rs` fallback 分支引用常量、旧硬编码已消失、常量注释标注 QEMU 来源；替代证据：QEMU user-mode 网络默认 10.0.2.0/24 启动路径 |
| `net_dual_stack_socket_test.rs` | 6 条纯源码 | 6 条，1 条行为 / 5 条结构锁 | 保留：`sm_socket` 接受 AF_INET6、functions bind/connect family 分流、`raw_read_sockaddr_in6` 28 字节、`smoltcp_impl` sockaddr 转换与接收缓冲；替代证据：QEMU 双栈 socket e2e + 内核内联单测 |

行为化判据：断言对象是**可观察的返回值/状态迁移/负控制**，不是“源码里出现了某个字符串”。例如 `FdTable` 的 first-fit、close 清槽、NOFILE 上界、`copy_from` 逐句柄回调均直接执行；`NetSnapshot` 的 `seal`/篡改检测/`save→load→clear` 均直接调用真实入口。保留的结构锁只承担“接线未被拆/归属未被搬走”，不承担逻辑正确性。

### 第二批（2 文件，2 条行为 / 10 条结构锁）

| 文件 | 行为化前 | 行为化后 | 保留结构锁的用途与替代证据 |
|---|---|---|---|
| `a10_signal_delivery_test.rs` | 帧尺寸用本地平行镜像 + 4 条源码接线锁 | 5 条，1 条行为 / 4 条结构锁 | 行为：直接对真实 `SignalFrame` / `Aarch64SignalFrame` 取 `size_of`，校验 184/280 字节与帧总尺寸，镜像漂移会立即失败。保留：`UserFrame` 共享单点、x86_64 帧头/对齐、aarch64 LR 返回、`restore` 从 `user_sp` 直接读；替代证据：QEMU `[SIG]` 探针。 |
| `td08_kernel_error_test.rs` | 错误码往返只扫源码中的 `N => Self::` | 7 条，1 条行为 / 6 条结构锁 | 行为：对 18 个共享 errno 直接调用 `KernelError::from_i32` / `as_errno` 往返，并验证未知码保留为 `Other(1234)`、反向回退 `Einval`。保留：`KernelError` 定义归属、`functions/error.rs` re-export、`SocketError` 别名、`UdsError` 九变体映射；替代证据：编译期 re-export 边界 + 内核调用方类型检查。 |



### 第三批（3 文件，4 条行为 / 22 条结构锁）

| 文件 | 行为化前 | 行为化后 | 保留结构锁的用途与替代证据 |
|---|---|---|---|
| `dhcp_policy_test.rs` | 默认配置与策略结果只扫源码字符串 | 15 条，2 条行为 / 13 条结构锁 | 行为：直接调用 `DefaultDhcpPolicy::decide`，覆盖 Idle、Discovering 重试 3/4 次、Failed→静态回退、Bound 的 T1/T2 边界、租期 0、Renewing 与纯函数重复调用。保留：trait 签名、`SmoltcpNetStack` 接线、内部 retry/elapsed/lease 字段与 9 条内核单测；替代证据：`smoltcp_impl` 内部集成测试 + QEMU DHCP 路径。 |
| `sigreturn_trampoline_shape_test.rs` | 只断言跳板地址/映射源码字符串 | 3 条，1 条行为 / 2 条结构锁 | 行为：直接读 `SIGRETURN_TRAMPOLINE`，校验固定地址、长度与 x86_64 `mov eax,15; syscall` / aarch64 `movz x8,#139; svc #0` 机器码。保留：`map_sigreturn_trampoline` 的 PRESENT\|USER、非可写映射、handler 返回不复制跳板到栈；替代证据：QEMU 信号 e2e。 |
| `userptr_copy_contract_test.rs` | 只锁窗口形状，不调用构造器 | 8 条，1 条行为 / 7 条结构锁 | 行为：`UserReadPtr`/`UserWritePtr`/`UserRefMut` 对 NULL、回绕、超界、未对齐返回 `None`；零长度窗口在非 NULL 时成立且 `commit(0)` 成功。保留：单页 pin 先行、唯一写回点 `commit`、析构退钉、调用面 `checked_new`/`commit` 配对、禁止 unsafe 构造；替代证据：`user_ptr_validation_r2` + QEMU 用户态拷贝路径。 |

三批合计 **11 个文件、28 条行为用例 / 69 条保留结构锁**；窄口径保持 **79 文件 / 138 处**（后续批次只替换既有断言，不清零文件读取点），纯结构锁由 55 降至 **50**。

## 剩余纯结构锁复核

剩余 50 项已按「host 可调用性」逐文件复核，详见 [`dp5-structural-lock-review.md`](dp5-structural-lock-review.md)：其中没有新增可直接 host 执行的高价值遗漏；能直接行为化的 11 个文件已在前三批完成，其余 50 项均缺少 host 可执行入口，或属于删除项/编译期元数据，保留结构锁并写明替代证据。

## 高风险候选复核
- `dhcp_policy_test.rs`：13 个用例全为源码文本，但 `src/kernel/functions/net/dhcp_policy.rs` 的 `#[cfg(test)]` 已覆盖 Idle/Discovering/Requesting/Bound T1/T2/Failed 全分支与默认配置；host 侧保留接线锁，不重复造策略镜像。
- `page_fault_vma_flags_test.rs`：3 个用例全为源码文本；`handle_page_fault` 依赖 `MmStruct`、用户页表与裸机异常入口，host 不可直接调用；I-27 行为由 QEMU 缺页路径承担。本文件继续锁“先查 VMA、不得硬编码 RWX”的形状。
- `ext2_test.rs`：已有 `Ext2SuperBlock::from_bytes` 真实解析行为用例；`utimensat` 落盘路径因无块设备 mock 只能锁源码接线，完整挂载读写由 QEMU 集成测试承担。报告“ext2 无行为测试”的旧结论已被该解析用例部分推翻，剩余缺口登记为已知限制。

## 结论
分诊完成：79 个文件全部有明确分类与用途标记；29 个混合文件的行为面已在同一文件内，50 个纯结构锁依赖内核单测或 QEMU 行为证据。**原结论“未发现需要把结构锁改成行为断言且 host 可执行的高价值遗漏”已被 DP-5 三批推翻**：`net_ipv6_addr`、`socket_wait_queue`、`net_snapshot`、`fd_table_extraction`、`dhcp_fallback_const`、`net_dual_stack_socket` 均可直接行为化；第二批把 `a10_signal_delivery` 的平行帧镜像换成真实类型尺寸、把 `td08_kernel_error` 的错误码往返换成真实 API 调用；第三批把 DHCP 策略决策、跳板机器码和 userptr fail-closed 构造换成真实 API 调用，累计 **28 条行为用例**。剩余 50 个纯结构锁已按“host 可调用性”逐文件复核（见 `dp5-structural-lock-review.md`），没有新增 host 可执行高价值遗漏，DP-5 可以收口；`ext2/exfat` 的挂载级行为缺口仍保留为已知限制。
