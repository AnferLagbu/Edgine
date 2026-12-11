# DP-4 零引用公开面逐项处置（分批）

> 状态：**已完成**。2026-12-11 完成台账对账、首批删除、高风险 50 项裁定、`functions/fs`、`functions/driver`、`privileged/arch`、`privileged/driver`、`privileged/mm` + `privileged/proc`、`privileged/freg`、`functions/ipc` + `privileged/sync` + `privileged/idt`、尾批非 SGEG 余量处置，以及 SGEG 12 项冻结；当前 `INFO=344`：高风险 35 R、FS 71 R、driver 69 R、arch 38 R、privileged/driver 17 R、mm 16 R、privileged/proc 14 R、freg 14 R、ipc 12 R、sync 12 R、idt 11 R、pci 8 R、dma 6 R、net 5 R、functions/proc 4 R、SGEG 12 冻结 R；余量 0，DP-4 已收口。

## 1. 读数对账

R3-2 收口时台账记 `INFO=395`，本轮以 `python3 scripts/audit_unwired_pub_fn.py --json` 实测为 392。差额 3 项均为**预存失效条目**，函数已有真实调用方：

| 失效条目 | 真实调用方 | 结论 |
|---|---|---|
| `privileged/arch/aarch64/gic.rs::disable_spi` | `privileged/arch/aarch64/gic.rs` 内部 `configure_and_enable_device_spi` | 已接线，移出台账 |
| `privileged/arch/aarch64/timer.rs::read_control` | 同文件计时器读取路径 | 已接线，移出台账 |
| `privileged/pci/mod.rs::find_device` | PCI 枚举/查找路径 | 已接线，移出台账 |

本批又删除 21 项零引用公开面，另有 1 项级联失效（`privileged/sgeg/secure_boot.rs::secure_boot_is_initialized`，唯一调用方是已删除的 functions 包装）。当前实测：

- 首批后 `INFO=371`，B-6 区块 371 行，`matched=371 / stale=0 / missing=0`；FS 批后读数见 1.1。
- 本轮台账变化：**395 → 371**（3 项预存失效 + 21 项本批删除 + 1 项级联失效中的区块内条目；级联项原不在区块内）。

### 1.1 `functions/fs` 批后读数

`functions/fs` 原审计面 76 项（`refs=1 / callers=0`）。本批删除 5 项审计条目、1 项因同名遮蔽解除而暴露的 `egfs/dataset.rs::get_ref_count`、2 项未入审计的 `reset_stats` 级联空壳，FS 余量 71 项全部定档为 R。删除前后读数：

- `INFO`：371 → **366**；`pub_fns_scanned`：6457 → 6456。
- B-6 区块：371 → **366** 行（移除 5 条；3 项非区块条目不入行数），`matched=366 / stale=0 / missing=0`。
- 余量：**260 项**（= 366 − 高风险 35 − FS R 71），尚未逐项处置。

### 1.2 `functions/driver` 批后读数

`functions/driver` 原审计面 73 项。本批删除 4 项（整模块 `firmware.rs` 2 项 + `display/controller.rs` 2 项统计读面），余 69 项全部定档为 R。删除前后读数：

- `INFO`：366 → **362**；`pub_fns_scanned`：6456 → 6452。
- B-6 区块：366 → **362** 行（移除 4 条），`matched=362 / stale=0 / missing=0`。
- 余量：**187 项**（= 362 − 高风险 35 − FS R 71 − driver R 69），尚未逐项处置。

### 1.3 `privileged/arch` 批后读数

`privileged/arch` 原审计面 44 项。本批删除 6 项（`aarch64/mmu.rs` 3 项纯算术构造器、`x86_64/apic.rs` 2 项重复 LINT 包装、`x86_64/gdt.rs` 1 项与 TSS 语义不符的构造器），余 38 项全部定档为 R。删除前后读数：

- `INFO`：362 → **356**；`pub_fns_scanned`：6452 → **6446**。
- arch 审计面：44 → **38**（`shadow_stack` 3、`aarch64/mmu` 5、`aarch64/timer` 2、`aarch64/gic` 4、`x86_64/gdt` 1、`x86_64/apic` 15、`x86_64/acpi` 2、`x86_64/ioapic` 6）。
- B-6 区块：362 → **356** 行（移除 6 条），`matched=356 / stale=0 / missing=0`。
- 余量：**143 项**（= 356 − 高风险 35 − FS R 71 − driver R 69 − arch R 38），尚未逐项处置。

### 1.4 `privileged/driver` 批后读数

`privileged/driver` 原审计面 22 项。本批删除 5 项（`power.rs` 2 项 C-state 元数据查表、`uefi.rs` 3 项空状态/重复便利入口），余 17 项全部定档为 R。删除前后读数：

- `INFO`：356 → **351**；`pub_fns_scanned`：6446 → **6441**。
- `privileged/driver` 审计面：22 → **17**。
- B-6 区块：356 → **351** 行（移除 5 条），`matched=351 / stale=0 / missing=0`。
- 余量：**121 项**（= 351 − 高风险 35 − FS R 71 − driver R 69 − arch R 38 − privileged/driver R 17），尚未逐项处置。

### 1.5 `privileged/mm` + `privileged/proc` 批后读数

`privileged/mm` 审计面 16 项，逐项定档后全部为 R，不删代码。`privileged/proc` 审计面 15 项，其中 `canary.rs::set_per_proc_seed` 判 D，其余 14 项为 R。删除前后读数：

- `INFO`：351 → **350**；`pub_fns_scanned`：6441 → **6440**。
- `privileged/mm` 审计面：16 → **16**（全 R）；`privileged/proc` 审计面：15 → **14**（1 D / 14 R）。
- B-6 区块：351 → **350** 行（移除 1 条），`matched=350 / stale=0 / missing=0`。
- 余量：**90 项**（= 350 − 高风险 35 − FS R 71 − driver R 69 − arch R 38 − privileged/driver R 17 − mm R 16 − proc R 14），尚未逐项处置。

`set_per_proc_seed` 的删除判据：`PER_PROC_SEED` 只有该 setter 一个写入方、没有任何读取方；进程 canary 的真实来源是 `Process::stack_canary`，在进程创建时由 `generate_canary()` 初始化，`process_get_current_canary()` 也只读该字段。保留静态种子会制造“每进程种子已生效”的假象，删除后 canary 取值路径不变。

### 1.6 `privileged/freg` 批后读数

`privileged/freg` 审计面 14 项，逐项定档后全部为 R，不删代码。本批没有改变零引用集合：

- `INFO`：维持 **350**；`pub_fns_scanned`：维持 **6440**。
- B-6 区块：维持 **350** 行，`matched=350 / stale=0 / missing=0`。
- 余量：**76 项**（= 350 − 高风险 35 − FS R 71 − driver R 69 − arch R 38 − privileged/driver R 17 − mm R 16 − proc R 14 − freg R 14），尚未逐项处置。

freg 这批的“零引用”有三类不同成因，不能合并成一句“未使用”：配额簇是已裁定保留的完整性与未来策略面；`lock_fast` 是免检查点的设计决策面；`snapshot.rs` 的 3 个 `test_*` 位于 `#[cfg(feature = "kernel_test")]` 模块，审计声明侧不感知 cfg，属构造性零引用。三类分别落表，不用同一个触发条件糊过去。

### 1.7 `functions/ipc` + `privileged/sync` + `privileged/idt` 批后读数

三块审计面共 35 项（IPC 12、sync 12、idt 11），逐项定档后全部为 R，不删代码。本批没有改变零引用集合：

- `INFO`：维持 **350**；`pub_fns_scanned`：维持 **6440**。
- B-6 区块：维持 **350** 行，`matched=350 / stale=0 / missing=0`。
- 余量：**41 项**（= 350 − 高风险 35 − FS R 71 − driver R 69 − arch R 38 − privileged/driver R 17 − mm R 16 − proc R 14 − freg R 14 − ipc R 12 − sync R 12 − idt R 11），尚未逐项处置。

这三块都没有“可删”的共同理由：IPC 是待用户态接线的 API/FFI 面，sync 是同步原语族完整性面，idt 是中断/异常入口与诊断面。把它们按“零引用”直接删掉，会分别打断用户态 ABI、锁原语族和异常处理入口。

### 1.8 尾批与 SGEG 冻结后读数

尾批处置 29 项非 SGEG 条目（CPU 6 删除、PCI 8 R、DMA 6 R、net 5 R、functions/proc 4 R），另按用户裁定把 SGEG 12 项整体冻结为 R：

