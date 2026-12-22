# glibc x86_64 动态装载 fixture

D7 G0/G1/G2/G3/G4/C1/L1 载荷：真实 glibc 动态 `true`、带 stdout 的 `hello`、启动
syscall 探针 `g2`、时间路径探针 `time`、pthread/TLS 探针 `glibc_pthread`、clone3
高级字段探针 `glibc_clone3` 与 dlopen 多共享对象探针 `glibc_dlopen` + 独立
`libdlprobe.so`，配合上游 `ld-linux` + `libc.so.6`，用于验证 glibc 解释器在
Edgine 上的装载、重定位、`exit(0)`、`printf`、启动 syscall、
`AT_SYSINFO_EHDR=0` 下的时间 fallback、`pthread_create`/TLS/`pthread_join`、
`clone3` 的 `exit_signal`/`CLONE_PIDFD`/短结构/`set_tid`/`cgroup` 正反边界，以及
第二个共享对象的 `dlopen`/`dlsym`/`dlclose`/重新装载。

LC-2-a 追加静态 glibc 探针 `glibc_static`：无 `PT_INTERP`/`PT_DYNAMIC`，不经过
动态 loader，直接验证 TLS、`brk`、stdio 与 `getrandom` 路径。

LC-2-b 扩展 `glibc_dlopen` 并追加八个无 libc 依赖的共享对象，覆盖
`RTLD_GLOBAL` 符号提升、构造/析构顺序、`dlclose` 后 TLS 卸载、缺失依赖与两个
共享对象互相 `DT_NEEDED`；每个场景单独输出 `[COMPAT] GLIBC DLOPEN <case> PASS`。

LC-2-d 追加 `glibc_search`/`glibc_runpath`/`glibc_rpath`/`glibc_cache` 与真实
`libm.so.6`/`libz.so.1`、三级 NEEDED 链及 `/etc/ld.so.cache`，覆盖默认路径
fallback、多级 `NEEDED`、`DT_RUNPATH`/`DT_RPATH` 与 `LD_LIBRARY_PATH` 优先级、
cache 命中以及 loader `--inhibit-cache` 正反对照。

## 来源

- `glibc_true`：Fedora 45 `/bin/true`（coreutils，ELF64 x86_64 PIE）
- `glibc_hello`：本目录 `glibc_hello.c` 用宿主 GCC 16.2.1 / glibc 2.44
  `-O2 -s -fPIE -pie` 编译，`NEEDED=libc.so.6`
- `glibc_g2`：本目录 `glibc_g2.c` 同编译器参数编译，直接调
  `SYS_set_tid_address`/`SYS_prlimit64`/`SYS_getrlimit`/`SYS_rseq`，逐项对比
  `getrlimit` 与 `prlimit64` 的 16 个资源读数，并验证 glibc 启动 rseq 注册、
  重复注册 `EBUSY`、非法 flags/len、签名不匹配 `EPERM`、注销/重注册与信号
  清理 `rseq_cs`
- `glibc_time`：本目录 `glibc_time.c` 同编译器参数编译，调用
  `clock_gettime`/`gettimeofday`/`time`/`clock_getres`，验证无 VDSO 的
  syscall fallback；D7 T1 追加真实 epoch 断言（`>= 2025-01-01`）与 root 下
  `settimeofday` 前进 2 秒再恢复腿（glibc 实际走 `clock_settime`）
- `glibc_pthread`：本目录 `glibc_pthread.c` 同编译器参数加 `-pthread` 编译，
  调用 `pthread_create`/TLS/`pthread_join`，验证 glibc 线程创建路径（含
  `clone3` 栈参数换算）与 TLS 隔离
- `glibc_clone3`：本目录 `glibc_clone3.c` 同编译器参数编译，覆盖
  `exit_signal=SIGUSR1` + `waitpid(__WALL)`、`CLONE_PIDFD` 写回/`CLOEXEC`/退出后
  零超时 `poll`（Edgine 的通用 poll 当前为单次快照，不消费 timeout）、
  `size=64` 短结构、`set_tid` 指定 PID 与 `set_tid_size=2` 拒绝、`CLONE_INTO_CGROUP`
  经 cgroupfs 目录 fd 直迁与未置标志拒绝（并覆盖 EBADF/ENOTDIR/ENOENT 负例）、`exit_signal=65` 期望 `EINVAL`；
  另含 LC-3-a auxv 腿（`AT_PLATFORM`/`AT_HWCAP*`/`AT_SYSINFO_EHDR` 与已映射 vDSO ELF 头，打印 `[LC3] AUXV ... PASS`）
