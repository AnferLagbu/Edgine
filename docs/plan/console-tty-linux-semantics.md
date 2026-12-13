# console/tty 的 Linux 语义对齐

## 结论

三处归属一律按 Linux 定，不再自创：

| 设备 | 归属 | 写 | 读 |
| --- | --- | --- | --- |
| `/dev/console` | 系统控制台 | 串口 + **当前 active VT**（跟随切换） | 系统控制台输入 |
| `/dev/tty` | 进程控制终端 | **open 时绑定的那个 VT**，不随 active 变 | 绑定 VT 的输入，后台读阻塞 |
| `/dev/ttyN` | 第 N 个 VT | 恒为 VT N | 恒为 VT N，后台读阻塞 |

`/dev/tty` 若跟随 active，`Ctrl+Alt+F2` 会把 VT1 上程序的输入劫持到 VT2 —— 这是 Linux 明确不做的语义。引用计数解决的是"谁在用"，不解决"绑定到谁"；绑定必须在 open 时定死。

## 现状差距

1. `devfs::write`：`DevKind::Console | DevKind::Tty` 统一走 `klog::console_write_bytes`，该函数只出串口，**完全不碰 GfxConsole** —— 今天写 `/dev/console` 与 `/dev/tty` 都不上屏，两者在写路径上也没有区别。
2. `devfs::read`：`Console | Tty` 直接返回 `0`（EOF），没有输入队列。
3. `DevFsInode::new_opened`：`Tty | Console` 都调 `console::vt_open()` 取 active VT 引用，`Drop` 时 `vt_close`。绑定信息**已经存在**，但只用于引用计数/槽位回收，写路径没读它，也没区分 Console 与 Tty。
4. `GfxConsole::putchar_impl`：`!self.active` 时置 `needs_repaint = true`，**但仍执行 `font.render_char(fb, ...)`** —— 往后台 VT 写会直接画到当前屏幕。今天没有后台写者所以未暴露，档 A 一放开通路就会踩。
5. `console` 模块没有"向指定 VT 写字节"的 API；`mirror_line` 只画 `active_console()`，klog 因此只能写前台。
6. syscall 层 `read_syscall`/`write_syscall`：fd 0/1/2 仅在 fd 表**无条目**时走键盘/串口旁路，不是真实 fd —— 与 Linux「stdio 是 `/dev/console` 的 fd」相反。

## 档 A：写路径分流（不改 fd 形态）—— 已落地 2026-12-07

目标：把三个设备的**写**语义先按 Linux 落地，`read` 与 stdio 形态留到档 B。

落地形态（`bd80efe2` 之后的一条提交）：
- `GfxConsole::putchar_core` 收 `Option<&mut Framebuffer>`：`None` = 只更新 RAM 网格并置 `needs_repaint`；`write_bytes_deferred` 的形参里没有帧缓冲，后台写不碰显存由类型保证。
- `console::vt_write(vt, bytes)` 按**编号**取槽位（`VtTable::slot_console`），active 才落屏。
- `devfs`：`Console` → `klog::console_write_bytes`（串口 + active VT 镜像）；`Tty` → `vt_write(绑定 vt)`，不镜像串口；`vt` 为 `None`（legacy `DevFile`/handle 写）时 fail-closed。
- `klog::console_write_bytes` 在串口临界区**外**镜像到 active VT，锁序仍是 `LOG_EMIT_LOCK` → `GFX_CONSOLE` → 帧缓冲。

证据：
- host：`gfx_console` 两个单测（无 `Framebuffer` 也能写完一整行；字节流按 Latin-1 落格），`host-tests/tests/console_tty_write_routing_test.rs` 8 条形状锁。
- QEMU：`scripts/qemu_vt_test.sh` 断言 `[VT-WR] PASS`、`CONOUT-OK` 在串口日志里、`TTYBG-SECRET` **不在**串口（tty 不泄漏到串口）。
- 负控制：把 `Tty` 分支临时接回 `console_write_bytes`，`TTYBG-SECRET` 立刻出现在串口、门禁变红。

1. `gfx_console`：`putchar_impl` / `advance_line` 在 `!active` 时只更新 RAM 网格并置 `needs_repaint`，跳过一切 `render_char` / `repaint`。判据：后台写零显存访问。
2. `console::vt_write(vt, bytes)`：新增特权安全 API，按 vt 号取槽位 console，active 则带 `&mut Framebuffer` 写，非 active 只落网格；槽位不存在 → `ENXIO`。
3. `devfs`：`Console` 写 = 串口 + active VT 镜像（即 klog 的双路）；`Tty` 写 = `vt_write(bound_vt)`，**只进 VT、不串口**。`DevFsInode` 把 open 时的 vt 号存下来，随写请求传给 devfs（现在只存引用计数）。
4. `/dev/ttyN` 若尚未开放，保持"不存在"而不是"存在但不绑"——宁缺不假。

门禁：host 侧后台写后 `Framebuffer` 字节不变（负控制：删掉 `active` 判据即变红）；QEMU 侧在非 active 的 VT2 写字符串，切到 VT2 后可见、VT1 屏不变；`/dev/console` 写同时出现在串口与当前 active 屏。