- `INFO`：350 → **344**；`pub_fns_scanned`：6440 → **6434**。
- B-6 区块：350 → **344** 行（移除 CPU 6 条），`matched=344 / stale=0 / missing=0`。
- 余量：**0 项**。344 = 高风险 35 R + `functions/fs` 71 R + `functions/driver` 69 R + `privileged/arch` 38 R + `privileged/driver` 17 R + `privileged/mm` 16 R + `privileged/proc` 14 R + `privileged/freg` 14 R + `functions/ipc` 12 R + `privileged/sync` 12 R + `privileged/idt` 11 R + `privileged/pci` 8 R + `privileged/dma` 6 R + `functions/net` 5 R + `functions/proc` 4 R + SGEG 12 R（冻结）。

DP-4 的“处置完成”指 344 项零引用公开面全部有 W/D/R 定档与责任面，不等于 344 项都已接线；R 项的触发条件仍按各自条目追踪。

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

## 5. `functions/fs` 余量处置（76 项）

### 5.1 本批删除（审计面 5 项 + 非审计面 3 项）

| # | 条目 | 数量 | 判据 | 级联 / 说明 |
|---:|---|---:|---|---|
| 1 | `functions/fs/flock.rs::{flock_ops,posix_lock_ops}` | 2 | 仅读取 `FLOCK_OPS` / `POSIX_LOCK_OPS`，仓内零调用；统计无导出面 | 删除两个静态计数器与 `sys_flock` / `sys_posix_lock` 内两处 `fetch_add`；保留 `flock_count` / `posix_lock_count`（表占用诊断） |
| 2 | `functions/fs/inotify.rs::inotify_stats` | 1 | `INOTIFY_OPS` 的唯一读者，仓内零调用；实例数可另由实例表求值 | 删除静态计数器与 `sys_inotify_init1` / `add_watch` / `rm_watch` 三处 `fetch_add`，并移除 `Ordering` 导入 |
| 3 | `functions/fs/dcache.rs::icache_get_ref_count` | 1 | 私有 `get_ref_count` 的 public 诊断包装，仓内零调用 | 级联删除私有 `get_ref_count`；`ref_count` 字段仍被 `try_evict_entries` 的 `ref_count == 0` 使用，不删字段 |
| 4 | `functions/fs/ramfs.rs::is_read_only` | 1 | `O_RDONLY` 位测试包装，仓内零调用；同族 `is_writable` 保留 | 删除；文件打开标志的只读判定由调用方直接看 `VfsOpenFlags` |
| 5 | `functions/fs/egfs/dataset.rs::get_ref_count` | 1 | 与 `dcache::get_ref_count` 同名遮蔽解除后暴露；只读 `pub ref_count: AtomicU64`，仓内零调用 | 删除 getter，保留 `pub ref_count` 字段；不改变数据集引用计数语义 |
| 6 | `functions/fs/flock.rs::reset_stats` | 1 | 只重置第 1 项已删的两个 ops 计数器，失去唯一语义 | 级联删除；`flock_count` / `posix_lock_count` 的计数不受影响 |
| 7 | `functions/fs/dcache.rs::reset_stats` | 1 | 只重置 dcache/icache 命中计数器，仓内零调用 | 级联删除；`icache_hit_rate` / `dcache_count` / `icache_count` 仍由 procfs 读取，计数器保留 |

删除前逐项 `rg -w` 复核，均非 `#[no_mangle]`、非 trait impl、非顶层 `pub use` 导出；`cargo check --release --lib` 0 诊断；`python3 scripts/audit_unwired_pub_fn.py` 由 `INFO=371` 降至 **366**，`HIGH=0`。

### 5.2 保留 R（71 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `cgroupfs::{delete_group,mount_cgroupfs,umount_cgroupfs}` | 3 | 触发：cgroupfs 作为 `/sys/fs/cgroup` 挂载并暴露层级删除；当前 cgroup syscall 只管理控制组，未接 VFS 挂载。责任：fs/proc |
| 2 | `configfs::{delete_dir,mount_configfs,umount_configfs}` | 3 | 触发：configfs 挂载及内核对象配置目录删除；0.1 无 configfs 消费者。责任：fs |
| 3 | `devfs::{is_virtual,is_physical}` | 2 | 触发：devfs 读写分发需要按 `DevKind` 区分虚拟/物理设备；当前分发直接匹配 `DevType` 变体。历史 B-3 已按硬件原语面保留，本批不翻案。责任：fs/driver |
| 4 | `devpts::{alloc_pty,free_pty,get_pty,pty_exists,pty_count,umount_devpts}` | 6 | 触发：`/dev/pts` 挂载 + PTY 分配/释放路径；`umount_devpts` 当前误调 mount 辅助函数，接线前必须先修正。责任：fs/tty |
| 5 | `flock::{flock_count,posix_lock_count}` | 2 | 触发：procfs `locks` 导出锁表占用；计数由锁表 `count` 字段维护，保留为诊断读面。责任：fs |
| 6 | `egfs/bp::{with_gang,is_gang,is_encrypted,set_encrypted,is_data,is_metadata}` | 6 | 触发：EGFS 块指针的 gang / 加密 / 数据-元数据分类特性启用；当前 0.1 池只用普通 BP。责任：egfs |
| 7 | `egfs/dataset.rs::list_entries` | 1 | 触发：EGFS 根数据集通过 VFS `readdir` 暴露；当前 `dir_zap` 只内部维护。责任：egfs |
| 8 | `egfs/dedup::{cas_init,cas_lookup,cas_insert,cas_ref_inc,cas_ref_count,cas_is_known,cas_stats,sha256_matches,cas_aware_write,cas_aware_free}` | 10 | 触发：数据集 `dedup=on` 且写/释放路径进入 CAS 索引；`cas_stats` 为去重命中统计，`sha256_matches` 为内容校验。责任：egfs |
| 9 | `egfs/dmu.rs::is_zap` | 1 | 触发：DMU 对象打开分发需要识别 ZAP 对象；当前对象类型分支未接 ZAP。责任：egfs |
| 10 | `egfs/raidz::{generate_parity,reconstruct_data,create_stripe,scrub_block}` | 4 | 触发：raidz vdev 创建、降级重建与 scrub；0.1 池未启用 raidz。责任：egfs |
| 11 | `egfs/spa::{sync_uberblock,is_disk_present,is_formatted}` | 3 | 触发：EGFS 池导入/格式化/磁盘存在性探测；当前启动只走固定盘探测。责任：egfs |
| 12 | `egfs/txg::{drain_free,drain_io,get_open_txg_mut,add_free_to_open,add_io_to_open}` | 5 | 触发：开放 txg 的异步 free/IO 队列启用；当前同步提交路径不经过这些队列。责任：egfs |
| 13 | `egfs/zil::{new_setattr,new_dedup_unref}` | 2 | 触发：setattr 与 dedup unref 进入 ZIL 日志；0.1 未启用 ZIL 重放。责任：egfs |
| 14 | `egfs/zil_persist.rs::as_static_str` | 1 | 触发：ZIL 持久化错误码导出为诊断字符串；当前错误只回传码值。责任：egfs |
| 15 | `exfat/alloc.rs::{alloc_cluster,free_cluster_chain}`、`exfat/dir.rs::{stream_length,valid_length}` | 4 | 触发：exfat 以读写方式挂载，进入簇分配/释放与目录项长度更新；0.1 只读挂载不走写路径。责任：fs/exfat |
| 16 | `ext2/bitmap.rs::{is_set,count_free}`、`ext2/inode.rs::get_block` | 3 | 触发：ext2 写路径的位图分配与 inode 块映射；当前 ext2 只读。责任：fs/ext2 |
| 17 | `handle.rs::vfs_readdir_safe` | 1 | 触发：`vfs_*_safe` 族统一迁移或退役；历史 G6 已裁定该族 17 员 / 14 员在用，单删会造成族残缺。责任：fs/vfs |
| 18 | `sysfs.rs::{has_node,write_node_value}` | 2 | 触发：`/sys` 挂载且可写属性进入 `write_node_value`；0.1 无 `/sys` 挂载点。责任：fs |
| 19 | `systree::{add_attr,delete_attr,find_attr_mut,read_int_attr,write_int_attr,mount_systree,umount_systree}` | 7 | 触发：systree 挂载及属性增删读写；当前仅保留节点表，无挂载编排。责任：fs |
| 20 | `tmpfs::{free_size,sub_used}` | 2 | 触发：tmpfs `statfs` 空闲空间与 unlink 已用空间记账；当前 tmpfs 无 statfs/空间回收接线。责任：fs |
| 21 | `vfs_manager.rs::get_fs_name` | 1 | 触发：挂载信息消费者需要文件系统名，或 `get_fs_type`/`get_fs`/`set_fs` 访问器族退役；历史 G6 已按族完整性保留。责任：fs/vfs |
| 22 | `virtiofs::{mount_virtiofs,umount_virtiofs}` | 2 | 触发：virtio-fs 设备探测 + FUSE 通道建立后挂载；0.1 未启用 virtio-fs。责任：fs/driver |

