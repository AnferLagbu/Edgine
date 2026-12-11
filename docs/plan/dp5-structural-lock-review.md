# DP-5 纯结构锁二次复核（50 项）

日期：2026-12-11

口径：对 `test-text-assertion-triage.md` 中剩余的 50 个纯结构锁逐文件判断 host 可调用性。判定分四类：**不可 host 执行**（裸机异常/架构汇编/QEMU 时序）、**需全局或生命周期**（进程表/调度器/分配器/全局单例）、**需块设备或挂载上下文**、**编译期/元数据/删除项反回归**。没有新增的 host 可执行高价值遗漏；已能直接行为化的 11 个文件在前三批完成。

| 文件 | 判定 | 依据与替代证据 |
|---|---|---|
| `elf_dual_image_wiring_test.rs` | 需进程地址空间 | `execve`/双映像装载要 `Process`、mm、ELF 解释器与用户栈；host 只做文本接线锁。替代：QEMU execve e2e + ELF loader 内核单测。 |
| `privileged_spinlock_migration_test.rs` | 编译期/全树策略 | 对象是「全 privileged 不得再用 `spin::Mutex`/`SpinOnce`」的源码策略，没有运行期实例。替代：`ci/audit.sh full` + 双架构编译。 |
| `sigaltstack_test.rs` | 裸机/全局状态 | 替代栈决策内联于 `do_signal_deliver`，依赖 `PROCESS_TABLE`、异常帧和默认信号动作；文件已记录 B08-20 不可 host 直测。替代：QEMU `[SIG]` 探针。 |
| `test_runner_init_test.rs` | 全局初始化 | `register_tests`/`prepare_test_env` 会重复注册并初始化 DevFS/ProcFS 全局单例，host 调用会污染测试进程。替代：内核测试 runner 真实启动腿。 |
| `arch_isr_debug_removed_test.rs` | 删除项/反回归 | 锁的是已删除的 `out 0x3F8` 诊断残留和汇编帧形状，没有可调用的运行期 API。替代：源码反回归 + QEMU 启动无诊断输出。 |
| `egfs_trait_abstract_test.rs` | 编译期结构 | trait 存在与「无循环 sibling use」是模块边界/编译期事实；EGFS 行为面由 `egfs_test`/dataset 用例覆盖。替代：EGFS 集成测试 + 编译。 |
| `page_fault_vma_flags_test.rs` | 裸机异常入口 | `handle_page_fault` 依赖 `MmStruct`、用户页表和裸机 #PF 入口，host 不可直接调用。替代：QEMU 缺页/COW 路径。 |
| `feature_attr_minimal_test.rs` | 编译期/元数据 | 锁 `Cargo.toml`/`lib.rs` 的 feature 集合与 `core::arch::asm!` 迁移，属于构建元数据。替代：双架构构建门禁。 |
| `lockdep_low_overhead_test.rs` | 全局状态/低收益 | lockdep 全局表、锁序与日志延后都在内核运行期；host 模拟会复制整套锁模型，边际收益低。替代：内核 lockdep 单测 + QEMU。 |
| `nic_probe_arch_neutral_test.rs` | 编译期 cfg | 网卡探测的架构互斥是 `cfg` 与驱动注册形状，运行期由具体设备枚举验证。替代：双架构构建 + QEMU 网卡启动。 |
| `uaccess_pin_contract_test.rs` | 需页表/生命周期 | pin 协议依赖用户页表、帧引用计数、`VMM_LOCK` 与直射区，host 无等价模型。替代：内核 pin 单测 + QEMU 用户拷贝路径。 |
| `a16_current_mm_task_source_test.rs` | 源码单一真源 | 锁「当前任务 `Process.mm` 是唯一地址空间来源」的访问器形状，运行期需要真实进程上下文。替代：编译期访问器 + QEMU 进程切换。 |
| `aarch64_boot_page_table_zeroing_test.rs` | 架构启动汇编 | 三页 boot 页表清零与 MMU/UART 顺序发生在 aarch64 启动汇编。替代：aarch64 QEMU 启动 + 构建门禁。 |
| `aarch64_cow_fault_wiring_test.rs` | 架构异常路径 | COW 恢复、KPTI 槽位、ESR 适配与帧生命周期都是 aarch64 异常/页表路径。替代：aarch64 QEMU 缺页/COW 腿。 |
| `aarch64_el0_frame_symmetry_test.rs` | 架构异常帧 | EL0 压帧/恢复对称性由异常汇编与 `tpidrro` stash 保证，host 无异常入口。替代：aarch64 QEMU 用户态/信号腿。 |
| `aarch64_el0_irq_reachable_test.rs` | 架构异常路径 | EL0 IRQ 可达性取决于 SPSR/RFLAGS 与异常帧保存，需真实中断。替代：aarch64 QEMU 抢占/时钟腿。 |
| `aarch64_el1_view_minimal_test.rs` | 页表/架构 | EL1 视图只含用户页、不含内核 DRAM 块，是页表构造不变量。替代：aarch64 KPTI QEMU 腿。 |
| `aarch64_eret_window_mask_test.rs` | 架构异常返回 | ERET 前屏蔽窗口是汇编时序（P-32 flaky 根因），host 无法复现。替代：aarch64 QEMU 中断/返回压力腿。 |
| `aarch64_low_identity_retirement_test.rs` | 架构启动/页表 | TTBR0 低恒等退役、AP trampoline 清零与高别名切换在启动汇编。替代：aarch64 QEMU SMP 启动。 |
| `aarch64_low_identity_split_test.rs` | 架构页表 | TTBR0/TTBR1 根拆分与 AP 双根是启动页表构造。替代：aarch64 QEMU SMP 启动。 |
| `aarch64_pa_va_conversion_unify_test.rs` | 架构地址换算 | 高半区 PA→VA 单一入口贯穿启动、PMM、kmalloc、VMM，需真实地址布局。替代：aarch64 QEMU 全腿 + 编译。 |
| `ci_uefi_boot_leg_test.rs` | CI 脚本接线 | 锁 `audit.sh` 的 UEFI 腿调用与判据红/绿分支，不是内核 API。替代：`bash ci/audit.sh full` 真跑 OVMF。 |
| `dns_dual_stack_test.rs` | 私有/协议栈 | `merge_dns_servers` 是 `pub(crate)`，查询路径依赖 DHCPv6 ctx、smoltcp DNS 和真实网络。替代：`dns.rs` 内联单测 + QEMU 双栈 e2e。 |
| `eevdf_btreemap_bench_test.rs` | 基准/决策锁 | 基准测的是通用 `BTreeMap`，不是内核 `EevdfRunQueue`；源码锁固化「暂不换 intrusive RB tree」的决策。替代：基准读数 + EEVDF 内核单测。 |
| `elf_loader_racy_cell_test.rs` | 需进程上下文 | 真实 ELF loader 需要 `Process`/mm/页分配；文件里的双线程测试只是自包含 mock，不能替代内核路径。替代：QEMU execve + loader 单测。 |
| `i43_block_bridge_test.rs` | 块设备/驱动 | 锁 EDGF 块设备注册入口与驱动 thunk，需块设备和挂载上下文。替代：QEMU AHCI/NVMe 磁盘腿。 |
| `kpti_x86_user_table_test.rs` | 页表/架构 | KPTI 用户页表装配、trampoline 上界与内核高半区映射是页表/汇编不变量。替代：QEMU KPTI + 双架构构建。 |
| `mm_refcount_lifecycle_test.rs` | 内核生命周期 | `MmStruct` 引用计数、`Box::from_raw`、cr3 分层与 fork/exec 所有权需真实进程生命周期。替代：QEMU fork/exec/exit 压力腿。 |
| `mmap_no_mm_fail_closed_test.rs` | syscall/当前进程 | `mmap/munmap` 无 mm 路径依赖当前进程与 syscall 入口，host 无当前任务。替代：QEMU 用户态 mmap 负控制。 |
| `net_sockaddr_in6_test.rs` | 私有 C ABI | `SockaddrIn6` 私有、`write_sockaddr`/`parse_endpoint_trait` 为 `pub(crate)`；host 不能直接构造/调用。替代：QEMU 双栈 socket e2e。 |
| `net_tx_drop_observability_test.rs` | 设备桥私有 | `EGDFTxToken` 与 `NetOps::send` 在 smoltcp 设备桥内部，需驱动/网卡上下文。替代：QEMU 网络 e2e + TX 掉帧日志。 |
| `numa_alloc_wiring_test.rs` | 分配器内部 | `PMM::alloc_pages`、`select_numa_node` 与 NUMA policy 是内核分配器内部状态。替代：NUMA 内核单测 + QEMU。 |
| `nvme_ahci_activation_test.rs` | 硬件/存储 | NVMe/AHCI wire 类型、HBA 寄存器与 `storage_init` 退位需真实控制器。替代：QEMU AHCI/NVMe 存储腿。 |
| `nx_ifetch_fault_shape_test.rs` | 裸机 #PF | NX 取指缺页与可执行 VMA 按需分配在 x86_64 #PF 处理器内。替代：QEMU NX/取指缺页腿。 |
| `p24_neighbor_rate_limit_test.rs` | vendored 私有 | 锁的是 vendored smoltcp `neighbor.rs` 的私有 `silent_until` 形状；上游内部 `#[cfg(test)]` 不作为 gate。替代：vendored 内联测试 + QEMU 邻居发现。 |
| `p78_boot_entry_barrier_test.rs` | 启动/调度 | 首个用户进程的 P-21 投送屏障依赖 boot → schedule → 用户态的真实顺序。替代：QEMU 启动/调度腿。 |
| `p78_wait_reap_blocking_test.rs` | 调度/回收 | wait4 阻塞与子组退出唤醒依赖调度器阻塞队列和进程回收。替代：QEMU wait/reap e2e。 |
| `plan_b_inode_test.rs` | VFS/块设备 | 30 条多为 Inode/OpenFile/VFS 分发形状；`FdTable` 的 first-fit/close 已由 `fd_table_extraction` 行为覆盖，其余需挂载上下文。替代：EGFS/VFS 集成 + QEMU。 |
| `safety_boilerplate_test.rs` | 静态文本 | 锁 `// SAFETY:` 注释差异化与全树清单，没有运行期对象。替代：`ci/audit.sh full` 的 unsafe/SAFETY 检查。 |
| `sched_current_type_consistency_test.rs` | 删除项/反回归 | 锁线程级调度器已删除、不得复活；这是源码不存在性。替代：编译 + 调度器单测。 |
| `session_per_process_test.rs` | 全局/进程字段 | Session 全局单例退役、字段迁入 `Process`，需进程表与 per-process 生命周期。替代：进程/会话 QEMU 腿。 |
| `smoltcp_integration_runtime_test.rs` | 协议栈/句柄域 | `SocketHandle` 域、`handle_map` 与 smoltcp socket 生命周期需真实网络栈。替代：QEMU socket e2e。 |
| `smoltcp_vendored_test.rs` | 依赖元数据 | 锁 vendored 版本、path 依赖与无本地补丁，属于 `Cargo.toml`/git 状态。替代：构建 + `git diff` 清洁检查。 |
| `socket_multicast_membership_test.rs` | 需扩公共面 | `McastRegistry` 算法本身可 host 调用，但地址类型 `smoltcp::wire::IpAddress` 未在公共面 re-export；为测试扩 API 收益低，且内联单测已覆盖全部引用计数分支。替代：mcast 内联单测 + QEMU 组播 e2e。 |
| `td09_log_sink_test.rs` | 全局注册表/unsafe | `klog_register_sink` 是 unsafe 全局注册表，host 模拟需伪造内核启动与并发发射锁。替代：klog 内核单测 + QEMU 启动日志。 |
| `td11_12_13_klog_cleanup_test.rs` | 宏接线/源码 | GPF/DF/定时器错误路径的 klog 宏接线是源码形状，异常路径需裸机入口。替代：QEMU 异常/定时器腿。 |
| `td15_fd_numeric_space_retired_test.rs` | 删除项/反回归 | 全局数值 FD 编号空间已退役，锁符号/模块不存在性与单一容量来源。替代：编译 + fd 对象模型测试。 |
| `user_proc_reclaim_contract_test.rs` | 裸机生命周期 | `USER_PROC_MANAGER` 镜像、`Box::from_raw`、cr3/栈所有权与进程退出路径需裸机生命周期。替代：QEMU 进程退出/exec 压力腿。 |
| `usermode_ring3_test.rs` | 架构切换 | `enter_user_mode` 是 noreturn，x86_64 `swapgs+iretq` / aarch64 `eret` 需真实内核态切换。替代：QEMU 首用户进程腿。 |
| `virtio_net_arch_unify_test.rs` | 编译期 cfg | 锁 virtio-net 驱动的架构互斥与 `let` 赋值形状，运行期由设备枚举验证。替代：双架构构建 + QEMU virtio-net。 |

## 结论

- 50 项全部有明确判定，逐项保留理由与替代证据；没有再把「源码里出现某字符串」当成行为验证。
- 已在三批中把 11 个文件、28 条断言改为真实 API/真实类型/真实机器码行为；剩余 50 项均缺少 host 可执行入口，或属于删除项/编译期元数据，保留结构锁是诚实选择。
- 与行为化的边界：`socket_multicast_membership_test` 的 `McastRegistry` 算法本可 host 调用，但公共面未暴露 `smoltcp::wire::IpAddress`；为测试扩 API 的收益低于内联单测 + QEMU 已有覆盖，登记为已知的「可做但暂不做」，不作为 host 高价值遗漏。