## 档 B：stdio 变真实 fd（含 P2 输入队列）—— 已落地

Linux 的 stdio 是 fd，前提是 tty 有输入队列；无队列时 `read` 只能 EOF。故档 B 先做 P2 输入队列，再把 0/1/2 换成真实 fd。

**P2 输入队列（形状）**
- 队列在 VT 层：`VT_INPUT: IrqSpinLock<[InputRing; VT_SLOTS]>`，每 VT 固定 64 字节环（`VT_INPUT_CAPACITY`），满即丢**新**字节，不扩容、不覆盖旧字节。
- 键盘扫描码转 ASCII 后只投 `push_input_active(ascii)` —— 键位归属当时前台 VT（Linux `kbd`/`vc` 归属规则）。驱动里原来的私有 `KeyboardBuffer` 已删除：单队列 = 单真相源。
- 与 `GFX_CONSOLE` 分开成一把锁：键盘 IRQ 不为投递一个字节去等整屏重绘结束。
- 槽位回收（`reap_free`）在 VT 表锁**外**清输入环，避免 `GFX_CONSOLE → VT_INPUT` 嵌套锁序。
- 生产者只有 PS/2 键盘，故 `push_input`/`push_input_active`/`pop_input`/`pop_input_active` 与 `InputRing::push` 都按 `target_arch = "x86_64"` 收窄；aarch64 上环恒空，`read` 一律 EAGAIN —— 没有键盘驱动就不假装有输入，读侧（devfs）与 `clear_input` 仍双架构编译。

**读语义**
- `DevfsData::read(dev_type, vt, buf) -> KernelResult<usize>`：`Console` 读 active VT；`Tty` 读 open 时绑定号，`vt=None`（legacy `DevFile`/handle）→ `InvalidArgument` fail-closed；空环 → `WouldBlock`（EAGAIN）。
- 不睡眠的理由：`Inode::read` 在 `OPEN_FILE_TABLE` 自旋锁内执行，锁内睡眠会死锁。
- 阻塞由 syscall 层承担：`read_syscall` 收到终端 EAGAIN 后 `wait_tty_eagain` 睡 5 ms 重试（`O_NONBLOCK` 直接返回 EAGAIN）。**取舍**：键盘 IRQ 不在中断上下文调 `scheduler_unblock`，所以用有界轮询睡眠；代价是每次击键最多多等一个睡眠片，收益是 IRQ 路径保持纯粹。若日后要真唤醒，应走 softirq 排空。
- 字节流（非行规程）：有 1 字节就返回 1 字节，不等换行 —— 行规程属 C3。

**stdio 形态**
- `init` 在 `dev_mount()` 之后 `open("/dev/console")` 并把结果 `dup2` 到 0/1/2，打印 `[STDIO] PASS`（BSD 式，与"init 生产挂 `/dev`"自洽）。
- `io.rs` 的 **fd 0 键盘旁路已删除**：没有 fd 表条目时按 Linux 语义 `EBADF`，不再"猜"键盘。
- **遗留偏差（明确登记）**：`write_syscall` 的 fd 1/2 后备分支仍保留。原因：`init` 的第一行输出发生在 `/dev` 挂载之前，那时无法 `open("/dev/console")`；该分支因此等价于引导期 printk，而不是产品期 stdio。关闭条件是"内核在启动 init 前挂好 devfs"，属另一条路线，未纳入本批。

**证据**
- host：`make test-kernel-host` 804 + 760 通过；`host-tests/tests/console_tty_input_routing_test.rs` 5 条形状锁（IRQ 只投 active、环固定容量、devfs 归属、无 fd 0 旁路、init 装 stdio 顺序）。
- QEMU：`scripts/qemu_vt_test.sh` 新增 `[STDIO] PASS` 与 `[KBD-IN] n=1 ch=h` 判据 —— 用 monitor `sendkey h` 打到真实 IRQ1，`init` 阻塞在 `read(0)` 后取到 `h`。
- 口径修正：档 A 提交时 host-tests 实为红（`console_display_owner_test` / `console_line_atomicity_test` / `console_tty_write_routing_test` 三条断言停在档 A 之前的形状），本批已按落地形态对齐 —— 即档 A 的"host-tests 全绿"验收口径不完整。
- 负控制：① 日志里把 `[KBD-IN] n=1 ch=h` 改成 `n=0`，门禁立刻变红；② 把 `push_input_active` 临时改成固定投 VT2，VT1 上的 `read(0)` 收不到键，门禁在 50s 内判红（已恢复）。

## 档 C：怎么处理 —— 不做，但把"没实现"做成可见的

档 C 不是"以后再说"，而是**现在就把 errno 边界钉死**：不实现的能力必须显式失败，绝不返回 0 或假结构让程序以为能力存在。分三级（C2 再拆 C2a / C2b1 / C2b2，均已落地）：