- `glibc_dlopen`：本目录 `glibc_dlopen.c` 同编译器参数加
  `-Wl,--export-dynamic` 编译（导出 `dlprobe_append`/`dlprobe_ctor_log`/
  `dlprobe_ctor_log_len`），保留原 L1 腿（`RTLD_NOW|RTLD_LOCAL` 装载
  `/lib64/libdlprobe.so`，首次返回 12、缺失符号返回 `NULL`、`dlclose` 后重装载
  初始化为 5），并依次跑 LC-2-b 五场景：`GLOBAL` 验证无 provider 时
  `libdlconsumer.so` 装载失败、`RTLD_GLOBAL` 后能解析 `probe_global_value`；
  `CTOR_DTOR` 验证构造顺序 `AB`、`probe_ctor_sum()==73`、析构顺序 `ba`；
  `TLS_UNLOAD` 验证 `__thread probe_tls_counter` 从 10→15，`dlclose` 后重装载
  回到 10；`MISSING_DEP` 验证缺 `libdlmissingdep.so.1` 时 `dlopen` 返回 `NULL`
  且 `dlerror` 含该名字；`MUTUAL` 验证 `libdlmutuala.so` 与 `libdlmutualb.so`
  双向 `DT_NEEDED` 并互调符号（`a(5)==13`、`b(5)==12`）
- LC-2-b 共享对象（均以 `-O2 -s -fPIC -fno-stack-protector -shared -nostdlib
  -Wl,--build-id=none` 编译，详见 `../build_glibc_dlopen.sh`）：
  - `libdlglobal.so`：导出 `probe_global_value()==41`，无 `NEEDED`
  - `libdlconsumer.so`：不声明 `libdlglobal.so` 的 `NEEDED`，引用
    `probe_global_value`，导出 `probe_consumer_value`
  - `libdlctor_dep.so` / `libdlctor.so`：后者的 `NEEDED` 只含
    `libdlctor_dep.so`；构造/析构分别追加 `A`/`a` 与 `B`/`b`，导出
    `probe_ctor_sum`
  - `libdltls.so`：定义 `__thread int probe_tls_counter = 10`，导出
    `probe_tls_get`/`probe_tls_add`
  - `libdlmissing.so`：链接期 `NEEDED=libdlmissingdep.so.1`，该桩仅存在于临时
    构建目录，不入仓也不进 initramfs
  - `libdlmutuala.so` / `libdlmutualb.so`：互相 `NEEDED` 并互调
    `probe_mutual_a`/`probe_mutual_b`/`probe_mutual_a_base`
- `libdlprobe.so`：本目录 `libdlprobe.c` 用
  `gcc -O2 -s -fPIC -fno-stack-protector -shared -nostdlib -Wl,-soname,libdlprobe.so`
  编译，`NEEDED` 为空，导出 `probe_counter`/`probe_add`/`probe_get`
