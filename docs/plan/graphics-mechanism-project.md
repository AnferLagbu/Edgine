# 用户态图形服务器的内核机制工程

> 内核只做驱动、模式设置、显示所有权、缓冲生命周期、翻页/同步、输入事件与共享缓冲原语；图形合成、窗口管理与图形服务器全部交给用户态软件。

## 工程计划 GFX: 用户态图形服务器的内核机制

### 背景

- **现状能力与目标边界**
  - 描述：当前已有引导期线性帧缓冲（Multiboot2 tag 8、DTB `simple-framebuffer`、x86 Bochs DISPI 回退）、`GfxConsole` 与 16 个文本 VT、CPU 像素绘制原语，以及用户态 `fbterm` 通过私有 `SYS_FB_OPEN` / `SYS_FB_MMAP` / `SYS_FB_RELEASE` 直接映射物理 scanout。该链路只支撑单进程全屏直写：没有模式设置、显示所有权仲裁、双缓冲与 page flip/vblank、鼠标/触摸或 evdev 风格事件、共享缓冲的 fd 传递；任意进程可映射 scanout，内核日志与 `GfxConsole` 会与其互相覆盖。
  - 方案：按 [display-stack-design.md](../design/display-stack-design.md) 的 VT + KMS 方向，只把“用户态图形服务器所需的最小内核机制”立为本工程；内核不实现合成器、窗口管理、客户端协议或绘制策略。旧 `SYS_FB_*` 与 `fbterm` 定位为 P0/P1 临时探针，GFX-5 退役或迁移。
  - 状态：[X]
- **既有 P0/P1 与后续缺口**
  - 描述：[basic-display-handoff.md](./basic-display-handoff.md) 已完成 P0（显示权令牌、可挂起/恢复 `GfxConsole`）与 P1（16 槽文本 VT、按需分配、键盘切换、`/dev/console` 与 `/dev/tty` 语义）；“图形栈路线”条目仅登记路线、尚未启动实现。`docs/explain/vision-hope.md` 把 OpenHarmony 标准系统用户态兼容作为长期目标，图形起步依赖 framebuffer/ramfb、evdev 与共享缓冲原语，KMS 语义可以后置；当前缺的正是这些内核机制。
  - 方案：本册承接 `basic-display-handoff.md` 的“图形栈路线”，以 GFX-0..GFX-5 分阶段推进；用户态合成器、窗口系统与客户端协议不在本工程内实现，只用最小测试探针验证内核机制。
  - 状态：[X]

### 目标

- **GFX-1 输入事件通道**
  - 描述：提供 evdev 兼容的用户态输入事件接口：`/dev/input/event*`、Linux `input_event` 布局、按键按下/释放、相对位移与绝对坐标、`EV_SYN` 同步事件、阻塞读与 `poll`/`epoll` 就绪、基本设备元信息 ioctl；覆盖 x86_64 PS/2 键盘与鼠标，aarch64 至少接入一个可用输入源。
  - 方案：内核输入核心统一产出事件，现有控制台保留 ASCII 字节环作为派生消费者，同时为每个 `/dev/input/event*` 打开实例维护独立事件队列；详见 GFX-1。
  - 状态：[]
- **GFX-2 显示所有权、缓冲对象与呈现接口**
  - 描述：显示权可从 Console/VT 移交给用户态显示服务器；GUI 持有显示期间控制台与内核日志不写 scanout，VT 切换挂起 GUI、恢复时重画控制台，panic 强制回收；提供受控的缓冲对象分配/映射/销毁、双缓冲、提交/翻页与 vblank 等待；进程退出或关闭 fd 自动清理并恢复控制台。
  - 方案：引入最小显示设备接口与后端抽象；boot framebuffer/simpledrm 后端先以固定模式 + present 拷贝实现，作为 KMS 前的机制基线；详见 GFX-2。
  - 状态：[]
