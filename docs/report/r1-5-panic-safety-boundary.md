# R1-5 panic 与安全边界收口复核

- 复核日期：2026-12-08
- 复核基线：`484a3ea6`（R1-4 收口后工作树）
- 范围：`docs/report/panic-reachability-assessment.md` 的 SEC-1–SEC-6 子集
- 结论：SEC-1 / SEC-2 / SEC-3 / SEC-5 / SEC-6 已达成本轮“相对完整”口径；
  SEC-4 的 I6 按降级宣称处理；F2 黑名单对 `privileged::proc::raw` 的封口
  仍未完成，列入 R1-5 残余项，不以“已闭环”表述。

## 1. SEC-2 vendored smoltcp 两处 panic 源

`scripts/audit_smoltcp_purity.py` 的口径是 vendored 源与上游 **byte-level 一致**，
本仓不得直接改 `src/kernel/functions/net/smoltcp/**`。因此本轮不改 vendored，
只复核前置不变量并加结构锁。

### 1.1 分片重组 `total_size.unwrap()`

`iface/fragmentation.rs` 的 `assemble()` 先调用 `is_complete()`，为真才继续：
`is_complete()` 的定义是 `self.total_size == Some(self.assembler.peek_front())`。
该比较为真必然意味着 `total_size` 是 `Some`，故 `unwrap()` 结构不可达。
`set_total_size()` 在 `Some(size)` 前保证 buffer 容量；非 alloc 路径在
`buffer.len() < size` 时返回 `AssemblerError`，alloc 路径先 `resize`。因此
`&self.buffer[..total_size]` 也不越界。

结构锁：`host-tests/tests/r15_panic_safety_boundary_test.rs` 的
`sec2_vendored_panic_preconditions_remain_visible` 钉住
`if !self.is_complete()` 出现在 `unwrap()` 之前，且 `is_complete()` 仍以
`total_size == Some(peek_front())` 为完成判据。若上游同步改动破坏该次序，
结构锁转红。

### 1.2 ARP/NDP `neighbor_addr.expect(...)`

`iface/interface/mod.rs` 的 `respond` 闭包先执行
`neighbor_addr = Some(response.ip_repr().dst_addr())`，再执行
`device.transmit(...)`；`EgressError::Dispatch` 只可能由 `transmit` 返回，
故进入 `neighbor_addr.expect("non-IP response packet")` 时 `neighbor_addr`
必为 `Some`。该 expect 结构不可达。

结构锁钉住赋值语句位于 expect 之前。两处均不修改 vendored，纯度审计的
byte-level 约束保持成立。

## 2. SEC-3 socket 句柄：去 panic 访问器

`SocketSet::get_mut/remove` 在句柄失效或类型不符时 panic。本轮在
`privileged/net/init/raw.rs` 新增 checked 访问器：

- `tcp_socket_mut` / `udp_socket_mut` / `dhcpv4_socket_mut` /
  `dns_socket_mut` / `raw_socket_mut`：用 `iter_mut()` 线性查找句柄，
  再显式匹配 `Socket::Tcp/Udp/Dhcpv4/Dns/Raw`；不存在或类型不符返回 `None`。
- `remove_socket`：先 `iter().any(|(h, _)| h == handle)` 验证句柄存在，
  验证通过后才调用 `remove`；不存在返回 `None`。

调用面替换读数（特权网络层）：

| 类型 | 调用点 |
|------|--------|
| TCP | 11 |
| UDP | 10 |
| DNS | 5 |
| DHCPv4 | 1 |
| raw ICMPv6 | 1 |
| remove | 3 |

`sm_fi.rs` 的 bind/listen/connect/send/recv/close/poll 路径、`dhcpv6.rs` 的
recv/send/recv_ra、`dns.rs` / `dns_wait.rs` 的查询与取消、`raw.rs` 的 DHCP
状态机均改走上述访问器。`grep 'get_mut::<' src/kernel/privileged/net` 为 0。
句柄失效时现在返 `EBADF` 或 `None`/`false`，不再 panic。

`sm_close`/`sm_send` 并发语义：两条路径都在 `NET_STATE` 锁内执行，close 先
销毁 socket 再清槽位；后续 send 在 `fd_type == 0` 或 `socket_handle == None`
处早退 `EBADF`。本轮 checked 访问器再提供一层“句柄存在且类型匹配”的显式
校验，关闭与发送的交错不再依赖 `get_mut` 的 panic 作为兜底。

## 3. SEC-5 Process::context 收口

`privileged/proc/process.rs`：

- 字段由 `pub context: Mutex<ProcessContext>` 改为
  `pub(crate) context: Mutex<ProcessContext>`；
- 新增 `pub fn context_snapshot(&self) -> ProcessContext`（只读快照）；
- 新增 `pub fn with_context_mut<R>(&self, f: impl FnOnce(&mut ProcessContext) -> R) -> R`
  （锁内受控修改）。

`functions/proc/clone.rs` 的 3 处直接锁访问改为：

- `p.with_context_mut(|ctx| ctx.rsp = child_stack)`；
- `api::process_with(parent_pid, |p| p.context_snapshot())`；
- 子上下文初始化整体包进 `child.with_context_mut(|child_ctx| { ... })`。

`functions` 层不再能命名或锁 `Process::context`；privileged 内部
（`scheduler.rs` / `user_proc.rs` / `proc_ops.rs` / `process.rs`）仍可在
crate 内访问。

