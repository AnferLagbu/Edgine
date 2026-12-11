# EGDB 设计立场

> EGDB（Edgine Debug Bridge）把“串口语义”与“物理接口”解耦：主机始终看到一条字节流，目标侧按可用硬件选择原生以太网、USB CDC 或外置探针；不试图在电气层把消费接口改造成 UART。

本文是设计立场讨论稿，不是 `plan/` 条目。开放议题收敛前不拆分为可执行任务，也不进入立项。

## 问题与定位

消费级 PC、笔记本和迷你主机通常不保留 UART，开发板上常见的调试排针在消费硬件上不可用。可用的外部接口往往只有 USB、以太网、HDMI/DisplayPort、音频和无线。EGDB 要解决的是：**两台消费级硬件之间，如何建立一条可用于早期日志、console 和设备控制的调试链路。**

串口的独特价值不在“古老”，而在四点：

- 不需要枚举、协议栈、堆、中断或调度器；
- 上电后只要初始化一个收发寄存器就能出字；
- 双向字节流，语义简单，主机侧工具链成熟；
- 可以承载 bootloader monitor、内核 early console、panic 输出和运行期控制。

EGDB 不复刻 UART 的电气层，而是复刻这四点语义。物理上可以是原生以太网、USB CDC、USB-UART 桥或外置探针；上层始终是 `putc/getc/tx_ready/rx_ready`。

## 设计立场

**语义优先于物理。** 上层只依赖字节流接口，不依赖“这是串口还是网口”。传输后端可替换，console、日志、GDB、控制命令不随后端重写。

**早期可用性优先于带宽。** bootloader 阶段只要求轮询收发、固定缓冲、无堆、无中断；吞吐和复用留到内核阶段。任何需要完整网络栈或 USB 枚举的方案，都不能宣称能抓 reset 级行为。

**标准主机接口优先。** 主机侧优先使用 CDC-ACM、TCP/UDP、HID 这类已有驱动/协议；自定义 USB vendor class 会把“调试”变成“先装驱动”，不适合作为默认路径。

**硬件角色不能被软件突破。** USB Host/Device、HDMI Source/Sink、PCIe Root Complex/Endpoint 由控制器和 PHY 决定。EGDB 只使用硬件已经支持的角色；需要反向角色时，使用对等接口、硬件 MUX 或外置探针，不靠改驱动硬闯。

**最小 TCB。** 内核侧只保留传输、仲裁和必要的安全内存访问原语；命令解析、认证、GDB、文件传输尽量放用户态。调试桥不能成为内核里的大后门。

**默认关闭，显式进入。** 生产构建不编译 EGDB；调试构建也要通过物理存在、启动参数、GPIO strap 或认证后才能取得接口所有权。

**一条链路，多阶段交接。** bootloader 与内核复用同一物理通道，通过 handoff 描述符传递控制器状态，避免 boot 到 kernel 的日志断档。

**失败可恢复。** 主机断开、链路丢失、认证失败、命令超时都必须释放接口并恢复原功能；不能让目标永久停在调试态。

## 分层架构

```text
egdb-host       外部开发机（如 BIXI）
  CLI / PTY / COM / GDB server / 日志 / 传输插件
        │
egdb-proto      双端共享的帧格式、命令号、版本与能力协商
        │
egdb-boot       bootloader 内的早期 agent：轮询、raw console、monitor
egdb-kernel     内核内的最小 agent：传输、claim/release、handoff
egdbd           用户态服务：认证、多路复用、GDB、文件、trace
egdb-probe      可选外置探针：USB Device ↔ UART/JTAG
```

`egdb-host` 不把 GDB 或终端逻辑塞进目标；它把 EGDB 链路桥接成 PTY/虚拟 COM，现有 `screen`、`minicom`、`gdb`、IDE 可以直接使用。

`egdb-proto` 必须是 `no_std` 可用、无分配、版本化的。host 与 target 可以独立升级，通过 capability 协商降级，不允许“版本不匹配就静默错位”。

