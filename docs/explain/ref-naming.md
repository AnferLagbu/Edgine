# edgine 命名与生态兼容立场书

> 定义 edgine 内核在命名/syscall 编号/工具链/libc/路径等关键设计点上的立场。直接实现 Linux ABI 作为务实路径。

## 一、edgine 哲学

### 核心立场（3 句话）

edgine 工程哲学的 3 个核心信条：(1) 不盲从任何 OS，包括 Linux，必要才参考业界惯例；(2) 直接实现 Linux ABI 以获得最大兼容性，内核内部实现保持 Rust 纯净；(3) 务实而非教条，工具链用现成（GCC/LLVM），libc 复用 glibc/musl，不重造轮子。

edgine 自有内核代码 100% Rust（privileged unsafe + functions safe），ABI 层面直接采用 Linux syscall 编号。学 Asterinas 路线：内核实现与 ABI 兼容性不冲突，syscall 编号是 ABI 约定而非内核实现细节。**0.1 不宣称完整 ABI 兼容**，证据边界见 §七与 `docs/plan/v0.1-claim-ledger.md`。

## 二、命名规则（NetBSD 风格中性）

### 文件与目录命名

核心路径命名（NetBSD 风格中性，0 OS 商标）。动态链接器 `/lib64/ld-linux-x86-64.so.2`（Linux 标准）/ libc `glibc` 或 `musl`（直接复用）/ 内核镜像 `/boot/kernel.bin` / 用户目录 `/bin /usr/bin /usr/lib /etc`（Linux 标准）。

采用 Linux 标准路径，不自创路径。与 Asterinas 一致：直接兼容比自建命名更有价值。

### 内核与子系统命名

项目主名为 `Edgine`（Edge + Engine 拼接，意为软硬件边界的引擎，指内核），符号前缀缩写为 `EG`（保留给内核私有扩展符号，如 `EG_*` 常量与私有 syscall）。独有定制子系统采用 `EG` 后缀（标记"并非每个内核都必需"的设计），通用子系统则用中性描述性缩写。各组件命名如下：

| 组件 | 名称 | 含义 |
|---|---|---|
| 内核 | Edgine | Edge + Engine，软硬件边界的引擎 |
| 符号前缀 | EG | 内核私有扩展符号前缀（原 `QX`） |
| 文件系统 | EGFS | Edgine File System |
| 驱动框架 | EGDF | Edgine Driver Framework |
| 安全子系统 | SGEG | Security Guarantee Edgine |
| 容错子系统 | FREG | Fault Recovery Edgine |

重命名映射（旧名 → 新名）：`QueenX → Edgine` / `QX → EG` / `NestFS → UNKFS → EGFS` / `Chitin → EGDF` / `Credo → SGEG` / `Barrier → FREG`。除子系统外，通用内存屏障（Barrier）原语一并归入 `FREG`。

框内核双层目录命名：`framework → privileged`（TCB 子树）/ `services → functions`（去特权子树）。`framework`/`services` 属框内核架构术语（源自 Asterinas 框架论文），非本项目自有目录名；本项目改用描述性命名区分两个子树，避免与架构概念混同。内部嵌套模块 `driver/framework → driver/infra` 同步改名。架构术语本身（`OS Framework`/`OS Services`）与外部标准术语（UEFI `BootServices`/`RuntimeServices`、smoltcp `Differential Services`）保留不动。

### 路径层级

采用 Linux 标准路径层级。`/bin/` + `/usr/bin/` + `/usr/lib/` + `/usr/lib64/` + `/etc/` + `/proc/` + `/sys/` + `/dev/` — 与 Linux 完全一致。

### 命名禁词表

通用 .so 命名约束。内核内部代码禁止 OS 商标词；用户态文件名直接使用 Linux 标准命名（ld-linux-*.so.2, libc.so.6）。

## 三、syscall 编号（直接 Linux ABI）

### 编号设计

直接使用 Linux syscall 编号，无需翻译层。(1) 标准 POSIX/Linux syscall 使用 Linux 原始编号（0-299 起，实测延伸至该区间外的真实 Linux 号）；(2) **≥400 全为 Edgine 私有**，按功能分区并预留扩展空间，分区表以 `src/kernel/privileged/syscall/types.rs` 的段注释为唯一事实源；(3) 无需 linuxulator 翻译层。