- LC-2-d 夹具（`../build_glibc_search.sh` 重建）：
  - `glibc_search`：无 RPATH/RUNPATH，`NEEDED=libm.so.6, libz.so.1,
    liblc2d_top.so, libc.so.6`；调用真实 `cos`/`sqrt`、`zlibVersion`/`crc32`
    与三级链 `top -> mid -> leaf`（`top()==121`）
  - `glibc_runpath`：`DT_RUNPATH=/opt/lc2d/runpath`，无环境变量命中 301，
    `LD_LIBRARY_PATH=/opt/lc2d/override` 时命中 401
  - `glibc_rpath`：传统 `DT_RPATH=/opt/lc2d/runpath`，默认与注入
    `LD_LIBRARY_PATH=/opt/lc2d/override` 均命中 301（RPATH 优先于 env）
  - `glibc_cache`：只 `NEEDED=liblc2d_cache.so`（位于 `/opt/lc2d/cachelib`，
    只登记在 `/etc/ld.so.cache`）
  - `libm.so.6` / `libz.so.1`：Fedora 45 `/lib64/libm.so.6`（1,174,800 B）与
    `/lib64/libz.so.1`（zlib-ng compat 1.3.1，169,536 B）
  - `liblc2d_leaf.so` / `liblc2d_mid.so` / `liblc2d_top.so`：默认路径三级链，
    `mid` 只 NEEDED `leaf`，`top` 只 NEEDED `mid`
  - `liblc2d_route.so` / `liblc2d_route_runpath.so` /
    `liblc2d_route_override.so`：同 `SONAME=liblc2d_route.so`，返回值分别为
    201/301/401；分别放 `/lib64`、`/opt/lc2d/runpath`、`/opt/lc2d/override`
  - `liblc2d_cache.so`：无 NEEDED，返回值 501，只落 `/opt/lc2d/cachelib`
  - `ld.so.cache`：由宿主 `ldconfig -r` 生成，只登记
    `/opt/lc2d/cachelib/liblc2d_cache.so`（以及 libc/loader）
- 解释器：Fedora 45 `/lib64/ld-linux-x86-64.so.2`（glibc 2.44）
- libc：Fedora 45 `/lib64/libc.so.6`（glibc 2.44）
- `glibc_static`（LC-2-a）：本目录 `glibc_static.c` 用宿主 GCC 16.2.1 +
  Fedora 45 `glibc-static 2.44-3.fc45` 的 `libc.a`，以
  `-O2 -Wall -Wextra -static -s -no-pie -Wl,--build-id=none` 编译；无动态段，
  验证 `__thread` TLS 初值/改写、`sbrk` 扩展与 `malloc` 堆访问、stdio
  `snprintf`/`fputs`/`fflush`/`printf` 与 `getrandom(2)` 32 字节读取。重建脚本见
  `../build_glibc_static.sh`。
- 所有二进制均 `strip --strip-all`，与仓内 musl fixture 同口径：只保留运行所需
  `PT_LOAD`/动态段/重定位，避免 Fedora 未剥离调试信息把解释器顶过
  `ELF_MAX_SIZE = 1 MiB`。

## 读数