`egdb-boot` 与 `egdb-kernel` 共享同一套字节流 API，但实现可以完全不同：前者是轮询和静态缓冲，后者可以接中断、DMA 和多通道。

## 传输后端

| 后端 | 主机侧 | 目标侧前提 | 适用阶段 | 评价 |
|---|---|---|---|---|
| 原生以太网 raw L2 | `AF_PACKET` / 原始套接字 | MAC/PHY + 最小网卡驱动 | bootloader 起 | 消费硬件首选，但驱动按网卡型号 |
| 以太网 TCP | 普通 socket | 网卡驱动 + TCP/IP 栈 | 内核网络栈起来后 | 字节流语义最自然，适合 runtime |
| 以太网 UDP | 普通 socket | 网卡驱动 + IP/UDP 栈 | runtime | 低延迟，但需自己做序号/重排/重传 |
| USB CDC-ACM | 系统自带虚拟 COM | USB Device/OTG + CDC 栈 | bootloader 或 kernel | 最接近“插上就是串口”，角色受限 |
| USB HID | 系统自带 HID | USB Device + HID 栈 | runtime 控制通道 | 免驱，带宽低，适合命令/控制 |
| USB-UART 桥 | 系统自带串口驱动 | 目标侧真 UART | 最早 | 语义最纯，但需要桥接硬件 |
| USB-C / Thunderbolt | 系统网络/PCIe 隧道 | 机型相关控制器与固件 | runtime | 不能作为通用方案 |
| Wi-Fi / 蓝牙 | 系统网络栈 | 完整无线驱动与配对 | runtime | 不适合作为调试主通道 |
| HDMI / DisplayPort | 无标准双向字节流 | Source/Sink 硬件角色 | 不适用 | 主链路不可复用，DDC/AUX 不可靠 |
| 音频口 | 无标准双向字节流 | AC 耦合与编解码 | 不适用 | 不适合 |

后端选择的第一原则是**对等性**：两端都能主动发送的接口优先。以太网天然对等；USB 和 HDMI 默认不是。

## 早期启动与串口语义

“早期”必须定义到具体阶段，否则设计无法收敛：

| 阶段 | 可用后端 | 约束 |
|---|---|---|
| reset 到 bootloader | 硬件 UART、JTAG/SWD、Intel DCI、USB-UART 桥、外置探针 | 纯软件无法在 Host-only USB 上凭空造出通道 |
| bootloader 到内核入口 | 上述通道、bootloader 内 USB CDC、UEFI UNDI | USB/网络需要 bootloader 自带栈，初始化时间明显长于 UART |
| 内核入口到驱动初始化 | 轮询 UART/桥、预初始化 USB、最小 L2 网卡 | 不能依赖完整驱动模型、堆或调度器 |
| 内核运行期 | TCP/UDP、USB CDC、HID | 可多路复用，带宽和功能完整 |

**raw 模式**是 EGDB 的最低共同 denominator：无帧、无协商、无分配，字节即 console。**framed 模式**在内核或用户态启用，提供通道、序号、CRC、流控和命令分发。raw 模式必须永远可用，不能因为 framed 模式初始化失败而失去 console。

以太网后端有一个语义陷阱：串口是有序字节流，UDP 是数据报。第一版运行期后端优先 TCP；如果坚持 UDP，必须在 EGDB 层实现序号、重排、重传和去重，不能把 UDP 直接当串口。

## 接口所有权与共存

同一时刻只能有一个 owner 操作同一控制器。EGDB 的接入必须先解决所有权，而不是直接改原驱动。

| 策略 | 做法 | 适用 |
|---|---|---|
| 独占 | EGDB 取得整块设备，原功能 suspended | bootloader、专用调试口、崩溃接管 |
| 分时 | 启动窗口、按键、GPIO、panic 时切换 | 单网口/单 USB 口，正常功能可暂停 |
| 共存 | 一个驱动 + 多消费者：USB composite、EtherType 分流、VLAN/端口隔离 | 运行期需要原功能同时工作 |

