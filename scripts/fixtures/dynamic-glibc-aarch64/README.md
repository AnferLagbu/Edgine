# glibc aarch64 动态装载 fixture

D7 A1 载荷：aarch64 真实 glibc 动态 `true`、带 stdout 的 `hello`、启动
syscall `g2`、时间路径 `time`、pthread/TLS `glibc_pthread`、clone3 高级字段
`glibc_clone3` 与 dlopen `glibc_dlopen` + `libdlprobe.so`，配合上游
`ld-linux-aarch64.so.1` + `libc.so.6`，把 D7 G0–G4/C1/L1 的验收面从 x86_64
扩到 aarch64。

LC-2-a 追加静态 glibc 探针 `glibc_static`：无 `PT_INTERP`/`PT_DYNAMIC`，不经过
动态 loader，直接验证 TLS、`brk`、stdio 与 `getrandom` 路径。

LC-2-b 扩展 `glibc_dlopen` 并追加八个无 libc 依赖的共享对象，覆盖
`RTLD_GLOBAL` 符号提升、构造/析构顺序、`dlclose` 后 TLS 卸载、缺失依赖与两个
共享对象互相 `DT_NEEDED`；aarch64 的新共享对象默认搜索目录为 `/lib`，由探针内
`LC2B_LIB_DIR` 与 x86_64 保持同一源码。

LC-2-d 追加 `glibc_search`/`glibc_runpath`/`glibc_rpath`/`glibc_cache` 与真实
`libm.so.6`/`libz.so.1`、三级 NEEDED 链及 `/etc/ld.so.cache`，覆盖默认路径
fallback、多级 `NEEDED`、`DT_RUNPATH`/`DT_RPATH` 与 `LD_LIBRARY_PATH` 优先级、
cache 命中以及 loader `--inhibit-cache` 正反对照；aarch64 默认路径为 `/lib`。

## 来源与构建

- `glibc_true`：Debian 13 (trixie) `coreutils 9.7-3` arm64 的 `/usr/bin/true`
- 六个探针：直接复用 `../dynamic-glibc-x86_64/` 下的同名 `.c`（未改源码），
  用 Fedora 45 交叉 `gcc-aarch64-linux-gnu 16.2.1` + Debian 13 arm64 sysroot
  (`libc6/libc6-dev/linux-libc-dev 2.41-12+deb13u5`、`libatomic1/libgcc-s1
  14.2.0-19`) 编译：

  ```bash
  CC="aarch64-linux-gnu-gcc --sysroot=<sysroot> \
      -isystem <sysroot>/usr/include/aarch64-linux-gnu \
      -L<sysroot>/usr/lib/aarch64-linux-gnu -fno-link-libatomic"
  $CC -O2 -s -fPIE -pie -Wl,--dynamic-linker=/lib/ld-linux-aarch64.so.1 \
      glibc_hello.c -o glibc_hello
  # glibc_pthread 追加 -pthread；其余探针同参数。
  ```

  `-fno-link-libatomic` 只用于绕开 Fedora 交叉 GCC specs 对
  `libatomic_asneeded` 的命名假设，探针没有原子运行库依赖。
- `libdlprobe.so`：`libdlprobe.c` 用
  `-O2 -s -fPIC -fno-stack-protector -shared -nostdlib -Wl,-soname,libdlprobe.so`
  编译，`NEEDED` 为空，导出 `probe_counter`/`probe_add`/`probe_get`
- LC-2-b 的 `glibc_dlopen` 与八个共享对象（`libdlglobal.so`、`libdlconsumer.so`、
  `libdlctor_dep.so`、`libdlctor.so`、`libdltls.so`、`libdlmissing.so`、
  `libdlmutuala.so`、`libdlmutualb.so`）直接复用
  `../dynamic-glibc-x86_64/*.c` 与 `../build_glibc_dlopen.sh` 交叉编译；主程序
  加 `-Wl,--export-dynamic`，缺失依赖桩 `libdlmissingdep.so.1` 只在临时构建目录
  生成，不入仓也不进 initramfs
