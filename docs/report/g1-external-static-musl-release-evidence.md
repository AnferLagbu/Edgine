# G1 外部静态 musl 闭环发布证据重跑（x86_64）

日期：2026-12-09
关联：`docs/plan/v0.1-release-closure.md` R1-7、§0.1 G1
前序技术腿报告：`docs/report/g1-external-static-musl.md`（2026-12-08）
载荷：`scripts/fixtures/g1_external_probe.c`
驱动：`scripts/g1_external_test.sh`

## 结论

在 R1-2–R1-6 收口后的 HEAD `761353a9436cc0dcc30fa439dbf162fdb10e4bfe`（R1-5 已 `[X]`、含 F2 收口）上，以 `AUDIT_RELEASE=1` 发布证据模式重跑 G1：外部 Zig 0.13.0 产出的 20,592 B 静态 musl 单线程 ELF 由 init 的既有 cwd / chroot-root 两腿各 `execve` 一次，串口 `[G1] PASS` 出现 2 次、`[EXEC] PASS` 1 次、`[G1] FAIL` 与 panic 均为 0，父进程 `wstatus == 0`，脚本 fail-closed 退出码 0。

探针哈希与本条技术腿报告完全一致（`4e738735…6b950`），说明 R1-5 的 SEC/F2 改动没有改变 G1 的外部程序闭环。R1-7 的发布证据重跑完成；本报告是 0.1 发布说明引用 G1 主宣称的证据锚点。

本报告只回答 x86_64 的静态单线程硬门槛。动态 musl、glibc 动态链接、pthread 属保留能力口径，不是 G1 判据；aarch64 不纳入 G1 门槛。

## 固定命令与运行环境

发布证据重跑使用以下固定命令：

```bash
cd /home/anfer/Projects/Edgine
AUDIT_RELEASE=1 \
ZIG_BIN=/tmp/zig013/zig-linux-x86_64-0.13.0/zig \
G1_TIMEOUT=90 \
bash scripts/g1_external_test.sh
```

`AUDIT_RELEASE=1` 是 R1-6 定义的发布证据模式标记；G1 脚本本身不消费该变量，也不改变自身判据。G1 的 fail-closed 出口只读脚本退出码、串口 `[G1]`/`[EXEC]` 行与 `[G1] FAIL`/panic 读数；发布证据模式对“未执行腿必须为 0”的硬判由 `ci/audit.sh full` 执行，见 §七门槛终态读数。

环境读数：

| 项 | 值 |
|---|---|
| 宿主机 | BIXI，Linux `7.3.8-300.fc45.x86_64` |
| QEMU | `qemu-system-x86_64` 11.1.3 |
| GRUB | `grub2-mkrescue` 2.12 |
| Zig | 0.13.0，`zig cc` 目标 `x86_64-linux-musl` |
| 超时 | `G1_TIMEOUT=90`（秒） |

工具链包仍为 `zig-linux-x86_64-0.13.0.tar.xz`，47,082,308 B，sha256 `d45312e61ebcc48032b77bc4cf7fd6915c11fa16e4aad116b66c9468211230ea`。

首次调用曾把 `ZIG_BIN` 指向只复制了单个 `zig` 二进制的 `/tmp/zig013/zig`，编译阶段报 `error: unable to find zig installation directory: FileNotFound` 并以退出码 2 失败。该失败不是内核或载荷缺陷，而是工具链安装树不完整；改为指向解压后的完整安装目录 `/tmp/zig013/zig-linux-x86_64-0.13.0/zig` 后通过。发布重跑必须用完整安装树，不能只复制二进制文件。

## 载荷与哈希

编译行为与 2026-12-08 技术腿一致：

```bash
"$ZIG_BIN" cc -target x86_64-linux-musl -static -O2 -s \
  -Wall -Wextra -Werror -o other/build/g1/g1_probe_x86_64 \
  scripts/fixtures/g1_external_probe.c
```

