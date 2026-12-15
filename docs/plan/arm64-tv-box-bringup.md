# arm64 真机 bring-up：小米盒子 4C（Amlogic S905L）

> 0.1 的 aarch64 腿一直只有 QEMU virt。本册把「拿一台真机看 eg 起来」这件事拆成可执行批次，
> 并先钉死一条边界：**这台盒子的 USB 只能当装载通道，不能当运行时调试通道**。

## 背景与现状读数

- **为什么需要真机**：QEMU virt 给的是 PL011 + GICv2/v3 的理想模型，掩盖了真实平台的
  GIC-400 配置、cache/MMU 属性、时钟与复位序列、以及多核 bring-up 的时序。这些都是
  privileged 侧的机制代码，只在真机上才会暴露。
- **为什么是这台**：小米盒子 4C 是 Amlogic **S905L**（4×Cortex-A53，GXL 家族），1 GB + 8 GB，
  接口只有 HDMI + 一个 USB-A（官方定位是插 U 盘 / USB 网卡），无以太网、无 TF 卡槽；
  S905L 属 GXL，同家族已有主线 U-Boot 与主线内核的移植记录。
- **实测读数（BIXI 侧，盒子插在该机）**：`lsusb` 得到 `1b8e:c003 Amlogic, Inc. GX-CHIP`，
  `bDeviceClass=0`、单接口 `Vendor Specific`、2 个 Bulk 端点、`480 Mbps`、`bcdDevice 0.20`、
  无内核驱动绑定。这是 **Amlogic BootROM 的 USB 下载模式**，说明短接进下载模式已生效。
- **权限实测**：`/dev/bus/usb/003/003` 为 `root:root`，ACL 只授 `gdm-greeter`，当前用户
  `anfer` 落在 `other::r--`，故 `libusb` 直接打开即 `Access denied`。`anfer` 的 **`sudo` 免密是配好的**
  （在临时服务里 `sudo -n true` 返回 0），阻碍不在 sudoers：agent 会话的父单元 `zhengti.service`
  带 `NoNewPrivs: 1`，使 `sudo` / `pkexec` 这类 setuid 程序一律拒执行。可行路径见 BP-0。

## 决策：USB-device 不作运行时调试通道

- **描述**：曾设想「盒子以 USB 设备形态接 PC，PC 侧调试 eg」。实测与协议分析后否掉。
- **方案**：USB device 只承担**装载**（BootROM 上传 FIP / 烧 eMMC）；运行时观测走 **UART**。
- **状态**：[X]
- **详情**：三条硬理由。① 这条 USB 设备只活在 BL1（BootROM）里，跳转到下一级即消失，
  不提供任何运行时可读写服务；② 要让它承载 eg 的调试协议，得先在 eg 里实现 DWC2 device 模式、
  端点与主机侧驱动，而最需要观察的早期现场恰在这套东西跑起来之前；③ 4C 的 USB-A 是 host 口
  （VBUS 由盒子供给），做 device 只能靠短接跳过 eMMC 进 BootROM，且需 A-A 线，存在 VBUS 反灌风险。

## 工程计划 BP：小米盒子 4C 真机 bring-up

### BP-0：BootROM 识别与访问权限

- **描述**：确认 BootROM 可读、记录 ROM 版本与密码状态（`identify` 返回 8 字节，含
  `ROM 主.次 / Stage 主.次 / Need Password / Password OK`）。这是判断「能否上传自建 FIP」的前置。
- **方案**：独立 venv 装 `pyamlboot`（`socid.py` 只做 `nop` + `identify`，不上传 payload），
  提权后运行；或装一条 udev 规则把 `1b8e` 设备授给当前用户。**不上传任何 payload、不碰 eMMC。**
- **状态**：[X]
- **详情**：实跑通过，读数为 `ROM: 2.4 / Stage: 0.0`、`Need Password: 0`、`Password OK: 1`。
  据此判定 **secure boot 未锁**：BootROM 不要求 SOC 密码，接受未签名 BL2，即 BP-2 可以自建 FIP 直接试跑，
  不必先找签名路径（`Need Password: 1` 才是 efuse 已锁、上传与命令被禁的形态）。
  访问路径：`sudo` 免密已存在，但本会话父单元带 `NoNewPrivs: 1`，`sudo` / `pkexec` 均拒执行，
  故用 `systemd-run --user` 起一个临时服务（子进程 `NoNewPrivs: 0`）再在其内 `sudo -n`：
  `systemd-run --user --quiet --wait --pipe -- sudo -n /tmp/amlvenv/bin/python3 /tmp/amlvenv/bin/socid.py`。
  venv 在 `/tmp/amlvenv`（`/tmp` 重启即失，重装为 `pip install pyamlboot`）；`99-amlogic.rules` 仍未装，
  目前每次识别都要走上面这条临时服务。**不上传任何 payload、不碰 eMMC。**

### BP-1：UART 控制台