- **GFX-3 最小 KMS**
  - 描述：至少一个可 modeset 的后端完成模式枚举/设置、VRAM dumb buffer、page flip 与 vblank；首轮选 QEMU Bochs/DISPI，AMD R5-3500U 真机与 virtio-gpu 后置。
  - 方案：在 functions 层建立最小 KMS 核心（CRTC/connector/mode/plane 的最小模型），privileged 层提供 Bochs DISPI MMIO/PIO 与 VGA 时序读取；详见 GFX-3。
  - 状态：[]
- **GFX-4 共享缓冲与 fd 传递**
  - 描述：Unix socket `SCM_RIGHTS` 可跨进程传递 fd；`memfd_create` + `ftruncate` + `mmap(MAP_SHARED)` 的文件后端共享内存可被两个进程同时映射并互相可见，供用户态合成器接收客户端 surface。
  - 方案：只做 CPU 可见共享缓冲与 fd 传递，不做 DMA-BUF、fence 或 GPU 加速；详见 GFX-4。
  - 状态：[]
- **GFX-5 最小 UAPI、e2e 探针与旧接口退役**
  - 描述：把显示/输入接口的常量与结构体收进 `edgine-abi` 和 `userlib`；用用户态测试探针验证“取显示权 → 分配双缓冲 → 画图 → 翻页/等 vblank → 读输入 → VT 切换/退出/panic 恢复”全链路；迁移 `fbterm` 并退役物理 scanout 直通 syscall。
  - 方案：测试探针只做机制验证，不实现合成器或窗口系统；详见 GFX-5。
  - 状态：[]

### 非目标与后置边界

- **用户态图形服务器与合成器本体**
  - 描述：多客户端 surface 管理、窗口管理、裁剪/缩放/旋转策略、客户端协议（Wayland 或自研）、字体与桌面 UI、光标合成均属用户态软件，不在内核工程内实现。
  - 方案：内核只提供 GFX-1..GFX-5 的机制与测试探针；完整图形服务器另立用户态工程。
  - 状态：[~]
- **GPU 加速、DMA-BUF 与真机 GPU 驱动**
  - 描述：GPU 2D/3D、命令提交、DMA-BUF 导入导出、fence、AMD R5-3500U 的 `amdgpu` 等价驱动、硬件光标、多显示器与热插拔均不在首轮范围。
  - 方案：等最小显示服务与 CPU 合成路径稳定后，按真实消费者和硬件到位情况单独立项。
  - 状态：[~]
- **virtio-gpu 与 DRM/KMS 兼容层**
  - 描述：virtio-gpu 后端、aarch64 的 modeset 后端、Linux DRM ioctl 全兼容及 OpenHarmony HDF 显示服务适配均后置；首轮只用 Bochs/DISPI + simpledrm 双后端验证机制。
  - 方案：GFX-2 的后端抽象预留接入点，但不在首轮实现未被消费者验证的 DRM property/atomic 面。
  - 状态：[~]
- **输入热插拔与多客户端 grab**
  - 描述：触摸屏、游戏手柄、输入热插拔、`EVIOCGRAB` 独占与多显示器级输入路由后置；GFX-1 先覆盖键盘与鼠标事件核心及基本查询。
  - 方案：事件核心按 `EV_KEY` / `EV_REL` / `EV_ABS` / `EV_SYN` 建模，后续设备类型按同一事件通道接入。
  - 状态：[~]

### 现状

- **显示与模式设置**
  - 描述：[display/mod.rs](../../src/kernel/privileged/driver/display/mod.rs) 只消费引导交接的线性帧缓冲；`functions/driver/display/controller.rs` 的 `DisplayController` trait 无实现，`hdmi.rs` / `dp.rs` 为无硬件绑定或未接入 scanout 的 fallback/policy 代码；没有 KMS/DRM、page flip、vblank 或热插拔。
  - 方案：GFX-3 以 Bochs/DISPI 为首个可测试 modeset 后端；GFX-2 先定义后端无关的缓冲/呈现面。
  - 状态：[X]
