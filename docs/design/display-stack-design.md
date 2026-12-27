# 图形栈设计立场：VT + KMS

> 目标形态取 Linux / FreeBSD 路线：内核只提供 **VT**、**KMS**、显示所有权、缓冲与输入事件等机制，控制台是 VT 的一个客户端；用户态图形服务器通过受控显示接口拥有显示并负责合成、窗口管理与客户端协议，VT 切换时控制台重画。不取 macOS 式 GUI 独占、无 VT 的路线。

## 一、为什么选这条

- **与既有引导交接连续**：固件/引导器设模式，内核消费线性帧缓冲；KMS 只是把「谁设模式、谁拥有显示」从引导器延伸到内核驱动。现有 `display_init()` 的探测、自检、MTRR WC 都能原样保留为 KMS 之前的简化后端。
- **控制台与 GUI 的共存有明确语义**：不是硬件文本模式与图形模式并存，而是同一图形模式下多个客户端轮流拥有屏幕；VT 切换是绘制权/缓冲区切换，不是 VGA 模式切换。
- **与 framekernel 分工一致**：KMS 的 MMIO、中断、命令提交属 privileged 机制；VT 策略、控制台布局、GUI 合成属 functions / 用户态。
- **业界已验证**：Linux `fbcon` + DRM/KMS、FreeBSD `vt(4)` + KMS 在 x86 上走通；OpenBSD / NetBSD 的 `wscons` 同构。Edgine 不需要发明新的显示模型。

## 二、目标分层

从下到上：

1. **显示设备与模式设置（KMS）**：枚举 connector / encoder / crtc，设模式，管理 framebuffer、plane、page flip、vblank。
2. **帧缓冲控制台后端（fbcon 等价）**：把字符网格画进当前 scanout framebuffer；负责滚动、字体、光标。
3. **VT 层**：多个虚拟终端，每个有独立的文本网格、滚动缓冲和前台状态；active VT 绑定到 console 后端；VT switch 负责保存/恢复。
4. **控制台核心**：`klog` 输出路由到 active VT；panic 路径绕过 VT 锁，直接写当前 scanout。
5. **用户态显示服务 / 合成器**：通过 Linux DRM/KMS legacy ioctl 子集（首轮 `/dev/dri/card0`：master、dumb buffer、modeset、page flip、vblank 与事件读取）拿显示权，负责图形合成、窗口管理、客户端协议、光标合成与渲染策略；GUI 运行时 console VT 被挂起，切回时重画。这些都属于用户态软件，内核不实现合成器。

## 三、阶段

- **P0 所有权抽象**：把 `GfxConsole` 从「全局唯一实例」改成「可挂起/恢复的 console 后端」，引入 display owner token；`display_init()` 只负责探测和初始绑定。此阶段不改变用户可见行为。
- **P1 VT 层**：多 VT + 键盘输入 + VT switch；先只有文本 VT，验证 `Ctrl+Alt+F1..Fn`、panic 切换、console 重画。
- **P2 控制台重绘**：fbcon 等价的 damage / scroll（copyarea 或 dirty rect）与滚动缓冲；WC 已具备，重点是从整屏重画过渡到局部更新。
- **P3 最小 KMS**：先 virtio-gpu / Bochs 这类可测试设备，做 modeset + dumb framebuffer + page flip + vblank；AMD R5-3500U 的 `amdgpu` 属后置大工程，不在首轮。
- **P4 用户态 GUI**：合成器通过 KMS 拿显示；VT 与 GUI 切换；console 作为 VT 保留。
- **P5 加速与多显示器**：GPU 2D/3D、多 connector、hotplug。

可执行的批次切分、依赖与验收见 [graphics-mechanism-project.md](../plan/graphics-mechanism-project.md)。

### P1 VT 容量与分配（暂定）

