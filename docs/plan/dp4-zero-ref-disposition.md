# DP-4 零引用公开面逐项处置（首批）

> 状态：**进行中**。2026-12-11 完成台账对账、首批删除与高风险 50 项逐项裁定；余量 336 项尚未逐项处置，DP-4 仍为 `[ ]`。

## 1. 读数对账

R3-2 收口时台账记 `INFO=395`，本轮以 `python3 scripts/audit_unwired_pub_fn.py --json` 实测为 392。差额 3 项均为**预存失效条目**，函数已有真实调用方：

| 失效条目 | 真实调用方 | 结论 |
|---|---|---|
| `privileged/arch/aarch64/gic.rs::disable_spi` | `privileged/arch/aarch64/gic.rs` 内部 `configure_and_enable_device_spi` | 已接线，移出台账 |
| `privileged/arch/aarch64/timer.rs::read_control` | 同文件计时器读取路径 | 已接线，移出台账 |
| `privileged/pci/mod.rs::find_device` | PCI 枚举/查找路径 | 已接线，移出台账 |

本批又删除 21 项零引用公开面，另有 1 项级联失效（`privileged/sgeg/secure_boot.rs::secure_boot_is_initialized`，唯一调用方是已删除的 functions 包装）。当前实测：

- `INFO=371`，B-6 区块 371 行，`matched=371 / stale=0 / missing=0`。
- 本轮台账变化：**395 → 371**（3 项预存失效 + 21 项本批删除 + 1 项级联失效中的区块内条目；级联项原不在区块内）。

## 2. 判据与边界

### 四个根

逐项处置只认四个生产根的可达性，不以「文本零引用」直接等于「死代码」：

1. 启动路径（`src/kernel/lib.rs` 的 `kernel_init` 编排）；
2. syscall 分发表（`privileged::syscall::dispatch` 与 `functions::syscall::dispatch` 策略臂）；
3. 中断/异常入口（`isr.asm` / `exception.rs` 的 IDT、IRQ、异常帧）；
4. 驱动注册表（PCI/USB/块设备/网络设备的 probe 与 `Driver` 注册）。

### 四态

- `W` 接线：补一个从上述根出发的真实调用点；
- `D` 删除：无 ABI 面、无反射式调用、无计划引用，或明确是重复包装/空壳；
- `R` 保留：写死触发条件与责任面，不接受「未来预留」一句话；
- `V` 降可见性：本仓**不可行**，见下。

### 降可见性为什么不可行

R1 声明正则 `pub(?:\([^)]+\))?` 本就把 `pub(crate)` 计入；降级不改变 INFO。零引用 `pub(crate) fn` 又会触发 rustc `dead_code`，与 0-warning 门禁冲突，而 F9 禁止 `#[allow(dead_code)]`。因此本批不产生 `V` 态，证据沿用 [zero-ref-pub-fn-disposition-verdict.md](../report/zero-ref-pub-fn-disposition-verdict.md) 的 scratch crate 实测。

### 审计边界

- 只判仓内文本引用；`extern "C"`、`#[no_mangle]`、函数指针、宏生成调用不可见。本批删除前逐项用 `rg -w` 复核，并确认不是 `#[no_mangle]` / trait impl / 顶层 re-export。
- `refs_total=1` 可能含声明文件内的文档自指；本批删除项均另做词边界检索，不只看审计计数。
- tests 里的引用会计入 refs，因此「生产零调用、仅测试引用」不在本批 R1 集合内；这类项另归 DP-5 行为化，不混入 DP-4 删除。

## 3. 首批删除（21 项 + 1 项级联）