- **用户态显示访问**
  - 描述：[privileged/syscall/dispatch.rs](../../src/kernel/privileged/syscall/dispatch.rs) 的 `sys_fb_open` / `sys_fb_mmap` / `sys_fb_release` 暴露 `FbInfo` 并把物理 scanout 页以 `WRITE_THROUGH` 直接映射给用户态；不检查调用者权限或显示所有权，映射记录是单槽 `SIMPLIFIED`。`src/user/fbterm` 通过该接口直接画屏。
  - 方案：GFX-2 引入受控显示设备与缓冲对象，GFX-5 迁移 `fbterm` 并删除 `SYS_FB_*` 与 `FB_MAP_RECORD`。
  - 状态：[X]
- **控制台与 VT**
  - 描述：[console/mod.rs](../../src/kernel/privileged/console/mod.rs) 的 `DISPLAY_OWNER` 只有 `Unclaimed` / `Gfx`，没有用户 GUI owner；`GfxConsole` 支持 suspend/resume 与 panic 接管，16 个文本 VT 已落地；`klog` 仍固定镜像到 active 的 `GfxConsole`。
  - 方案：GFX-2 扩展显示所有权状态机，GUI owner 绑定 active VT；VT 切换挂起 GUI 并恢复文本控制台，panic 始终抢占。
  - 状态：[X]
- **输入**
  - 描述：[driver/input/mod.rs](../../src/kernel/privileged/driver/input/mod.rs) 仅 x86_64 有 PS/2 键盘；[keyboard.rs](../../src/kernel/privileged/driver/input/keyboard.rs) 把可打印 ASCII 投进每 VT 64 字节环，Enter/Backspace/方向键等 `SpecialKey` 在入队前直接返回，无键码按下/释放事件；没有鼠标/触摸驱动，aarch64 的 `input_init` 为空；devfs 对 `DevKind::Input` 的 read 返回 `EIO`，尚无 `/dev/input/event*`。
  - 方案：GFX-1 新增输入核心与 evdev 节点，保留现有 VT ASCII 环作为兼容派生路径；PS/2 键盘补全键码与释放事件，PS/2 鼠标先落地；aarch64 输入源另选 virtio-input 或 USB HID boot。
  - 状态：[X]
- **共享缓冲与 IPC 基础**
  - 描述：`mmap` 已支持文件后端 `MAP_SHARED` 与匿名 `MAP_SHARED`，`ppoll`/`epoll` 具备等待与唤醒登记，`memfd_create` 返回匿名文件 fd；但 [net/syscall.rs](../../src/kernel/functions/net/syscall.rs) 的 `SCM_RIGHTS` 仍标为 deferred，跨进程 fd 传递不成立，memfd 跨进程 `mmap` 尚未作为图形共享缓冲验证。
  - 方案：GFX-4 完成 `SCM_RIGHTS` 与 memfd/文件共享映射的跨进程闭环及负测试。
  - 状态：[X]
- **设备节点与 ABI**
  - 描述：没有 `/dev/fb0`、`/dev/dri/*`、`/dev/input/event*`；显示只有私有 syscall 720–722，没有可用的显示设备接口；`ioctl` 已有按 fd 对象分派入口（[file_ops.rs](../../src/kernel/functions/fs/file_ops.rs) 的 `io_control`），`poll`/`ppoll` 等待框架存在。
  - 方案：GFX-1/GFX-2 以 DevFS 设备节点 + `ioctl`/`read`/`mmap`/`poll` 承载新接口；UAPI 常量集中到 `src/rust/edgine-abi`。
  - 状态：[X]

### 待办

推进关系：GFX-0 完成后，GFX-1（输入）、GFX-2（显示权/缓冲）、GFX-4（共享缓冲）可并行；GFX-3 依赖 GFX-2 的所有权/缓冲/后端抽象；GFX-5 依赖 GFX-1..GFX-4 全部收口。建议第一波先开 GFX-1 与 GFX-2，GFX-4 并行；GFX-2 的 UAPI 名称与命令号在 DECISION-003 裁定后冻结，所有权状态机与缓冲核心可先做。