**C1 廉价兼容（已做）**
- `TIOCGWINSZ`：几何取自该终端**绑定的 VT**（`Inode::tty_vt` → `console::vt_geometry`），stdio 旁路（fd 0/1/2 无表项）取 active VT；两者都没有 → `ENOTTY`。原先固定返回 80×25 是假值，程序会按错误宽度排版，已删除。
- 用户指针边界先于终端判定：内核空间地址仍返回 `EFAULT`（I4 契约不随"有没有 VT"漂移）。
- QEMU 腿断言 `[VT-GEO] rc=0 cols=… rows=…`（本机 800×600/8×16 ⇒ 100×37；门禁只钉"成功 + 合理量级"，不把分辨率写成第二个真相源）。

**C2a 作业控制（已落地）**

前台进程组是**终端**属性，不是会话属性 —— Linux 的 `tty_struct` 就是这么放的。据此：

- `VT_FG_PGRP: [AtomicU32; VT_SLOTS]`（`console/vt.rs`，普通原子静态，不新增锁类）。读路径只取一个原子字、**不取 `GFX_CONSOLE`** —— 每次 `read` 都要过闸门，不能为它等整屏重绘。槽位回收时一并清 0，新 VT 不继承上一轮的前台。
- open 认领：`DevFsInode::new_opened` 在 `vt_open()` 之后按打开者的进程组 `compare_exchange(0, pgid)`（Linux `tty_open` 同款）。已有主不改 —— 后开的进程不能靠 open 抢前台。
- `TIOCGPGRP`(0x540F) / `TIOCSPGRP`(0x5410) 走 `file_ops::tty_pgrp_ioctl`，准入顺序：非终端 `ENOTTY` → 用户指针 `EFAULT` → 请求专属。`TIOCGPGRP` 在未认领时返回 `EIO`（Linux 同款，不返回假 pgid）；`TIOCSPGRP` 依次 `SIGTTOU`/`EINTR` → `pgid==0` `EINVAL` → 组不存在 `ESRCH` → 记账。
- 读闸门在 `read_syscall` 里、**VFS 分发之前**：后台且 `SIGTTIN` 未屏蔽 → 向自己的组投 `SIGTTIN` + `EINTR`；已屏蔽 → 放行（Linux 行为，否则屏蔽了也读不了就成了死等）。后台改前台同一套 `SIGTTOU` 逻辑。
- `/dev/console` 的闸门跟随 active VT，`/dev/tty` 跟随 open 时绑定的 VT —— 由 `Inode::tty_current_vt`（默认转调 `tty_vt`）与各自的**读路径同源**，闸门不会拦错屏。
- `tcgetpgrp`/`tcsetpgrp`（号位 130/133，**非 Linux 号位的自定义 syscall**，无用户侧调用者）语义已对齐 `TIOCGPGRP`/`TIOCSPGRP`：按 **fd 的终端**解析，不再"忽略 fd 读当前会话"。

证据（`scripts/qemu_vt_test.sh` 的 `[JC]` 腿，init 里跑真 `fork`+`setpgid`+`read`）：

```
[JC] getfg rc=0 ok=1 pg=5 mine=5      # 前台组初值来自真实 TIOCGPGRP
[JC] bg n=-4 exp=-4 sig=1             # 后台读 → EINTR，handler 命中 1 次
[JC] setfg rc=0                        # 父组 TIOCSPGRP 移交成功
[JC] fg n2=1 ch=j                      # 轮到前台后 read(0) 取到 monitor 的 'j'
```

负控制两条：① 把 `tty_read_gate` 的判据短路成放行，`[JC] bg` 一行根本不出现（后台读直接挂住等按键），门禁 25s 超时判红；② 把 `TIOCGPGRP` 的未认领返回值改成 `EINVAL`，host 形状锁 `console_tty_job_control_test` 立刻红。

基线同步：`tcgetpgrp`/`tcsetpgrp` 改按 fd 的终端解析后，`functions/proc/session.rs` 对 privileged 全局 `SESSION_MANAGER` 的生产引用由 1 处降为 0 ⇒ `audit_implicit_deps` 债项消解 1 处（38 → **37 处 / 13 项 / 13 文件 / 9 全局**），已 `--update-baseline` 重导快照并随本批提交。

顺带修掉的真实缺陷：userlib `SYS_GETPGID` 写的是 111（内核是 121，111 无 dispatch）⇒ `getpgid()` 恒返 `-38`(ENOSYS)；作业控制里"交还前台"因此拿到组号 0。已对齐并加形状锁钉住两处同号。

**C2b1 真停止态（已落地）**

用户裁定走"新增独立状态"而不是复用 `Frozen`：`Frozen` 只归 cgroup freezer / 调试挂起，`Stopped` 对位 Linux `TASK_STOPPED`。合并会两头错 —— freezer 会把作业控制信号当成解冻放行，`SIGCONT` 也会把 freezer 冻着的任务放跑。