| # | 条目 | 判据 | 替代/说明 |
|---:|---|---|---|
| 1-8 | `functions/sgeg/secure_boot.rs::{init_secure_boot,is_secure_boot_initialized,init_tpm,is_tpm_initialized,secure_boot_syscall,tpm_syscall,hash_sha256,hash_sha256_extend}` | 整模块只被 `sgeg/mod.rs` re-export，仓内零消费者；启动已由 `privileged::sgeg::sgeg_init` 调 `secure_boot_init`/`tpm_init`，syscall 由 privileged 分发臂直连 | 删除整个 `functions/sgeg/secure_boot.rs` 与 `pub mod secure_boot;`；安全机制仍在 `privileged/sgeg/secure_boot.rs` |
| 9-10 | `functions/fs/sysfs.rs::{mount_sysfs,umount_sysfs}` | `mount_sysfs` 只检查节点表后返回 `Ok`，从未调用 `vfs_mount`；`umount_sysfs` 是空体；0.1 没有 `/sys` 挂载点，仓内零调用 | 删除；sysfs 真正进入根文件系统时从 VFS 挂载编排重新接线 |
| 11 | `functions/proc/elf.rs::is_executable` | 零调用；且 `len < 16` 后读 `[16]`/`[17]`，16/17 字节输入会越界 | 删除；ELF 类型判定由 `read_elf_prefix` + `Elf64Header` 路径承担 |
| 12-13 | `functions/sgeg/crypto.rs::{ct_eq_salt,ct_eq_password}` | 只是 `ct_eq` 的 typed 包装，仓内零调用 | 保留权威 `ct_eq`；盐/哈希比较由调用方直接走 `ct_eq` |
| 14-15 | `functions/sgeg/identity.rs::{try_genesis,create_first_identity}` | 与 privileged `pwm_try_genesis` / `pwm_create_first_identity` 及 `functions::sgeg::auth` 登录/创世路径重复，仓内零调用 | 删除；创世入口走 auth syscall 策略 |
| 16-18 | `privileged/klog/mod.rs::{log_warn,log_debug,log_crit}` | 零调用别名；生产宏 `klog_*!` 走 `log_filtered`，`log_info`/`log_err` 仍有调用 | 删除三个别名，保留 `log`/`log_filtered`/`log_info`/`log_err` |
| 19 | `privileged/proc/session.rs::get_session` | 只是 `find_session` 的 public 别名，零调用；内部调用方直接用 `find_session` | 删除 |
| 20 | `privileged/proc/user_proc.rs::create_from_binary` | legacy 裸二进制装载包装，零调用；规范路径是 `UserProcManager::create` + ELF 装载 | 删除；级联删除仅它使用的 `alloc_code_page`/`map_code_page` |
| 21 | `privileged/proc/process.rs::allocate_user_space` | 零调用；`UserProcManager::create` 自己分配用户页表 | 删除；级联删除 `process.rs` 内已无消费者的 `vmm_create_user_page_table` extern |
| 22 | `privileged/sgeg/secure_boot.rs::secure_boot_is_initialized` | 唯一调用方是第 1-8 项里的 functions 包装；删除后无其他读取方 | 级联删除；`SecureBootSubsystem::is_initialized` 方法仍保留自持 |

删除判据的共同前提：逐项 `rg -w` 零命中、非 `#[no_mangle]`、非 trait impl、非顶层 `pub use` 导出面；`make test-host` 0 warning / 0 error。

## 4. 高风险 50 项逐项裁定

风险口径：安全边界、进程/内存生命周期、中断异常入口优先；`D` 表示本批已删除，`R` 表示保留并写死触发条件。证据列中的 `refs=1/callers=0` 是 2026-12-11 R1 读数（删除项为删除前读数）。