- **GFX-0：立项、边界冻结与基线**
  - 描述：完成用户态图形服务器所需内核机制的立项，冻结“内核只做机制、合成器归用户态”的边界，并固定当前代码基线。
  - 方案：新增本计划册；同步 [display-stack-design.md](../design/display-stack-design.md) 的内核/用户态分工与非目标；把 [basic-display-handoff.md](./basic-display-handoff.md) 的“图形栈路线”条目转为引用本册；在 [progress-active-tasks.md](./progress-active-tasks.md) 登记关联；记录显示控制面 ABI 开放决策。
  - 状态：[X]
  - 详情：本阶段不改内核代码；基线包括 boot framebuffer 路径、`SYS_FB_*` 与 `fbterm`、`GfxConsole`/VT、PS/2 键盘 ASCII 环、`map_shared`/`memfd`/`SCM_RIGHTS` 现状，以及 `DisplayController`/HDMI/DP 的未接线状态。GFX-1..GFX-5 均为 `[]`。

- **GFX-1：输入事件核心与 evdev ABI**
  - 描述：为图形服务器提供多设备、可阻塞/可 poll 的原始输入事件流，取代“只有可打印 ASCII 字节环”的现状。
  - 方案：
    1. 输入核心：在 functions 层建立设备注册表与事件编码表（`EV_SYN`/`EV_KEY`/`EV_REL`/`EV_ABS`），privileged 驱动只负责硬件中断/端口读取并投递原始事件；每个 `/dev/input/eventN` 打开实例持独立事件队列，队满按 evdev 语义丢新事件并记录计数；读取阻塞/非阻塞与 `poll` 就绪走现有等待框架，不用 5 ms 轮询模拟。
    2. evdev ABI：采用 Linux `struct input_event`（双架构 64 位 `timeval` + type/code/value）与 Linux `input-event-codes` 常量，放入 `src/rust/edgine-abi`；实现 `EVIOCGVERSION`、`EVIOCGID`、`EVIOCGNAME`、`EVIOCGBIT` 最小集及非法请求 `ENOTTY`；`read` 按记录对齐返回，短缓冲 `EINVAL`/`EFAULT` 明确。
    3. 设备：x86_64 PS/2 键盘输出完整按下/释放与 Linux keycode，保留 Ctrl+Alt+F1..F12、Alt+Left/Right 作为内核 VT 切换热键（在事件分发前消费，作为不锁死屏幕的逃生通道）；新增 i8042 aux 口 PS/2 鼠标（3 字节包 → `EV_REL` X/Y + `BTN_LEFT/RIGHT/MIDDLE`）；aarch64 在 QEMU virt 上接入 virtio-input 或 USB HID boot 其中一个可用输入源，实施前先核对现有 virtio-mmio 传输或 USB HID 骨架的复用成本。
    4. 兼容面：现有 `/dev/console` / `/dev/tty` 的 ASCII 字节环保留，作为键盘事件的派生消费者，不破坏既有 tty 测试；VT 切换热键是否同时向 evdev 投递按键事件在实施时按“内核保留热键”口径固定并写测试。
  - 状态：[]
  - 详情：验收 = host 单测覆盖扫描码→keycode、按下/释放、队列满、多打开实例隔离、poll 就绪与非法 ioctl；QEMU x86_64 通过 `sendkey` 驱动键盘、通过 QEMU monitor 鼠标注入驱动鼠标，测试探针打印 `[INPUT]` 事件行；aarch64 在输入设备接入后跑同类设备事件腿；负控制至少包含“无设备返回 ENODEV/ENOTTY”“短用户缓冲 EFAULT/EINVAL”。