- `ProcessState::Stopped = 7`（`Frozen` 仍 `6`），`is_job_stopped()` 是唯一判定口径；`thaw_target_state` 只处理 `Frozen`，`Stopped` 的恢复路径是 `SIGCONT`。
- 停止默认动作：经状态机写 `Stopped` → `Scheduler::deactivate_stopped`（**真的摘出运行队列**，与 `block()` 同一撤账口径）→ `jobctl |= JOBCTL_STOP_NOTIFY` + 记 `stop_signal` → 唤醒父组内阻塞于 `wait*` 的线程。投递点 `do_signal_deliver` 随后 `while Stopped { schedule() }` 让出 CPU —— 只改状态就返回用户态会让"停止"退化成一个 tick 的延迟，父进程看到 `T` 时子进程其实还在跑。
- 恢复：`SIGCONT` 在**发送侧**落定（目标停着不会自己上核执行默认动作），与 `Cont` 默认动作共用 `job_continue`：清 `STOP_NOTIFY` / 置 `CONT_NOTIFY` / `stop_signal=0` / `Scheduler::resume_stopped` / 唤醒父组。`resume_stopped` 是唯一接受 `Stopped` 的入队入口（普通 `unblock` 不接受），使"谁能恢复停止态"在调用图上是可数的。
- 停止中的 `SIGKILL`：只拉起、不置 `CONT_NOTIFY` —— 父进程该看到"被信号终止"，不是"继续"。
- `wait4`/`waitid`：`WaitOutcome` 增 `Stopped{pid,signal}` / `Continued{pid}`；wstatus 按 Linux 编码 —— 停止 `(sig<<8)|0x7f`（`WIFSTOPPED`），继续 `0xffff`（`WIFCONTINUED`）；`waitid` 撤掉对 `WSTOPPED`/`WCONTINUED` 的 `EINVAL`，改报 `CLD_STOPPED(5)` / `CLD_CONTINUED(6)`，继续事件的 `si_status` 固定 `SIGCONT`。通知位在报告后清除（一次停止只报告一次），扫描顺序是**组内退出优先于停止/继续**（对齐 `wait_consider_task`）。
- `/proc/[pid]/stat` 状态字符订正：旧表整体错位一位（`4`=Zombie 写 "T"、`6`=Frozen 落 "X"、`5`=Terminated 写 "Z"）。现为 `4=Z 5=X 6=D 7=T`；`Frozen` 取 `D` 是因为 Linux 不改 `task->state`、没有对应字符，取 `T` 会与作业控制停止混淆。

证据（`scripts/qemu_vt_test.sh` 的 `[JS]` 腿，init 里跑真 `fork`+`kill`+`wait4`）：

```
[JS] stop r=9 st=4991 sig=19 ok=1            # (19<<8)|0x7f
[JS] nohang r=0 st=-1 ok=1                   # 无 WUNTRACED 时不把停止当退出
[JS] tick before=2330 after=2330 frozen=1    # 停止期间子进程计数不涨
[JS] cont r=9 st=65535 ok=1                  # WIFCONTINUED
[JS] kill r=9 st=622336 ok=1                 # 停止中可终止并回收
```

负控制：把 `deactivate_stopped` 去掉（停止后任务仍挂在运行队列上），`resume_stopped` 的入队与既有 `on_rq` 记账冲突，`[JS] kill` 一行不再出现、门禁 30s 超时判红。

覆盖边界（诚实记录两条）：

- `/proc` 已由 PF-5 接入 VFS 并由生产 init 挂载，用户态可读取 `/proc/<pid>/status`；停止态字符本身仍由 host 形状锁 `console_tty_stop_state_test` 钉，尚未在 `/proc/<pid>/status` 上做逐字符 e2e。
- `tick frozen=1` 只证明子进程没在跑用户代码，不区分"已摘出运行队列"与"仍在队列但在 `schedule` 里睡"；后者由上面那条负控制间接钉住。

**C2b2 会话↔终端绑定（已落地）**

原状：`sys_tiocsctty` 有实现但没接线，控制终端只存在会话侧且存的是 fd 转来的整数（不是任何真实标识）；`TIOCSPGRP` 只钉"组存在"；`SIGTTIN`/`SIGTTOU` 只认 blocked。实测首个用户进程 pid=4、pgid=5 —— 它不是组长，fork 出的子进程确实能 `setsid`，缺的是接线而不是权限模型。