| 项 | 大小 | sha256 |
|---|---:|---|
| `other/build/g1/g1_probe_x86_64` | 20,592 B | `4e7387359848fab00bfd7f26d47c05dba178e2552b3e553266111ed0b7e6b950` |
| `other/build/x86_64/kernel.bin` | 5,773,072 B | `a4a419ef2677828ed85d52edf30f182cedb2c0d1b318b2c6c6c6adc48b26bd5c` |
| `other/build/x86_64/kernel.flat` | 2,229,624 B | `65b50421bec69ab418197461757d4f0c390c6603576fd6f990ae92b1e5f859d2` |
| `other/build/g1/initramfs-g1-x86_64.cpio` | 5,133,912 B | `1d0c787b9813a89409f160fcc171af4a9ac6fb7f09ec54ff06f0d4a71c12a583` |
| `other/build/g1/g1_external-x86_64.iso` | 41,261,056 B | `3d6331825bd5ff1636d6109fb97ccbf7b1edd6f387439170d897036b3364e9c9` |
| `other/build/g1/g1_serial-x86_64.log` | 287,823 B / 3,157 行 | `a68ecd2d771d721221717be2d59b5e5b5867dfbd838e02fce814ca6d54f54f89` |

`file` 读数：`ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, stripped`。

G1 重跑前先执行了 `./ci/build.sh all`（Passed 6 / Failed 0，RC=0），`kernel.bin` 哈希与 G1 启动所用内核一致。探针先编译后重打 G1 专用 cpio/ISO，不改动共享 `initramfs.cpio` 与 `boot_module.iso`。

## QEMU 参数与串口读数

实际启动参数：

```text
timeout 90 qemu-system-x86_64 \
  -serial file:other/build/g1/g1_serial-x86_64.log \
  -display none -no-reboot \
  -m 512 -smp 2 -cdrom other/build/g1/g1_external-x86_64.iso
```

串口判据行（完整日志保留每行之间穿插的内核 INFO 行）：

```text
[G1] probe start pid=23 argc=3
[G1] mount devfs at /g1mnt OK
[G1] read+close /g1mnt/zero 16 bytes all-zero OK
[G1] write+close /g1mnt/null OK
[G1] brk before=0x1008000 grow=262144
[G1] brk grow 262144+rw OK
[G1] mmap+munmap 1048576 bytes+rw OK
[G1] pipe+fork+wait4 child=25 status=0 payload=10B OK
[G1] PASS: external-static-musl
[G1] probe start pid=26 argc=3
[G1] mount devfs at /g1mnt OK
[G1] read+close /g1mnt/zero 16 bytes all-zero OK
[G1] write+close /g1mnt/null OK
[G1] brk before=0x1008000 grow=262144
[G1] brk grow 262144+rw OK
[G1] mmap+munmap 1048576 bytes+rw OK
[G1] pipe+fork+wait4 child=28 status=0 payload=10B OK
[G1] PASS: external-static-musl
[EXEC] PASS: cwd+root argv+envp
```

读数为 `[G1] PASS=2`、`[EXEC] PASS=1`、`[G1] FAIL=0`、`grep -ciE 'panic|PANIC|kernel BUG|BUG:' = 0`。两条腿的子进程 `status=0` 与父进程 `[EXEC] PASS` 共同证明探针未“打印 PASS 后挂住”。判据覆盖、载荷动作与逐项串口证据见前序技术腿报告 §判据覆盖；本轮逐项标记序列与技术腿一致。

G1 专用 QEMU 未配置 `hostfwd` 端口映射，init 既有网络回显探针在本日志中打印 `[net6] FAIL: recv() timeout`、`[mcast] FAIL: recv() timeout`、`[udp] FAIL: echo recvfrom() timeout`、`[dns6] FAIL: getaddrinfo()=-2`。这些行不是 G1 判据，也不是网络栈回归：常规 `qemu_boot_test.sh` 会为 guest 配置 hostfwd 与对端，G1 脚本为最小启动面未配置。发布说明不得用本日志宣称网络能力，G1 结论只覆盖静态单线程程序的 execve/syscall 闭环。

## 失败样本保留

本轮 G1 无内核失败样本：没有 `[G1] FAIL`、没有 panic、没有父进程非零退出。唯一失败调用是工具链路径错误（只复制单个 `zig` 二进制），已在上文记录并可复现；它不是内核拒绝，未计入 G1 通过。

2026-12-08 技术腿的 `brk` musl 桩失败样本仍保留在前序报告 §失败样本与载荷侧订正，本轮未重复该失败。