计数校验：以旧基线 `/tmp/dp4_audit_371.json` 的 76 项逐名对照，76/76 均落入 5.1/5.2，无遗漏；5.1 的 5 项审计面 + 5.2 的 71 项 = 76 项。另有 4 项不在原审计面：`dcache::get_ref_count`（私有级联）、`flock::reset_stats`、`dcache::reset_stats`、`egfs/dataset::get_ref_count`（同名遮蔽解除后暴露）。71 项全部为 R，未使用「未来预留」笼统表述，每项均给出触发条件与责任模块。

## 6. `functions/driver` 余量处置（73 项）

### 6.1 本批删除（4 项）

| # | 条目 | 数量 | 判据 | 级联 / 说明 |
|---:|---|---:|---|---|
| 1 | `functions/driver/firmware.rs` 整模块（`firmware_request`、`firmware_name_hash` 及 6 项类型/错误码 re-export） | 2 | 只是 `privileged::egdf::{devtree_get_firmware,fnv1a_32}` 的重复包装；真实消费者 `functions/syscall/firmware.rs` 直接调 privileged；全仓无 `driver::firmware` 路径引用，re-export 面零消费者 | `git rm` 整文件并删 `driver/mod.rs` 的 `pub mod firmware;`；固件存取仍由 privileged `egdf/firmware.rs` 承担 |
| 2 | `functions/driver/display/controller.rs::{connected_count,enabled_count}` | 2 | 仅遍历 `monitors` 做 `connected` / `enabled` 计数的诊断读面，仓内零调用；`monitor_count` / `get_monitor` 仍保留 | 只删两个方法；`connected` / `enabled` 字段仍被 `enable_monitor` / `disable_monitor` / `detect_all` 使用，不删字段 |

删除前逐项 `rg -w` 复核，均非 `#[no_mangle]`、非 trait impl、非顶层 `pub use` 导出；`cargo check --release --lib` 0 诊断；`python3 scripts/audit_unwired_pub_fn.py` 由 `INFO=366` 降至 **362**，`HIGH=0`，driver 面 73 → 69。

### 6.2 保留 R（69 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `acpi.rs::{ioapic_addr,ioapic_gsib,ioapic_list,ioapic_count,hpet_info,rsdp_found,madt_parsed,fadt_parsed,hpet_parsed,dmar_parsed}` | 10 | 触发：x86 中断路由（IOAPIC/HPET/DMAR）与 sysfs/sysinfo 的 ACPI 表状态导出；历史 B-6 已明确 `driver/acpi.rs` 的 `get_*` / `hpet_info` 属 functions 的 privileged 安全代理壳，零调用 ≠ 无用。责任：driver/acpi + privileged ACPI |
| 2 | `char/serial.rs::{send_str,read_from_buffer,available_bytes,clear_buffer,clear_tx_buffer,enqueue_tx,tx_available}` | 7 | 触发：中断驱动串口 console 或 EGDF char 读路径接入缓冲收发；当前 console 写出走 privileged 串口，缓冲 API 尚无消费者。历史 B-6 已按安全代理壳保留。责任：driver/char + privileged UART |
| 3 | `char/vga.rs::{with_blink,read_cell,scroll_up,clear_row,write_string_at}` | 5 | 触发：functions VGA 文本迁移或回退控制台启用；实际文本控制台在 `privileged/console/vga_text.rs`，本模块整体无外部消费者。历史 B-6 明确 `scroll_up` 为 VGA 文本硬件原语「只登记不删」，本批不翻案；同族读写/滚动原语一并保留。责任：driver/char + privileged console |
| 4 | `display/controller.rs::{remove_monitor,get_monitor_mut,set_active_monitor,get_active_monitor,set_primary_monitor,get_primary_monitor,disable_monitor,set_display_mode,get_best_mode}` | 9 | 触发：`DisplayManager` 作为 EGDF 显示设备被真实显示策略消费；当前 QEMU 无 HDMI/DP 硬件，factory 只注册 fallback 控制器，管理器方法无消费者。责任：driver/display |
| 5 | `display/dp.rs::{from_iomem,read16,has_mst,has_tps3}` | 4 | 触发：DisplayPort AUX/DPCD 链路训练与 MST/TPS3 能力判定；`from_iomem` 供 privileged 构造函数复用，`read16` 是 MMIO 宽度访问器族的完整成员，`has_*` 是 DPCD 能力位读面。0.1 无真实 DP 硬件。责任：driver/display + privileged display |
| 6 | `display/hdmi.rs::{with_interlaced,with_double_scan,with_vsync_positive,interlaced,double_scan}` | 5 | 触发：HDMI 隔行/双扫描/正极性同步模式启用；当前模式表只使用逐行时序与 hsync/vsync 极性位，隔行/双扫描未启用。标志构造器与读取器成对保留，避免 `VideoModeFlags` 只写不读。责任：driver/display |
| 7 | `storage/ahci.rs::{cmd_list_base,fis_base,implemented_ports}` | 3 | 触发：AHCI 端口命令表/FIS 基址回读与已实现端口枚举（热插拔重扫描/诊断）；`cmd_list_base` / `fis_base` 与既有 `set_*` 成对，`implemented_ports` 从 `ports_implemented()` 派生。责任：driver/storage + privileged AHCI |
| 8 | `storage/nvme.rs::{set_admin_cq_phase,ring_admin_sq,ring_cq_head}` | 3 | 触发：NVMe Admin 队列初始化/错误恢复的 CQ phase 重设与 SQ/CQ doorbell 写入；phase 字段已由提交路径直接推进，公开 setter 与 doorbell 写面保留给恢复路径。责任：driver/storage + privileged NVMe |
| 9 | `usb/xhci.rs::{hci_version,hcs_params2,hcs_params3,hcc_params1,crcr,dcbaap,set_config,is_halted,port_enabled,set_command_ring,set_dcbaa,physical_address,enqueue_offset,push_control_transfer,push_interrupt_transfer}` | 15 | 触发：xHCI 控制器初始化、命令/事件环、端口状态与控制/中断传输提交；`hci_version` / `hcs_params2` / `hcs_params3` / `hcc_params1` / `dcbaap` 5 项历史 B-6 已按「寄存器读探针 / 硬件规范完整性面」保留、待接诊断导出；其余为初始化与传输路径的成对写面/提交面。0.1 无 USB 设备消费者。责任：driver/usb |
| 10 | `usb/usb_core.rs::{register_controller,find_device_by_class,find_device_by_vid_pid}` | 3 | 触发：USB 核心枚举完成后按类/VID-PID 查找设备并注册主机控制器；当前无 USB 类驱动消费者。责任：driver/usb |
| 11 | `usb/mass_storage.rs::{build_read_capacity_10_cbw,build_request_sense_cbw}` | 2 | 触发：USB BBB/SCSI 大容量存储 probe 与错误恢复（READ CAPACITY(10) / REQUEST SENSE）；0.1 未启用 USB 存储。责任：driver/usb |
| 12 | `usb/ring.rs::{enqueue_pointer,dequeue_pointer}` | 2 | 触发：xHCI Command/Event Ring 的生产者/消费者指针回读；环本体已被 xhci 使用，两个 getter 暂无外部消费者。责任：driver/usb |
| 13 | `virtio/net.rs::read_link_status` | 1 | 触发：virtio-net 运行时链路状态查询；初始化路径已有一次链路检查，运行时消费者（linkwatch/ethtool 类接口）未接。责任：driver/virtio + net |

计数校验：以旧基线 `/tmp/dp4_fs_audit2.json` 的 driver 73 项逐名对照，73/73 均落入 6.1/6.2，无遗漏；6.1 的 4 项 + 6.2 的 69 项 = 73 项。69 项全部为 R，未使用「未来预留」笼统表述，每项均给出触发条件与责任模块。

## 7. `privileged/arch` 余量处置（44 项）

### 7.1 本批删除（6 项）