- **GFX-2：显示所有权、缓冲对象与呈现接口（simpledrm 基线）**
  - 描述：把“任意进程直写物理 scanout”收口为受控的用户态显示服务接口，并在无 KMS 的 simpledrm 后端上先跑通所有权、缓冲生命周期与 present 拷贝。
  - 方案：
    1. 显示设备：注册 `/dev/display0`（或按最终 ABI 决策命名），实现 `DISPLAY_INFO`/`GET_MODE`、`ACQUIRE`、`RELEASE`、`BUFFER_CREATE`/`BUFFER_INFO`/`BUFFER_DESTROY`、`PRESENT`、`WAIT_VBLANK` 最小 ioctl；所有结构体与命令号进 `edgine-abi`，用户指针复制与权限校验沿用 privileged 安全代理。
    2. 所有权模型：把 `DISPLAY_OWNER` 扩展为 `Console` 与 `User { pid, vt }`；`ACQUIRE` 只允许当前 active VT 上的单一下属显示服务器取得，其他进程返回 `EBUSY`；取得时挂起 `GfxConsole`、停止 `klog` 对 scanout 的镜像，释放时恢复当前 VT 并触发整屏重画；VT 切换离开时挂起 GUI 并恢复文本控制台，切回该 VT 时恢复 GUI（由用户态重新提交一帧）；panic 路径无条件抢占并标记 GUI 已暂停。
    3. 缓冲与呈现：缓冲对象由内核分配并持有，用户态只能通过 `mmap`（缓冲 fd 或设备 fd + offset，具体形态按 DECISION-003 定）获得可写映射，不能映射物理 scanout；每个进程有独立 buffer handle 表，`close`/`exit` 自动销毁并释放所有权。simpledrm 后端把 `PRESENT(handle)` 作为受所有权锁保护的 CPU 拷贝到固定 scanout，支持双缓冲语义但不承诺硬件 page flip；`WAIT_VBLANK` 在该后端明确返回不支持或按后端能力降级，不伪造 vblank。
    4. 旧路定位：`SYS_FB_*` 与 `fbterm` 暂保留到 GFX-5 退役，但内核内部不再新增裸 scanout 映射面；GFX-2 的测试探针使用新显示设备接口。
  - 状态：[]
  - 详情：验收 = host 状态机测试覆盖 `Console → User → Console`、重复 `ACQUIRE` 返回 `EBUSY`、关闭/退出自动释放、panic 抢占、无效 buffer handle、零尺寸/超大尺寸/非法 pitch、用户指针错误；QEMU x86_64 与 aarch64 各跑一次 simpledrm 显示探针：取得显示权、双缓冲交替绘制并 present、退出后控制台恢复；QEMU `screendump` 或像素断言验证前景色块切换；负控制至少覆盖“无显示权直接 present 被拒”“释放后旧 buffer handle 失效”。

- **GFX-3：最小 KMS（Bochs/DISPI）**
  - 描述：在 GFX-2 的显示/缓冲接口下实现第一个可 modeset 的显示后端，支持模式设置、VRAM 缓冲、硬件 page flip 与 vblank 等待。
  - 方案：
    1. 最小 KMS 核心：functions 层建立 CRTC/connector/mode 的最小模型与 mode 枚举/校验；把 `functions/driver/display/controller.rs` 的未实现 `DisplayController` 骨架接入或收编为该核心的后端契约，清除“有 trait 无实现/有控制器文件但不参与 scanout”的悬空面，避免新增并行假抽象（F9）。
    2. Bochs 后端：privileged 层提供 DISPI MMIO/PIO 与 VGA 寄存器访问；支持至少 `800x600x32`、`1024x768x32`、`1280x720x32` 的模式设置；缓冲对象从 VRAM 分配（QEMU `-vga std` 的 16 MiB VRAM 足够双缓冲），通过设置 `VIRT_WIDTH`/`VIRT_HEIGHT`/`X_OFFSET`/`Y_OFFSET` 实现硬件 page flip；vblank 用 VGA 输入状态寄存器轮询或后端可用寄存器实现，`WAIT_VBLANK` 返回递增计数。
    3. 后端选择：x86_64 在 QEMU `-vga std`（PCI `0x1234:0x1111`）识别到 Bochs 兼容设备时注册 KMS 后端；否则回落到 simpledrm 固定模式后端；aarch64 首轮继续 simpledrm。真实 AMD 硬件不参与本轮。
    4. 所有权与 VT：KMS 后端沿用 GFX-2 的 `Console/User` 所有权与 VT 挂起/恢复语义；page flip 只能在当前 owner 持有显示且 buffer 合法时提交，所有模式/缓冲变更在锁序上位于 console → display 之后，不引入反向边。
  - 状态：[]
  - 详情：验收 = QEMU x86_64 `-vga std` 下探针切换两种模式、创建两块 VRAM 缓冲、交替 page flip、连续若干次 `WAIT_VBLANK` 计数递增、退出后 VT 控制台恢复；QEMU `screendump` 或像素读回验证双缓冲内容；负控制覆盖不支持的模式、超出 VRAM、无所有权 flip、flip 已销毁缓冲。既有非图形启动腿与 VT 腿保持通过。

