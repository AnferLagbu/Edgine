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

## 档 A：写路径分流（不改 fd 形态）

目标：把三个设备的**写**语义先按 Linux 落地，`read` 与 stdio 形态留到档 B。

1. `gfx_console`：`putchar_impl` / `advance_line` 在 `!active` 时只更新 RAM 网格并置 `needs_repaint`，跳过一切 `render_char` / `repaint`。判据：后台写零显存访问。
2. `console::vt_write(vt, bytes)`：新增特权安全 API，按 vt 号取槽位 console，active 则带 `&mut Framebuffer` 写，非 active 只落网格；槽位不存在 → `ENXIO`。
3. `devfs`：`Console` 写 = 串口 + active VT 镜像（即 klog 的双路）；`Tty` 写 = `vt_write(bound_vt)`，**只进 VT、不串口**。`DevFsInode` 把 open 时的 vt 号存下来，随写请求传给 devfs（现在只存引用计数）。
4. `/dev/ttyN` 若尚未开放，保持"不存在"而不是"存在但不绑"——宁缺不假。

门禁：host 侧后台写后 `Framebuffer` 字节不变（负控制：删掉 `active` 判据即变红）；QEMU 侧在非 active 的 VT2 写字符串，切到 VT2 后可见、VT1 屏不变；`/dev/console` 写同时出现在串口与当前 active 屏。

## 档 B：stdio 变真实 fd（需与 P2 输入队列同批）

Linux 的 stdio 是 fd，前提是 tty 有输入队列；无队列时 `read` 只能 EOF。若先做 B，`init` 的 stdin 会从"键盘旁路"退化成"永远 EOF"，属于可见回退。故 B 的前置是 P2 输入队列（前台 VT 收键、后台读者阻塞/`EAGAIN`）。

形态选 **init 侧 open + `dup2` 三次**（BSD 式，语义与 Linux 等价），而不是内核 `console_on_rootfs`：本内核的 devfs 由 init 在根定下来后挂载，内核里没有可打开的 `/dev/console`；为对齐 Linux 而把挂载搬回内核，等于撤销"生产 init 挂 `/dev`"这条已定路线。

配套：撤掉 `io.rs` 里 fd 0/1/2 的旁路分支，`write(1)` 与 `write(fd_of_console)` 走同一条路径。

## 档 C：明确不在本批

`termios` / 行规程 / 作业控制（`SIGTTIN`、前台进程组 `TIOCSPGRP`）/ `TIOCGWINSZ`。这些依赖 P2 输入队列与进程组模型，写进文档只为划边界，不承诺。

## 风险

- `GfxConsole` 已是内部锁（B 方案），`vt_write` 要在持表锁的前提下取 console，再取帧缓冲 —— 锁序必须与 `mirror_line` 一致，否则 panic 路径可重入会死锁。
- panic 模式只允许写前台；`vt_write` 在 panic 上下文应直接降级为串口，不做跨 VT 调度。
- 后台写与 `repaint` 竞争：非 active 只置 `needs_repaint`，恢复时整屏重绘，不做增量拼接。