- LC-2-d 夹具（`../build_glibc_search.sh` 交叉构建，源码复用
  `../dynamic-glibc-x86_64/` 同名 `.c`）：
  - `glibc_search`：无 RPATH/RUNPATH，`NEEDED=libm.so.6, libz.so.1,
    liblc2d_top.so, libc.so.6`；验证 `cos`/`sqrt`、`zlibVersion`/`crc32`
    与三级链 `top -> mid -> leaf`（`top()==121`）
  - `glibc_runpath`：`DT_RUNPATH=/opt/lc2d/runpath`，默认命中 301，
    `LD_LIBRARY_PATH=/opt/lc2d/override` 时命中 401
  - `glibc_rpath`：传统 `DT_RPATH=/opt/lc2d/runpath`，默认与注入
    `LD_LIBRARY_PATH=/opt/lc2d/override` 均命中 301（RPATH 优先于 env）
  - `glibc_cache`：只 `NEEDED=liblc2d_cache.so`（只登记在 `/etc/ld.so.cache`）
  - `libm.so.6`：Debian 13 `/usr/lib/aarch64-linux-gnu/libm.so.6`（glibc 2.41，
    591,960 B）；`libz.so.1`：Debian 13 arm64 `zlib1g 1.3.1`（133,600 B）
  - `liblc2d_leaf.so` / `liblc2d_mid.so` / `liblc2d_top.so`：默认 `/lib` 三级
    NEEDED 链；`liblc2d_route*.so` 同 `SONAME=liblc2d_route.so`，返回值
    201/301/401；`liblc2d_cache.so` 返回值 501
  - `ld.so.cache`：`qemu-aarch64-static -L <sysroot>` 调 Debian arm64
    `ldconfig -r` 生成，只登记 `/opt/lc2d/cachelib/liblc2d_cache.so`（及
    libc/loader）
- 解释器：Debian 13 `/lib/ld-linux-aarch64.so.1`（glibc 2.41）
- libc：Debian 13 `/lib/aarch64-linux-gnu/libc.so.6`（glibc 2.41）
- `glibc_static`（LC-2-a）：直接复用 `../dynamic-glibc-x86_64/glibc_static.c`，
  用 Fedora 45 交叉 `gcc-aarch64-linux-gnu 16.2.1` + Debian 13 arm64 sysroot
  （`libc6-dev 2.41-12+deb13u5` 的 `libc.a`）以
  `-O2 -Wall -Wextra -static -s -no-pie -Wl,--build-id=none` 编译；无动态段，
  验证 TLS、`brk`、stdio 与 `getrandom(2)`。重建脚本见
  `../build_glibc_static.sh`。
- 探针均 `strip --strip-all`；`glibc_true` 为 Debian 原始 stripped 产物。

## 读数