- **双向归属**：终端侧 `VT_CT_SESSION[vt] = sid`（`compare_exchange(0, sid)`：同一会话幂等、别的会话 `EPERM`），会话侧 `terminal = vt`（存 **VT 编号**，不是 `dev_t` —— tty 层没有设备号）。只记会话侧时第二个会话能把同一块屏也认成自己的控制终端，"不抢占"就不成立（负控制实测变成 `rc=0`）。两侧在各自锁域用 CAS 落定，`release_controlling_terminal` 一起还，VT 槽回收时清 0。
- `TIOCSCTTY`(0x540E) 接进 `ioctl_syscall`：**在 `arg == 0 → EINVAL` 的通用前置之前**分流 —— 它的参数是整数标志，`TIOCSCTTY(fd, 0)` 是合法调用。准入：fd 必须是终端（`ENOTTY`）→ 参数只接受 0/1（`EINVAL`）→ 调用者必须是会话 leader（`EPERM`）→ 终端已被别会话占用（`EPERM`）。`arg == 1` 的"抢占"不实现（没有 capability 模型），不假装成功。
- `/dev/tty` open **只**绑会话控制终端（`vt_open_at`）；无控制终端或槽位已回收一律 `ENXIO`（`KernelError::NoSuchDeviceOrAddress`，Linux `tty_open` 同款）。C2b2 曾回退 active，C4 已撤销（见下节）。
- `TIOCSPGRP` 与 `tcsetpgrp` 统一 `process_group_in_session(pgid, sid)`：目标组必须存在**且同会话**，否则 `ESRCH`。`sid == 0` 的引导期组之间按同会话处理，否则 init 与子组之间的合法移交会被判死。
- `SIG_IGN` 与 blocked 同口径放行：被忽略的信号送出去不会有任何作用，再拦只会给调用方一个它无法处理的 `EINTR`。读闸门与改前台闸门都补。
- 顺带修掉的既有缺陷：`open` 的 flags 转换丢了 `O_NONBLOCK`（`0o4000`）⇒ "非阻塞打开终端"会静默退化成 5 ms 轮询。现已保留该位，`[CT] ttin` 拿到 `EAGAIN` 就是它的端到端证据。

证据（`[CT]` 腿，init 里跑真 `fork`+`setsid`+`ioctl`+`read`）：

```
[CT] setsid sid=4 ok=1
[CT] ctty rc=0 ok=1
[CT] ctty2 rc=0 ok=1                      # 同会话重复调用幂等
[CT] ttyfg fd=3 rc=0 fg=5 pg=5 ok=1       # /dev/tty 跟随控制终端
[CT] ttin n=-11 ok=1                      # SIG_IGN(SIGTTIN) + 非阻塞读 → EAGAIN
[CT] ttou rc=0 ok=1                       # SIG_IGN(SIGTTOU) + 后台改前台成功
[CT] xsess rc=-3 ok=1                     # 跨会话组 → ESRCH
[CT] ctty_x sid=11 rc=-1 ok=1             # 第二个会话抢同一终端 → EPERM
```

负控制：把终端侧认领换成无条件 `store`（不查已有主），`[CT] ctty_x` 变成 `rc=0 ok=0`，门禁判红 —— 证明"不抢占"由终端侧归属钉住，不是会话侧的幂等分支顺带挡住的。

覆盖边界（诚实记录三条）：

- ~~`/dev/tty` 的"跟随控制终端"与"回退 active"不可区分~~ —— **已关闭（C4）**：回退已删除，`[CT] ttyfg` 走的就是控制终端路径，`[VT-USER]` 子进程也在 `TIOCSCTTY` 之后才开 `/dev/tty`；无控制终端的 `ENXIO` 另有 `[VT-USER] no-ct open=-6` 正判据。
- `TIOCSCTTY(fd, 1)` 的抢占语义未实现（无 capability 模型），返回 `EPERM` 而非成功。
- ~~会话 leader 退出时的 `SIGHUP`/`SIGCONT` 仍读 `session.foreground_pgid`~~ —— **已修（C3 收尾）**：改按 Linux `disassociate_ctty(on_exit=1)` 脱挂三步 —— 用具名终端（`get_controlling_terminal`）查 `VT_FG_PGRP` 得前台组 → 先 `SIGHUP` 再 `SIGCONT`（顺序不可反，被停止的组要先恢复才会处理挂断）→ 清该 VT 前台组（`vt_clear_fg_pgrp`）→ 还控制终端归属。旧形态的缺陷是判据表面成立却**永不发信号**（会话级字段恒 0）。回归锁 `console_tty_session_test::leader_exit_hangs_up_terminal_foreground_group` 钉形状。会话级 `foreground_pgid` 仍无写入方，`signal_foreground_pgid` 仍是空转，未接线。

门禁稳定性（本批取证时暴露，两条都不是本批逻辑引入）：