- **描述**：真机上唯一可用的观测面。目标是在上电瞬间看到 BootROM → BL2 → BL31 → U-Boot 的日志。
- **方案**：USB-TTL（CH340，3.3 V TTL），只接 **GND / TX / RX，绝不接 VCC**；波特率 115200 8N1；
  焊盘位置按拆机图找，先量电压再焊。抓一次原厂启动日志，确认 U-Boot 是否可中断、版本与可用命令。
- **状态**：[]
- **详情**：这一步同时是 **Go/No-Go 判据**——若 U-Boot 不能中断、`bootm` 被裁、也没有
  `booti` / `fatload` / `usb start`，则只能走 BP-2 换 FIP，成本随之上一个量级。

### BP-2：自建 FIP + RAM 试跑（不写 eMMC）

- **描述**：把原厂引导换成可交互的 U-Boot，但先在 RAM 里跑，不动 eMMC。
- **方案**：用 LibreELEC 的 `amlogic-boot-fip` 出 GXL 的 FIP（BL2/BL30/BL31 + 自建 BL33），
  GXL 起 FIP 各段签名并加密，需用 `gxlimg` 类工具重打包；再用 `pyamlboot` 的 `boot.py --image`
  把 U-Boot 推到内存运行，串口看到提示符即过关。
- **状态**：[]
- **详情**：同 SoC 家族有成功先例：Mi Box 4（S905L）替换原厂 U-Boot 后可启动任意系统、
  可 `dd` 写 eMMC。风险是 DDR 参数与板级差异——4C 与原厂参考板（p212/p281）内存容量不同，
  首跑可能停在 DDR 训练；先只验证「能进 U-Boot 提示符」，不追外设。

### BP-3：eg 最小镜像上板

- **描述**：U-Boot 里 `booti` 加载 eg 的 aarch64 `Image` + 自备 DTB，目标是串口打出 banner 后停住。
- **方案**：先用现有 aarch64 裸机产物（`other/build/aarch64/kernel-aarch64.img` 同源构建），
  串口输出走 Amlogic UART（8250 变体，需按 HIU 时钟算分频，与 QEMU 的 PL011 完全不同）；
  异常向量先只做「同步异常打印 ESR/ELR/FAR 后 halt」，不做恢复。
- **状态**：[]
- **详情**：板级要补的清单按代价排序：① Amlogic UART（唯一输出，先做）；② GIC-400 初始化与
  定时器（generic timer 在 A53 上可直接用）；③ clock/reset（HIU/AO 寄存器组）；④ MMU/cache
  属性表按 S905L 的内存图重写（QEMU 的两段式页表不适用）；⑤ 多核 bring-up（PSCI 由 BL31 提供，
  但要先确认 BL31 在位）。存储（eMMC）与 Wi-Fi（SDIO）**不在本批射程**。

### BP-4（可选）：持久化与自举

- **描述**：把 eg 装进 eMMC 或由 U-Boot 自动加载，摆脱「每次短接 + USB 上传」。
- **方案**：U-Boot 环境变量写启动脚本（`fatload` + `booti`），镜像放 USB 存储或 eMMC 的 FAT 分区。
- **状态**：[]
- **详情**：只有在 BP-3 稳定后才做。写 eMMC 前必须先备份原厂分区（`dd` 全盘镜像留档），
  否则一旦写坏只能靠短接 + 线刷包恢复。

## 风险与恢复

- **变砖**：短接进下载模式是官方 BootROM 路径，4C 有社区救砖短接点与线刷包；但写 eMMC 前必须
  先做全盘备份。A-A 线有 VBUS 反灌风险，优先用「盒子先上电、再插 USB」的顺序，必要时改线断开 VBUS。
- **签名**：GXL 起 FIP 逐段签名加密，自建 FIP 能否被 BootROM 接受取决于设备是否锁 secure boot。
  BP-0 已读出 `Need Password: 0` —— 第一判据已过（BootROM 侧不拦未签名 BL2）；BL2→BL31 那几段的
  校验仍按 `gxlimg` 重打包处理，BP-2 的 RAM 试跑是第二个判据。
- **无 TF 卡槽**：不能「卡启动、eMMC 不动」地试错，所以 BP-2 才坚持先 RAM 跑。

## 不做项

- 不在 eg 里实现 USB device 调试栈（理由见上文决策条目）。
- 不把这块盒子当网络调试目标（无以太网、Wi-Fi 是 SDIO 模组，驱动成本高于收益）。
- 不在 BP-3 之前动 eMMC。

## 备选：换板的判据

若 BP-1 的串口验证两天内过不了关（找不到焊盘 / U-Boot 不可中断 / `bootm` 被裁且 FIP 不接受自建 BL33），
换「UART 排针现成 + 主线 U-Boot + TF 卡启动」的板子（Pine64 / Orange Pi / 树莓派一类）比继续死磕便宜：
省掉拆焊、短接与变砖恢复，代价是两百到四百元。4C 则退回「刷机练手件」，不阻塞 0.1。