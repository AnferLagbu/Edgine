# glibc x86_64 动态装载 fixture

D7 G0/G1/G2/G3/G4/C1/L1 载荷：真实 glibc 动态 `true`、带 stdout 的 `hello`、启动
syscall 探针 `g2`、时间路径探针 `time`、pthread/TLS 探针 `glibc_pthread`、clone3
高级字段探针 `glibc_clone3` 与 dlopen 多共享对象探针 `glibc_dlopen` + 独立
`libdlprobe.so`，配合上游 `ld-linux` + `libc.so.6`，用于验证 glibc 解释器在
Edgine 上的装载、重定位、`exit(0)`、`printf`、启动 syscall、
`AT_SYSINFO_EHDR=0` 下的时间 fallback、`pthread_create`/TLS/`pthread_join`、
`clone3` 的 `exit_signal`/`CLONE_PIDFD`/短结构/`set_tid`/`cgroup` 边界，以及
第二个共享对象的 `dlopen`/`dlsym`/`dlclose`/重新装载。

LC-2-a 追加静态 glibc 探针 `glibc_static`：无 `PT_INTERP`/`PT_DYNAMIC`，不经过
动态 loader，直接验证 TLS、`brk`、stdio 与 `getrandom` 路径。

LC-2-b 扩展 `glibc_dlopen` 并追加八个无 libc 依赖的共享对象，覆盖
`RTLD_GLOBAL` 符号提升、构造/析构顺序、`dlclose` 后 TLS 卸载、缺失依赖与两个
共享对象互相 `DT_NEEDED`；每个场景单独输出 `[COMPAT] GLIBC DLOPEN <case> PASS`。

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
  `size=64` 短结构、`set_tid`/`cgroup` 期望 `ENOSYS`、`exit_signal=65` 期望 `EINVAL`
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
| `glibc_clone3` | 11,272 B | `4fb861c111430dc7eb181598c0ca5c1ccc97276d550db5e9c58a3329bb48fc88` |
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
```

`ld-linux` 的默认搜索路径包含 `/lib64`，因此不需要 `ld.so.cache`；cpio 不支持
符号链接，故 libc 按独立文件放入。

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

`glibc_clone3` 是内核语义探针：`set_tid`/`cgroup` 期望 `ENOSYS`，不应在普通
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