- **上限固定 16 个用户 VT**：0 号保留 dummy，用户可见编号 1..16，槽位表 17 项。不照搬 Linux 的 63——那是 `MAX_NR_CONSOLES` 的历史 ABI 上限（串口控制台从 64 起），不是硬件限制；16 已足够容纳内核控制台、GUI 与若干 shell/诊断 VT。
- **启动只分配 VT 1**：其余 VT 首次切换或显式申请时才创建 `GfxConsole`（文本网格 + 行缓冲）；网格与行缓冲都走 `try_reserve`，失败返回失败并保持槽位空闲，不把用户触发的分配失败升级为 panic。
- **编号稳定**：分配期间不重排编号；`VT_ACTIVATE`（ioctl `0x5606`）只激活已分配号，未分配返回 `ENXIO`，不触发懒分配。P1 的键盘 `Ctrl+Alt+F1..F12` 作为策略例外，可按需创建目标 VT。
- **释放**：`/dev/tty` 与 `/dev/console` 每次 open 锁定 active VT 并递增引用，最后一次 close/drop 递减；只有**曾被 tty 打开过**、非 active 且计数归零的槽位才在锁外析构回收，键盘懒创建但从未打开的 VT 保留其文本网格。VT 1 永不释放，0 号 dummy 不参与。
- **DevFS 前置**：标准设备（`null/zero/console/tty/sgeg`）在 `functions::fs::init` 注册；生产 init 在根定下来之后（`switch_root` 之后）把 devfs 挂到 `/dev`，切根前后统一由挂载表按真实路径解析，带盘 pivot 后落到 `/disk/dev`。真实用户态验证由测试专用 init 探针在**已挂好的** `/dev` 上跑：`open("/dev/tty")` → `VT_ACTIVATE(1)` → close → 再 `VT_ACTIVATE(2)=ENXIO`，证明确实回收了 VT2。挂载动作本身是产品启动路径，探针不再自建挂载点。
挂载动作本身是产品启动路径，探针不再自建挂载点。

- **console/tty 写路径（Linux 归属）**：`/dev/console` 是系统控制台，写 = 串口 + **当前 active** VT；`/dev/tty` 是进程控制终端，写只进 **open 时绑定**的那个 VT（后台 VT 只更新 RAM 网格并置 `needs_repaint`，恢复时整屏重绘），不镜像串口。`GfxConsole` 的后台写路径形参里没有帧缓冲，"不糊前台屏"由类型保证，不靠调用方自觉。`TIOCGWINSZ` 取自绑定 VT 的真实网格（无终端 → `ENOTTY`），不再返回 80×25 假值。

