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

## 档 B：stdio 变真实 fd（需与 P2 输入队列同批）

Linux 的 stdio 是 fd，前提是 tty 有输入队列；无队列时 `read` 只能 EOF。若先做 B，`init` 的 stdin 会从"键盘旁路"退化成"永远 EOF"，属于可见回退。故 B 的前置是 P2 输入队列（前台 VT 收键、后台读者阻塞/`EAGAIN`）。

形态选 **init 侧 open + `dup2` 三次**（BSD 式，语义与 Linux 等价），而不是内核 `console_on_rootfs`：本内核的 devfs 由 init 在根定下来后挂载，内核里没有可打开的 `/dev/console`；为对齐 Linux 而把挂载搬回内核，等于撤销"生产 init 挂 `/dev`"这条已定路线。

配套：撤掉 `io.rs` 里 fd 0/1/2 的旁路分支，`write(1)` 与 `write(fd_of_console)` 走同一条路径。

## 档 C：怎么处理 —— 不做，但把"没实现"做成可见的

档 C 不是"以后再说"，而是**现在就把 errno 边界钉死**：不实现的能力必须显式失败，绝不返回 0 或假结构让程序以为能力存在。分三级：

**C1 廉价兼容（已做）**
- `TIOCGWINSZ`：几何取自该终端**绑定的 VT**（`Inode::tty_vt` → `console::vt_geometry`），stdio 旁路（fd 0/1/2 无表项）取 active VT；两者都没有 → `ENOTTY`。原先固定返回 80×25 是假值，程序会按错误宽度排版，已删除。
- 用户指针边界先于终端判定：内核空间地址仍返回 `EFAULT`（I4 契约不随"有没有 VT"漂移）。
- QEMU 腿断言 `[VT-GEO] rc=0 cols=… rows=…`（本机 800×600/8×16 ⇒ 100×37；门禁只钉"成功 + 合理量级"，不把分辨率写成第二个真相源）。

**C2 依赖 P2，随档 B 一起**
- 作业控制：`TIOCSPGRP` / `TIOCGPGRP`、`SIGTTIN`/`SIGTTOU`、前台进程组。没有输入队列与进程组前台概念之前，这些只能是 `ENOTTY`；实现它们等于先做 P2。

**C3 明确不做，也不假装**
- `termios` / 行规程（`TCGETS`/`TCSETS` 保持 `ENOSYS`，`isatty()` 因此正确返回 0）；
- UTF-8 宽字符与字体：VT 网格是 `u8` 单元，高位字节按 Latin-1 落格且通常无字形，已在 `write_bytes` 文档里写明；
- `TIOCSTI` 一类注入命令：不支持，`ENOTTY`。

判据（三条，缺一不可）：
1. 未知 / 未实现的 tty 命令一律 `ENOTTY`，没有"返回 0 但什么也没做"的分支；
2. host 单测钉 errno 表（`ioctl_enosys_test.rs`），改语义必须同时改测试；
3. 真机与用户程序兼容按需补，补之前先在本文档登记，不靠口头约定。

## 风险

- `GfxConsole` 已是内部锁（B 方案），`vt_write` 要在持表锁的前提下取 console，再取帧缓冲 —— 锁序必须与 `mirror_line` 一致，否则 panic 路径可重入会死锁。
- panic 模式只允许写前台；`vt_write` 在 panic 上下文应直接降级为串口，不做跨 VT 调度。
- 后台写与 `repaint` 竞争：非 active 只置 `needs_repaint`，恢复时整屏重绘，不做增量拼接。
