# dynamic-musl-aarch64 fixture

D5/D6 aarch64 动态装载验收载荷。它不是自研程序，而是 Alpine 3.20.3 aarch64
minirootfs 里的真实外部程序：`/bin/busybox`。

- `busybox`（919,232 B）：动态 PIE，`PT_INTERP=/lib/ld-musl-aarch64.so.1`，
  `NEEDED=libc.musl-aarch64.so.1`；init 以 argv
  `["/bin/dyntest", "echo", "hello dynamic musl", NULL]` 执行，输出固定字符串后
  以 0 退出。
- `ld-musl-aarch64.so.1`（723,408 B）：上游 musl 动态解释器。
- `libc.musl-aarch64.so.1`（723,408 B）：Alpine 镜像中它是 loader 的符号链接；
  当前 cpio 解析器不支持 symlink，故归档同字节副本。

来源：

- `https://dl-cdn.alpinelinux.org/alpine/v3.20/releases/aarch64/alpine-minirootfs-3.20.3-aarch64.tar.gz`
- 归档 sha256：`041fa34a81788242df9e78fa69b97ab45b8ec47ddbf88864755610414a7bf3de`

校验：`sha256sum -c SHA256SUMS`。宿主交叉运行验证（构建机需 qemu-user）：

```sh
qemu-aarch64 -L /path/to/alpine-rootfs /path/to/busybox echo "hello dynamic musl"
```

`ELF_MAX_SIZE = 1 MiB`，busybox 919 KB、loader 723 KB 均 fit；busybox 的
`PT_LOAD` 按 64 KiB 对齐，内核按 4 KiB 页拆分映射。

## LC-1-a：musl pthread 探针

`musl_pthread` 是真实 musl 动态程序，`PT_INTERP=/lib/ld-musl-aarch64.so.1`，
`NEEDED=libc.musl-aarch64.so.1`。源码与 x86_64 夹具共用同一份
`musl_pthread.c`，覆盖 `pthread_create/join`、`pthread_detach`、TLS、
`pthread_key_create/setspecific/getspecific`、mutex 与
`pthread_attr_setstacksize/getstacksize`。成功打印
`[COMPAT] MUSL PTHREAD PASS`，失败打印
`[COMPAT] MUSL PTHREAD FAIL: <tag> rc=<n>`。

构建方式见仓库 `scripts/fixtures/build_musl_pthread.sh`；二进制用 Zig 0.13 的
musl 头文件编译，再链接本目录的上游 `libc.musl-aarch64.so.1`。

## LC-1-b：musl dlopen 探针

`musl_dlopen` 的 `PT_INTERP=/lib/ld-musl-aarch64.so.1`，
`NEEDED=libc.musl-aarch64.so.1`；它在固定路径 `/lib/libdlprobe.so` 装载共享对象，
覆盖 `dlopen(RTLD_NOW|RTLD_LOCAL)`、`dlsym`、缺失符号、`dlclose` 与重装载。
`libdlprobe.so` 是 ET_DYN，`SONAME=libdlprobe.so`，只有单级
`NEEDED=libc.musl-aarch64.so.1`；`probe_strlen` 实际调用 libc `strlen`。成功只打印
`[COMPAT] MUSL DLOPEN PASS`；Alpine musl 1.2.5 的 `dlclose` 是兼容性 no-op，探针按真实语义
断言重装载后 `probe_counter` 保持 12。

构建方式见 `scripts/fixtures/build_musl_dlopen.sh`；共享对象由 Zig 0.13 的 lld
生成，主程序链接本目录的上游 `libc.musl-aarch64.so.1`，构建期不联网。

## LC-1-c：busybox 七 applet + 动态 Lua

本目录的 `busybox` 同时承担 D5 的 `bin/dyntest` 与 LC-1-c 的 `bin/busybox`：
init 以 `/bin/busybox <applet>` 分别执行 `sh/ls/cp/grep/sed/awk/find`，每个
applet 单独打印 `[COMPAT] APP <name> PASS`。

`lua`（255,936 B）是 Lua 5.4.6，由 `scripts/fixtures/build_musl_lua.sh` 用 Zig 0.13
的 musl 头文件/crt 构建，链接本目录的上游 `libc.musl-aarch64.so.1`；只保留
`NEEDED=libc.musl-aarch64.so.1`。上游 tarball 与 SHA256 见 x86_64 同目录说明
（`7d5ea1b9...`）。预编译夹具复制进 initramfs，CI 不联网。

## LC-1-d：musl 多级 NEEDED 链与 LD_LIBRARY_PATH

`musl_chain` 是真实 musl 动态程序，`PT_INTERP=/lib/ld-musl-aarch64.so.1`，
直接 `NEEDED=libc.musl-aarch64.so.1, libone.so`。`libone.so`（SONAME `libone.so`）
只 `NEEDED=libtwo.so`；`libtwo.so`（SONAME `libtwo.so`）只 `NEEDED=libc.musl-aarch64.so.1`
并调用 libc `strlen`。initramfs 布局为 `/lib/libone.so` 与 `/usr/lib/libtwo.so`，
主程序按默认两级合计返回 101。

`libone_override.so` / `libtwo_override.so` 与默认库同 SONAME，合计返回 202；
initramfs 将其放在 `/opt/lc1d/override/`，父进程注入
`LD_LIBRARY_PATH=/opt/lc1d/override` 后运行 `musl_chain override`，只有一级与二级
都命中覆盖目录才得到 202（只覆盖一级为 102，只覆盖二级为 201，均判失败）。

构建方式见 `scripts/fixtures/build_musl_chain.sh`（Zig 0.13 的 musl 头文件/crt/lld，
不把 Zig 或构建期网络带入 CI）；预编译产物与哈希见同目录 `SHA256SUMS`。