- **GFX-4：共享缓冲与 fd 传递**
  - 描述：补齐用户态图形服务器接收客户端 surface 所需的 CPU 可见共享内存与跨进程 fd 传递原语。
  - 方案：
    1. 实现 Unix socket `SCM_RIGHTS`：`sendmsg` 解析 `cmsg` 并把源进程 fd 复制到目标进程 fd 表，`recvmsg` 返回接收 fd；处理截断控制消息、非法 fd、fd 表满、接收进程退出与发送进程关闭等生命周期；`SCM_CREDENTIALS` 仍按既有路径保留。
    2. 验证并补齐 `memfd_create` → `ftruncate` → `mmap(MAP_SHARED)` 文件后端共享：确认匿名 inode 的 `mmap_backing` 与页缓存跨进程共享成立，补齐 `memfd_create` 参数/名字校验与失败回收；不实现 sealing、DMA-BUF、fence。
    3. 共享缓冲只依赖 CPU 可见内存；用户态合成器自行决定像素格式、窗口布局与重绘策略，内核不解析 surface 内容。
  - 状态：[]
  - 详情：验收 = 双进程 e2e：服务端创建 memfd 并 `ftruncate`，经 Unix socketpair 用 `SCM_RIGHTS` 把 fd 传给客户端，客户端 `mmap(MAP_SHARED)` 写入图案，服务端读回相同字节；一方关闭 fd 后另一方仍可访问；负控制覆盖无 `SCM_RIGHTS` 支持时的错误路径、非法 fd、控制消息截断、接收方退出后的资源回收；host 测试补源码/生命周期契约锁。

- **GFX-5：最小 UAPI 收口、用户态探针与旧 fb 直通退役**
  - 描述：冻结 GFX-1..GFX-4 的用户态接口，用最小探针跑通端到端，并退役物理 scanout 直通与旧 `fbterm` 访问方式。
  - 方案：
    1. 在 `src/rust/edgine-abi` 固化输入/显示 ioctl 常量与结构体，在 `src/user/lib` 提供薄封装；文档同步 `docs/explain/ref-naming.md` 与 `guide-hardware-boot.md` 中的接口说明。
    2. 新增测试专用用户态探针（不是合成器产品或生产 init 组件）：取得显示权 → 查询模式 → 分配两块缓冲 → 调用 `mmap` 绘制测试图案/简单光标 → `PRESENT`/`WAIT_VBLANK` 交替 → 从 `/dev/input/event0` 读取按键/鼠标事件并更新光标 → 正常退出释放；另跑 Ctrl+Alt+F1 切回控制台再切回、owner 被 kill 后控制台恢复、panic 抢占三条场景。
    3. 迁移 `src/user/fbterm` 到显示设备 + 单缓冲/双缓冲 present 接口；确认无调用方后删除 `SYS_FB_OPEN` / `SYS_FB_MMAP` / `SYS_FB_RELEASE`、dispatch 分支、`FB_MAP_RECORD`、userlib 包装与 ABI 边界测试中的保留项，`rg "SYS_FB_(OPEN|MMAP|RELEASE)" src host-tests` 归零（历史文档除外）。
    4. 文档收口：更新 [display-stack-design.md](../design/display-stack-design.md)、[guide-hardware-boot.md](../explain/guide-hardware-boot.md) 和本册状态；`basic-display-handoff.md` 只保留历史条目引用。
  - 状态：[]
  - 详情：验收 = 双架构七门槛全绿；QEMU x86_64 同时跑 simpledrm 与 Bochs KMS 两条显示腿，aarch64 跑 simpledrm 腿；探针输出 `[GFX] ACQUIRE/MODE/BUFFER/PRESENT/VBLANK/INPUT/RELEASE/EXIT` 里程碑；QEMU monitor 发键鼠注入与 VT 切换键，检查串口日志和 screendump；旧 `SYS_FB_*` 检索零命中、旧裸映射测试删除或改写为显示设备契约锁。