```rust
// Linux 标准编号（直接使用）
pub const SYS_READ: u64    = 0;
pub const SYS_WRITE: u64   = 1;
pub const SYS_OPEN: u64    = 2;
pub const SYS_CLOSE: u64   = 3;
pub const SYS_MMAP: u64    = 9;
pub const SYS_BRK: u64     = 12;
pub const SYS_GETPID: u64  = 39;
pub const SYS_FORK: u64    = 57;
pub const SYS_EXECVE: u64  = 59;
pub const SYS_SOCKET: u64  = 41;

// Edgine 私有扩展（≥400，按功能分区；段表以 types.rs 为准，本册不复抄）
pub const SYS_SGEG_LOGIN: u64 = 400;
pub const SYS_FB_OPEN: u64 = 720;
pub const EG_FW_LOAD: u64 = 730;
// ...
```

### 编号空间分配

两段归属，而非两段号区：**Linux 原生编号**（0 起，含 300 区间内 Linux 自己新增的号）与 **Edgine 私有编号**（≥400，按功能分区，实测 22 段；500-659 多为预留空段）。段名一律标注在 `privileged/syscall/types.rs` 的分区注释里，本册只记归属判据、不复抄段表。私有段内的常量名有两族——沿用 Linux 名的 `SYS_*`（如 `SYS_SGEG_LOGIN=400`、`SYS_seteuid=597`，后者行内注释自述"x86_64 无独立 seteuid syscall"）与 EG 自有的 `EG_*`（实测 730 起）。故旧表述"400+ 用户态 / 700+ 内核态"不成立：`SYS_FB_*` 720-722 与 `EG_FW_*` 730-733 同处 700 区却分属用户态与内核态语义。

### 关键认知

3 个关键认知澄清：(1) Asterinas 展示了“内核 100% Rust + 直接 Linux ABI”的路线可行性，不等于 Edgine 已证明完整兼容；(2) syscall 编号是 ABI 约定，不影响内核内部 Rust 实现；(3) 直接 ABI 比翻译层更简单、更可靠。

业界对照：Asterinas 直接使用 Linux 编号（240+ syscall）/ Redox 使用自有编号但生态有限 / FreeBSD linuxulator 需要翻译层。

## 四、工具链（务实复用，不重写）

### 工具链组件

复用标准 Linux 工具链。GCC/LLVM + binutils + glibc/musl — 直接使用 Linux 标准工具链，无需 wrapper。

### 不重写原则

3 条不重写原则：❌ 不重写编译器 / ❌ 不重写链接器 / ❌ 不重写汇编器。

## 五、libc 选型（直接复用，不派生）

### 选型决策

直接使用 glibc 或 musl，不派生。Linux 二进制自带 glibc 依赖，直接提供 glibc 运行时；Edgine 原生程序可用 musl 静态编译；不需要 edgine_libc 派生。

直接 ABI 兼容的机制是不需要自定义 libc：已接入的 glibc/musl 探针按 Linux 编号直接运行；全量应用覆盖见 §七证据边界。

## 六、Linux 应用兼容（直接 ABI）

### 设计（学 Asterinas）

直接 ABI 兼容（syscall 编号与 ELF 装载直连，无翻译层；覆盖边界见 §七）。(1) 实现 Linux syscall 接口（编号一致）；(2) **procfs/devfs 已验证**（procfs 为只读 `/proc` 子集加 PF-7 三个写节点：`mount("procfs")` 与用户态 `ls/cat/status/cmdline/fd/comm` 及 hostname/domainname 读写双架构 e2e；PF-8 起无写后端返回 `EIO`、`chmod` / `chown` 返回 `EPERM`；PF-9 起 `readlink("/proc/self")` 返回当前 PID、`/proc/self/<子项>` 路径别名与 `/proc/<pid>/limits` 只读；PF-10 起 `/proc/filesystems` 读取运行时 FS 注册表并输出 `nodev` 标记；PF-11 起 `/proc/cmdline` 输出 boot 层同一次读取的引导器原始命令行；不含 Linux procfs 全量语义）；ext2 后端已注册，但 0.1 证据链未覆盖真实挂载/读写；(3) 支持 Linux ELF 格式（PT_INTERP 检测并加载 ld-linux.so，已验证 hello/pthread/dlopen 定向探针）。

### 关键设计点

3 个关键设计点：(1) 二进制原汁原味，无需修改/重编译；(2) 无需 PT_INTERP 改写；(3) 无需 syscall 翻译层。

### 不实现的（红线）