- `scripts/qemu_vt_test.sh` 原用 `-serial file:`。QEMU 的文件 chardev 在事件循环下偶发延迟落盘，`wait_marker` 对着还没刷新的文件空转到超时 —— 同一镜像 10 次里 3~5 次假红，而日志事后完整、连 `[VT-USER] PASS` 都在。改为 `-serial stdio` + `stdbuf -o0`（每次 `write(1)` 直接落盘）后假红消失。
- 另有一类**真卡死**（本批已定位并修复；此前"C2b2 门禁稳定性"一节把它记成"停在 `anon_shared_probe` 的 fork"，该结论是错的）：约 30~40% 的启动停在 `[JC] fg n2=1 ch=j` 之后、`[JS]` 首行之前，`wait4` 父进程永久阻塞。同一份卡死日志里 `[ANONSHARED] PASS` 已打印，`[SWROOT] SKIP` / `[DEVMNT] PASS` / `[STDIO] PASS` / `[KBD-IN] n=1 ch=h` / `[JC] getfg`·`bg`·`setfg`·`fg` 全部通过，卡点在 `jc_probe` 收尾与 `js_probe` 首行之间，**不在**匿名共享探针。
  根因（`functions/proc/wait4.rs::wait_reap` 的丢唤醒闭窗）：`take_job_notify` 是**一次性**通知位——读到 `JOBCTL_STOP_NOTIFY` 就清位并返回 `Candidate::Stopped`；而"置 Blocked 后复核"只取 `scan_children(...).is_some()`，把候选**丢弃**再 `continue`，回到循环顶部重扫时位已被本次复核清掉，事件永久丢失；父进程第二次 `scheduler_block` 后再无唤醒源。
  取证：把 `serial_write_bytes` 裸写临时插进 SIGSTOP 默认动作与 `wake_child_waiters`。卡死样本呈 `[SIGSTOP] enter ok`（停止已生效）→ `[WAKE] hit`（父确被唤醒一次）→ 静默；通过样本同位置多为 `[WAKE] direct`（唤醒先于父 block 到达，无害）。这排除了"SIGSTOP 未生效"与"父 wait 从未被唤醒"两个候选。
  修复：复核结果**直接消费并按候选返回**（`Exited` / `Stopped` / `Continued`），不再丢弃后重扫；`child_gone` 分支保持原样。回归锁 `host-tests/tests/p78_wait_reap_blocking_test.rs` 增"复核结果必须直接消费返回"断言。
  实测：修复前 8 次 3 过（5 次卡死）；修复后 11 次 11 次内核探针全过。
- **已修**（与本卡死无关的测量缺陷）：用户态探针行原先用 `print` + `print_dec` 逐段拼，一行跨多个 `write`；内核 klog 的整行会从段间穿入，把 `[JS] kill r=<pid> st=<st> ok=1` 切成 `[JS] kill r=` / 内核日志行 / `622336 ok=1`，脚本的整行正则漏判 ⇒ 约 1/10 假红（内核事实完整，`✓ 停止态通过` 与 `[TIMERFD] PASS` 都在）。
  修法（选"探针行行原子"，未选"判据放宽"）：`userlib` 新增 `LineWriter` / `line(..)`，把字符串与十进制数攒进栈上缓冲后**一次 `write`** 输出整行（正文 ≤255 + `\n` = 256，正好落在内核单次分块上限内）；`jc_probe` / `js_probe` / `ct_probe` / `[VT-GEO]` / `[VT-USER] activate(..)` 全部判据行改用该出口。未做全局行缓冲 —— 那会把没有换行的半行压住，恰是卡死取证最需要的可见性。
  连带收紧：`[CT] setsid` 的判据从"随后三行内出现 `ok=1`"（旧 `-A3` 迁就）恢复成同行 `[CT] setsid sid=<n> ok=1` —— 证据强度回到"同一行必须自证"。
  实测：连续 6 轮门禁 RC=0，判据行逐行完整，无截断样本。

同批订正（C2b1 的形状锁欠账）：C2b1 把 `unblock` 拆成两入口、`wait_reap` 增 `report`、事件扫描下沉 `scan_children`、SIGCONT/Stop 改走状态机，但收口时只跑了新增测试文件，没跑 host-tests 全量 —— 6 条旧形状锁仍锚在已消失的符号上。本批一并订正锚点（意图不变）：`smp_rq_migration` 的唤醒主体改指 `unblock_inner`；`reap_terminal_state` 的"不可重排集合"补 `Stopped`；`redispatch_diag` 的 §5 由"裸写必须保留"翻转为"裸写必须为 0、恢复必须经 `job_continue`/`set_state_safe(Stopped)`"；`thread_group_k04` 两处（`find_waitable_child` → `has_matching_child`/`pid_matches`、`sys_tiocsctty` → `bind_controlling_terminal`）与 `thread_group_k06` 的 `wait_reap` 签名/扫描位置同步更新。全量 `cargo test` 现为 1829 passed / 0 failed。

**C4 `/dev/tty` 无控制终端对齐（已落地）**

原状：C2b2 对"没有控制终端"的 `/dev/tty` 回退到 active VT，登记的理由写的是"init 的引导期 stdio 就在这条路径上"。C4 复核发现这条理由是错的 —— init 的 fd 0/1/2 装的是 `/dev/console`（`[STDIO] PASS` 那条腿），全树里无控制终端开 `/dev/tty` 的只有测试载荷 `vt_user_probe` 两处。回退的真实代价是把"随便哪块屏"当成控制终端：读会去抢 active 的输入环，写会落到别人的屏上，而且全程静默。