### 决策记录

- **DECISION-001：内核只做机制，图形合成与图形服务器归用户态**
  - 描述：Edgine 内核只提供硬件访问、显示模式设置、缓冲对象与翻页/同步、显示所有权与 VT/panic 仲裁、输入事件与共享缓冲原语；不实现合成器、窗口管理、客户端协议、渲染策略或桌面会话。
  - 方案：内核侧变更限定在 privileged 硬件机制 + functions 安全策略 + 最小设备 ABI；`GfxConsole`/VT 只作为启动、panic 与救援文本控制台，不作为图形合成器。`fbterm` 与 `SYS_FB_*` 是过渡验证路径。
  - 状态：[X]
  - 详情：用户明确裁定的工程理念；后续新增图形功能先按“是否必须由内核仲裁或接触硬件”判断，不属于内核职责的交给用户态图形服务器工程。

- **DECISION-002：输入事件 ABI 采用 Linux evdev 兼容面**
  - 描述：用户态输入使用 `/dev/input/eventN`、`struct input_event` 与 Linux `input-event-codes` 常量，不发明私有键码或字节流作为图形输入接口。
  - 方案：内核输入核心产出类型化事件，既有 tty ASCII 环作为派生消费者保留；VT 切换热键由内核消费，不交付给图形客户端作为普通按键。支持 `EV_KEY`/`EV_REL`/`EV_ABS`/`EV_SYN`，首轮落地键盘与鼠标。
  - 状态：[X]
  - 详情：与 `docs/explain/vision-hope.md` 的 OpenHarmony 图形起步（evdev 输入）一致；事件结构布局与常量集中到 `edgine-abi` 以便 ABI 边界测试钉住。

- **DECISION-003：显示控制面首轮 UAPI 选型（待用户裁定）**
  - 描述：显示控制面需要提供 acquire/release、buffer 创建与映射、present、wait_vblank、mode 查询；可选先做最小私有 ioctl，或直接做 Linux DRM/KMS ioctl 兼容子集。
  - 方案：
    - **方案 A（推荐）**：`/dev/display0` 最小私有 ioctl + `edgine-abi` 结构体，先完成机制与双后端验证；稳定后按真实消费者增加 DRM-compat 适配层。优点是范围可控、能先在 QEMU 双架构闭环；代价是 OpenHarmony 显示服务若直接使用 libdrm/DRM ioctl 还需后续适配。
    - **方案 B**：首轮直接实现 Linux DRM/KMS ioctl 子集（dumb buffer、mmap、modeset、page flip、vblank），内核内部仍走同一最小机制。优点是与 OH 用户态显示栈更近；缺点是 GEM handle、property/blob、master/auth 等兼容面大，首轮测试成本高。
  - 状态：[]
  - 详情：本册 GFX-2/GFX-3/GFX-5 的工作量与测试按方案 A 书写；选定后同步更新本条与相关阶段描述。内核内部机制（显示所有权、缓冲对象、后端抽象）在两种方案下不变。

- **DECISION-004：首个 modeset 后端选 Bochs/DISPI，simpledrm 保留为固定模式后端**
  - 描述：首轮 KMS 只做 QEMU `-vga std` 的 Bochs/DISPI 后端，验证 modeset + VRAM 缓冲 + page flip + vblank；boot framebuffer/simpledrm 后端承担 GFX-2 的所有权/缓冲/present 基线；aarch64 在 GFX-3 继续 simpledrm。
  - 方案：真实 GPU（AMD R5-3500U）与 virtio-gpu 后端后置；不用未实现的 HDMI/DP fallback 控制器假装 KMS 后端。
  - 状态：[X]
  - 详情：与 [display-stack-design.md](../design/display-stack-design.md) 的 P3 口径一致，范围缩到可自动化的 QEMU 后端优先。