| 文件 | 大小 | sha256 |
|---|---:|---|
| `glibc_true` | 36,424 B | `684bc05bc973d1bfec940279475ece99740a78765696fcd3ea2dbd540df16fb5` |
| `glibc_hello` | 11,176 B | `9aafb5ee74847ad39d6704447e6197f0545b8894964bd53f9815b1c763c58709` |
| `glibc_g2` | 10,960 B | `85d0e104fe084ff592b86e145728a1eb9dbc17bfda78cb85fbc609fd8de2e0dd` |
| `glibc_time` | 11,248 B | `8e2035e5d0f0373c729f11e6141d5750bb19e1e821747973a14692c75a574942` |
| `glibc_pthread` | 11,088 B | `d110b2cd4797daf43554433d7091490062dbebc9eeaf464a033b43f0438d2b3f` |
| `glibc_clone3` | 19,456 B | `3b39931aab4432c154f87012de8959443ab0875457457873e712ab51a69a5412` |
| `glibc_dlopen` | 15,256 B | `e09d347631cae66ddc7e3f3cbfa3d91324a7e6fdec2665bf88f1187235178e3d` |
| `libdlprobe.so` | 9,424 B | `22c71de1d00e41469b418da82770b940598645ff3f2464beba67e1f1f97f4f73` |
| `libdlglobal.so` | 9,120 B | `c94aa0fb568495408985504594d503a75d00b97b1889611fcd14fbf0654d781b` |
| `libdlconsumer.so` | 9,272 B | `93df98b2b07e99c19cd6573c224152d8d8bf4538757368a55a1bf3e047211727` |
| `libdlctor_dep.so` | 9,568 B | `4740ee00a2e9d9920b40a9a9bcc430bcb310339968cae9d3cd9c64cc2a94e8ce` |
| `libdlctor.so` | 9,632 B | `e5085308ebc83cf3da44ec53e065f4e53b380657a308a7c8f481e21da9ca2895` |
| `libdltls.so` | 9,416 B | `13bfcacb8a967178276a29b7b7cee1cf2bbcb2d0af91fd84175d9029b76cb358` |
| `libdlmissing.so` | 9,272 B | `ac67202ddf3b2ac9270bb0e2b7066b63fd62bb8d7c56576ce903a08fcd37ec74` |
| `libdlmutuala.so` | 9,272 B | `31fcaeca75a631901aee9b42dae1c8df9a271288c81908d3f6e25504ddc53dc9` |
| `libdlmutualb.so` | 9,272 B | `8db4e5af5012a6e2b54c8dc501247e5026237a92f06af3c18b0a6ff5c8538f6e` |
| `glibc_static` | 741,840 B | `9fe60ce8b3defc3fd9fbd49b90d8fc7435e13b1d8a3103ebaab9dbaaf865eec7` |
| `glibc_search` | 11,136 B | `8313b2fe4fd924a9617d8f03b2dac22f6974477f663ee12e0d272925e0d3e449` |
| `glibc_runpath` | 11,120 B | `faccc5d80856e5844f59df70ea7f56873d2f66b7ae57e0a9886ac8f4d5c5e447` |
| `glibc_rpath` | 11,120 B | `6d86e5aebae8544c7f406231eadc1949708a3b108ebadcbd089aff8e9ded15f4` |
| `glibc_cache` | 11,120 B | `75254abac41bae7bd2231818a4397f21755bae06b32d7e32ae421a36b15d82d1` |
| `libm.so.6` | 1,174,800 B | `3244b7de99364c5cb8f743519edc41b1f7d125cf440f5aca27e2dcc32e888c3e` |
| `libz.so.1` | 169,536 B | `bcc97bb783dd4986a54482af2182841712728646ed19236aac3f4aad6605e172` |
| `liblc2d_leaf.so` | 9,120 B | `6612c18e7718aecfc3f4915aef1c8704030ac1bdde771d44d758b553820d02b9` |
| `liblc2d_mid.so` | 9,272 B | `f244ece4cbad9c548789ad19057d19eb31b05dd592d3779406893486960bde0f` |
| `liblc2d_top.so` | 9,272 B | `021fdc53a04b2f37ae24f0733f42703b9006e6c232b010687c0c9ccc5c7733d7` |
| `liblc2d_route.so` | 9,120 B | `a0658bb5116c5b494264d1beab006fc4c361c680d3b3f2c5b42b3d574134b7d2` |
| `liblc2d_route_runpath.so` | 9,120 B | `f2fc411f5ef4cfdefaa0b311d53b94ab3b43a077980e42121c4470deb4eb7b8c` |
| `liblc2d_route_override.so` | 9,120 B | `34753c1881b8e5a5f8254ae0ce3fa3bdb79e70029e3f723a9537bc451beb530a` |
| `liblc2d_cache.so` | 9,120 B | `2217b054eec0d553a3b8646f9a66f116e5892c745fc3bf697ccc1448e426647b` |
| `ld.so.cache` | 275 B | `ab9b9ba410dae4be412eb4407922be2ae822542ee903da9911b62003ca6020f1` |
| `ld-linux-x86-64.so.2` | 260,320 B | `6c3d7bdd7c5b6155fb6f7660bd49955f993580aac951e16bbe6eb004f87429e4` |
| `libc.so.6` | 2,187,808 B | `958416ed2a6831d8c739c75da15ebe0ed570299a768967dcff3fc736ca62aadb` |

关键 ELF 事实：