| # | 条目 | 数量 | 判据 | 级联 / 说明 |
|---:|---|---:|---|---|
| 1 | `aarch64/mmu.rs::{make_user_rw_entry,make_kernel_rw_entry,make_user_ro_entry}` | 3 | 纯算术页表条目构造器，仓内零调用；真实映射路径由 `MmuArch` / 静态页表按 descriptor 位直接拼装，三个函数没有形成独立抽象 | 删除后私有常量 `PT_AP_ALL_RW` 失去唯一读者，一并删除；`PT_AP_EL1_RW` 仍被内核静态映射使用 |
| 2 | `x86_64/apic.rs::{configure_lint0,configure_lint1}` | 2 | 与 `unmask_lint0` / `unmask_lint1` 函数体逐字相同（仅文档不同），属重复包装；LINT0/LINT1 初始化在 `init()` 中直接写 LVT，仓内零调用 | 只删重复入口，保留 `mask_lint0/1` 与 `unmask_lint0/1` 一对读写面 |
| 3 | `x86_64/gdt.rs::tss_64bit` | 1 | `Granularity::tss_64bit` 零调用；TSS 描述符由 `GdtEntry::tss_low` 构造，且该函数明确把 `granularity_limit_high` 置 0（TSS 不使用粒度位），本构造器与 TSS 语义不符 | 删除避免误导；`Granularity::{code_64bit,data_32bit}` 仍在使用 |

删除前逐项 `rg -w` 复核，均非 `#[no_mangle]`、非 trait impl、非顶层 `pub use` 导出；删除后 `cargo check` 暴露的 `PT_AP_ALL_RW` 失去读者属本批级联，已同步清除；`INFO` 由 362 降至 **356**，`pub_fns_scanned` 由 6452 降至 **6446**，arch 审计面 44 → 38，`HIGH=0`。

### 7.2 保留 R（38 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `shadow_stack.rs::{set_ssp,is_ssp_valid,alloc_kernel_shadow_stack}` | 3 | 触发：CET/SSP 影子栈启用、影子栈有效性校验与内核影子栈分配；高风险 50 项已裁定 R，CET 路线图（ISSUE-SRC-001 / ISSUE-SRC-018）未收敛，删除会让安全面入口消失。责任：arch/shadow_stack + mm |
| 2 | `aarch64/mmu.rs::{write_ttbr0,tlbi_vaae1,tlbi_vmalle1,allows_el0_access,diagnose_permission}` | 5 | 触发：KPTI/用户页表切换、TLB shootdown、缺页权限诊断；前三个是 TTBR0 写入与 VA/VMALL 失效的硬件原语，后两个是页表描述符权限诊断面。责任：arch/aarch64 mmu |
| 3 | `aarch64/timer.rs::{set_compare,set_timeout_ms}` | 2 | 触发：hrtimer/oneshot deadline；`set_compare` 是 `CNTP_CVAL_EL0` 绝对比较值原语，`set_timeout_ms` 是 `set_timer + enable` 的毫秒封装。责任：arch/aarch64 timer + clockevent |
| 4 | `aarch64/gic.rs::{is_ppi,set_spi_pending,configure_spi_edge,is_spi_pending}` | 4 | 触发：设备 SPI 诊断、SPI 电平/边沿配置、EGDF IRQ 路由；`is_ppi` 是 PPI 范围谓词，`is_spi_pending` 读 GICD 状态，`set_spi_pending` / `configure_spi_edge` 已在高风险 50 项裁定 R。责任：arch/aarch64 gic + egdf |
| 5 | `x86_64/gdt.rs::get_gdt_table` | 1 | 触发：GDT dump / 调试器读取；函数注释自述调试用途，属 unsafe 调试访问器，不是生产路径的空壳。责任：arch/x86_64 gdt |
| 6 | `x86_64/apic.rs::{get_version,selftest_nmi_self,mask_lint0,mask_lint1,unmask_lint0,unmask_lint1,apic_read_isr,apic_read_tmr,apic_read_irr,apic_is_in_isr,apic_is_level_triggered,send_ipi_level,broadcast_ipi_level,icr_level,icr_broadcast}` | 15 | 触发：NMI/LINT 路由、APIC 状态诊断、level-triggered IPI；`get_version` 是版本探针，`selftest_nmi_self` 已在风险表裁定 R，LINT mask/unmask 是运行时重配置面，ISR/TMR/IRR 读与 ISR/触发模式查询是中断诊断面，`send_ipi_level` / `broadcast_ipi_level` / `icr_*` 是 level IPI 与 ICR 常量面。责任：arch/x86_64 apic + timer |
| 7 | `x86_64/acpi.rs::{get_ap,get_dmar_host_addr_width}` | 2 | 触发：AP 启动信息查询、IOMMU/VT-d DMA 地址宽度；`get_ap` 属 AP 信息访问器族（`get_ap_list` / `get_ap_count` 在用），`get_dmar_host_addr_width` 属已解析 DMAR 数据的消费面。责任：arch/x86_64 acpi + pci/dma |
| 8 | `x86_64/ioapic.rs::{get_max_irq,set_irq_level,set_id,get_arbitration_id,delivery_lowest,delivery_init}` | 6 | 触发：多 IOAPIC 路由与诊断、legacy 单 IOAPIC API、APIC 投递模式；`get_max_irq` 是多 IOAPIC 跨度诊断，`set_irq_level` / `set_id` / `get_arbitration_id` 是单 IOAPIC 兼容面（GSI 主路径与 `*_on` 面仍在），`delivery_lowest` / `delivery_init` 是投递模式常量。责任：arch/x86_64 ioapic + acpi |

计数校验：以 arch 44 项清单逐名对照，44/44 均落入 7.1/7.2，无遗漏；7.1 的 6 项 + 7.2 的 38 项 = 44 项。38 项全部为 R，每项均给出触发条件与责任模块；未使用「未来预留」笼统表述。

## 8. `privileged/driver` 余量处置（22 项）

### 8.1 本批删除（5 项）

| # | 条目 | 数量 | 判据 | 级联 / 说明 |
|---:|---|---:|---|---|
| 1 | `power.rs::{latency_us,power_saving}` | 2 | `CpuIdleState` 的纯元数据查表，仓内零调用；C-state 选择主路径走 `from_u32` / `select_cstate`，两个方法与硬件操作、策略判定均无耦合 | 只删两个查表方法；`CpuIdleState` 枚举与选择逻辑保留 |
| 2 | `uefi.rs::{set_memory_map,get_memory_map}` | 2 | 内存映射字段无写入方也无读取方：`memory_map` 只在构造时初始化为空，两个访问器零调用，属空状态对 | 删除两个访问器与私有 `memory_map` 字段/初始化行；同步删除 `scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md` 的 `UEFI.memory_map` 锁类；`EfiMemoryDescriptor` 类型仍在，供 functions 层 re-export 与后续 UEFI ABI 使用 |
| 3 | `uefi.rs::variable_count` | 1 | 仓内零调用；与 `list_variables().len()` 等价，是重复便利入口 | 删除；变量枚举仍走 `list_variables()` |

删除前逐项 `rg -w` 复核，均非 `#[no_mangle]`、非 trait impl、非顶层 `pub use` 导出；`uefi.rs` 的字段级联删除后双架构构建 0 源码 warning；`INFO` 由 356 降至 **351**，`pub_fns_scanned` 由 6446 降至 **6441**，privileged/driver 审计面 22 → 17，`HIGH=0`。

### 8.2 保留 R（17 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `bus/pci.rs::pci_scan` | 1 | 触发：PCI 总线重扫描/热插拔诊断；函数遍历 `scan_all_buses()` 并逐设备打日志，是枚举结果的诊断导出面，不替代 `pci::init()` 主路径。历史 B-6 已登记为潜在删候选但未获授权，本批不翻案。责任：driver/bus + privileged/pci |
| 2 | `display/framebuffer.rs::scroll_rows_up` | 1 | 触发：需要原地搬移像素行的显示路径；该原语是读+写 MMIO 搬移，真机 UC 显存上很慢，图形控制台已改用 RAM 文本网格 + 写-only 重绘，历史 B-6 明确「只登记不删」。责任：driver/display + framebuffer |
| 3 | `infra.rs::{inw,outw}` | 2 | 触发：x86 PIO 设备的 16 位端口读写；两者是 `in`/`out` 指令原语，仓内没有 Arch trait 等价方法，属硬件规范完整性面。责任：driver/infra |
| 4 | `mod.rs::list_devices` | 1 | 触发：EGDF 设备注册表 dump / 诊断命令；函数只做分类格式化，不参与 probe 或数据路径。责任：driver 核心 + EGDF |
| 5 | `net/e1000_io.rs::{ims,tx_head,rx_ctl,tx_ctl}` | 4 | 触发：e1000 中断掩码、TX 头指针、RX/TX 控制寄存器诊断；历史 B-6 已按「寄存器读探针 / 硬件规范完整性面」保留、待接诊断导出。责任：driver/net + e1000 |
| 6 | `power.rs::{ondemand_check,register_notifier,pm_subsystem,pm_is_initialized}` | 4 | 触发：ondemand governor 的调度 tick 钩子、挂起通知器注册、PM 全局状态查询；`ondemand_check` 注释已写明应由调度器 tick 调用但尚未接线，`suspend_prepare` 已有通知器消费面。责任：driver/power + scheduler |
| 7 | `storage/mod.rs::xhci_read_trb` | 1 | 触发：xHCI Transfer Ring 的 TRB 回读/错误恢复；与在用的 `xhci_write_trb` 成对，当前传输提交只需写面，回读留给恢复与诊断。责任：driver/storage + xhci |
| 8 | `uefi.rs::set_gop_mode` | 1 | 触发：引导交接把 GOP 模式写入 UEFI 子系统；`get_gop_mode()` 已被 `uefi_syscall` 消费，但生产写入方尚未接线，删 setter 会让该读取路径永久为空。责任：driver/uefi + 引导交接 |
| 9 | `virtio/mod.rs::{set_status,read_config64}` | 2 | 触发：virtio MMIO 原始状态写入与 64 位设备配置读取；状态机主路径走 `ack`/`features_ok`/`driver_ok`/`reset`，`read_config32` 已用于 net/blk，`set_status` 与 `read_config64` 是规范完整性面。责任：driver/virtio |