残余项：`functions/proc/clone.rs` 仍 `use crate::privileged::proc::raw`，
用于 `alloc_process` / `process_ref_mut` / `drop_boxed_process` / `copy_kstack`。
F2 黑名单 `scripts/audit_functions_boundary.py` 尚未加入
`privileged::proc::raw`。该出口把 `&mut Process` 暴露给 functions，属
SEC-5 未完成部分，不得宣称 F2 已封口；后续应把这些入口迁到
`privileged::proc::api` 的闭包式安全 API，再补黑名单条目。

## 4. SEC-6 IrqLine 阶段门与注销

`privileged/irqline.rs`：

- 新增 `IrqError { AlreadyRegistered, RegistrationClosed, NotRegistered }`；
- 新增 `REGISTRATION_PHASE: AtomicU8`（0=启动期，1=运行期）；
- `on_interrupt` 改为 `Result<(), IrqError>`：运行期返回
  `RegistrationClosed`，重复注册返回 `AlreadyRegistered`；
- 新增 `off_interrupt`：运行期拒绝，未注册返回 `NotRegistered`；
- 新增 `close_registration()` 与 `registration_open()`。

启动接线：`kernel_init_boot` 的 `boot_syscall_and_launch()` 在
`launch_first_user_process()` 之前调用
`crate::privileged::irqline::close_registration()`。此后 `ISR_TABLE`
只读，注册/注销表项都在启动单线程期完成，避免运行期与 `dispatch_irq`
的无锁读竞争。

当前全仓无 `IrqLine` 生产调用方，API 变更不涉及驱动迁移；`prelude`
仍导出 `IrqLine` / `InterruptHandler`。

## 5. SEC-1 release 溢出检查

`src/kernel/Cargo.toml` 的 `[profile.release]` 新增
`overflow-checks = true`。release 默认静默回绕，用户可控的长度/偏移
加法一旦回绕会绕过边界校验；现在溢出即 abort（`panic = "abort"`）。
`test-debug` 继承 release，同样开启。

首次发布证据 QEMU 腿即证实该开关并非纸面配置：aarch64 启动到 init
载入后，在 `privileged/proc/user_proc.rs:2132` 触发
`attempt to subtract with overflow`。根因是初始栈上限写成
`stack_top - USER_STACK_TOP + USER_STACK_SIZE`，而 `stack_top` 是
ASLR 下移后的 `initial_rsp`；当 ASLR 偏移大于 `USER_STACK_SIZE - 8`
时无符号差值下溢。该值在未开检查的 release 中回绕成巨大上限，使栈
越界校验形同虚设。修正为实际映射深度 `USER_STACK_SIZE - 8`（ASLR
只平移映射，不改变可用深度），并加结构锁禁止旧式差值回归。修正后
aarch64 QEMU 全量启动、EL0、KPTI、双核与网络 e2e 软观测均通过。

`panic-reachability-assessment.md` 的“生产代码 314 处 panic 源 / smoltcp
479 处 / 至少 6 处用户可触达”是 HEAD `a7b6d87b` 的旧快照，本轮不以旧读数
宣称全仓 panic 已清零；本轮只关闭 SEC-2/3/5/6/1 的指定面。

## 6. SEC-4 I6 降级宣称

`privileged/arch/x86_64/acpi.rs` 有 `get_dmar_drhd_list()`，但全仓无调用方；
DMAR/DRHD 未编程，IOMMU remapping 未启用。0.1 只能按“保守 DMA 域 +
降级宣称”处理：不宣称 I6 已闭环，不把 DMA 隔离写成已保证属性。该结论与
`panic-reachability-assessment.md` 的 I6 段一致。

## 7. 回归锁与残余清单

新增 `host-tests/tests/r15_panic_safety_boundary_test.rs`（6 例）：

1. SEC-5 `context` 非 pub + 两个方法存在 + clone 走快照；
2. SEC-6 Result API / 注销 / 阶段门 / 启动封窗次序；
3. SEC-3 privileged 网络层无 `get_mut::<` + 访问器齐全 + remove 先验证；
4. SEC-1 release 显式 `overflow-checks`；
5. SEC-1 初始栈上限不得回到 ASLR 下溢写法（钉 `USER_STACK_SIZE - 8`）；
6. SEC-2 vendored 两处前置不变量与纯度口径。

本项未关闭的残余：

- F2 黑名单未补 `privileged::proc::raw`（见 §3）；
- SEC-4 I6 仅降级宣称；
- 旧 panic 快照未按现 HEAD 重算，0.1 不以“零 panic 源”作为发布声明。

七门槛复跑读数：`./ci/build.sh all` 6/0；`AUDIT_RELEASE=1 bash ci/audit.sh full`
RC=0 且未执行腿 0；`make test-host` 253 套 1867 passed；`make test-kernel-host`
12 + 807 + 760 全 0 failed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0。
rustdoc 首轮因 `privileged/console/gfx_console.rs` 两处公共文档链接到私有
`putchar_core` 而红（`private_intra_doc_links`），改为纯代码引用后转绿；
该改动只影响文档链接，不改变显示路径行为。

因此 R1-5 状态记 `[~]`，不记 `[X]`；R1-7 仍需在 R1-5 残余清零后以
`AUDIT_RELEASE=1` 重跑 G1 发布证据。
