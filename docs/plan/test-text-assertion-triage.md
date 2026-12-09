# R3-4 测试文本断言分诊
日期：2026-12-09
## 口径
本表只统计 **host-tests 直接读取 `src/kernel` 源码** 的断言点：`read_to_string` / `include_str!` 调用点前后窗口内出现 `src/kernel`、`../../src` 或 `../src/kernel`。CI/构建脚本源码读取另属门禁结构锁，不在本表。按此口径当前为 **80 文件 / 139 处**；里程碑报告中的 91/146 含更宽的文件面（脚本、构建与用户态源码），二者不是同一集合。
- 总文件：**80**，总读取点：**139**
- 混合（同文件另有 `edgine::` 运行时行为用例）：**19**
- 纯结构锁（无运行时内核调用，靠源码形状/符号存在）：**61**
- 本轮补 `R3-4 结构锁` 用途标记：**35** 个此前未在头部说明用途的文件；其余 45 个已有“结构锁/静态契约/源码文本”等等价说明。
- 本轮补行为用例：**1** 个（`td10_utime_stime_test::test_in_kern_toggle_round_trip_behavior` 直接调用 `proc_set_in_kern` / `proc_get_in_kern` 验证标记往返）。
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
| `a10_signal_delivery_test.rs` | 4 | 5 | 结构锁 |
| `privileged_spinlock_migration_test.rs` | 4 | 6 | 结构锁 |
| `sigaltstack_test.rs` | 4 | 2 | 结构锁 |
| `test_runner_init_test.rs` | 4 | 4 | 结构锁 |
| `arch_isr_debug_removed_test.rs` | 3 | 8 | 结构锁 |
| `egfs_trait_abstract_test.rs` | 3 | 3 | 结构锁 |
| `fd_table_extraction_test.rs` | 3 | 7 | 结构锁 |
| `page_fault_vma_flags_test.rs` | 3 | 3 | 结构锁 |
| `feature_attr_minimal_test.rs` | 2 | 3 | 结构锁 |
| `lockdep_low_overhead_test.rs` | 2 | 8 | 结构锁 |
| `nic_probe_arch_neutral_test.rs` | 2 | 2 | 结构锁 |
| `sigreturn_trampoline_shape_test.rs` | 2 | 2 | 结构锁 |
| `td08_kernel_error_test.rs` | 2 | 7 | 结构锁 |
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
| `dhcp_fallback_const_test.rs` | 1 | 5 | 结构锁 |
| `dhcp_policy_test.rs` | 1 | 14 | 结构锁 |
| `dns_dual_stack_test.rs` | 1 | 5 | 结构锁 |
| `eevdf_btreemap_bench_test.rs` | 1 | 3 | 结构锁 |
| `elf_loader_racy_cell_test.rs` | 1 | 6 | 结构锁 |
| `i43_block_bridge_test.rs` | 1 | 4 | 结构锁 |
| `kpti_x86_user_table_test.rs` | 1 | 13 | 结构锁 |
| `mm_refcount_lifecycle_test.rs` | 1 | 7 | 结构锁 |
| `mmap_no_mm_fail_closed_test.rs` | 1 | 2 | 结构锁 |
| `net_dual_stack_socket_test.rs` | 1 | 6 | 结构锁 |
| `net_ipv6_addr_test.rs` | 1 | 7 | 结构锁 |
| `net_snapshot_test.rs` | 1 | 15 | 结构锁 |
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
| `socket_wait_queue_test.rs` | 1 | 24 | 结构锁 |
| `td09_log_sink_test.rs` | 1 | 11 | 结构锁 |
| `td11_12_13_klog_cleanup_test.rs` | 1 | 7 | 结构锁 |
| `td15_fd_numeric_space_retired_test.rs` | 1 | 3 | 结构锁 |
| `user_proc_reclaim_contract_test.rs` | 1 | 8 | 结构锁 |
| `usermode_ring3_test.rs` | 1 | 7 | 结构锁 |
| `userptr_copy_contract_test.rs` | 1 | 7 | 结构锁 |
| `virtio_net_arch_unify_test.rs` | 1 | 2 | 结构锁 |

## 高风险候选复核
- `dhcp_policy_test.rs`：13 个用例全为源码文本，但 `src/kernel/functions/net/dhcp_policy.rs` 的 `#[cfg(test)]` 已覆盖 Idle/Discovering/Requesting/Bound T1/T2/Failed 全分支与默认配置；host 侧保留接线锁，不重复造策略镜像。
- `page_fault_vma_flags_test.rs`：3 个用例全为源码文本；`handle_page_fault` 依赖 `MmStruct`、用户页表与裸机异常入口，host 不可直接调用；I-27 行为由 QEMU 缺页路径承担。本文件继续锁“先查 VMA、不得硬编码 RWX”的形状。
- `ext2_test.rs`：已有 `Ext2SuperBlock::from_bytes` 真实解析行为用例；`utimensat` 落盘路径因无块设备 mock 只能锁源码接线，完整挂载读写由 QEMU 集成测试承担。报告“ext2 无行为测试”的旧结论已被该解析用例部分推翻，剩余缺口登记为已知限制。

## 结论
分诊完成：80 个文件全部有明确分类与用途标记；19 个混合文件的行为面已在同一文件内，61 个纯结构锁依赖内核单测或 QEMU 行为证据。未发现需要“把结构锁改成行为断言”且 host 可执行的高价值遗漏；`ext2/exfat` 的挂载级行为缺口保留为已知限制，不在本轮用文本断言冒充行为验证。