计数校验：以 privileged/driver 22 项清单逐名对照，22/22 均落入 8.1/8.2，无遗漏；8.1 的 5 项 + 8.2 的 17 项 = 22 项。17 项全部为 R，每项均给出触发条件与责任模块。

## 9. `privileged/mm` + `privileged/proc` 余量处置（31 项）

### 9.1 本批删除（1 项）

| # | 条目 | 数量 | 判据 | 级联 / 说明 |
|---:|---|---:|---|---|
| 1 | `proc/canary.rs::set_per_proc_seed` | 1 | `PER_PROC_SEED` 只有该 setter 一个写入方、无任何读取方；真实 canary 由 `Process::stack_canary` 在进程创建时用 `generate_canary()` 初始化，`process_get_current_canary()` 只读该字段 | 删除 setter 与私有静态 `PER_PROC_SEED`；`ENTROPY_POOL` / `next_random_u64` / `generate_canary` 保留，canary 取值路径不变 |

删除前 `rg -w` 复核：`set_per_proc_seed` 与 `PER_PROC_SEED` 在仓内均只有声明/定义，无调用、无测试引用、非 `#[no_mangle]`、非 trait impl、非顶层 `pub use`。

### 9.2 `privileged/mm` 保留 R（16 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `kpti.rs::{invpcid_flush_single,kpti_user_pml4_or_kernel}` | 2 | 触发：KPTI 用户/内核页表切换与 PCID/INVPCID 失效；`invpcid_flush_single` 是 `INVPCID` 单地址失效的硬件原语，`kpti_user_pml4_or_kernel` 是 KPTI 关闭时的根页表回退入口，高风险 50 项已裁定 R（第 4 节第 48 行）。责任：mm/kpti + arch |
| 2 | `numa.rs::{set_distance,nearest_free_node,contains_cpu,all_nodes}` | 4 | 触发：SRAT/SLIT 拓扑导入、per-node 分配回退、CPU 归属查询、NUMA 拓扑快照；`set_distance` 是距离矩阵唯一写入口（当前拓扑恒 UMA），`nearest_free_node` 与 `contains_cpu`/`all_nodes` 是 N-1/N-2 的消费面，路线图见 `numa-multinode.md`。责任：mm/numa + 路线图排期 |
| 3 | `page_fault.rs::page_fault_count` | 1 | 触发：缺页统计导出 / `/proc` 或诊断命令；`PAGE_FAULT_COUNT` 是 `pub static`，本函数是唯一封装读法，不等价于让调用方直接读静态。责任：mm/page_fault + proc |
| 4 | `slab.rs::utilization` | 1 | 触发：slab 使用率诊断 / 内存压力观测；函数把已用/总量折算为百分比，调用方自行除法只是部分等价，保留统一口径。责任：mm/slab |
| 5 | `vmm_aarch64.rs::{is_desc_table,is_desc_block,is_desc_page,is_desc_device_memory,is_desc_non_cacheable,diagnose_descriptor}` | 6 | 触发：aarch64 页表描述符分类、MAIR 设备/非缓存属性识别、缺页/权限诊断输出；前五项是描述符位域谓词，`diagnose_descriptor` 是诊断输出面，B-6 已按「aarch64 门控 + 硬件内省」桶保留，x86_64 维下整模块不编译。责任：mm/vmm_aarch64 + arch/aarch64 |
| 6 | `mod.rs::{arm_entry_injection,arm_syscall_window_injection}` | 2 | 触发：tick-stall P5 故障注入器的惰性启用；两项是注入器 arming 面，`tick-stall-architecture-verdict.md` 明确「保留在代码中但默认惰性」，删除会让 P5 验证失去唯一入口。责任：mm + tick-stall |

计数校验：`privileged/mm` 16 项全部落入 9.2，2 + 4 + 1 + 1 + 6 + 2 = 16；无删除项，`INFO` 不变。

### 9.3 `privileged/proc` 保留 R（14 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `cgroup.rs::{try_charge,uncharge}` | 2 | 触发：cgroup v2 内存控制器接入 `pmm_alloc` / `mmap`；两项是 charge/uncharge 成对入口，当前分配器未 charge，高风险 50 项已裁定 R（第 4 节第 21–22 行）。责任：proc/cgroup + mm |
| 2 | `cgroup.rs::{check_budget,period_reset}` | 2 | 触发：CPU controller 接入 `scheduler_tick` 与配额周期重置；两项是 CPU 配额检查/周期滚动入口，当前调度 tick 未调用，高风险表已裁定 R（第 4 节第 23–24 行）。责任：proc/cgroup + scheduler |
| 3 | `cgroup.rs::{is_over_limit,account_read,account_write,cgroup_of}` | 4 | 触发：cgroup 只读诊断、IO controller 统计、进程→cgroup 归属查询/迁移；`is_over_limit` 是限额诊断面，`account_read`/`account_write` 是 io.stat 计数面，`cgroup_of` 是归属查找面，均未接 VFS/块层或 sysfs。责任：proc/cgroup + fs |
| 4 | `namespace.rs::{to_clone_flag,map_uid,map_gid}` | 3 | 触发：`CLONE_NEW*` 标志构造、user namespace 的 UID/GID 映射进入 VFS/cred 判定；`to_clone_flag` 是 `from_clone_flag` 的逆映射，`map_uid`/`map_gid` 是 idmap 查询面，当前 userns 未启用。责任：proc/namespace + sgeg |
| 5 | `rlimit.rs::get_stack_limit` | 1 | 触发：`RLIMIT_STACK` 进入 `#PF` 栈增长路径；`#PF` 上下文不能持 `PROCESS_TABLE` 锁，需先做无锁快照，当前栈增长专项未落地，高风险表已裁定 R（第 4 节第 29 行）。责任：proc/rlimit + mm |
| 6 | `scheduler.rs::{set_deadline_params,add_rt_task}` | 2 | 触发：`SCHED_DEADLINE` 进入 syscall 策略、`SCHED_FIFO/RR` 任务注册；两项分别是 deadline 参数设置与 RT 队列注册入口，当前 syscall 策略臂未接，高风险表已裁定 R（第 4 节第 19–20 行）。责任：proc/scheduler |

计数校验：`privileged/proc` 15 项 = 9.1 的 1 项 D + 9.3 的 14 项 R；14 项均给出触发条件与责任模块，无「未来预留」笼统表述。

## 10. `privileged/freg` 余量处置（14 项）

### 10.1 本批删除（0 项）

本批不删代码。14 项逐项复核后均有明确的完整性、设计决策或 cfg 门控依据；没有出现“既无 ABI 面、又无计划引用、且与在用人族重复”的三合一删除条件。