- **DECISION-005：显示所有权绑定 active VT，退出与 panic 自动回收**
  - 描述：用户 GUI 取得显示权时绑定当前 active VT；切换到其他 VT 时挂起 GUI 并恢复文本控制台，切回该 VT 时恢复 GUI 所有权（用户态需重新提交一帧）；owner 进程退出或关闭显示 fd 自动释放，panic 无条件抢占。
  - 方案：扩展 `DISPLAY_OWNER` 为 `Console` / `User { pid, vt }`，所有 present/flip 检查 owner 与 buffer handle；内核日志的图形控制台镜像在 GUI owner 持有期间暂停，避免后台覆盖；panic 路径始终可夺回 scanout。
  - 状态：[X]
  - 详情：VT 热键由内核保留，保证图形服务器崩溃或锁住输入时仍可回到文本控制台；被 kill 后控制台 resume 触发整屏重画。

- **DECISION-006：物理 scanout 直通在 GFX-5 退役**
  - 描述：`SYS_FB_OPEN`/`SYS_FB_MMAP`/`SYS_FB_RELEASE` 与直接映射物理 scanout 只保留为 P0/P1 过渡验证，不进入目标接口；GFX-5 迁移 `fbterm` 后删除。
  - 方案：GFX-2 起新增功能只走显示设备 + 缓冲对象；GFX-5 删除旧 syscall、dispatch 分支、`FB_MAP_RECORD` 与 userlib 包装，并更新 `ref-naming.md` 与 ABI 边界测试。
  - 状态：[X]
  - 详情：最终用户态只能映射内核分配的缓冲对象，不能映射 scanout 物理页；这同时消除“任意进程可破坏内核控制台/panic 画面”的隔离缺口。

### 验收判据

- **底线**
  - 描述：每批改动仍须满足 `AGENTS.md` §2.3 七门槛：双架构编译、clippy + fmt、`ci/audit.sh full`、`make test-host`、QEMU 集成、内核单测、双架构 rustdoc；不得以测试专用 `#[allow(dead_code)]` 或假接线绕过 F9。
  - 方案：GFX-1..GFX-5 每阶段独立提交并跑七门槛；新增公共内核 API 按 F8 写中文文档；privileged 新增 unsafe 位点逐条 `// SAFETY:`。
  - 状态：[]
- **功能闭环**
  - 描述：工程完成时，x86_64 与 aarch64 的 simpledrm 后端、x86_64 QEMU Bochs KMS 后端均通过 GFX-5 探针；输入、显示所有权、双缓冲、present/page flip、vblank、VT 切换、进程退出/被 kill、panic 接管、共享缓冲 fd 传递全部有可重复 QEMU 腿或宿主契约锁。
  - 方案：以 `[GFX]` 里程碑行和 QEMU 非零退出码/像素断言作为硬判据，负控制至少覆盖无权限/无所有者、非法尺寸与句柄、无效 ioctl、buffer 生命周期、fd 传递失败路径。
  - 状态：[]
- **边界不外溢**
  - 描述：内核不新增合成器、窗口管理、客户端协议或渲染策略；用户态只新增测试探针与必要的 `fbterm` 迁移，不把桌面/合成器产品写进本工程；后置项保持 `[~]`，不悄悄拉入首轮。
  - 方案：每阶段收口时按本册“非目标与后置边界”自检，并由用户审阅阶段边界。
  - 状态：[]

### 关联

- 设计立场：[display-stack-design.md](../design/display-stack-design.md)
- 前序显示计划：[basic-display-handoff.md](./basic-display-handoff.md)
- 战略愿景：[vision-hope.md](../explain/vision-hope.md)
- 控制台语义：[console-tty-linux-semantics.md](./console-tty-linux-semantics.md)
- 活跃任务登记：[progress-active-tasks.md](./progress-active-tasks.md)
- 现状引导：[guide-hardware-boot.md](../explain/guide-hardware-boot.md)