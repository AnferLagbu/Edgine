# G1 外部静态 musl 单线程程序闭环（x86_64）

日期：2026-12-08
关联：`docs/plan/v0.1-release-closure.md` §0.1 G1、R1-7
载荷：`scripts/fixtures/g1_external_probe.c`
驱动：`scripts/g1_external_test.sh`

## 结论

G1 在 QEMU x86_64 上通过。外部 Zig 0.13.0 工具链产出的 20,592 B 静态 musl 单线程
ELF 由 init 的既有 `exec_probe` 以 cwd / chroot-root 两腿各 `execve` 一次；两腿
各自完成串口 `write`、`brk`、`mmap/munmap`、`read/write/close`、`pipe`、`fork`、
`wait4`、`exit_group`，并在一次真实 `mount("none", ..., "devfs", ...)` 后完成
`open/read` 往返。串口无 `[G1] FAIL`、无 panic，父进程 `wstatus == 0`，脚本
fail-closed 退出码为 0。

本报告只证明 x86_64 发布门槛；aarch64 未纳入 G1（`v0.1` 架构口径中 aarch64 非门槛）。

## 工具链与载荷

- 编译器：Zig 0.13.0 `zig cc`，目标 `x86_64-linux-musl`
- 工具链包：`zig-linux-x86_64-0.13.0.tar.xz`，47,082,308 B，
  sha256 `d45312e61ebcc48032b77bc4cf7fd6915c11fa16e4aad116b66c9468211230ea`
- 链接参数：`-static -O2 -s -Wall -Wextra -Werror`
- 输出：`other/build/g1/g1_probe_x86_64`，20,592 B，
  sha256 `4e7387359848fab00bfd7f26d47c05dba178e2552b3e553266111ed0b7e6b950`
- `file`：`ELF 64-bit LSB executable, x86-64, version 1 (SYSV), statically linked, stripped`

载荷源码是本仓新增的最小验收夹具；编译器、static libc 与链接器均来自仓库外 Zig
0.13.0，不是 `src/user/init` 自证。此口径与 T7 外部 hello 先例
（`scripts/fixtures/t7_external_hello.c`）一致。

完整编译命令：

```bash
ZIG_BIN=/tmp/zig013/zig G1_TIMEOUT=90 \
  bash scripts/g1_external_test.sh
```

脚本内的编译行为：

```bash
"$ZIG_BIN" cc -target x86_64-linux-musl -static -O2 -s \
  -Wall -Wextra -Werror -o other/build/g1/g1_probe_x86_64 \
  scripts/fixtures/g1_external_probe.c
```

## 注入与启动

- 复制 `other/build/x86_64/user/` 到临时目录，仅把 `exectest.bin` 替换为外部探针；
- `scripts/make_initramfs_cpio.py` 重打 cpio，不改动共享 `initramfs.cpio`；
- 用该 cpio 与 `other/build/x86_64/kernel.bin` 组 G1 专用 GRUB
  `multiboot2 + module2` ISO，不覆盖共享 `boot_module.iso`；
- QEMU：`qemu-system-x86_64 -m 512 -smp 2 -cdrom <g1.iso> -serial file:<log> -display none -no-reboot`；
- init 的 `exec_probe` 对 `/bin/exectest` 做 cwd / chroot-root 两腿，探针因此执行两次。

本次镜像与载体哈希：

| 项 | 大小 | sha256 |
|---|---:|---|
| `other/build/x86_64/kernel.bin` | 5,291,664 B | `bfb530f71e92570a9079b6c4d54f5fb534f9d9da454f4404f9a62a004c64ff31` |
| `other/build/x86_64/kernel.flat` | 2,123,136 B | `084e31df4cbd35e2570cd7c99dfe858ae61f3a273aa4f88d68e6221d0afd9b9c` |
| `other/build/g1/initramfs-g1-x86_64.cpio` | 5,133,912 B | `1d0c787b9813a89409f160fcc171af4a9ac6fb7f09ec54ff06f0d4a71c12a583` |
| `other/build/g1/g1_external-x86_64.iso` | 40,779,776 B | `961e199f7d7508f5bd3051ce219aa755ce4ef7a27d1afc349c9b400bdee33a1c` |

最终干净内核串口日志：`other/build/g1/g1_serial-x86_64.log`，317,512 B / 3,529 行，
sha256 `fa0dd3ccc5d34b63017fa8988e2600461a952e7c56b0cc6114f34623bf6d534a`。

## 串口读数

两腿标记序列一致；为便于阅读，下列删去标记之间穿插的内核 INFO 行，原始日志保留完整行：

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