```text
glibc_true: PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_hello: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_g2: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_time: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_pthread: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_clone3: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
glibc_dlopen: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libc.so.6
libdlprobe.so: ET_DYN, SONAME=libdlprobe.so, NEEDED=<empty>
libdlglobal.so: ET_DYN, SONAME=libdlglobal.so, NEEDED=<empty>
libdlconsumer.so: ET_DYN, SONAME=libdlconsumer.so, NEEDED=<empty>, U=probe_global_value
libdlctor_dep.so: ET_DYN, SONAME=libdlctor_dep.so, NEEDED=<empty>
libdlctor.so: ET_DYN, SONAME=libdlctor.so, NEEDED=libdlctor_dep.so
libdltls.so: ET_DYN, SONAME=libdltls.so, NEEDED=<empty>, TLSDESC
libdlmissing.so: ET_DYN, SONAME=libdlmissing.so, NEEDED=libdlmissingdep.so.1
libdlmutuala.so: ET_DYN, SONAME=libdlmutuala.so, NEEDED=libdlmutualb.so
libdlmutualb.so: ET_DYN, SONAME=libdlmutualb.so, NEEDED=libdlmutuala.so
glibc_static: ET_EXEC, 静态链接, PT_INTERP=<无>, PT_DYNAMIC=<无>, NEEDED=<无>
glibc_search: ET_DYN PIE, PT_INTERP=/lib64/ld-linux-x86-64.so.2, NEEDED=libm.so.6/libz.so.1/liblc2d_top.so/libc.so.6, RPATH/RUNPATH=<无>
glibc_runpath: ET_DYN PIE, NEEDED=liblc2d_route.so/libc.so.6, RUNPATH=/opt/lc2d/runpath
glibc_rpath: ET_DYN PIE, NEEDED=liblc2d_route.so/libc.so.6, RPATH=/opt/lc2d/runpath
glibc_cache: ET_DYN PIE, NEEDED=liblc2d_cache.so/libc.so.6, RPATH/RUNPATH=<无>
liblc2d_leaf.so: SONAME=liblc2d_leaf.so, NEEDED=<empty>
liblc2d_mid.so: SONAME=liblc2d_mid.so, NEEDED=liblc2d_leaf.so
liblc2d_top.so: SONAME=liblc2d_top.so, NEEDED=liblc2d_mid.so
liblc2d_route*.so: SONAME=liblc2d_route.so, NEEDED=<empty>, 返回值 201/301/401
liblc2d_cache.so: SONAME=liblc2d_cache.so, NEEDED=<empty>, 返回值 501
ld.so.cache: magic=glibc-ld.so.cache1.1, 只登记 /opt/lc2d/cachelib/liblc2d_cache.so
ld-linux-x86-64.so.2: ET_DYN, BIND_NOW, RELR
libc.so.6: ET_DYN, SONAME=libc.so.6
```

`libc.so.6` 只由上游 loader 经 `mmap` 读取，内核不整文件读它；内核只读主程序
（36 KB/11 KB/11 KB/11 KB）与解释器（260 KB），均在 `ELF_MAX_SIZE` 内。

## initramfs 布局

```text
/bin/glibc_true
/bin/glibc_hello
/bin/glibc_g2
/bin/glibc_time
/bin/glibc_pthread
/bin/glibc_clone3
/bin/glibc_dlopen
/bin/glibc_static
/bin/glibc_search
/bin/glibc_runpath
/bin/glibc_rpath
/bin/glibc_cache
/etc/ld.so.cache
/lib64/ld-linux-x86-64.so.2
/lib64/libc.so.6
/lib64/libdlprobe.so
/lib64/libdlglobal.so
/lib64/libdlconsumer.so
/lib64/libdlctor_dep.so
/lib64/libdlctor.so
/lib64/libdltls.so
/lib64/libdlmissing.so
/lib64/libdlmutuala.so
/lib64/libdlmutualb.so
/lib64/libm.so.6
/lib64/libz.so.1
/lib64/liblc2d_leaf.so
/lib64/liblc2d_mid.so
/lib64/liblc2d_top.so
/lib64/liblc2d_route.so
/opt/lc2d/cachelib/liblc2d_cache.so
/opt/lc2d/runpath/liblc2d_route.so
/opt/lc2d/override/liblc2d_route.so
```

`ld-linux` 的默认搜索路径包含 `/lib64`；LC-2-d 另放 `/etc/ld.so.cache` 验证 cache
路径，但 cache 只登记 `/opt/lc2d/cachelib/liblc2d_cache.so`（及 libc/loader），不登记
默认路径上的 libm/libz/链库，确保默认路径与 RPATH/RUNPATH 腿不靠 cache 伪装命中。
cpio 不支持符号链接，故 libc 按独立文件放入。

## 复现

宿主侧可直接用 loader 验证 fixture：