共存时不允许两个驱动绑定同一个 PCI 设备。正确形态是“原驱动保留，EGDB 注册一个消费面”：USB 用 composite interface，以太网用 EtherType/VLAN 分流，UART 用 console mux。独占和分时则必须走 `quiesce → save → reset → claim → release → restore`，不能让两套状态机同时活着。

## 消费级硬件之间的拓扑

消费硬件的根本问题是角色不对称：两台机器默认都是 Host/Source，不是设备。普通 USB-A 对 USB-A 线不能把两个 Host 连起来；HDMI 也不能反向。

可选拓扑按优先级：

1. **两端都有原生 RJ45**：直连网线，raw L2 或 TCP。这是最接近“对等串口”的消费硬件方案，也是唯一有希望覆盖 bootloader 的纯软件路径。
2. **只有 USB-C/USB-A**：两端各接 USB 网卡，中间网线。目标侧需要 USB Host 栈和网卡驱动，只能覆盖运行期。
3. **USB-C/Thunderbolt 主机互联**：依赖机型、控制器和固件，可能可用，但不能作为通用承诺。
4. **没有原生网口，又必须抓早期**：外置探针、平台 DCI/AMT/vPro、BMC 或 KVM over IP。纯 EGDB 软件无法突破 Host-only 端口。

消费硬件之间最现实的产品形态是两层：**EGDB-Software 负责运行期和原生网口早期，EGDB-Probe 负责没有物理早期通道的机器。** 不承诺纯软件复用所有消费接口。

## 参考目标：GMKtec G10

**硬件摘要**：AMD Ryzen 5 3500U（4 核 8 线程，Zen+，25 W，最高 35 W），Radeon Vega 8；2×DDR4 SO-DIMM；2×M.2 2280 PCIe 3.0×4；1×2.5G RJ45（Realtek RTL8125BG）；Wi-Fi 5（RTL8822CE）与蓝牙 5.0；前置 2×USB-A 3.2、3.5 mm 音频；后置 1×USB-A 2.0、1×USB-C 全功能（DP1.4 + USB3.2 + PD）、1×USB-C 仅供电、HDMI 2.1、DP 1.4；机身 103×98×42 mm。

**对 EGDB 的意义**：

- 原生 2.5G 网口是消费级硬件里最合适的 EGDB 入口。BIXI 侧有 2 个 RTL8111/8168/8411 千兆口，与 G10 直连可跑 1 Gbps，足够承载 console、日志和控制命令。
- G10 没有原生串口、Thunderbolt/USB4 或 Intel DCI。USB-C 全功能口在官方手册里被明确列为 DP Alt Mode 显示输出，角色是下行主机（DFP）+ DP Source，没有证据支持 USB Device/DRD；USB-C 线缆不能把两个 host 直接连成调试链路。它可以作为 USB 主机侧桥接（USB-C 转 UART/以太网）或 PD 电源控制的辅助试验点，但不能作为与 RJ45 并列的原生 EGDB 传输。
- G10 的 UEFI 提供 Network Stack / PXE 选项，可在 bootloader 阶段用 `EFI_SIMPLE_NETWORK_PROTOCOL` 收发 raw L2 帧；退出 Boot Services 后必须由内核侧驱动接管。
- Edgine 当前只支持 e1000 与 virtio-net，没有 RTL8125BG 驱动。G10 作为目标需要新增一个最小 RTL8125 L2 驱动，或先用 UEFI SNP 过渡；这是第一个具体工程缺口。
- 两个 M.2 2280 插槽是 PCIe 3.0×4，理论上可插 M.2 网卡，但机箱开孔、挡板与天线都不适配，不作为首选。
- 结论：G10 适合作为“原生以太网 + bootloader/UEFI 阶段”的 EGDB 第一目标，不适合作为“USB CDC 直连”或“reset 级串口”的目标。内部 UART/EC 排针需要拆机确认，公开资料未给出。