- 内核：`DevFsInode::new_opened` 去掉 `.or_else(vt_open)`，`/dev/tty` 只走 `current_controlling_vt()` → `vt_open_at(vt)`；任一步为空即打开失败。`fs_open` 把它映射成新增的 `KernelError::NoSuchDeviceOrAddress` → `ENXIO(6)`（既有的 `NoDevice` 是 `ENODEV(19)`，不能借用）。`/dev/console` 不变 —— 控制台未安装时仍允许打开（Linux 引导期不会因为"没有屏"拒绝 console）。
- 探针：`vt_user_probe` 重构为 fork + `setsid` + `open("/dev/console")`（绑 active VT2）+ `TIOCSCTTY`，再由子进程开 `/dev/tty` —— 这条腿现在证明的是**控制终端路径**本身，不再是回退的副作用。子进程 close 掉两份 VT2 引用后退出，顺带走一遍 leader 退出挂断（清前台组 + 释放控制终端）；父进程 `wait4` 收尸后在 fd 0（console 绑 VT1）上 `VT_ACTIVATE(2)` 取 `ENXIO`，证明槽位确实被回收。
- 判据：新增 `[VT-USER] no-ct open=-6 (expect -6)`（init 无控制终端时的正判据），与既有的 `activate(1)=0` / `activate(2)=-6` 一起钉住；脚本按同行整行匹配。
- 回归锁：`console_tty_session_test::dev_tty_requires_controlling_terminal` —— `/dev/tty` 分支不得出现 `or_else`、`fs_open` 必须映射 `NoSuchDeviceOrAddress`、`error.rs` 必须有 `Enxio` 映射。

**C3 不做的三块 — 已登记为可执行条目，不排期**

立场不变：不实现，且把"没实现"做成可见错误。以下三条是**将来真要开工时的工程内容**（涉及文件、数据结构、判据、依赖），状态均为 `[]`；登记不等于排期，也不改变当前 errno 契约。

**C3-1 termios 结构与行规程**

描述：现状是纯原始字节流。`TCGETS`(0x5401) 在 `functions/fs/file_ops.rs` 的 `ioctl_syscall` 显式返回 `ENOSYS`（`host-tests/tests/ioctl_enosys_test.rs` 钉住），`TCSETS`/`TCSETSW`/`TCSETSF`(0x5402–0x5404) 未定义常量、落默认分支 `ENOTTY`。输入侧 `VT_INPUT` 是每 VT 64 字节原始环，`read` 有 1 字节返 1 字节，不等换行、不回显、不解释特殊字符；以 `ioctl(TCGETS)` 成败判定的 `isatty()` 因此正确返回 0。不做的理由：行规程是一整层状态机（规范/原始模式、回显、特殊字符、信号、流控），做半个比不做更坏 —— 程序会看到"设置成功但行为不对"。

方案（两阶段，可分别开工）：
1. **结构面**：新增每 VT `Termios` 状态（`privileged/console/vt.rs`，随 VT 槽回收清零），布局以 Linux `asm-generic/termbits.h` 为准 —— `c_iflag`/`c_oflag`/`c_cflag`/`c_lflag` 各 u32 + `c_line` u8 + `c_cc[19]`，共 36 字节；**不是** glibc 的 `NCCS=32`/60 字节形态。`TCGETS` 按 `TIOCGWINSZ` 同一准入序：用户指针 `EFAULT` 先判 → 非终端 `ENOTTY` → 拷贝。`TCSETS`/`TCSETSW`/`TCSETSF` 接受 `optional_actions` 0/1/2 并保存；本内核 `write` 同步完成，`TCSETSW`/`TCSETSF` 的"排空"退化成立即生效（**在此登记为简化，不得对外宣称有输出队列**）；`TCSETSF` 的冲刷输入可落为清 `VT_INPUT` 环。
2. **行规程面**：在 `read_syscall`（`functions/fs/io.rs`）拿到原始字节之后、`Inode::read` 的 `OPEN_FILE_TABLE` 自旋锁之外插入解释层 —— 行缓冲与编辑状态按 VT 存放（`VT_LINE_BUF`）。`ICANON` 下缓冲到 `\n`/`VEOL`；`VERASE` 删前一字符、`VKILL` 删整行、`VEOF` 产生 0 长度读；`ECHO` 回显走 `vt_write`（**必须在 OFT 锁外**，否则新增 `OPEN_FILE_TABLE → GFX_CONSOLE` 锁边，过不了 `audit_deadlock_matrix`）；`ISIG` 把 `VINTR`/`VQUIT`/`VSUSP` 投给前台组且该字节不入输入流；`IXON`/`IEXTEN` 要么实现要么显式不认，不许静默吞字节。
状态：[]

详情（判据与已知坑）：
- 判据：host 形状锁（termios 结构读写、`TCSETSF` 清环、errno 表）+ QEMU `[TM]` 腿（ICANON 下 `read` 阻塞到换行；`VERASE` 生效；`ECHO` 后绑定 VT 网格可见；`ISIG` 下 Ctrl+C 触发 SIGINT 且 `read` 返 `EINTR`）。
- 必须同批改的既有测试：`ioctl_enosys_test.rs` 的"未知命令"用例把 0x5404 当未知命令，而 0x5404 正是 `TCSETSF` 的值 —— 实现 TCSETS 族后该用例必然翻红，需换成真正未实现的命令（如 `TIOCSTI` 0x5412）。
- aarch64 无键盘，输入环恒空：行规程逻辑双架构编译，端到端腿只挂 x86_64。

**C3-2 UTF-8 宽字符与字体**