| 文件 | 大小 | sha256 |
|---|---:|---|
| `glibc_true` | 68,048 B | `c5884f055e6a99450a4712bc03cc6551f8e28c80c81a3787174e78737860c530` |
| `glibc_hello` | 68,040 B | `6f6ac22781594d4eee834fc85202ec1f39a02dbcf5b2451d65dd40904ae183aa` |
| `glibc_g2` | 68,080 B | `57dcc30fdb82f2115e72936fa59bad550a520c64c91c41c7d255e7f3871fbb27` |
| `glibc_time` | 68,112 B | `ef84e4b1d40654eb52b5bc39e32534f8e79e175a07cae2299edc4fc634539182` |
| `glibc_pthread` | 68,208 B | `3ec65429d31bf7a4255b5fca2813bc9fc5ce993327365d475923daf782d19ce5` |
| `glibc_clone3` | 68,176 B | `3dd2cd223fea8e07b5654cda6d9882e577f6d21fd3916b1a49f1842a62620a76` |
| `glibc_dlopen` | 68,024 B | `2e76e4c115ff79eed9fcc03e0d98a19785d88d26c3fc5c6e23469a3555db4f12` |
| `libdlprobe.so` | 66,888 B | `2cc08c905349caf322b3b8521aa3e16ed69d1884af6d658c24b15d9967aff37c` |
| `libdlglobal.so` | 66,656 B | `c7fa50bec6e9d8a65bd4e4809e171eb899cec7a917ec7c0939eeb2c5dec8ff8f` |
| `libdlconsumer.so` | 66,800 B | `685cf4ba896ebfec183e77b8a82ac21f0691b093cb7ccdcf93f3d1384de5a65b` |
| `libdlctor_dep.so` | 67,104 B | `bab0f8970c892cc2e5bc99221da676715012a14ef97e2721eb40c253ee70b995` |
| `libdlctor.so` | 67,096 B | `b66e4fd427dbd0fe562eca84c71bab396f881cd4ff100e634649f468a353ce4f` |
| `libdltls.so` | 66,880 B | `41f61f446b68e9246c6c0db28b60e762be1c6aa948a47c2a70cb2554844665ec` |
| `libdlmissing.so` | 66,800 B | `52cbf7adbea2ba57ac43d13984458422a2ab4476fdc509c27c38c6661922323d` |
| `libdlmutuala.so` | 66,800 B | `acade6a2a26807827cb255f82bead83facaee691db28979a477cb2e810f4b93c` |
| `libdlmutualb.so` | 66,800 B | `3c5134f89ca9c0b9c035b279f7ef3c69b9e9f968d1dcddc9b980dfa4e09fc6c0` |
| `glibc_static` | 599,288 B | `93495b9e0dbcb17d5af65da9ebb6ae16f766d0a0bde4f2c0eedef48c59ccef3d` |
| `glibc_search` | 68,000 B | `3b2b9d1224ba6eef1ec8d8669c3da57dbacb9dbdaf5a1daa4d22572d981fe3af` |
| `glibc_runpath` | 67,984 B | `9798dd65be42d5a2ae394ad9ccbdb3582c8e65b809e538895ebe93b930bb97fc` |
| `glibc_rpath` | 67,984 B | `207c1ce186da6fb3b22a545152c400bc38da66a6cb33d5c2a491c8ae1fa0c511` |
| `glibc_cache` | 67,984 B | `642440c851354ce53485e64dd16069f743c6be70d4c08fdcff068bb6162d67a7` |
| `libm.so.6` | 591,960 B | `a8afb2d1f4a0c5e14c0fc82f794ec839eafe29738907aa92895410f57630bbe2` |
| `libz.so.1` | 133,600 B | `ac4b7f163145ca73ddba8e657cc35c5b5380ce01f75cbf3b65f8deeebd9c1e72` |
| `liblc2d_leaf.so` | 66,656 B | `3ce1cd66ab8417659a2c84e4c4d095858617903ef13e2617aed6a4ffe27c6833` |
| `liblc2d_mid.so` | 66,800 B | `af39a119b003db2ec19934d895e64f2c1397e5f56632fa349939f93eeba20053` |
| `liblc2d_top.so` | 66,800 B | `36a69c67c3feb23467de81da1aa2d9c2de54629a5785cfe69a14c9587eb66790` |
| `liblc2d_route.so` | 66,656 B | `d0c54863633f91e8744918b57a66b0891477a5370ff7ebdb656f26b7b506b64f` |
| `liblc2d_route_runpath.so` | 66,656 B | `8b6feb74d3b058f7224abfc4a9469e2f5aa92f31fb6ffa7551714b6aa38a183f` |
| `liblc2d_route_override.so` | 66,656 B | `24a3831afca76c6cea1c6333101250f633bfaeb55b67bd491268b0a58a1646c5` |
| `liblc2d_cache.so` | 66,656 B | `22f146948e44f1d1098ac39fca57eb3ff255afde24b420c736c229789d592479` |
| `ld.so.cache` | 291 B | `08000e0e9fbc5f0f62d5fb48da5b84d4a643227cf88507b0c0cdfc83fb981aab` |
| `ld-linux-aarch64.so.1` | 201,344 B | `8839358cf3489b3399256c8ad6daff5147e61023cc3dd584966dfb3eb1928035` |
| `libc.so.6` | 1,716,616 B | `8ca3645e66bacafe8f1f0d3a1919ec2b1f3931ec99015beec432a88ec5a4704e` |

关键 ELF 事实：