### 10.2 保留 R（14 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `domain.rs::{consume_quota_tick,check_quota,is_quota_exceeded,check_proc_limit}` | 4 | 触发：CPU 配额在调度 tick 中执行、配额超限诊断导出、进程数上限在 clone/fork 记账中执行；`consume_quota_tick` 是“本 tick 是否用尽 `cpu_quota_max`”的原语，`check_quota` 是带周期与超限计数的策略检查，两者不是重复包装；`is_quota_exceeded` 是诊断读面；`check_proc_limit` 依赖尚未有写入方的 `proc_limit_current`。B-6 G7/G3 已裁定完整性保留，删除会推翻既有裁定。责任：freg/domain + scheduler/proc |
| 2 | `recoverable.rs::lock_fast` | 1 | 触发：域内状态需要免检查点快速路径（不写 undo 日志）；与常规 `lock()` 的能力不同，不是可等价替换的便利入口。B-6 G3 已按“机制设计决策”保留；若 reviewer 判非保留，须先过安全面/TCB 复核并取得授权。责任：freg/recoverable + TCB 复核 |
| 3 | `mod.rs::check_and_clear_bsr_escalation` | 1 | 触发：BSR（阶段回滚）升级消费者读取并清除 `NEED_BSR_ESCALATION`；`manager.rs` 已有唯一写入方 `store(true)`，当前没有消费线程，删除会让该标志永久只写不读。责任：freg/manager + 恢复路径 |
| 4 | `recovery.rs::{recovery_registry_init,recovery_subdomain_save_checkpoint,cascade_recover,hard_reset_domain}` | 4 | 触发：启动期初始化恢复域注册表、子域故障时保存检查点、按拓扑序级联恢复、BSR 升级后的硬重置；`recovery_domain_register` 已有 net/egfs/pmm/process 生产注册点，四个入口是恢复编排面，当前故障路径尚未接到它们。责任：freg/recovery + 启动/故障恢复路径 |
| 5 | `snapshot.rs::{test_snapshot_basic,test_registry_register,test_registry_priority_order}` | 3 | 触发：`kernel_test` 测试运行器注册这三个设备快照用例，或按 DP-5 迁移为行为化测试；三者位于 `#[cfg(feature = "kernel_test")] pub mod tests`，R1 声明侧不感知 cfg，零引用是构造性结果，不是生产死代码。删除会直接丢失三组测试意图。责任：freg/snapshot + 测试基础设施 |
| 6 | `reset/audit.rs::count_by_result` | 1 | 触发：按恢复结果维度的审计统计导出；同文件 `count_by_layer` 是另一维度，不能等价替代。B-6 G4 已按“诊断查询 API 面”保留。责任：freg/reset/audit |

计数校验：`privileged/freg` 14 项 = 4 + 1 + 1 + 4 + 3 + 1，14/14 均落入 10.2；本批 0 删除，`INFO` 维持 350。

## 11. `functions/ipc` + `privileged/sync` + `privileged/idt` 余量处置（35 项）

### 11.1 本批删除（0 项）

本批不删代码。三块都属于“入口/原语族”而不是“重复包装”：IPC 的 `ipc_*` 是待用户态接线的另一组入口，sync 的 manual unlock/IRQ-save 是锁原语族的另一半，idt 的注册/诊断/屏障函数直接对应异常入口。没有出现三合一删除条件。

### 11.2 `functions/ipc` 保留 R（12 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `async_ipc.rs::{with_buffer,filter_by_type,wait_for_condition}` | 3 | 触发：用户态异步 IPC / 非阻塞管道与消息队列接线；`with_buffer` 与 `filter_by_type` 是 `AsyncPipeReader` / `AsyncMsgReceiver` 的 builder 面，`wait_for_condition` 是通用条件等待 helper。当前整个 async 层没有生产调用者，属待接线的 API 面。责任：functions/ipc + syscall |
| 2 | `sem.rs::{ipc_sem_create,ipc_sem_wait,ipc_sem_post,ipc_sem_destroy}` | 4 | 触发：POSIX 信号量 syscall ABI 接线；四个函数是 `sem_*_safe` 的 C 风格入口，`IpcNamespaceRef::{sem_create,sem_wait,sem_post,sem_destroy}` 已有同能力安全封装，当前没有生产调用者。保留作为用户态接线候选，不把两套入口合并。责任：functions/ipc + syscall |
| 3 | `signal.rs::{ipc_signal_send,ipc_signal_register,ipc_signal_block,ipc_signal_unblock,ipc_signal_dispatch}` | 5 | 触发：IPC 信号 ABI 接线；前四个是 `signal_*_safe` 的 C 风格入口，`ipc_signal_dispatch` 转发到 `signal_dispatch_safe`。注意 `signal_dispatch_safe` 当前是空壳（只列了 1–5 步注释，没有 pending 位图与 action 分派），接线前必须先实现真实分发，不能把空壳直接挂到 syscall 返回路径。责任：functions/ipc + proc/signal |

计数校验：IPC 12 项 = 3 + 4 + 5；全部为 R，`INFO` 不变。

### 11.3 `privileged/sync` 保留 R（12 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `mutex.rs::wait_timeout` | 1 | 触发：条件变量需要真正的超时等待；当前实现是 `timer_sleep_busy` 忙睡后恒返回 `true`，不具备“被 signal 提前唤醒”的语义，保留是为了让 CondVar API 族完整，接线时必须改成定时器队列实现。责任：sync/mutex + timer |
| 2 | `pi_mutex.rs::{set_ceiling,get_ceiling,get_protocol}` | 3 | 触发：PI mutex 的 PCP 天花板协议落地；`ceiling` 当前只有 setter/getter、锁路径不读，`protocol` 恒为 `Pi`。B-6 已按“同步原语族完整性（PI 协议查询属规范形态）”保留，删除会抹掉 PCP 的配置面。责任：sync/pi_mutex + scheduler |
| 3 | `rwlock.rs::{raw_read_unlock,raw_write_unlock,read_irqsave,write_irqsave,pending_writer_count}` | 5 | 触发：需要手动释放读写锁、在关中断上下文取读写锁、诊断等待写者数量；guard 的 `Drop` 走内部 raw 路径，这五个是公开的手动控制/IRQ-save/诊断面，不是 guard 的重复包装。责任：sync/rwlock |
| 4 | `seqlock.rs::{current_sequence,get_valid}` | 2 | 触发：读者重试循环读取当前序号、判断快照是否仍然有效；两者是 seqlock 读侧协议的一部分，当前无生产读者。责任：sync/seqlock |
| 5 | `spinlock.rs::lock_irq` | 1 | 触发：关中断后获取自旋锁的 `lock_irq` 变体；与 `lock()` / `lock_irqsave()` 构成中断安全锁族，不能按“零引用”单独删除。责任：sync/spinlock + arch |

计数校验：sync 12 项 = 1 + 3 + 5 + 2 + 1；全部为 R，`INFO` 不变。

### 11.4 `privileged/idt` 保留 R（11 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `handlers.rs::category_count` | 1 | 触发：异常分类统计导出 / 诊断命令；函数只读统计聚合，不参与异常分派。责任：idt/handlers |
| 2 | `safety.rs::{memory_fence,store_fence,rdtsc_fence,save_frame_pointer}` | 4 | 触发：异常/中断路径的内存屏障、序列化与栈帧捕获；前三个是 `mfence`/`sfence`/`rdtsc` 序列化原语，`save_frame_pointer` 是栈展开/诊断的 frame pointer 读取面。责任：idt/safety + arch |
| 3 | `statistics.rs::get_recent_events` | 1 | 触发：异常/中断最近事件环形缓冲的诊断导出；当前只有写入侧，读侧留给 panic/诊断命令。责任：idt/statistics |
| 4 | `types.rs::{error_code_flags,dump_registers,set_handler}` | 3 | 触发：异常错误码位域解析、异常帧寄存器 dump、动态 IDT 门更新；高风险 50 项已裁定 R（第 4 节第 35–37 行），其中 `dump_registers` 属 panic/fault 诊断路径。责任：idt/types |
| 5 | `table.rs::{spurious_irq_count,set_exception_handler}` | 2 | 触发：procfs 中断统计、可加载异常处理器/诊断注入；高风险 50 项已裁定 R（第 4 节第 33–34 行），`set_exception_handler` 是动态异常注册面，`spurious_irq_count` 是 x86_64 伪中断诊断。责任：idt/table |

计数校验：idt 11 项 = 1 + 4 + 1 + 3 + 2；全部为 R，`INFO` 不变。三块合计 12 + 12 + 11 = 35，与审计面一致。

## 12. 尾批非 SGEG 余量处置（29 项）

### 12.1 本批删除（6 项）

`privileged/cpu/feature.rs` 的六个 `CpuFeatures` 便捷谓词全部删除：