| # | 条目 | 风险 | 处置 | 证据 / 触发条件 |
|---:|---|---|---|---|
| 1 | `functions/sgeg/secure_boot.rs::init_secure_boot` | 安全 | D | 重复 privileged 初始化；启动根已走 `sgeg_init` |
| 2 | `functions/sgeg/secure_boot.rs::is_secure_boot_initialized` | 安全 | D | 零消费者；仅 functions 包装自用 |
| 3 | `functions/sgeg/secure_boot.rs::init_tpm` | 安全 | D | 同上，`sgeg_init` 已调 `tpm_init` |
| 4 | `functions/sgeg/secure_boot.rs::is_tpm_initialized` | 安全 | D | 零消费者 |
| 5 | `functions/sgeg/secure_boot.rs::secure_boot_syscall` | 安全 | D | privileged 分发臂直连，包装无调用 |
| 6 | `functions/sgeg/secure_boot.rs::tpm_syscall` | 安全 | D | 同上 |
| 7 | `functions/sgeg/secure_boot.rs::hash_sha256` | 安全 | D | 重复 `privileged::crypto::sha256` 包装 |
| 8 | `functions/sgeg/secure_boot.rs::hash_sha256_extend` | 安全 | D | 同上 |
| 9 | `functions/sgeg/identity.rs::try_load` | 安全/持久化 | R | `refs=1/callers=0`；`persist::load_database` 已有实现，但启动根在 rootfs 挂载前不能读 `/pwm.db`。触发：可写根文件系统 + 身份管理器启动时，在 `launch_first_user_process` 解包后接线；责任：sgeg |
| 10 | `functions/sgeg/identity.rs::save_to_disk` | 安全/持久化 | R | `refs=1/callers=0`；身份变更路径尚未调用。触发：身份创建/改密/授权提交点统一调用；责任：sgeg |
| 11 | `functions/sgeg/identity.rs::load_from_disk` | 安全/持久化 | R | 同 `try_load`；保留为显式重载入口，避免与 `try_load` 二选一后失去语义 |
| 12 | `functions/sgeg/identity.rs::try_genesis` | 安全 | D | 与 privileged `pwm_try_genesis` 重复；auth 创世路径已有策略 |
| 13 | `functions/sgeg/identity.rs::create_first_identity` | 安全 | D | 与 privileged `pwm_create_first_identity` 重复 |
| 14 | `functions/sgeg/crypto.rs::ct_eq_salt` | 安全 | D | `ct_eq` 的 typed 包装，零调用 |
| 15 | `functions/sgeg/crypto.rs::ct_eq_password` | 安全 | D | 同上 |
| 16 | `privileged/arch/shadow_stack.rs::set_ssp` | 架构/CET | R | `refs=1/callers=0`；用户 shadow stack 走 `create_user_shadow_stack`，内核线程 CET 尚未启用。触发：内核 shadow stack 初始化/切换；责任：arch |
| 17 | `privileged/arch/shadow_stack.rs::is_ssp_valid` | 架构/CET | R | 同上；保留为 SSP 越界诊断原语，触发：CET 异常诊断导出 |
| 18 | `privileged/arch/shadow_stack.rs::alloc_kernel_shadow_stack` | 架构/CET | R | `refs=1/callers=0`；CPU 初始化未分配内核 shadow stack。触发：x86 CET 内核态启用；责任：arch |
| 19 | `privileged/proc/scheduler.rs::set_deadline_params` | 进程/调度 | R | `refs=1/callers=0`；`sched_setscheduler` 路径未接 `SCHED_DEADLINE`。触发：deadline 策略进入 syscall 策略；责任：proc |
| 20 | `privileged/proc/scheduler.rs::add_rt_task` | 进程/调度 | R | `refs=1/callers=0`；RT 队列注册入口，当前 RT 策略未从 syscall 路径调用。触发：`SCHED_FIFO/RR` 策略接线；责任：proc |
| 21 | `privileged/proc/cgroup.rs::try_charge` | 进程/资源 | R | `refs=1/callers=0`；cgroup 内存控制器存在，但分配器未 charge。触发：cgroup v2 内存限额接入 `pmm_alloc`/`mmap`；责任：proc/mm |
| 22 | `privileged/proc/cgroup.rs::uncharge` | 进程/资源 | R | 同上；与 `try_charge` 成对，释放路径未接 |
| 23 | `privileged/proc/cgroup.rs::check_budget` | 进程/资源 | R | CPU 配额检查未进调度 tick。触发：CPU controller 接入 `scheduler_tick`；责任：proc |
| 24 | `privileged/proc/cgroup.rs::period_reset` | 进程/资源 | R | 周期重置无调用；与 `check_budget` 同批 |
| 25 | `privileged/proc/cgroup.rs::is_over_limit` | 进程/资源 | R | 只读诊断入口；触发：/sys/fs/cgroup 或 OOM 路径导出 |
| 26 | `privileged/proc/cgroup.rs::account_read` | 进程/资源 | R | IO controller 统计未接 VFS/块层。触发：cgroup io.stat 接线；责任：proc/fs |
| 27 | `privileged/proc/cgroup.rs::account_write` | 进程/资源 | R | 同上 |
| 28 | `privileged/proc/cgroup.rs::cgroup_of` | 进程/资源 | R | 进程→cgroup 查找无生产调用；触发：cgroup 归属查询/迁移 |
| 29 | `privileged/proc/rlimit.rs::get_stack_limit` | 进程/内存 | R | `refs=1/callers=0`；RLIMIT_STACK 未进 `#PF` 栈增长路径；`#PF` 上下文不能持 `PROCESS_TABLE` 锁，需先做无锁快照。触发：栈增长专项；责任：proc/mm |
| 30 | `privileged/proc/namespace.rs::map_uid` | 安全/命名空间 | R | `refs=1/callers=0`；user namespace 的 UID 映射未进 VFS/cred 判定。触发：userns + idmap 启用；责任：proc/sgeg |
| 31 | `privileged/proc/namespace.rs::map_gid` | 安全/命名空间 | R | 同上；GID 映射未进文件权限判定 |
| 32 | `privileged/proc/session.rs::get_session` | 进程/会话 | D | `find_session` 的 public 别名，零调用 |
| 33 | `privileged/idt/table.rs::set_exception_handler` | 中断/异常 | R | `refs=1/callers=0`；异常 handler 在启动期静态装配，动态注册未用。触发：可加载异常处理器/诊断注入；责任：idt |
| 34 | `privileged/idt/table.rs::spurious_irq_count` | 中断/诊断 | R | 仅 x86_64；`/proc` 诊断未导出。触发：procfs 中断统计；责任：idt |
| 35 | `privileged/idt/types.rs::set_handler` | 中断/异常 | R | `refs=1/callers=0`；门描述符底层 setter，当前由表构造器直接写字段。触发：动态 IDT 门更新 |
| 36 | `privileged/idt/types.rs::error_code_flags` | 中断/诊断 | R | 错误码位域解析无调用；触发：异常诊断输出 |
| 37 | `privileged/idt/types.rs::dump_registers` | 中断/诊断 | R | `log` feature 下的异常帧 dump；触发：panic/fault 诊断路径 |
| 38 | `privileged/irq/mod.rs::register_tasklet` | 中断/软中断 | R | `refs=1/callers=0`；tasklet 表无注册者。触发：需要 softirq 延迟工作的驱动；责任：irq |
| 39 | `privileged/irq/mod.rs::schedule_tasklet` | 中断/软中断 | R | 同上；`raise_softirq` 已有，注册面未用 |
| 40 | `privileged/arch/x86_64/apic.rs::selftest_nmi_self` | 中断/诊断 | R | 只在取证构建由启动编排调用；正常启动不调用。触发：NMI 取证构建；责任：arch/x86_64 |
| 41 | `privileged/arch/aarch64/gic.rs::set_spi_pending` | 中断/硬件 | R | `refs=1/callers=0`；软件触发 SPI 未用。触发：设备自测/虚拟中断注入；责任：arch/aarch64 |
| 42 | `privileged/arch/aarch64/gic.rs::configure_spi_edge` | 中断/硬件 | R | 设备 SPI 当前走 level 配置；边沿触发未接。触发：边沿设备注册；责任：arch/aarch64 |
| 43 | `privileged/proc/user_proc.rs::create_from_binary` | 进程/装载 | D | legacy 裸二进制包装，零调用；规范路径 `create` + ELF 装载 |
| 44 | `privileged/proc/process.rs::allocate_user_space` | 进程/内存 | D | 零调用；`UserProcManager::create` 自建页表 |
| 45 | `privileged/io/iouring.rs::io_uring_destroy` | IO/生命周期 | R | `refs=1/callers=0`；P-08 已裁定 iouring 后置，0.1 不启用。触发：io_uring 进入 0.2 专项；责任：io |
| 46 | `privileged/io/iouring.rs::io_uring_reap` | IO/生命周期 | R | 同上；CQE 收割未接 syscall |
| 47 | `privileged/mm/kpti.rs::invpcid_flush_single` | 内存/安全 | R | `refs=1/callers=0`；当前 KPTI 刷新走批量/其他 helper。触发：PCID 单地址刷新优化；责任：mm |
| 48 | `privileged/mm/kpti.rs::kpti_user_pml4_or_kernel` | 内存/安全 | R | `refs=1/callers=0`；KPTI 关闭时回退内核根的 helper，当前调用方直接读 `USER_PML4`。触发：KPTI 双路径统一；责任：mm |
| 49 | `privileged/mm/mod.rs::arm_entry_injection` | 内存/验收 | R | tick-stall P5 注入器，已裁定「保留在代码中但默认惰性」；不调用则完全不生效。触发：入口/出口状态机验收 |
| 50 | `privileged/mm/mod.rs::arm_syscall_window_injection` | 内存/验收 | R | 同上；syscall 入口窗口注入，掩码 bit5 |

