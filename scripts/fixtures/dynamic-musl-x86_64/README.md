# 动态 musl 验收 fixture (x86_64)

用于 D5/D6：`hello_dyn` 带 `PT_INTERP=/lib/ld-musl-x86_64.so.1` 且
`NEEDED=libc.musl-x86_64.so.1`，由 init 的 `dyn_probe` 真 `execve`。

| 文件 | 来源 |
|---|---|
| `ld-musl-x86_64.so.1` | Alpine 3.20 minirootfs `/lib/ld-musl-x86_64.so.1`（musl MIT） |
| `libc.musl-x86_64.so.1` | 同一对象的副本（Alpine 中为符号链接；initramfs 不支持符号链接） |
| `hello_dyn` | `gcc -fPIE -pie -nostdlib -nostartfiles -Wl,-e,main -Wl,--dynamic-linker=/lib/ld-musl-x86_64.so.1 -L<alpine>/lib -l:libc.musl-x86_64.so.1 hello.c` |

`SHA256SUMS` 固定字节；构建侧只复制，不在构建期联网。

## LC-1-a：musl pthread 探针

`musl_pthread` 是真实 musl 动态程序，`PT_INTERP=/lib/ld-musl-x86_64.so.1`，
`NEEDED=libc.musl-x86_64.so.1`。源码 `musl_pthread.c` 覆盖：
`pthread_create/join`、`pthread_detach`、TLS、`pthread_key_create/setspecific/getspecific`、
mutex、`pthread_attr_setstacksize/getstacksize`。成功只打印
`[COMPAT] MUSL PTHREAD PASS`，失败打印 `[COMPAT] MUSL PTHREAD FAIL: <tag> rc=<n>`。

构建方式见仓库 `scripts/fixtures/build_musl_pthread.sh`；二进制用 Zig 0.13 的 musl
头文件编译，再链接本目录的上游 `libc.musl-x86_64.so.1`，不把 Zig 或构建期网络带入 CI。

## LC-1-b：musl dlopen 探针

`musl_dlopen` 是真实 musl 动态程序，`PT_INTERP=/lib/ld-musl-x86_64.so.1`，
`NEEDED=libc.musl-x86_64.so.1`；它在固定路径 `/lib/libdlprobe.so` 装载共享对象，
覆盖 `dlopen(RTLD_NOW|RTLD_LOCAL)`、`dlsym`、缺失符号、`dlclose` 与重装载。
`libdlprobe.so` 是 ET_DYN，`SONAME=libdlprobe.so`，只有单级 `NEEDED=libc.musl-*.so.1`；
`probe_strlen` 实际调用 libc `strlen`，用于验证已加载 libc 前提下的依赖与符号解析。
多级 `NEEDED` 留给 LC-2。

成功只打印 `[COMPAT] MUSL DLOPEN PASS`，失败打印
`[COMPAT] MUSL DLOPEN FAIL: <tag> rc=<n>`。注意 Alpine musl 1.2.5 的 `dlclose` 是兼容性
no-op，不卸载映射；探针按真实语义断言重装载后 `probe_counter` 保持 12，不伪造
“重新初始化”。

构建方式见 `scripts/fixtures/build_musl_dlopen.sh`；共享对象由 Zig 0.13 的 lld
生成，主程序链接本目录的上游 `libc.musl-x86_64.so.1`，构建期不联网。

## LC-1-c：busybox 七 applet + 动态 Lua

`busybox`（808,712 B）来自 Alpine 3.20.3 x86_64 minirootfs，动态 PIE，
`PT_INTERP=/lib/ld-musl-x86_64.so.1`、`NEEDED=libc.musl-x86_64.so.1`；init 以
`/bin/busybox <applet>` 形式分别执行 `sh/ls/cp/grep/sed/awk/find`，每个 applet
单独打印 `[COMPAT] APP <name> PASS`。

`lua`（263,352 B）是 Lua 5.4.6，由 `scripts/fixtures/build_musl_lua.sh` 用 Zig 0.13
的 musl 头文件/crt 构建，链接本目录的上游 `libc.musl-x86_64.so.1`；只保留
`NEEDED=libc.musl-x86_64.so.1`，不接 readline/dlopen。上游 tarball
`https://www.lua.org/ftp/lua-5.4.6.tar.gz`，SHA256
`7d5ea1b9cb6aa0b59ca3dde1c6adcb57ef83a1ba8e5432c0ecd06bf439b3ad88`。

两个文件都只作为预编译夹具复制进 initramfs，CI 不在构建期联网。

## LC-1-d：musl 多级 NEEDED 链与 LD_LIBRARY_PATH

`musl_chain` 是真实 musl 动态程序，`PT_INTERP=/lib/ld-musl-x86_64.so.1`，
直接 `NEEDED=libc.musl-x86_64.so.1, libone.so`。`libone.so`（SONAME `libone.so`）
只 `NEEDED=libtwo.so`；`libtwo.so`（SONAME `libtwo.so`）只 `NEEDED=libc.musl-x86_64.so.1`
并调用 libc `strlen`。initramfs 布局为 `/lib/libone.so` 与 `/usr/lib/libtwo.so`，
主程序按默认两级合计返回 101。

`libone_override.so` / `libtwo_override.so` 与默认库同 SONAME，合计返回 202；
initramfs 将其放在 `/opt/lc1d/override/`，父进程注入
`LD_LIBRARY_PATH=/opt/lc1d/override` 后运行 `musl_chain override`，只有一级与二级
都命中覆盖目录才得到 202（只覆盖一级为 102，只覆盖二级为 201，均判失败）。

构建方式见 `scripts/fixtures/build_musl_chain.sh`（Zig 0.13 的 musl 头文件/crt/lld，
不把 Zig 或构建期网络带入 CI）；预编译产物与哈希见同目录 `SHA256SUMS`。