| # | 条目 | 原语义 | 删除判据 |
|---:|---|---|---|
| 1 | `is_intel_style` | `VMX && !SVM` | 厂商风格启发式，不是 CPUID 厂商串；调用方可用 `has_feature(VMX)` / `has_feature(SVM)` 组合 |
| 2 | `is_amd_style` | `SVM && !VMX` | 同上，且与 `is_intel_style` 互为镜像 |
| 3 | `supports_64bit` | `LM` | x86_64 构建下恒真；长模式是编译目标前提，不是运行期能力查询 |
| 4 | `supports_simd` | `SSE \| SSE2` | `CpuFeatures::contains` 与 `CpuInfo::has_feature` 的等价组合 |
| 5 | `supports_avx` | `AVX \| AVX2` | 同上 |
| 6 | `supports_virtualization` | `VMX \| SVM` | 同上；`CpuInfo::has_feature(VMX \| SVM)` 可等价表达 |

删除依据：`CpuFeatures` 是 `pub` bitflags，`contains` 是公开权威入口；`CpuInfo::has_feature(feature)` 是既有的通用查询面。六项均为“同能力活入口 + 零调用者 + 非 API/FFI/硬件原语面”的重复便利包装，符合三合一删除条件。删除后 `pub_fns_scanned` 6440 → **6434**，`INFO` 350 → **344**。

### 12.2 `privileged/pci` 保留 R（8 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `api.rs::register_scanner` | 1 | 触发：`kernel_test` 注入 mock PCI 扫描器，或平台代码注册单根扫描器；B-6 B2 已登记 `register_scanner` 为 API/机制面。当前 `PciScanner` trait 无实现者，`scanner()` 无消费者。责任：pci/api + kernel_test |
| 2 | `mod.rs::{set_ecam_base,get_ecam_base}` | 2 | 触发：aarch64 从 ACPI MCFG 或设备树解析 ECAM 基址后写入；当前 `ECAM_BASE` 固定默认 `0x3F00_0000`，`set_ecam_base` 是唯一写入方但无调用者，真实硬件基址不同就会读错配置空间。B-6 B2 已登记。责任：pci + acpi/dtb |
| 3 | `mod.rs::{get_device_list,find_by_vendor}` | 2 | 触发：EGDF devtree 导出、procfs 诊断、按厂商匹配驱动；`find_by_class` 已有生产调用，`get_device_list` / `find_by_vendor` 是同一枚举面的副本查询。B-6 B2 已登记。责任：pci + egdf |
| 4 | `msi.rs::{msix_disable,msix_mask_vector,msix_unmask_vector}` | 3 | 触发：设备热插拔/错误恢复时关闭 MSI-X、按向量屏蔽与解除屏蔽（中断亲和或临时静默）；`msix_enable` 已由 e1000 / NVMe 生产调用，这三个是配置面的关闭/掩码半边。责任：pci/msi + irq |

计数校验：PCI 8 项 = 1 + 2 + 2 + 3；全部 R，`INFO` 不变。

### 12.3 `privileged/dma` 保留 R（6 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `engine.rs::unmap_single` | 1 | 触发：第一个流式 DMA 使用者（virtio / 网卡 / 存储）建立映射后需要释放；`map_single` 与 `unmap_single` 是成对 API，单独删 unmap 会留下“只能映射不能释放”的半条链。`map_single` 因同文件文档字符串含同名而未进 R1 清单，实际同样零调用，处置时必须成对看。责任：dma/engine |
| 2 | `engine.rs::sync_both` | 1 | 触发：双向流式缓冲区需要一次完成 CPU→设备与设备→CPU 两次缓存维护；实现只是 `sync_for_device` + `sync_for_cpu` 的组合，但属缓存维护硬件面，不在本批按“便利包装”删除。若未来整体退役流式 DMA API，可与之同批删除。责任：dma/engine |
| 3 | `engine.rs::{sg_init,sg_add_entry,sg_total_length}` | 3 | 触发：virtio / 块设备多段传输接入散聚表；`DmaScatterList` 是 `#[repr(C)]` 公共结构，三个函数是唯一的填充/清零/计量入口，当前无生产者。责任：dma/engine + virtio/block |
| 4 | `engine.rs::submit_transfer_async` | 1 | 触发：真实异步 DMA 通道与完成中断落地；当前实现同步调用 `submit_transfer` 后立即以 `completed=true` 调回调，**不是异步语义**，接线时不得把它当异步完成面使用。B-6 已登记“异步 DMA 面”。责任：dma/engine + irq |

计数校验：DMA 6 项 = 1 + 1 + 3 + 1；全部 R，`INFO` 不变。

### 12.4 `functions/net` 保留 R（5 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `route.rs::route_list` | 1 | 触发：`/proc/net/route` 或 netlink 路由 dump；`route_query` 是最长前缀查询，`route_list` 是全表快照，不能互相替代。责任：net/route + procfs |
| 2 | `unix.rs::uds_recv_with_creds` | 1 | 触发：`recvmsg` 的 `SCM_CREDENTIALS` 分流；发送侧已在 `passcred` 时追加 12 字节凭据，接收侧尚无 syscall 调用者。B-6 已登记“recvmsg UDS 凭据分流点缺失”。责任：net/unix + syscall |
| 3 | `unix.rs::uds_parse_path` | 1 | 触发：抽象 namespace（`sun_path[0] == 0`）接入 bind/connect；当前 `uds_bind` 直接复制原始路径，未区分抽象与文件系统路径。责任：net/unix |
| 4 | `mod.rs::{start_dhcp,reset_state}` | 2 | 触发：启动网络策略选择 DHCP、网络故障恢复；B-6 B1 已裁定二者是 privileged 对应项的唯一调用方，删除会让 privileged 入口失去全部调用链。责任：net + privileged/net |

计数校验：net 5 项 = 1 + 1 + 1 + 2；全部 R，`INFO` 不变。

### 12.5 `functions/proc` 保留 R（4 项）

| # | 模块 / 条目 | 数量 | 触发条件与责任面 |
|---:|---|---:|---|
| 1 | `canary.rs::get_canary_u64` | 1 | 触发：内核内栈保护自检/诊断需要直接读取当前进程 canary；`get_canary(buf,len)` 是写用户 buffer 的 ABI 面，`get_canary_u64` 是内核内返回值面。保留但不导出为用户 ABI，避免把 canary 直接暴露给用户态。责任：proc/canary |
| 2 | `coredump.rs::{coredump_allowed,coredump_limit}` | 2 | 触发：`do_coredump` 接入 `RLIMIT_CORE` 判定与大小上限；B-6 已登记“待接 prlimit/coredump 语义”。责任：proc/coredump + rlimit |
| 3 | `mod.rs::priority_from_u32` | 1 | 触发：调度 syscall 的优先级数值 ABI 接入；B-6 B1 已裁定它是 privileged `ProcessPriority::from_u32` 的唯一调用方，删除会产生新的零引用孤儿。责任：proc/sched |

计数校验：proc 4 项 = 1 + 2 + 1；全部 R，`INFO` 不变。尾批 29 项 = 6 D + 23 R，与审计面一致。

## 13. SGEG 冻结（12 项，按用户裁定越过）

用户裁定：**“越过 sgeg，因为设计文档明确后续要重写它。”** 依据是 [sgeg-design.md](../design/sgeg-design.md) 的 v2 立场：内核侧收敛为“主体标签、客体标签、转移规则、判定”四个原语；现有 32 个 `SYS_SGEG_*` 整体作废；身份、策略语言、可信启动与审计消费退到用户态。SGEG v2 是重写，不是对现有 12 项做局部修补。

因此本批**不删除、不改造、不逐项验证** SGEG 的 12 项零引用面，整体冻结为 R，触发条件写为“SGEG v2 重写批次统一替换”：

| # | 模块 / 条目 | 数量 | 冻结理由 |
|---:|---|---:|---|
| 1 | `functions/sgeg/crypto.rs::as_bytes_mut` | 1 | v2 重写会重排密码学封装；当前无调用者，局部删除对 v2 无收益 |
| 2 | `functions/sgeg/identity.rs::{try_load,get_capability_raw,get_fs_capability,current_gid,save_to_disk,load_from_disk}` | 6 | 身份/能力/持久化面在 v2 中整体退到用户态；当前实现不构成 v2 的可复用底座 |
| 3 | `privileged/sgeg/audit.rs::get_entries` | 1 | 审计消费在 v2 中退到用户态；内核侧只保留标签判定原语 |
| 4 | `privileged/sgeg/identity.rs::find_mut` | 1 | 身份表属 v2 要移除的内核侧服务面 |
| 5 | `privileged/sgeg/secure_boot.rs::add_trust_entry` | 1 | 可信启动在 v2 中退到用户态；当前信任链不延续 |
| 6 | `privileged/sgeg/types.rs::{to_uid,get_creator_pwm}` | 2 | v2 用标签判定替代 uid/pwm 身份派生；这两个转换面随类型体系一起重写 |