> 参考：[GMKtec G10 官方规格](https://www.gmktec.com/products/gmktec-g10-amd-ryzen-5-3500u-mini-pc)。官方中文页、英文页与第三方资料在 USB Gen 速率、网口标称上存在差异，以实物为准。

## 内核集成边界

EGDB 的内核部分遵循 [AGENTS.md](../../AGENTS.md) 的 F1–F9 与 privileged/functions 分离：

- `privileged`：MMIO/PIO、DMA、中断、控制器复位、claim/release、受控内存访问原语；
- `functions`：命令策略、认证、通道管理、日志格式化，只通过安全 API 使用 privileged；
- 用户态 `egdbd`：GDB、文件传输、复杂命令、日志落盘；
- 任意内存读写不能以裸指针形式暴露给 `functions`，必须由 privileged 做范围/白名单校验；
- 整个内核侧用 feature 门控，生产构建不编译；feature 关闭时不能留下 `dead_code` 抑制，符合 F9。

内核侧的第一目标不是“功能全”，而是“可启动、可退出、可恢复”。传输与仲裁优先，命令生态后置。

## 安全模型

调试桥本质上是受控后门，必须按后门设计：

- 生产构建默认移除，调试构建显式开启；
- 物理存在检测或启动 strap，不能仅凭网络包进入调试态；
- 进入写/控制能力前做挑战应答认证；
- 默认只读 console，内存写、flash、reset 等能力按命令白名单逐级解锁；
- 网络后端隔离在直连或专用 VLAN，不暴露到业务 LAN；
- 主机断开、认证失败、命令超时自动 release；
- 所有高权限操作留下目标侧审计记录；
- host 工具校验目标身份，避免连到错误设备。

## 非目标

- 不把 HDMI/DisplayPort/音频/普通 USB 线在电气层改造成 UART；
- 不替代 GDB、minicom 或 IDE，只提供链路和 PTY/COM 桥；
- 不在 bootloader 里实现完整 TCP/IP 或 USB 生态；
- 不承诺在 Host-only 消费端口上抓 reset 级日志；
- 不做通用网卡驱动矩阵；
- 不做常驻生产后门；
- 不把 EGDB 做成内核主路径的一部分。

## 开放议题

在进入 `plan/` 前，需要先收敛这些问题：

- 目标硬件的范围：笔记本、台式机、迷你主机还是特定开发板；是否带原生 RJ45、USB4/Thunderbolt、DCI 或调试排针。
- “早期”的准确阶段：reset、bootloader、内核入口、驱动初始化之后；不同答案决定第一后端。
- 第一块网卡型号与主机环境：BIXI 上的 `AF_PACKET`/TCP 工具链，目标侧的 `e1000e`/`virtio-net`/其他。
- 第一版走 raw L2 还是 TCP；raw L2 的 EtherType、帧头、序号/ACK、MTU 分片。
- USB 路线是否只做 CDC-ACM，是否为无 OTG 的机器准备外置探针。
- 内核侧与用户态的分界：char device ABI、共享环、权限模型。
- 认证与生产门控：挑战应答、物理存在、构建开关、密钥存放。
- 控制面的边界：reset、启动参数、内存/寄存器、flash 分别开放到哪一级。
- 多架构：x86_64 与 aarch64 的 DMA/cache 一致性、IOMMU、MMIO 顺序。
- 与原功能的共存策略：独占、分时还是 EtherType/VLAN 分流；谁负责恢复原驱动。
- 是否需要 KVM over IP/AMT/vPro/BMC 作为消费硬件的早期兜底。
- 设计收敛判据：例如“bootloader 日志可连续到内核”“BIXI 上出现 PTY 并可交互”“原网卡功能在 release 后恢复”。
- 命名与标识：`EGDB` 与 OpenBSD ports 里的 `egdb`（增强 GDB）、Esri 的 Enterprise Geodatabase 缩写冲突；是否保留全名、是否改 CLI 名，需要在公开前定。

这些议题没有收敛前，本文只描述设计立场，不拆分为可执行条目。