```text
glibc_true: PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6 + ld-linux-aarch64.so.1
glibc_hello: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6
glibc_g2: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6 + ld-linux-aarch64.so.1
glibc_time: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6
glibc_pthread: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6 + ld-linux-aarch64.so.1
glibc_clone3: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6
glibc_dlopen: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libc.so.6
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
glibc_search: ET_DYN PIE, PT_INTERP=/lib/ld-linux-aarch64.so.1, NEEDED=libm.so.6/libz.so.1/liblc2d_top.so/libc.so.6, RPATH/RUNPATH=<无>
glibc_runpath: ET_DYN PIE, NEEDED=liblc2d_route.so/libc.so.6, RUNPATH=/opt/lc2d/runpath
glibc_rpath: ET_DYN PIE, NEEDED=liblc2d_route.so/libc.so.6, RPATH=/opt/lc2d/runpath
glibc_cache: ET_DYN PIE, NEEDED=liblc2d_cache.so/libc.so.6, RPATH/RUNPATH=<无>
liblc2d_leaf.so: SONAME=liblc2d_leaf.so, NEEDED=<empty>
liblc2d_mid.so: SONAME=liblc2d_mid.so, NEEDED=liblc2d_leaf.so
liblc2d_top.so: SONAME=liblc2d_top.so, NEEDED=liblc2d_mid.so
liblc2d_route*.so: SONAME=liblc2d_route.so, NEEDED=<empty>, 返回值 201/301/401
liblc2d_cache.so: SONAME=liblc2d_cache.so, NEEDED=<empty>, 返回值 501
ld.so.cache: magic=glibc-ld.so.cache1.1, 只登记 /opt/lc2d/cachelib/liblc2d_cache.so
ld-linux-aarch64.so.1: ET_DYN, BIND_NOW
libc.so.6: ET_DYN, SONAME=libc.so.6
```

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
/lib/ld-linux-aarch64.so.1
/lib/libc.so.6
/lib/libdlglobal.so
/lib/libdlconsumer.so
/lib/libdlctor_dep.so
/lib/libdlctor.so
/lib/libdltls.so
/lib/libdlmissing.so
/lib/libdlmutuala.so
/lib/libdlmutualb.so
/lib/libm.so.6
/lib/libz.so.1
/lib/liblc2d_leaf.so
/lib/liblc2d_mid.so
/lib/liblc2d_top.so
/lib/liblc2d_route.so
/opt/lc2d/cachelib/liblc2d_cache.so
/opt/lc2d/runpath/liblc2d_route.so
/opt/lc2d/override/liblc2d_route.so
/lib64/libdlprobe.so
```

aarch64 glibc 的默认库搜索路径是 `/lib`，故 libc、loader、`libm`/`libz`、三级
NEEDED 链、route 默认副本与 LC-2-b 的八个共享对象同放 `/lib`；`glibc_dlopen`
的 L1 绝对路径 `/lib64/libdlprobe.so` 与 x86_64 保持一致。LC-2-d 的
`/etc/ld.so.cache` 只登记 `/opt/lc2d/cachelib/liblc2d_cache.so`（及 libc/loader），
不登记默认路径上的库，确保默认路径与 RPATH/RUNPATH 腿不靠 cache 伪装命中。

## 复现

宿主侧用 qemu-user 做冒烟（注意 `glibc_g2` 的 `rseq` 腿依赖 Edgine 内核语义，
qemu-user 不能作为该腿判据；`glibc_clone3` 的 `set_tid`/`cgroup` 使用 Edgine 根 PID namespace 与 cgroupfs 目录 fd
也不应在普通 Linux 上跑）：

```bash
qemu-aarch64-static -L <sysroot> ./glibc_true
qemu-aarch64-static -L <sysroot> ./glibc_hello
qemu-aarch64-static -L <sysroot> ./glibc_time
qemu-aarch64-static -L <sysroot> ./glibc_pthread
qemu-aarch64-static ./glibc_static
```

`glibc_static` 是静态链接，宿主 qemu-user 不需要 `-L`；期望五条 `[STATIC] ... PASS`。

Edgine 内核腿由 init 的 `glibc_probe()` 分别执行前七个 `/bin/glibc_*`，
LC-2-a 再由 `glibc_static_probe()` 单独执行 `/bin/glibc_static`；
按 `wstatus == 0` 与各探针 `PASS` 行判定；QEMU aarch64 门禁要求
`[GLIBC] PASS`/`HELLO PASS`/`G2 PASS`/`TIME PASS`/`PTHREAD PASS`/`CLONE3 PASS`/
`DLOPEN PASS` 全部出现且无 `FAIL`；LC-2-a 还要求 `[STATIC] TLS/BRK/STDIO/GETRANDOM/PASS`
与 `[COMPAT] GLIBC STATIC PASS`、`[GLIBC] STATIC PASS` 同时命中。

LC-2-b 由同一 `/bin/glibc_dlopen` 顺序执行五个新场景，逐条断言
`[COMPAT] GLIBC DLOPEN GLOBAL|CTOR_DTOR|TLS_UNLOAD|MISSING_DEP|MUTUAL PASS`，
任一 `[COMPAT] GLIBC DLOPEN .* FAIL` 或 `[DLOPEN] FAIL` 即阻断；L1 原有
`[DLOPEN] PASS` 仍须命中，不把“进程还活着”当成功。

LC-2-d 由 `glibc_search_probe()` 依次执行四个探针并做 loader
`--inhibit-cache` 正反对照：逐条断言 `[COMPAT] GLIBC SEARCH
DEFAULT|LIBM_Z|MULTI_NEEDED|RUNPATH|LD_LIBRARY_PATH|RPATH|RPATH_PRECEDENCE|
CACHE PASS`、`[GLIBC] SEARCH CACHE_MISSING PASS` 与 `[GLIBC] SEARCH PASS`
全部命中，任一 `[COMPAT] GLIBC SEARCH .* FAIL` 或 `[GLIBC] SEARCH FAIL` 即阻断。
正对照 `--inhibit-cache /bin/glibc_search` 必须成功，负对照
`--inhibit-cache /bin/glibc_cache` 必须失败（cache-only 库在默认路径不可见），
不把 loader 直跑失败误判成负控制通过。