计数校验：SGEG 12 项 = 1 + 6 + 1 + 1 + 1 + 2；全部冻结 R，`INFO` 不变。冻结不是对现有实现正确性的背书；v2 重写批次必须重新审计这 12 个入口的替代关系，不能把“已冻结”当成“已验收”。

## 14. 余量与收口

- 当前 **344 项全部有定档**：高风险 35 R + `functions/fs` 71 R + `functions/driver` 69 R + `privileged/arch` 38 R + `privileged/driver` 17 R + `privileged/mm` 16 R + `privileged/proc` 14 R + `privileged/freg` 14 R + `functions/ipc` 12 R + `privileged/sync` 12 R + `privileged/idt` 11 R + `privileged/pci` 8 R + `privileged/dma` 6 R + `functions/net` 5 R + `functions/proc` 4 R + SGEG 12 冻结 R。
- 余量 **0 项**；DP-4 的零引用公开面逐项处置到此收口。收口含义是“每项都有 W/D/R 与责任面”，不是“每项都已接线”。
- 后续不再按 DP-4 批次开新表；R 项按各自触发条件进入对应工程（syscall 接线、驱动接入、SGEG v2 重写、procfs 诊断等），触发时再改代码。

## 15. 验证

- `python3 scripts/audit_unwired_pub_fn.py --json`：`INFO=344`，台账 `matched=344 / stale=0 / missing=0`；`HIGH=0`，`pub_fns_scanned=6434`。
- 尾批七门槛全绿：`./ci/build.sh all` `Passed: 6 Failed: 0`、`make test-host` 1875 passed / 0 failed（254 套）、`make test-kernel-host` 12 + 826 + 771 passed / 0 failed、`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误、`bash ci/audit.sh full` `AUDIT_RC=0`、`python3 tools/check_doc_paths.py` 无漂移、`cargo fmt --manifest-path src/kernel/Cargo.toml --check` 通过。日志：`/tmp/dp4_tail_build_all.log`、`/tmp/dp4_tail_test_host.log`、`/tmp/dp4_tail_test_kernel_host.log`、`/tmp/dp4_tail_rustdoc.log`、`/tmp/dp4_tail_audit_full.log`、`/tmp/dp4_tail_docpaths.log`。
- `./ci/build.sh all`：`BUILD_ALL_RC=0`，双架构链接与 host 门禁通过。
- `make test-host`：`TEST_HOST_RC=0`，1875 passed / 0 failed（254 套），内核测试套件 `ALL 180 TESTS PASSED (49 skipped)`。
- `make test-kernel-host`：`TEST_KERNEL_HOST_RC=0`，12 + 826 + 771 项全通过。
- `make -f Makefile.ci ci-rustdoc`：`RUSTDOC_RC=0`，双架构 0 源码级 link 错误 / 0 私有项链接。
- `bash ci/audit.sh full`：`AUDIT_RC=0`，full 档全部腿通过（含双架构 check、clippy/fmt、核心审计、Lockbud、QEMU/P-62 与 D5 EGFS 磁盘腿）。
- `privileged/mm` + `privileged/proc` 批七门槛全绿：`cargo fmt --manifest-path src/kernel/Cargo.toml --check` 通过、`./ci/build.sh all` `Passed: 6 Failed: 0`、`make test-host` 1875 passed / 0 failed（254 套；内核套件 `ALL 180 TESTS PASSED (49 skipped)`）、`make test-kernel-host` 12 + 826 + 771 passed / 0 failed、`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误、`bash ci/audit.sh full` `AUDIT_RC=0`。日志：`/tmp/dp4_mmproc_build_all.log`、`/tmp/dp4_mmproc_test_host.log`、`/tmp/dp4_mmproc_test_kernel_host.log`、`/tmp/dp4_mmproc_rustdoc.log`、`/tmp/dp4_mmproc_audit_full.log`。
- `privileged/freg` 批为文档定档，未改代码；`python3 scripts/audit_unwired_pub_fn.py --json` 维持 `INFO=350`、`matched=350 / stale=0 / missing=0`、`pub_fns_scanned=6440`，`python3 tools/check_doc_paths.py` 无漂移，七门槛读数沿用 `acd1bcda` 的同一代码树结果。
- `functions/ipc` + `privileged/sync` + `privileged/idt` 批为文档定档，未改代码；审计维持 `INFO=350`、`matched=350 / stale=0 / missing=0`、`pub_fns_scanned=6440`，文档路径无漂移，七门槛沿用 `acd1bcda` 的同一代码树结果。
- arch 批复跑七门槛全绿：`./ci/build.sh all` `Passed: 6 Failed: 0`、`make test-host` 1875 passed / 0 failed（254 套；内核套件 `ALL 180 TESTS PASSED (49 skipped)`）、`make test-kernel-host` 12 + 826 + 771 passed / 0 failed、`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误、`bash ci/audit.sh full` `AUDIT_RC=0`。首跑 full audit 在 `2c/6 rustfmt` 转红：删除 `tss_64bit` 后 `GdtEntryFlags` 尾部多留一个空行；清空行后 `cargo fmt --check` 通过，复跑 full audit 全绿。日志：`/tmp/dp4_arch_build_all.log`、`/tmp/dp4_arch_test_host.log`、`/tmp/dp4_arch_test_kernel_host.log`、`/tmp/dp4_arch_rustdoc.log`、`/tmp/dp4_arch_audit_full.log`（首跑 fmt 红）、`/tmp/dp4_arch_audit_full2.log`（复跑绿）。
- privileged/driver 批复跑七门槛全绿：`./ci/build.sh all` `Passed: 6 Failed: 0`、`make test-host` 1875 passed / 0 failed、`make test-kernel-host` 12 + 826 + 771 passed / 0 failed、`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误、`bash ci/audit.sh full` `AUDIT_RC=0`。首跑 full audit 在 `0.5k/6 deadlock_matrix` 转红：删除 `UEFI.memory_map` 字段后，`scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md` 仍登记该锁类，序表对账报「已无注册点」；同步删除两处条目后 `python3 scripts/audit_deadlock_matrix.py` 为 `违规 0 项`，复跑 full audit 全绿。日志：`/tmp/dp4_pdriver_build_all.log`、`/tmp/dp4_pdriver_test_host.log`、`/tmp/dp4_pdriver_test_kernel_host.log`、`/tmp/dp4_pdriver_rustdoc.log`、`/tmp/dp4_pdriver_audit_full.log`（首跑锁类对账红）、`/tmp/dp4_pdriver_audit_full2.log`（复跑绿）。
- driver 批复跑七门槛全绿：`./ci/build.sh all` `Passed: 6 Failed: 0`、`make test-host` 1106 passed / 0 failed（141 套）、`make test-kernel-host` 12 + 826 + 771 passed / 0 failed、`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误、`bash ci/audit.sh full` `AUDIT_RC=0`；本轮未复现 FS 批的 clippy 与 EGFS 腿抖动。日志：`/tmp/dp4_driver_build_all.log`、`/tmp/dp4_driver_test_host.log`、`/tmp/dp4_driver_test_kernel_host.log`、`/tmp/dp4_driver_rustdoc.log`、`/tmp/dp4_driver_audit_full.log`。
- FS 批首跑 full audit 在 `2/6 clippy pedantic` 转红：删除 `FLOCK_OPS` 计数副作用后，`sys_flock` 被 `must_use_candidate` 点名；补 `#[must_use]` 后单跑 x86_64 clippy `CLIPPY_RC=0`，复跑 full audit `AUDIT_RC=0`。日志：`/tmp/dp4_fs_audit_full.log`（首跑红）、`/tmp/dp4_fs_audit_full2.log`（复跑绿）。
- 首轮 full audit 在 D5 aarch64 EGFS 二启腿偶发红：`scripts/aarch64_egfs_disk_boot_test.sh` 的 `boot_once` 只等到 `[SWROOT] PASS` 就杀 QEMU，而 `dev_mount()` 在其后才打印 `[DEVMNT] PASS`，读数依赖串口刷新时序。已把三相终态改为 `[DEVMNT] PASS`，并把 `[DEVMNT] FAIL` 纳入提前失败收尾；同步更新 `host-tests/tests/ci_aarch64_egfs_disk_leg_test.rs` 的形状锁。连续 3 次单独复跑均 `RC=0`，随后 full audit `AUDIT_RC=0`。
- `python3 tools/check_doc_paths.py`：`OK: 无文档路径漂移`。
- `git diff --check`：通过。
- 发布面 `AUDIT_RELEASE=1` 仍留到 DP-7；本批不触发发版。