描述：`TextGrid` 单元是 `Cell { ch: u8, fg, bg }`（`gfx_console.rs`），注释写明"字体只有 256 个字形，控制台只接收 ASCII"；`write_bytes` 逐字节 `char::from(b)` 按 Latin-1 落格，`putchar_core` 只对 `is_ascii_graphic() || ' '` 落格、其余静默丢弃；字体是 `include_bytes!("assets/font8x16.raw")` 的 8×16、256 字形单宽位图。不做的理由：这不是"加个解码器"，而是把整个显示层从"字节/单宽"改成"字符/显示宽度"模型，外加字体资产。

方案：
1. `Cell.ch: u8` → `char`（或 u32 + 宽度位），网格内存约 ×2–×4；`TextGrid` 的 `put`/`get`/`scroll_region` 随之改。
2. 宽度模型：`putchar_core` 的光标推进按显示宽度（东亚宽字符 2 列、组合字符 0 列）；宽字符占两格时第二格写延续标记，`resume`/整屏重绘跳过延续格；`need_wrap`/`advance_line`/制表位逻辑同步。
3. UTF-8 解码：`write_bytes` 增加**跨调用**解码状态（一次 `write(2)` 可能截断多字节序列），失败回退 U+FFFD，不静默丢。
4. 字体：新增 CJK 位图（16×16，先做常用字子集；完整 GB2312 约 6763 字、资产 ~200KB–1MB）与按码点查找；`Font` 的 `glyph_count`/`glyph_width` 需支持双宽。
状态：[]

详情（判据与已知坑）：
- 判据：host 单测（UTF-8 分片解码、宽字符推进两列、U+FFFD 回退、后台写 + `resume` 重绘一致性）；QEMU 端到端只钉"不 panic + 光标列正确"（当前无网格回读 API，不要为测试新开调试后门）。
- 坑：`write_bytes_deferred`（后台写）与 `resume` 重绘必须共用同一宽度模型，否则切回 VT 时错位；panic 路径维持 ASCII-only 并登记，不在 panic 上下文做 UTF-8 解码。
- `TIOCGWINSZ` 的列数语义不变（宽字符占两列，不改行列总数）。

**C3-3 TIOCSTI 输入注入**

描述：`TIOCSTI`(0x5412) 未定义，落默认 `ENOTTY`。Linux 语义是把用户指针指向的 1 字节塞进该终端输入队列，等同用户敲键 —— 历史上是向 root shell 注入命令的提权面，Linux 6.x 已默认关闭（`dev.tty.legacy_tiocsti=0`，需 `CAP_SYS_ADMIN`）。不做的理由：Edgine 没有 capability 模型，任何持有终端 fd 的进程都能调用，做了等于给全系统一个注入原语。

方案（前置条件先于实现）：
1. 前置：capability/权限模型落地（至少能判定"有管理权限的进程"）。没有它，这条永远 `ENOTTY`，不实现半套。
2. 实现：`ioctl_syscall` 分流（参数是用户指针，可复用 `arg == 0 → EINVAL` 前置）→ fd 是终端否则 `ENOTTY` → 权限不足 `EPERM` → `copy_from_user` 1 字节 → `vt::push_input(vt, byte)`。
3. aarch64 无键盘驱动，`push_input` 现为 `cfg(x86_64)`：该架构应返回 `ENOTTY`（无输入设备）并登记，不假装入队成功。
状态：[]

详情（判据与依赖）：
- 判据：host 形状锁（无权限 `EPERM`、非终端 `ENOTTY`、`arg` 不可读 `EFAULT`）+ QEMU 腿（有权限注入的字节被同 VT 的 `read` 取到）。
- 依赖：capability 模型、审计/留痕（注入行为应可追溯）。两条都没有时不开工。

三条准入判据（现行契约，任何 C3 条目开工前后都不得违反）：
1. 未知 / 未实现的 tty 命令一律 `ENOTTY`，没有"返回 0 但什么也没做"的分支；
2. host 单测钉 errno 表（`ioctl_enosys_test.rs`），改语义必须同时改测试；
3. 真机与用户程序兼容按需补，补之前先在本文档登记，不靠口头约定。

现状 errno 对照（实现任何一条前先按此对表）：

| 命令 | 编号 | 现状 | 目标 |
| --- | --- | --- | --- |
| `TCGETS` | 0x5401 | `ENOSYS`（显式分支） | 返回 36 字节 termios |
| `TCSETS`/`TCSETSW`/`TCSETSF` | 0x5402–0x5404 | `ENOTTY`（默认分支） | 0（保存并生效） |
| `TIOCSTI` | 0x5412 | `ENOTTY`（默认分支） | 有权限 0 / 无权限 `EPERM` |

## 风险

- `GfxConsole` 已是内部锁（B 方案），`vt_write` 要在持表锁的前提下取 console，再取帧缓冲 —— 锁序必须与 `mirror_line` 一致，否则 panic 路径可重入会死锁。
- panic 模式只允许写前台；`vt_write` 在 panic 上下文应直接降级为串口，不做跨 VT 调度。
- 后台写与 `repaint` 竞争：非 active 只置 `needs_repaint`，恢复时整屏重绘，不做增量拼接。