`[G1] PASS` 出现 2 次，`[EXEC] PASS` 出现 1 次；`grep -ciE 'panic|PANIC|kernel BUG|BUG:'`
读数为 0。父进程的 `[EXEC] PASS` 同时证明两条腿的子进程都以 `wstatus == 0`
退出，不是“打印 PASS 后挂住”。

### 判据覆盖

| G1 要求 | 载荷动作 | 串口证据 |
|---|---|---|
| `write` | 串口逐行单次 `write(1,...)`；`/g1mnt/null` 写入 7 B | 上述全部 `[G1]` 行；`write+close /g1mnt/null OK` |
| `brk` | 原始 `SYS_brk` 查询并增长 256 KiB，写入/回读校验 | `brk before=0x1008000`、`brk grow 262144+rw OK` |
| `mmap` | 1 MiB 匿名 `MAP_PRIVATE\|MAP_ANONYMOUS`，写入/回读后 `munmap` | `mmap+munmap 1048576 bytes+rw OK` |
| `read`/`write`/`close` | `/g1mnt/zero` 读 16 B 全零；`/g1mnt/null` 写；两者 `close` | `read+close ... all-zero OK`、`write+close ... OK` |
| `pipe` | 原始 `SYS_pipe` 创建管道 | `pipe+fork+wait4 ...` |
| `fork` | 原始 `SYS_fork` 创建子进程 | 同上；子进程 pid 25/28 |
| `wait4` | 原始 `SYS_wait4` 收割子进程并检查 `WIFEXITED` / `WEXITSTATUS==0` | `status=0` |
| `exit_group` | 子进程与父进程都显式 `SYS_exit_group(0)`；父进程不依赖 musl 的 `exit` 包装 | 子进程 `status=0`；`[EXEC] PASS` |
| 真实 `mount` 后 `open/read` | 载荷自己调用 `mount("none", "/g1mnt", "devfs", ...)`，随后 `open("/g1mnt/zero")` + `read` | `mount devfs at /g1mnt OK`、`read+close ... OK` |

两腿的根不同：cwd 腿挂载在真实 `/g1mnt`，chroot 腿挂载在 `/bin/g1mnt`（视图
路径同为 `/g1mnt`），因此两腿各自完成一次独立挂载，不是复用 init 已挂好的 `/dev`。

## 失败样本与载荷侧订正

首轮载荷用 musl 的 `brk()` / `sbrk()` API，两腿都在进入内核前失败：

```text
[G1] brk before=0x1009000 grow=262144
[G1] FAIL: brk(0x1049000) errno=12
[EXEC] FAIL: cwd=0 root=0
```

该失败日志：`other/build/g1/g1_serial.log`，sha256
`e9cc487c687ca33320c21e9063fde676425df73e7bf8268a3f49e66c48db1931`。
脚本当时 RC=1，未把失败计入通过。

根因在工具链而不在内核：Zig 0.13.0 随附 musl 的
`lib/libc/musl/src/linux/brk.c` 把 `brk()` 直接实现为
`return __syscall_ret(-ENOMEM);`，`sbrk.c` 只支持 `inc == 0` 的查询。
即该 musl 的 `brk/sbrk` 是 ENOMEM 桩，普通 `brk()` 调用根本不会发出 `SYS_brk`。

订正方式：载荷改用 `syscall(SYS_brk, ...)` 直接钉内核 ABI；这既绕开工具链桩，
也更贴合 G1 要验证的系统调用面。订正后同一断言从 FAIL 转 PASS。G1 的 `brk`
判据按**内核 `SYS_brk` 语义**成立，不把 musl 的 libc 桩当作内核失败。

## 边界

- 只压 x86_64；aarch64 未跑，不作为 G1 通过证据。
- 载荷是单线程进程；`fork` 产生的是独立进程，不构成 pthread/线程组回验（G2 另计）。
- `mount` 只验 devfs 挂载点与 `/dev/zero`、`/dev/null` 的 open/read/write；
  不覆盖块设备、EGFS 持久化或卸载语义。
- 本腿不接入默认 `ci/audit.sh`：它依赖仓库外 Zig 与 GRUB/QEMU，固化在
  `scripts/g1_external_test.sh` 供发布前手动重跑；默认门禁仍保持无外部下载。
- 通过不等于“所有 Linux 程序可跑”；动态 musl/glibc/pthread 的保留能力口径见
  `v0.1-release-closure.md`，G1 只回答 0.1 的静态单线程硬门槛。