明确不做的 Linux 兼容：❌ 不实现 glibc 私有 ABI（如 __堆栈_chk_fail）/ ❌ 不支持 Linux 内核模块加载 / ❌ 不抄 /proc/cpuinfo 私有字段。

## 七、兼容性矩阵（直接 ABI）

### 直接 ABI 兼容性

**0.1 不提供兼容性百分比。** 证据链只覆盖：G1 外部静态 musl 单线程程序（x86_64/QEMU，`docs/report/g1-external-static-musl-release-evidence.md`）；T7 静态/动态 musl hello；D7 glibc 定向探针（hello/pthread/dlopen）。静态 glibc 全量、动态 musl 全量、POSIX 软件 100%、python3/nginx/coreutils/bash 等应用矩阵均**未验证**，不得作为发布宣称；完整 Linux 应用兼容是目标，不是已证实结论。

### 永久不兼容的

永远无法兼容的 Linux 软件：❌ 依赖 Linux 内核模块的软件 / ❌ 依赖 glibc 私有 ABI 的软件 / ❌ 依赖 /proc/cpuinfo 私有字段的软件 / ❌ systemd/Docker（深度依赖 Linux 内核接口）。

## 八、对标业界（学 Asterinas）

### 对标矩阵

edgine 决策对标业界：内核纯 Rust → Asterinas / 直接 Linux ABI → Asterinas / 文件系统 → Linux 标准（ext2/procfs/devfs）/ 命名中性 → 保留（不影响兼容性）/ libc 直接复用 → Asterinas。

edgine = Asterinas 的 Rust 内核哲学 + 直接 Linux ABI + 中性命名保留。

## 九、明确不做的（红线圈外）

### 红线圈外清单

明确不做的设计决策：❌ 不重写编译器/汇编器/链接器 / ❌ 不实现 glibc 私有 ABI / ❌ 不支持 Linux 内核模块 / ❌ 不自建动态链接器（直接用 ld-linux.so）/ ❌ 不自建 libc（直接用 glibc/musl）。

## 十、Phase D 优先序（修订）

### D 任务优先序

Phase D 任务优先序（直接 ABI 路径）。D1 网络栈收尾（已完成）/ D2 EGFS e2e 测试（已完成）/ D3.5 eash 增强（已完成）/ D6 eash 测试（已完成）/ 实现 240+ Linux syscall（核心任务）/ 提供 glibc 运行时（关键）。

核心路径：实现 Linux syscall → 提供 glibc → Linux 二进制直接运行。

## 十一、一句话定位

### 一句话定位

edgine 工程定位：edgine = 自有内核代码 100% Rust + 直接 Linux syscall 编号 + 中性命名。0.1 只宣称证据链覆盖的子集（G1/T7/D7）；完整 Linux 应用兼容与 Asterinas 级别兼容性是目标，不是已证实结论。

## 附录 A: 业界对照表（修订）

### 业界 12 个 OS 对照

业界 OS 在 syscall 编号/命名/libc/跑 Linux 二进制 4 维度对照（外部数据，未在本仓复跑，仅作路线参考）：Linux/自己一套/ld-linux-*.so.2/glibc/99%；Asterinas/直接 Linux ABI/ld-linux-*.so.2/glibc/95%+；macOS/错开/dyld/libSystem/0%；FreeBSD/BSD 标准/ld-elf.so.1/BSD libc/~30%；NetBSD/BSD 标准/ld.elf_so/BSD libc/0%；OpenBSD/BSD 标准/ld.so/BSD libc/0%；Android/自有/linker64/Bionic/0%；Fuchsia/自有/fd.vmo/libmoneta/0%；Redox/自有/relibc/relibc/0%；edgine/直接 Linux ABI/ld-linux-*.so.2/glibc/未验证（不提供百分比）。

## 附录 B: 兼容性测试用例（修订）

### 直接 ABI 测试用例

直接 ABI 兼容性测试（0.1 证据链）：G1 静态 musl 单线程（x86_64/QEMU）通过；T7 静态/动态 musl hello 通过；D7 glibc hello/pthread/dlopen 定向探针通过。coreutils/bash/python3/nginx/busybox 的百分比读数未在 0.1 证据链中复跑，已删除；需要时按固定镜像/命令另立验收。

## 维护规则

### 维护者

文档维护组。edgine 架构组。

### 变更流程

任何修改本立场书的设计决策流程。必须经架构组评审，不可单方改动。