## 5. 余量与下一批

- 当前 371 项 = 高风险剩余 35 项（上表 `R`）+ 余量 336 项。
- 336 项不再按「整批未来预留」处理，下一批按模块集中面推进：
  - `functions/fs`（含各 FS mount/umount、EGFS dedup/raidz 等）；
  - `functions/driver`（xhci/ahci/acpi/serial 寄存器与 probe 辅助）；
  - `privileged/arch`（APIC/IOAPIC/GIC/MMU 诊断与能力面）；
  - `privileged/mm` / `privileged/sync` / `privileged/freg` 机制钩子；
  - `functions/ipc`、`functions/net`、`functions/timer` 策略面。
- 每个条目仍按 `W/D/R` 三态落表；`V` 不再作为候选。删除前必须逐项过 `rg -w` + `#[no_mangle]`/trait/re-export 三查。

## 6. 验证

- `python3 scripts/audit_unwired_pub_fn.py --json`：`INFO=371`，台账 `matched=371 / stale=0 / missing=0`。
- `./ci/build.sh all`：`BUILD_ALL_RC=0`，双架构链接与 host 门禁通过。
- `make test-host`：`TEST_HOST_RC=0`，0 warning / 0 error，内核测试套件 `ALL 180 TESTS PASSED (49 skipped)`。
- `make test-kernel-host`：`TEST_KERNEL_HOST_RC=0`，12 + 826 + 771 项全通过。
- `make -f Makefile.ci ci-rustdoc`：`RUSTDOC_RC=0`，双架构 0 源码级 link 错误 / 0 私有项链接。
- `bash ci/audit.sh full`：`AUDIT_RC=0`，full 档全部腿通过（含双架构 check、clippy/fmt、核心审计、Lockbud、QEMU/P-62 与 D5 EGFS 磁盘腿）。
- 首轮 full audit 在 D5 aarch64 EGFS 二启腿偶发红：`scripts/aarch64_egfs_disk_boot_test.sh` 的 `boot_once` 只等到 `[SWROOT] PASS` 就杀 QEMU，而 `dev_mount()` 在其后才打印 `[DEVMNT] PASS`，读数依赖串口刷新时序。已把三相终态改为 `[DEVMNT] PASS`，并把 `[DEVMNT] FAIL` 纳入提前失败收尾；同步更新 `host-tests/tests/ci_aarch64_egfs_disk_leg_test.rs` 的形状锁。连续 3 次单独复跑均 `RC=0`，随后 full audit `AUDIT_RC=0`。
- `python3 tools/check_doc_paths.py`：`OK: 无文档路径漂移`。
- `git diff --check`：通过。
- 发布面 `AUDIT_RELEASE=1` 仍留到 DP-7；本批不触发发版。