本轮发布证据会话另有一处非 G1 失败样本：首轮 `AUDIT_RELEASE=1 bash ci/audit.sh full` 在 x86_64 e2e 软观测的 40s 就绪窗口内未观察到 TCP 监听，QEMU 底座仍 2/2、P-62 4/4，但脚本 RC=1。失败日志 `other/build/log/qemu_e2e_tcp_x86_64.fail1.log`，295,469 B，sha256 `0af535dacdd73a93ab9a7d899335a52fa7f45a5ceb4655ea78b257819ebe1a24`，已保留。该轮串口已显示 DHCP 租约获取成功与网卡中断投递，失败只出现在 TCP 监听就绪时序，属 P-80 已登记的 e2e 抖动，不是 G1 判据；审计复跑读数见 §七门槛终态读数。


## 边界

- 只压 x86_64；aarch64 未跑，不作为 G1 通过证据。
- 载荷是单线程进程；`fork` 产生独立进程，不构成 pthread/线程组回验（G2 另计）。
- `mount` 只验 devfs 挂载点与 `/dev/zero`、`/dev/null` 的 open/read/write；不覆盖块设备、EGFS 持久化或卸载语义。
- G1 不接入默认 `ci/audit.sh`：它依赖仓库外 Zig 与 GRUB/QEMU，固化在 `scripts/g1_external_test.sh` 供发布前手动重跑；默认门禁保持无外部下载。
- 通过不等于“所有 Linux 程序可跑”；动态 musl/glibc/pthread 的保留能力口径见 `docs/plan/v0.1-release-closure.md`，G1 只回答 0.1 的静态单线程硬门槛。

## 七门槛终态读数

发布证据模式首轮 `AUDIT_RELEASE=1 bash ci/audit.sh full` 在 x86_64 e2e 的 40s 就绪窗口抖动，RC=1；失败样本与哈希见 §失败样本保留。同一 HEAD 复跑通过，下表为复跑读数。

| 门槛 | 命令 | 读数 |
|---|---|---|
| 双架构构建 | `./ci/build.sh all` | Passed 6 / Failed 0，RC=0 |
| 发布证据审计 | `AUDIT_RELEASE=1 bash ci/audit.sh full` | RC=0；未执行腿 0；QEMU 2/2 + P-62 4/4；VT、thread-stress 6/6、UEFI、reboot 均通过 |
| host 单测 | `make test-host` | 253 套 / 1868 passed / 0 failed，RC=0 |
| kernel host 单测 | `make test-kernel-host` | 12 + 807 + 760 passed / 0 failed，RC=0 |
| rustdoc | `make -f Makefile.ci ci-rustdoc` | x86_64、aarch64 两腿 exit 0；0 源码级 link 错误 + 0 私有项链接 |
| QEMU 全量 | `FAIL_OK=0 ./scripts/qemu_boot_test.sh all` | 2/2 通过，P-62 4/4，RC=0 |
| G1 | 本报告 §固定命令与运行环境 | RC=0；`[G1] PASS=2`、`[EXEC] PASS=1`、`[G1] FAIL=0`、panic=0 |

审计首轮与复跑的完整输出分别在 `/tmp/r17_audit_full.log`、`/tmp/r17_audit_full2.log`；复跑 QEMU 证据在 `other/build/log/audit_qemu_boot_all.log`，VT 在 `other/build/log/audit_qemu_vt.log`，thread-stress 在 `other/build/log/audit_thread_stress.log`，UEFI 在 `other/build/log/audit_uefi_boot.log`，reboot 在 `other/build/log/audit_reboot_cycle.log`。

## 发布说明引用口径

- 可宣称：0.1 在 QEMU x86_64 上可由内核 `execve` 装载并运行外部编译的静态 musl 单线程程序；证据为本报告与 `docs/report/g1-external-static-musl.md`。
- 必须带边界：x86_64、QEMU、静态、单线程；不包含动态 musl/glibc/pthread，不包含 aarch64，不包含“所有 Linux 程序可跑”。
- 不得引用：本 G1 串口日志中的 `[net6]` / `[mcast]` / `[udp]` / `[dns6]` 超时行作为网络能力证据；它们由 G1 专用 QEMU 未配置 `hostfwd` 导致，不是 G1 判据。