- **console/tty 输入路径（Linux 归属）**：键盘 IRQ 只把 ASCII 投进**当时 active VT** 的输入环（每 VT 固定 64 字节，满即丢新字节，不扩容）；`/dev/console` 读 active VT，`/dev/tty` 读 open 时绑定的 VT，空环返回 `EAGAIN`，由 syscall 层以 5 ms 有界睡眠重试（IRQ 不调调度器）。字节流语义，不等行尾 —— 行规程属明确不做的档 C。`init` 在挂好 `/dev` 后用 `open("/dev/console")` + `dup2` ×3 把 0/1/2 装成真实 fd；`fd 0` 的键盘旁路已删除，没有 fd 表条目一律 `EBADF`。
- **console/tty 作业控制（Linux 归属，C2a）**：前台进程组挂在**终端**上（每 VT 一个原子字，`VT_FG_PGRP`），open 时由打开者按 `compare_exchange(0, pgid)` 认领、槽位回收清 0；读路径只取原子字，不取 `GFX_CONSOLE`。`TIOCGPGRP`(0x540F)/`TIOCSPGRP`(0x5410) 按 fd 的终端解析（`/dev/console` 跟随 active、`/dev/tty` 跟随绑定），后台读在 VFS 分发前投 `SIGTTIN`+`EINTR`（`SIGTTIN` 已屏蔽则放行），后台改前台投 `SIGTTOU`+`EINTR`。未认领的终端 `TIOCGPGRP` 返回 `EIO`，不返回假 pgid。
- **console/tty 真停止态（Linux 归属，C2b1）**：`ProcessState::Stopped = 7` 与 cgroup freezer 的 `Frozen = 6` **分开**；停止默认动作经状态机写 `Stopped` 后 `deactivate_stopped`（真摘出运行队列）并在投递点 `while Stopped { schedule() }` 让出 CPU；`SIGCONT` 在发送侧（与 `Cont` 默认动作共用 `job_continue`）经唯一入口 `resume_stopped` 放回队列。`wait4`/`waitid` 支持 `WUNTRACED`/`WCONTINUED`，wstatus 按 Linux 编码（停止 `(sig<<8)|0x7f`、继续 `0xffff`），`waitid` 报 `CLD_STOPPED`/`CLD_CONTINUED`。`/proc/[pid]/stat` 字符订正为 `4=Z 5=X 6=D 7=T`。`TIOCSCTTY` 会话绑定与 `SIGTTIN/SIGTTOU` 的 `SIG_IGN` 放行见下一条。
- **console/tty 会话↔终端绑定（Linux 归属，C2b2）**：控制终端**双向记** —— 终端侧 `VT_CT_SESSION[vt] = sid`（CAS 认领，同一会话幂等、别的会话 `EPERM`），会话侧 `terminal = vt`（存 VT 编号，不是 `dev_t`）。`TIOCSCTTY`(0x540E) 在 `arg == 0 → EINVAL` 前置之前分流（参数是整数标志），只对会话 leader 开放，`arg == 1` 的抢占不实现。`/dev/tty` open 先绑控制终端、无则回退 active（Linux 为 `ENXIO`，偏差登记在计划册）。`TIOCSPGRP`/`tcsetpgrp` 补同会话校验（`process_group_in_session`）。`SIGTTIN`/`SIGTTOU` 被 `SIG_IGN` 时与 blocked 同口径放行。顺带修正 `open` 丢失 `O_NONBLOCK` 位的既有缺陷（非阻塞 tty 读此前会静默退化成 5 ms 轮询）。同批订正 C2b1 遗留的 6 条过期形状锁（锚点随 `unblock_inner` / `scan_children` / `bind_controlling_terminal` / `job_continue` 迁移，意图不变），host-tests 全量 1829 passed。
- **带盘门禁（双架构）**：`[DEVMNT] PASS` 必须在**带盘切根**的启动腿上也成立 —— 挂载点按真实路径登记与解析，只有 pivot 之后才暴露"挂载成功却不可见"。aarch64 三腿（空盘首启 / 同盘二启 / 无盘负控制）在 `scripts/aarch64_egfs_disk_boot_test.sh` 里各自断言；x86_64 由 `scripts/x86_64_ahci_qd_boot_test.sh devmnt` 承担（出货默认镜像、不切诊断 feature、空盘首启 + 同盘二启、看到判据行即结束 QEMU），并接入 `ci/audit.sh full` 步骤 4。两架构一律 `[DEVMNT] FAIL` 与 panic 硬零。
- **渲染资源**：字体是全局静态引用，所有 VT 共享；P1 每个 VT 暂持独立行缓冲（16 个约 80 KiB），P2 再把渲染器收敛为单实例。VT 的 RAM 网格是切回时重绘的唯一真源。
- **滚动历史**：P1 不做 scrollback；P2 单独设预算，不能按「16 × N 屏」无条件预分配。
- **键盘**：`Ctrl+Alt+F1..F12` 直达 VT 1..12；13..16 用 `Alt+Left/Right` 在 1..16 首尾循环，或由 `VT_ACTIVATE` 显式激活，不硬凑 F13..F16。
- **锁序**：VT 表锁（`GFX_CONSOLE`）→ `GLOBAL_FRAMEBUFFER`；VT 切换先定目标，再 suspend 旧后端、resume 新后端。键盘 IRQ 只写 pending 并 raise `SoftirqVec::Console`，搬屏在 softirq 中执行。

## 四、边界与非目标