```bash
ld-linux-x86-64.so.2 --library-path . ./glibc_true
echo "true_rc=$?"
ld-linux-x86-64.so.2 --library-path . ./glibc_hello
echo "hello_rc=$?"
ld-linux-x86-64.so.2 --library-path . ./glibc_g2
echo "g2_rc=$?"
ld-linux-x86-64.so.2 --library-path . ./glibc_time
echo "time_rc=$?"
ld-linux-x86-64.so.2 --library-path . ./glibc_pthread
echo "pthread_rc=$?"
```

`glibc_dlopen` 的绝对目标路径固定为 `/lib64/libdlprobe.so` 与 LC-2-b 的八个
`/lib64/libdl*.so`，只能在 initramfs 的 `/lib64` 布局下直接跑；宿主侧可把
`libdlprobe.so` 及新共享对象放到测试根目录的 `/lib64`（或用容器 bind mount）
后再执行。

静态探针可直接在宿主运行，期望五条 `[STATIC] ... PASS`：

```bash
./glibc_static
echo "static_rc=$?"
```

`glibc_clone3` 是内核语义探针：`set_tid`/`CLONE_INTO_CGROUP` 使用 Edgine 根 PID namespace 与 cgroupfs 目录 fd，不应在普通
Linux 宿主上直接跑（宿主内核对这两项有实现）；其验收腿只在 Edgine QEMU 串口。

`0` 表示主程序、loader、libc 三者 ABI 自洽；Edgine 内核腿由 init 的
`glibc_probe()` 分别执行 `/bin/glibc_true`、`/bin/glibc_hello`、`/bin/glibc_g2`、
`/bin/glibc_time`、`/bin/glibc_pthread`、`/bin/glibc_clone3`、
`/bin/glibc_dlopen`，LC-2-a 再由 `glibc_static_probe()` 单独执行
`/bin/glibc_static`。前两腿按 `wstatus == 0` 判定并检查
`hello dynamic glibc`；G2 腿要求 `set_tid_address` 返回当前 TID、`prlimit64` 返回成功，
`rseq` 必须成功注册并完成注销/信号清理；G3 腿要求时间函数在
`AT_SYSINFO_EHDR=0` 下全部返回成功；G4 腿要求 `pthread_create`/TLS/`pthread_join`
成功并打印 `[PTHREAD] PASS`；L1 腿要求 `[DLOPEN] PASS` 且 `dlopen`/`dlsym`/
`dlclose`/重装载全部成功，由 QEMU 门禁逐行断言；LC-2-a 腿要求
`[STATIC] TLS/BRK/STDIO/GETRANDOM/PASS` 与 `[COMPAT] GLIBC STATIC PASS`、
`[GLIBC] STATIC PASS` 同时命中，任一 `[STATIC] ... FAIL` 即阻断。

LC-2-b 由同一 `/bin/glibc_dlopen` 顺序执行五个新场景，逐条断言
`[COMPAT] GLIBC DLOPEN GLOBAL|CTOR_DTOR|TLS_UNLOAD|MISSING_DEP|MUTUAL PASS`，
任一 `[COMPAT] GLIBC DLOPEN .* FAIL` 或 `[DLOPEN] FAIL` 即阻断；L1 原有
`[DLOPEN] PASS` 仍须命中，不把“进程还活着”当成功。

LC-2-d 由 `glibc_search_probe()` 依次执行四个探针并做 loader
`--inhibit-cache` 正反对照：逐条断言 `[COMPAT] GLIBC SEARCH
DEFAULT|LIBM_Z|MULTI_NEEDED|RUNPATH|LD_LIBRARY_PATH|RPATH|RPATH_PRECEDENCE|
CACHE PASS`、`[GLIBC] SEARCH CACHE_MISSING PASS` 与 `[GLIBC] SEARCH PASS`
全部命中，任一 `[COMPAT] GLIBC SEARCH .* FAIL` 或 `[GLIBC] SEARCH FAIL` 即阻断。
正反对照中 `--inhibit-cache /bin/glibc_search` 必须成功，而
`--inhibit-cache /bin/glibc_cache` 必须失败（cache-only 库在默认路径不可见），
避免把 loader 直跑失败误判成负控制通过。