- **内核只做机制，合成器归用户态**：内核负责显示控制器与模式设置、缓冲对象生命周期与 page flip/vblank、显示所有权与 VT/panic 仲裁、输入事件设备（evdev 兼容）、共享缓冲与 fd 传递；不实现图形合成、窗口管理、客户端协议、光标合成或渲染策略。图形服务器本体属于用户态工程。
- **VT 与文本控制台的定位**：`GfxConsole` / VT 只承担启动、panic、救援和文本控制台职责，不是图形合成器；GUI 运行时文本控制台挂起，切回时重画。
- **过渡接口已退役（GFX-5）**：`fbterm` 已迁移到 `/dev/dri/card0` 的 dumb buffer + `SETCRTC`/`PAGE_FLIP` 呈现；旧的物理 scanout 直通 syscall、`FB_MAP_RECORD` 与 `FB_PHYS_*` 全局已删除，私有号 720–722 留墓碑不复用。最终用户态只能映射内核分配的缓冲对象，不能映射物理 scanout。
- 不在 KMS 之前引入正式合成器；单进程测试探针只用于验证机制，不是图形服务器产品。不把 GUI 直接画到 boot framebuffer 上绕过所有权。
- 不保留 VGA 文本模式作为 GUI 运行时的一部分；`vga_text` 只作无帧缓冲 / 文本介质的兜底，等价 `vgacon`。
- 不做 macOS 式「GUI 独占、无 VT」，也不做 Plan 9 式「内核完全不管显示」。
- 不在第一阶段追 AMD GPU 全功能；R5-3500U 先验证 boot framebuffer + WC，KMS 从虚拟/简单设备起步。

## 五、与现有代码的接点

- `src/kernel/privileged/driver/display/mod.rs::display_init()`：探测 framebuffer、自检、MTRR WC、绑定 console；未来改为注册 display device + 初始 console 绑定。
- `src/kernel/privileged/console/gfx_console.rs`：未来的 fbcon 后端；`TextGrid` 可下沉为 VT 的 screen buffer。
- `src/kernel/privileged/console/mod.rs::GFX_CONSOLE`：未来的 console core / active VT 绑定；锁序保持 console → framebuffer。
- `src/kernel/privileged/console/vga_text.rs`：文本介质兜底，保留但不参与 GUI 运行时。
- `klog` 的 `mirror_line`：未来路由到 active VT，而不是固定 `GfxConsole`。
- `src/kernel/privileged/driver/input/` 与输入核心：提供 evdev 兼容的 `/dev/input/event*` 事件通道；VT 切换热键仍由内核消费。
- 用户态显示访问：统一经 `/dev/dri/card0` 的 Linux DRM/KMS legacy ioctl；布局与常量在 `src/rust/edgine-abi/src/drm.rs`，薄封装在 `src/user/lib/src/sys/drm.rs`，`src/user/fbterm` 与测试探针 `src/user/gfx-probe` 均只经该路径呈现（`fbterm` 原物理 scanout 直通已退役）。
- `src/kernel/functions/net/syscall.rs` 的 UDS `SCM_RIGHTS` 与 `memfd_create` / `mmap`：用户态合成器接收客户端共享缓冲的传递原语。

## 六、验证策略

日常开发与回归以 **QEMU 为默认门禁**，host 单测与 QEMU 启动断言覆盖绝大多数改动；真机不作为每轮回归的必需项，只在以下节点验收：

- 引导链与介质：GRUB / U-Boot 交付、固件帧缓冲交接；
- 显示时序与缓存属性：MTRR WC 是否 `applied=1`、写探针周期比、翻页是否连续；
- VT 切换与输入：真实键盘、`Ctrl+Alt+F1..Fn`、console 重画、`/dev/input/event*` 事件语义；
- 显示所有权与恢复：用户态获取/释放 DRM master、VT 切换撤销与重新获取、owner 被 kill 后控制台恢复、panic 抢占、双缓冲 page flip；
- 共享缓冲：`SCM_RIGHTS` fd 传递与 `memfd` / `mmap(MAP_SHARED)` 跨进程可见；
- KMS modeset / page flip：首轮覆盖 QEMU Bochs/DISPI 与 simpledrm 固定模式后端；真实 GPU 或 virtio-gpu 的 scanout、vblank、DPMS 后置；
- 发布候选：整机冷启动、长时间运行、panic 路径。

`x86_64` 真机启动可行性已确认，后续实现默认在 QEMU 中推进；真机只在这些节点上补时序与硬件差异证据。
