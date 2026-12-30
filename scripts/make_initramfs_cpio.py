#!/usr/bin/env python3
"""initramfs 载体生成器 —— 把用户态 ELF 打包成 cpio (newc) 归档 (K-07b).

背景: 内核的 initramfs 通路把 `other/build/<arch>/user/initramfs.cpio` 由引导器以
boot-module 交付 (严格零嵌入 D4: 不再编译期 `include_bytes!` 进镜像), 启动时
解压进 ramfs 根, 再从 `/init` 载入 PID 1 —— 即"用户态程序经文件系统载体进入",
是 `execve` 运行时射程的前提. 内核侧无条件解包 (D4-e: `initramfs` feature 已退役).

为什么自带打包器而不调用系统 `cpio`:
1. **确定性** —— ino 顺序编号、mtime/uid/gid 固定 0, 同一份输入两次得到同一份字节,
   便于镜像比对与跨架构排查; 系统 cpio 会把 mtime 写进头, 每次构建都变.
2. **无外部依赖** —— CI / 干净环境不必装 cpio.
3. **与内核解析器同源对齐** —— 内核侧 `functions/fs/initramfs.rs` 按 110 字节头 +
   `align4(name_offset + namesize)` + `align4(data)` 逐条前进, 本脚本按同一套对齐
   规则写出, 并由 `--self-test` 现场重解析自证.

归档布局 (条目名按 cpio 惯例带 `./` 前缀, 目录带独立条目):

    ./                    目录 040755
    ./init                init.bin   ⇒ 内核从 `/init` 载入 PID 1 (必需)
    ./bin                 目录 040755 ⇒ 校验解压器的嵌套路径处理 (逐级建目录)
    ./bin/<prog>          其余用户态程序 (缺失即跳过, 两架构产物集不同)

用法:
    python3 scripts/make_initramfs_cpio.py --arch x86_64
    python3 scripts/make_initramfs_cpio.py --arch aarch64 --out /tmp/initramfs.cpio
    python3 scripts/make_initramfs_cpio.py --self-test

退出码: 0 = 产出成功 / 自测通过, 1 = 参数或产物问题.
"""

from __future__ import annotations

import argparse
import sys
import tempfile
import zlib
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent

# cpio newc 头部长度: magic (6) + 13 个 8 位十六进制字段 (104) = 110
HEADER_SIZE = 110
# 归档结束条目的名字 (内核解析器以此停止)
TRAILER_NAME = "TRAILER!!!"
# TRAILER 条目定长: 头 (110) + 名字含 NUL (11) 填充到 4 ⇒ 124
TRAILER_BYTES = 124
# 字段顺序 = 头部偏移顺序 (与内核 initramfs.rs 的取数偏移一一对应)
FIELD_ORDER = (
    "ino",
    "mode",
    "uid",
    "gid",
    "nlink",
    "mtime",
    "filesize",
    "devmajor",
    "devminor",
    "rdevmajor",
    "rdevminor",
    "namesize",
    "check",
)

# POSIX 类型位 (cpio 头 mode 字段取八进制值)
S_IFDIR = 0o040_000
S_IFREG = 0o100_000
S_IFMT = 0o170_000
PERM_DIR = 0o0755
PERM_EXEC = 0o0755

# LC-2-b: glibc dlopen 广度的八个共享对象。x86_64 loader 默认搜索 /lib64，
# aarch64 loader 默认搜索 /lib；两套条目按架构互斥收录（见 collect_entries）。
LC2B_GLIBC_LIBS = (
    "libdlglobal.so",
    "libdlconsumer.so",
    "libdlctor_dep.so",
    "libdlctor.so",
    "libdltls.so",
    "libdlmissing.so",
    "libdlmutuala.so",
    "libdlmutualb.so",
)

# LC-2-d: glibc 默认库路径上的真实 libm/libz 与多级 NEEDED / 路径判别库。
# 两架构默认搜索目录不同（x86_64 /lib64，aarch64 /lib），按架构互斥收录。
LC2D_GLIBC_DEFAULT_LIBS = (
    "libm.so.6",
    "libz.so.1",
    "liblc2d_leaf.so",
    "liblc2d_mid.so",
    "liblc2d_top.so",
    "liblc2d_route.so",
)

# LC-2-c: 发行版 coreutils/bash/python3 的 Debian 闭包依赖库（7 个）。
# libc/loader/libm/libz 复用上面既有条目；本组按架构落在 loader 默认库目录。
LC2C_GLIBC_EXTRA_LIBS = (
    "libselinux.so.1",
    "libcap.so.2",
    "libacl.so.1",
    "libattr.so.1",
    "libpcre2-8.so.0",
    "libtinfo.so.6",
    "libexpat.so.1",
)

# LC-2-c: python3.13 -c 启动与运行所需的最小 stdlib 子集（22 个 .py 源文件）。
# 与 scripts/fixtures/build_glibc_lc2c.sh 的 PY_STDLIB_FILES 保持同源。
LC2C_PY_STDLIB_FILES = (
    "collections/__init__.py",
    "copyreg.py",
    "encodings/aliases.py",
    "encodings/__init__.py",
    "encodings/utf_8.py",
    "enum.py",
    "functools.py",
    "json/decoder.py",
    "json/encoder.py",
    "json/__init__.py",
    "json/scanner.py",
    "keyword.py",
    "linecache.py",
    "operator.py",
    "os.py",
    "reprlib.py",
    "re/_casefix.py",
    "re/_compiler.py",
    "re/_constants.py",
    "re/__init__.py",
    "re/_parser.py",
    "types.py",
)

# 归档布局: (条目名, 类型, 源文件名). 顺序即归档内顺序, 固定以保证确定性.
# 目录条目的源文件名为空串; 文件的源文件名缺失即跳过 (两架构产物集不同),
# 唯 `init` 必需 —— 它是 PID 1 的载体, 缺了整条 initramfs 启动路径无意义.
ARCHIVE_LAYOUT: tuple[tuple[str, str, str], ...] = (
    (".", "dir", ""),
    ("init", "file", "init.bin"),
    # 生产 `dev_mount()` 的挂载点; 引导根必须自带 `/dev` (Linux initramfs 同构).
    # 有盘时磁盘根另有 installer 建的 `/dev`, mkdir EEXIST 复用. 放在 init 之后:
    # 生成器自测钉住「根条目 . 在前、init 紧随」(PID 1 载体优先解析).
    ("dev", "dir", ""),
    # LC-2-d: glibc loader 的 /etc/ld.so.cache；由 build_glibc_search.sh
    # 按目标架构 ldconfig 生成，只登记 /opt/lc2d/cachelib 的 cache 库.
    ("etc", "dir", ""),
    ("etc/ld.so.cache", "file", "ld.so.cache"),
    # RF-3: 最小启动树补齐 FHS 常见运行时目录; 安装后目标根的其余标准目录
    # 由 RF-4 安装器建立, 这里只放引导期实际需要的空挂载点/包目录.
    ("run", "dir", ""),
    ("var", "dir", ""),
    ("var/log", "dir", ""),
    ("var/tmp", "dir", ""),
    # RF-3: 测试专属载荷统一收拢到 /opt/edgine-test/{bin,share}, 不再混入 /bin.
    # /opt 属 FHS 附加应用包区域; 目录条目先于所有子文件, 保持固定归档顺序.
    ("opt", "dir", ""),
    ("opt/edgine-test", "dir", ""),
    ("opt/edgine-test/bin", "dir", ""),
    ("opt/edgine-test/share", "dir", ""),
    # B-05: 系统级基准数据文件。仅 bench 腿在重打 cpio 前创建 4 MiB
    # `bench.dat`；普通构建缺失即跳过。放在大目录之前，避免尾段安装回归
    # 把基准载体误判成安装失败。
    ("opt/edgine-test/share/bench.dat", "file", "bench.dat"),
    ("bin", "dir", ""),
    # LC-2-c: 发行版 glibc 小型用户态程序（coreutils 五件直接 exec；
    # bash/python 主 ELF 超过 1 MiB 可加载前缀预算，由探针显式经 loader 启动）.
    ("opt/edgine-test/bin/ls", "file", "lc2c/bin/ls"),
    ("opt/edgine-test/bin/cat", "file", "lc2c/bin/cat"),
    ("opt/edgine-test/bin/cp", "file", "lc2c/bin/cp"),
    ("opt/edgine-test/bin/mv", "file", "lc2c/bin/mv"),
    ("opt/edgine-test/bin/rm", "file", "lc2c/bin/rm"),
    ("opt/edgine-test/bin/bash", "file", "lc2c/bin/bash"),
    # D3 乙: 测试 init 独立 crate; 只有 `--selftest-payload` 打包才收录, 生产镜像
    # 不带测试二进制. 生产 `/init` 见到 `opt/edgine-test/share/selftest` 时 execve 到本条目.
    ("opt/edgine-test/bin/init-test", "file", "init-test.bin"),
    # B-04.2: 完成中断唤醒探针标记。只有 `x86_64_ahci_qd_boot_test.sh wake`
    # 在重打 cpio 前创建该零字节文件；普通构建缺失即跳过，init 的 file_present
    # 守卫保证不执行。放在归档前部，避开大文件落盘回归对尾段的干扰。
    ("opt/edgine-test/share/ahci-wake", "file", "ahci-wake.flag"),
    # B-05: 基准探针标记；只有 bench 腿创建，普通启动缺失即跳过。
    ("opt/edgine-test/share/blk-bench", "file", "blk-bench.flag"),
    # P1: 真实用户态 VT/tty 探针标记。只由 scripts/qemu_vt_test.sh 在重打 cpio
    # 前创建；普通启动缺失即跳过，init 不挂测试专用 devfs。
    ("opt/edgine-test/share/vt-ioctl", "file", "vt-ioctl.flag"),
    # 档 B: 键盘 → 输入环 → read(0) 端到端探针标记。只由 scripts/qemu_vt_test.sh
    # 在重打 cpio 前创建；普通启动缺失即跳过，init 不会阻塞等键。
    ("opt/edgine-test/share/kbd-in", "file", "kbd-in.flag"),
    ("opt/edgine-test/share/jc", "file", "jc.flag"),
    ("opt/edgine-test/share/js", "file", "js.flag"),
    ("opt/edgine-test/share/ct", "file", "ct.flag"),
    # GFX-1: evdev 输入探针标记。只由 scripts/qemu_input_test.sh 在重打 cpio
    # 前创建；普通启动缺失即跳过，不进入出货镜像.
    ("opt/edgine-test/share/input-evdev", "file", "input-evdev.flag"),
    # GFX-2: DRM/KMS legacy 探针标记。只由 scripts/qemu_drm_test.sh /
    # qemu_drm_a64_test.sh 在重打 cpio 前创建；普通启动缺失即跳过，不进入出货镜像.
    ("opt/edgine-test/share/gfx-drm", "file", "gfx-drm.flag"),
    # GFX-4: UDS SCM_RIGHTS + memfd 共享缓冲双进程探针标记。只由
    # scripts/qemu_gfx_shm_test.sh 在重打 cpio 前创建；普通启动缺失即跳过.
    ("opt/edgine-test/share/gfx-shm", "file", "gfx-shm.flag"),
    # GFX-5: 最小 DRM/KMS UAPI 探针与 panic 抢占场景标记。只由
    # scripts/qemu_gfx_probe_test.sh 在重打 cpio 前创建；普通启动缺失即跳过.
    ("opt/edgine-test/share/gfx-uapi", "file", "gfx-uapi.flag"),
    ("opt/edgine-test/share/gfx-panic", "file", "gfx-panic.flag"),
    ("opt/edgine-test/bin/gfx-probe", "file", "gfx-probe.bin"),
    # BPF-7: 用户态 BPF 全链路探针标记。只由 scripts/qemu_bpf_probe_test.sh
    # 在重打 cpio 前创建；普通启动缺失即跳过.
    ("opt/edgine-test/share/bpf-probe", "file", "bpf-probe.flag"),
    ("bin/eash", "file", "eash.bin"),
    ("opt/edgine-test/bin/proctest", "file", "proctest.bin"),
    ("opt/edgine-test/bin/exectest", "file", "exectest.bin"),
    ("bin/install", "file", "install.bin"),
    ("bin/fbterm", "file", "fbterm.bin"),
    ("bin/httpsrv", "file", "httpsrv.bin"),
    # D4 零嵌入 / P4: 用户态 wasmi 运行时恒入归档, exec 的 `\0asm` 派发唯一目标.
    ("bin/wasmrun", "file", "wasmrun.bin"),
    ("opt/edgine-test/share/hello.wasm", "file", "hello.wasm"),
    # P1 wasmi stdio demo 载荷 (wasi-sdk 真产物, 见 scripts/make_wasi_demo.py);
    # 最小 WASI 子集 (fd_write + proc_exit), 由 P1 wasmi 腿消费.
    ("opt/edgine-test/share/hello_wasi.wasm", "file", "hello_wasi.wasm"),
    # P3 WASI 覆盖探针 (wasi-sdk 真产物, 见 scripts/make_wasi_p3_probe.py); 覆盖
    # P2 未在真机载荷跑过的 fd_allocate/fd_advise/fd_renumber/fd_dup/
    # path_filestat_set_times/fd_prestat_* 与错误分支. 缺失即跳过.
    ("opt/edgine-test/share/wasi_p3.wasm", "file", "wasi_p3.wasm"),
    # D5/D6 动态 musl 验收: 主程序 + 解释器 + libc 副本 (Alpine 中 libc 是 loader
    # 的符号链接, cpio 解析器不支持符号链接, 故给两份相同字节). 两架构的 loader/libc
    # 条目并列登记; 当前架构未构建的源文件由 collect_entries 跳过.
    ("opt/edgine-test/bin/dyntest", "file", "dyntest.bin"),
    # D6 失败路径: 合法 ELF 头 + 一条指向不存在解释器的 PT_INTERP；内核应在
    # 读解释器阶段返回 ENOENT，不得 panic 或静默执行旧映像.
    ("opt/edgine-test/bin/dyntest_nointerp", "file", "dyntest_nointerp.bin"),
    # D6 扩展失败路径：相对 PT_INTERP（内核应 ENOEXEC）。
    ("opt/edgine-test/bin/dyntest_badfmt", "file", "dyntest_badfmt.bin"),
    # LC-1-a: 真实 musl 动态 pthread 探针 (create/join/TLS/mutex/detach/栈边界).
    ("opt/edgine-test/bin/musl_pthread", "file", "musl_pthread.bin"),
    # LC-1-b: 真实 musl dlopen 主程序与固定路径 /lib/libdlprobe.so 的共享对象.
    ("opt/edgine-test/bin/musl_dlopen", "file", "musl_dlopen.bin"),
    ("lib/libdlprobe.so", "file", "libdlprobe-musl.so"),
    # LC-1-c: 真实 busybox applet 组与独立 Lua 解释器.
    ("opt/edgine-test/bin/busybox", "file", "busybox.bin"),
    ("opt/edgine-test/bin/lua", "file", "lua.bin"),
    # LC-1-d: 多级 NEEDED 链（主程序 → /lib/libone.so → /usr/lib/libtwo.so）
    # 与 LD_LIBRARY_PATH 覆盖副本（/opt/lc1d/override）。
    ("opt/edgine-test/bin/musl_chain", "file", "musl_chain.bin"),
    ("lib/libone.so", "file", "libone-musl.so"),
    ("usr/lib/libtwo.so", "file", "libtwo-musl.so"),
    ("opt/lc1d/override/libone.so", "file", "libone-override-musl.so"),
    ("opt/lc1d/override/libtwo.so", "file", "libtwo-override-musl.so"),
    # D7 G0/G1/G2/G3/G4: 真实 glibc 动态 true/hello/启动 syscall/时间路径/pthread 探针 +
    # 上游 ld-linux/libc（x86_64 专用；源缺失跳过）.
    ("opt/edgine-test/bin/glibc_true", "file", "glibc_true.bin"),
    ("opt/edgine-test/bin/glibc_hello", "file", "glibc_hello.bin"),
    ("opt/edgine-test/bin/glibc_g2", "file", "glibc_g2.bin"),
    ("opt/edgine-test/bin/glibc_time", "file", "glibc_time.bin"),
    ("opt/edgine-test/bin/glibc_pthread", "file", "glibc_pthread.bin"),
    ("opt/edgine-test/bin/glibc_clone3", "file", "glibc_clone3.bin"),
    ("opt/edgine-test/bin/glibc_dlopen", "file", "glibc_dlopen.bin"),
    # LC-2-a: 静态 glibc 探针（无 PT_INTERP/PT_DYNAMIC，验证 TLS/brk/stdio/getrandom）.
    ("opt/edgine-test/bin/glibc_static", "file", "glibc_static.bin"),
    # LC-2-d: 默认路径/libm+libz/多级 NEEDED/RUNPATH/RPATH/cache 探针.
    ("opt/edgine-test/bin/glibc_search", "file", "glibc_search.bin"),
    ("opt/edgine-test/bin/glibc_runpath", "file", "glibc_runpath.bin"),
    ("opt/edgine-test/bin/glibc_rpath", "file", "glibc_rpath.bin"),
    ("opt/edgine-test/bin/glibc_cache", "file", "glibc_cache.bin"),
    ("lib", "dir", ""),
    ("usr", "dir", ""),
    ("usr/bin", "dir", ""),
    ("usr/lib", "dir", ""),
    ("usr/share", "dir", ""),
    # LC-2-c: Python 3.13 解释器与最小 stdlib 目录树.
    ("usr/bin/python3.13", "file", "lc2c/usr/bin/python3.13"),
    ("usr/lib/python3.13", "dir", ""),
    ("usr/lib/python3.13/collections", "dir", ""),
    ("usr/lib/python3.13/encodings", "dir", ""),
    ("usr/lib/python3.13/json", "dir", ""),
    ("usr/lib/python3.13/re", "dir", ""),
    ("usr/lib/python3.13/lib-dynload", "dir", ""),
    *(
        (f"usr/lib/python3.13/{rel}", "file", f"lc2c/usr/lib/python3.13/{rel}")
        for rel in LC2C_PY_STDLIB_FILES
    ),
    ("opt/lc1d", "dir", ""),
    ("opt/lc1d/override", "dir", ""),
    ("opt/lc2d", "dir", ""),
    ("opt/lc2d/cachelib", "dir", ""),
    ("opt/lc2d/runpath", "dir", ""),
    ("opt/lc2d/override", "dir", ""),
    ("lib/ld-musl-x86_64.so.1", "file", "ld-musl-x86_64.so.1"),
    ("lib/libc.musl-x86_64.so.1", "file", "libc.musl-x86_64.so.1"),
    ("lib/ld-musl-aarch64.so.1", "file", "ld-musl-aarch64.so.1"),
    ("lib/libc.musl-aarch64.so.1", "file", "libc.musl-aarch64.so.1"),
    # glibc 的 PT_INTERP 是 /lib64/ld-linux-x86-64.so.2；loader 默认搜索 /lib64.
    ("lib64", "dir", ""),
    ("lib64/ld-linux-x86-64.so.2", "file", "ld-linux-x86-64.so.2"),
    ("lib64/libc.so.6", "file", "libc.so.6"),
    # D7 A1: aarch64 glibc 的 PT_INTERP 是 /lib/ld-linux-aarch64.so.1，
    # libc 同放 /lib；collect_entries 按架构跳过另一套条目.
    ("lib/ld-linux-aarch64.so.1", "file", "ld-linux-aarch64.so.1"),
    ("lib/libc.so.6", "file", "libc.so.6"),
    # D7 L1: dlopen 探针的第二个共享对象；绝对路径 /lib64/libdlprobe.so.
    ("lib64/libdlprobe.so", "file", "libdlprobe.so"),
    # LC-2-b: glibc dlopen 广度共享对象；x86_64 放 loader 默认搜索路径 /lib64.
    ("lib64/libdlglobal.so", "file", "libdlglobal.so"),
    ("lib64/libdlconsumer.so", "file", "libdlconsumer.so"),
    ("lib64/libdlctor_dep.so", "file", "libdlctor_dep.so"),
    ("lib64/libdlctor.so", "file", "libdlctor.so"),
    ("lib64/libdltls.so", "file", "libdltls.so"),
    ("lib64/libdlmissing.so", "file", "libdlmissing.so"),
    ("lib64/libdlmutuala.so", "file", "libdlmutuala.so"),
    ("lib64/libdlmutualb.so", "file", "libdlmutualb.so"),
    # LC-2-b: aarch64 loader 默认搜索 /lib，依赖对象也必须同在此目录.
    ("lib/libdlglobal.so", "file", "libdlglobal.so"),
    ("lib/libdlconsumer.so", "file", "libdlconsumer.so"),
    ("lib/libdlctor_dep.so", "file", "libdlctor_dep.so"),
    ("lib/libdlctor.so", "file", "libdlctor.so"),
    ("lib/libdltls.so", "file", "libdltls.so"),
    ("lib/libdlmissing.so", "file", "libdlmissing.so"),
    ("lib/libdlmutuala.so", "file", "libdlmutuala.so"),
    ("lib/libdlmutualb.so", "file", "libdlmutualb.so"),
    # LC-2-d: x86_64 默认路径上的真实 libm/libz 与多级 NEEDED / 判别库.
    ("lib64/libm.so.6", "file", "libm.so.6"),
    ("lib64/libz.so.1", "file", "libz.so.1"),
    ("lib64/liblc2d_leaf.so", "file", "liblc2d_leaf.so"),
    ("lib64/liblc2d_mid.so", "file", "liblc2d_mid.so"),
    ("lib64/liblc2d_top.so", "file", "liblc2d_top.so"),
    ("lib64/liblc2d_route.so", "file", "liblc2d_route.so"),
    # LC-2-d: aarch64 默认路径 /lib 的同组库.
    ("lib/libm.so.6", "file", "libm.so.6"),
    ("lib/libz.so.1", "file", "libz.so.1"),
    ("lib/liblc2d_leaf.so", "file", "liblc2d_leaf.so"),
    ("lib/liblc2d_mid.so", "file", "liblc2d_mid.so"),
    ("lib/liblc2d_top.so", "file", "liblc2d_top.so"),
    ("lib/liblc2d_route.so", "file", "liblc2d_route.so"),
    # LC-2-d: 非默认路径的三份判别副本；cache 库只放 cachelib 并登记 cache.
    ("opt/lc2d/cachelib/liblc2d_cache.so", "file", "liblc2d_cache.so"),
    ("opt/lc2d/runpath/liblc2d_route.so", "file", "liblc2d_route_runpath.so"),
    ("opt/lc2d/override/liblc2d_route.so", "file", "liblc2d_route_override.so"),
    # LC-2-c: coreutils/bash/python 的 7 个 Debian 闭包依赖库；
    # x86_64 落 /lib64，aarch64 落 /lib（另一组源缺失即跳过）.
    *(
        (f"lib64/{lib}", "file", f"lc2c/lib64/{lib}")
        for lib in LC2C_GLIBC_EXTRA_LIBS
    ),
    *(
        (f"lib/{lib}", "file", f"lc2c/lib/{lib}")
        for lib in LC2C_GLIBC_EXTRA_LIBS
    ),
)
# 必需条目 (源文件缺失即失败)
REQUIRED_SRC = "init.bin"


def align4(n: int) -> int:
    """向上取整到 4 字节 (与内核 `align4` 同式)."""
    return (n + 3) & ~3


def _hex(value: int) -> str:
    return f"{value & 0xFFFF_FFFF:08X}"


def build_entry(name: str, mode: int, data: bytes, ino: int) -> bytes:
    """编码一个 cpio newc 条目 (名字与其后对齐填充、数据与其后填充)."""
    name_bytes = name.encode("utf-8") + b"\x00"
    namesize = len(name_bytes)
    fields = {
        "ino": ino,
        "mode": mode,
        "uid": 0,
        "gid": 0,
        "nlink": 2 if (mode & S_IFMT) == S_IFDIR else 1,
        "mtime": 0,
        "filesize": len(data),
        "devmajor": 0,
        "devminor": 0,
        "rdevmajor": 0,
        "rdevminor": 0,
        "namesize": namesize,
        "check": 0,
    }
    header = "070701" + "".join(_hex(fields[f]) for f in FIELD_ORDER)
    assert len(header) == HEADER_SIZE, f"头部长度非 110: {len(header)}"
    out = bytearray(header.encode("ascii"))
    out += name_bytes
    out += b"\x00" * (align4(HEADER_SIZE + namesize) - (HEADER_SIZE + namesize))
    out += data
    out += b"\x00" * (align4(len(data)) - len(data))
    return bytes(out)


def build_archive(entries: list[tuple[str, int, bytes]]) -> bytes:
    """按条目列表 (去前缀名, mode, 数据) 生成完整归档 (含 `./` 前缀与 TRAILER)."""
    out = bytearray()
    for idx, (name, mode, data) in enumerate(entries, start=1):
        out += build_entry(f"./{name}", mode, data, idx)
    out += build_entry(TRAILER_NAME, 0, b"", 0)
    return bytes(out)


def iter_entries(blob: bytes) -> list[tuple[str, int, bytes]]:
    """按内核解析器的同一套规则重解析归档 (自测用): 返回 (去 `./` 前缀名, mode, 数据)."""

    def parse_hex(field: bytes) -> int:
        return int(field.decode("ascii"), 16)

    entries: list[tuple[str, int, bytes]] = []
    offset = 0
    while offset + HEADER_SIZE <= len(blob):
        if blob[offset : offset + 6] != b"070701":
            break
        mode = parse_hex(blob[offset + 14 : offset + 22])
        filesize = parse_hex(blob[offset + 54 : offset + 62])
        namesize = parse_hex(blob[offset + 94 : offset + 102])
        name_start = offset + HEADER_SIZE
        raw_name = blob[name_start : name_start + namesize]
        name = raw_name.rstrip(b"\x00").decode("utf-8")
        if name == TRAILER_NAME:
            break
        data_start = align4(name_start + namesize)
        data = blob[data_start : data_start + filesize]
        assert len(data) == filesize, f"{name}: 数据长度不足 {filesize}"
        entries.append((name.removeprefix("./"), mode, data))
        offset = align4(data_start + filesize)
    return entries


# 生产 initramfs 最小启动树: 只收录 FHS 最小目录骨架与五个生产入口 + PID 1.
# 其余 ARCHIVE_LAYOUT 条目全部属于动态链接/兼容性/功能自测载荷, 只能随
# `--selftest-payload` 打包; 生产镜像不再把 /opt/lc*、Python stdlib、/lib*
# 夹具或 /etc/ld.so.cache 当成"常驻例外".
PRODUCTION_DIRS = frozenset({
    ".", "bin", "dev", "etc", "lib", "lib64", "opt", "run", "usr", "usr/bin",
    "usr/lib", "usr/share", "var", "var/log", "var/tmp",
})
PRODUCTION_FILES = frozenset({
    "init", "bin/eash", "bin/install", "bin/fbterm", "bin/httpsrv", "bin/wasmrun",
})

# 安装介质独立布局:
# 根 `/init` 是安装器本身 (install.bin), 目标根文件放在 `/payload/rootfs/`,
# 清单 `/payload/manifest` 记录每个目标文件的大小与 CRC-32; `/boot/esp` 是
# 目标系统 ESP 源树 (目标 UKI/BLS), 由内核 boot_install 写入目标 FAT32 ESP.
TARGET_ROOTFS_FILES: dict[str, str] = {
    "init": "init.bin",
    "bin/eash": "eash.bin",
    "bin/fbterm": "fbterm.bin",
    "bin/httpsrv": "httpsrv.bin",
    "bin/wasmrun": "wasmrun.bin",
    "boot/kernel.bin": "boot/kernel.bin",
}

INSTALL_TARGET_EXTRA_DIRS = frozenset({
    "boot", "boot/efi", "boot/esp", "etc/edgine", "home", "lib/modules",
    "media", "mnt", "proc", "root", "sbin", "srv", "sys", "tmp", "usr/sbin",
    "usr/share/backgrounds", "usr/share/fonts", "usr/share/icons",
    "usr/share/themes", "var/cache", "var/lib", "var/lib/edgine",
})

INSTALL_ROOT_LAYOUT: tuple[str, ...] = (
    ".", "dev", "proc", "mnt", "boot", "boot/esp", "boot/esp/EFI",
    "boot/esp/EFI/BOOT", "boot/esp/EFI/Linux", "boot/esp/loader",
    "boot/esp/loader/entries", "payload", "payload/rootfs",
)


def install_target_dirs() -> list[str]:
    dirs = (set(PRODUCTION_DIRS) - {"."}) | INSTALL_TARGET_EXTRA_DIRS
    return sorted(dirs)


def install_media_entries(src_dir: Path, arch: str) -> list[tuple[str, int, bytes]]:
    """构建独立安装介质归档条目: 安装器 + 目标根载荷 + 清单 + 目标 ESP 树."""
    if arch == "x86_64":
        boot_path = "boot/esp/EFI/BOOT/BOOTX64.EFI"
    elif arch == "aarch64":
        boot_path = "boot/esp/EFI/BOOT/BOOTAA64.EFI"
    else:
        raise ValueError(f"unsupported arch: {arch}")

    required = [
        "install.bin",
        "init.bin",
        "eash.bin",
        "fbterm.bin",
        "httpsrv.bin",
        "wasmrun.bin",
        "boot/kernel.bin",
        "boot/esp/EFI/Linux/edgine.efi",
        "boot/esp/loader/entries/edgine.conf",
        boot_path,
    ]
    for rel in required:
        if not (src_dir / rel).is_file():
            raise FileNotFoundError(f"安装介质必需产物缺失: {src_dir / rel}")

    target_dirs = install_target_dirs()
    entries: list[tuple[str, int, bytes]] = []
    for d in sorted(set(INSTALL_ROOT_LAYOUT) | {f"payload/rootfs/{x}" for x in target_dirs}):
        entries.append((d, S_IFDIR | PERM_DIR, b""))

    def add_file(name: str, src_rel: str) -> bytes:
        data = (src_dir / src_rel).read_bytes()
        entries.append((name, S_IFREG | PERM_EXEC, data))
        return data

    add_file("init", "install.bin")
    # 根 /boot/esp 为目标系统引导树; boot_install 只读这些固定路径.
    for rel in (
        "boot/esp/EFI/Linux/edgine.efi",
        "boot/esp/loader/entries/edgine.conf",
        boot_path,
    ):
        add_file(rel, rel)
    # 兼容既有契约: 安装介质根仍保留 /boot/kernel.bin 供检查, 目标根另有副本.
    add_file("boot/kernel.bin", "boot/kernel.bin")

    manifest = ["# edgine installer payload v1"]
    for d in target_dirs:
        manifest.append(f"D {d}")
    for dst in sorted(TARGET_ROOTFS_FILES):
        data = (src_dir / TARGET_ROOTFS_FILES[dst]).read_bytes()
        entries.append((f"payload/rootfs/{dst}", S_IFREG | PERM_EXEC, data))
        crc = zlib.crc32(data) & 0xFFFF_FFFF
        manifest.append(f"F {dst} {len(data)} {crc:08x}")
    manifest_bytes = ("\n".join(manifest) + "\n").encode("utf-8")
    entries.append(("payload/manifest", S_IFREG | 0o644, manifest_bytes))
    return entries


def collect_entries(
    src_dir: Path,
    arch: str = "x86_64",
    selftest_payload: bool = False,
    install_media: bool = False,
) -> list[tuple[str, int, bytes]]:
    """按固定布局读产物; `init.bin` 缺失即报错, 其余缺失即跳过.

    `selftest_payload=True` 收录所有测试/动态链接夹具并追加零字节标记
    `opt/edgine-test/share/selftest`; 默认生产打包只收录最小启动树
    (`PRODUCTION_DIRS` + `PRODUCTION_FILES`), 不把测试载荷带进产品镜像.
    `install_media=True` 额外要求并打包 `/boot/kernel.bin` 与 `/boot/esp`
    标准 ESP 文件树, 供安装器实际写入目标 ESP. 标记刻意不做成源文件:
    是否注入只由打包命令决定, 默认 `make` 永远不会带上它.
    """
    entries: list[tuple[str, int, bytes]] = []
    skipped: list[str] = []
    other_arch_paths = {
        "x86_64": {"lib/ld-linux-aarch64.so.1", "lib/libc.so.6"}
        | {f"lib/{name}" for name in LC2B_GLIBC_LIBS}
        | {f"lib/{name}" for name in LC2D_GLIBC_DEFAULT_LIBS}
        | {f"lib/{name}" for name in LC2C_GLIBC_EXTRA_LIBS},
        "aarch64": {"lib64/ld-linux-x86-64.so.2", "lib64/libc.so.6"}
        | {f"lib64/{name}" for name in LC2B_GLIBC_LIBS}
        | {f"lib64/{name}" for name in LC2D_GLIBC_DEFAULT_LIBS}
        | {f"lib64/{name}" for name in LC2C_GLIBC_EXTRA_LIBS},
    }
    if install_media:
        entries.extend(install_media_entries(src_dir, arch))
        if selftest_payload:
            entries.append(("opt/edgine-test/share/selftest", S_IFREG | PERM_EXEC, b""))
        return entries
    layout: list[tuple[str, str, str]] = list(ARCHIVE_LAYOUT)
    for name, kind, src in layout:
        if name in other_arch_paths.get(arch, set()):
            continue
        if not selftest_payload:
            if kind == "dir" and name not in PRODUCTION_DIRS:
                continue
            if kind == "file" and name not in PRODUCTION_FILES:
                continue
        if kind == "dir":
            entries.append((name, S_IFDIR | PERM_DIR, b""))
            continue
        path = src_dir / src
        if not path.is_file():
            if src == REQUIRED_SRC:
                raise FileNotFoundError(
                    f"必需产物缺失: {path} (先运行 `make ARCH=<arch> user` 生成用户态 ELF)"
                )
            skipped.append(name)
            continue
        entries.append((name, S_IFREG | PERM_EXEC, path.read_bytes()))
    if selftest_payload:
        entries.append(("opt/edgine-test/share/selftest", S_IFREG | PERM_EXEC, b""))
    for name in skipped:
        print(f"[cpio] 跳过缺失产物: {name}")
    return entries


def write_cpio(
    src_dir: Path,
    out_path: Path,
    arch: str = "x86_64",
    selftest_payload: bool = False,
    install_media: bool = False,
) -> int:
    """生成归档并落盘, 返回写出的条目数."""
    blob = build_archive(collect_entries(src_dir, arch, selftest_payload, install_media))
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(blob)
    print(f"[cpio] 写出 {out_path}: {len(blob)} 字节 (源目录 {src_dir})")
    return len(blob)


def self_test() -> int:
    """校验对齐规则、写-读往返、确定性与必需项失败路径. 全部通过返回 0."""
    failures: list[str] = []

    def check(cond: bool, msg: str) -> None:
        if not cond:
            failures.append(msg)

    check(align4(0) == 0 and align4(1) == 4 and align4(3) == 4, "align4 基本式")
    check(align4(HEADER_SIZE) == 112 and align4(111) == 112, "align4 跨界")

    fake = [
        ("init", S_IFREG | PERM_EXEC, b"\x7fELF" + bytes(range(256))),
        ("bin", S_IFDIR | PERM_DIR, b""),
        ("bin/eash", S_IFREG | PERM_EXEC, b"small"),
        # 非 4 倍数长度: 验数据段填充
        ("bin/odd", S_IFREG | PERM_EXEC, b"1234567"),
    ]
    blob = build_archive(fake)
    check(len(blob) % 4 == 0, "归档整体 4 字节对齐")
    parsed = iter_entries(blob)
    check([n for n, _, _ in parsed] == [n for n, _, _ in fake], f"条目名序列: {parsed}")
    check([d for _, _, d in parsed] == [d for _, _, d in fake], "条目数据逐字节往返一致")
    check([m for _, m, _ in parsed] == [m for _, m, _ in fake], "条目 mode 往返一致")
    # 内核解析器按 `mode & 0o170000` 分派类型, 故类型位必须原样可读回
    check(parsed[1][1] & S_IFMT == S_IFDIR, "目录类型位可读回")
    check(parsed[0][1] & S_IFMT == S_IFREG, "常规文件类型位可读回")

    # 名字长度决定头后填充量: 逐一构造 1..12 字节名字, 断言解析器仍能对齐前进
    for ln in range(1, 13):
        got = iter_entries(build_archive([("a" * ln, S_IFREG | PERM_EXEC, b"")]))
        check(len(got) == 1 and got[0][0] == "a" * ln, f"名字长度 {ln} 往返")

    check(build_archive(fake) == blob, "同输入两次写出字节一致 (确定性)")
    check(
        blob[-TRAILER_BYTES:-TRAILER_BYTES + 6] == b"070701",
        "TRAILER 条目落在末尾且头部对齐",
    )
    # TRAILER 条目 124 字节: 头 110 + 名字含 NUL 11 + 填充 3 ⇒ 名字起于倒数第 14 字节
    check(
        blob[-(TRAILER_BYTES - HEADER_SIZE) : -4] == b"TRAILER!!!",
        "TRAILER 名字段位置符合内核取数偏移",
    )

    with tempfile.TemporaryDirectory() as td:
        empty = Path(td)
        try:
            collect_entries(empty)
            failures.append("init.bin 缺失时 collect_entries 未报错")
        except FileNotFoundError:
            pass
        (empty / "init.bin").write_bytes(b"\x7fELF init")
        names = [n for n, _, _ in collect_entries(empty)]
        check(names[0] == "." and names[1] == "init", f"根目录条目先于 init: {names}")
        check("bin" in names and "bin/eash" not in names, "嵌套目录条目在、缺失产物跳过")
        for d in (
            "run",
            "var",
            "var/log",
            "var/tmp",
            "opt",
            "usr/share",
        ):
            check(d in names, f"最小启动树缺少 FHS 目录条目: {d}")
        check(
            "opt/edgine-test" not in names
            and "opt/lc1d" not in names
            and "opt/lc2d" not in names
            and "usr/bin/python3.13" not in names
            and "etc/ld.so.cache" not in names,
            "生产打包仍包含测试/动态链接夹具条目",
        )
        layout_bin = {n for n, _, _ in ARCHIVE_LAYOUT if n.startswith("bin/")}
        check(
            layout_bin
            == {"bin/eash", "bin/install", "bin/fbterm", "bin/httpsrv", "bin/wasmrun"},
            f"测试载荷不得混入 /bin: {sorted(layout_bin)}",
        )
        check("opt/edgine-test/bin/init-test" not in names, "默认打包不含测试 init")
        # 测试 init 即使源产物在场, 也只有 --selftest-payload 才收录.
        (empty / "init-test.bin").write_bytes(b"\x7fELF init-test")
        check(
            "opt/edgine-test/bin/init-test" not in [n for n, _, _ in collect_entries(empty)],
            "源产物在场但默认打包仍跳过测试 init",
        )
        test_names = [n for n, _, _ in collect_entries(empty, selftest_payload=True)]
        check(
            "opt/edgine-test/bin/init-test" in test_names
            and "opt/edgine-test/share/selftest" in test_names
            and "opt/edgine-test" in test_names
            and "opt/lc1d" in test_names
            and "opt/lc2d" in test_names
            and "usr/lib/python3.13" in test_names,
            "测试打包收录完整夹具与 selftest 标记",
        )
        rt = dict((n, d) for n, _, d in iter_entries(build_archive(collect_entries(empty))))
        check(rt.get("init") == b"\x7fELF init", "产物字节经归档写-读往返一致")

    if failures:
        for f in failures:
            print(f"[cpio] 自测失败: {f}", file=sys.stderr)
        return 1
    print(f"[cpio] 自测通过 ({len(fake)} 条目写-读往返 + 确定性 + 失败路径)")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="生成 initramfs cpio (newc) 归档")
    parser.add_argument("--arch", default="x86_64", choices=("x86_64", "aarch64"))
    parser.add_argument("--src", default="", help="用户态产物目录 (默认 other/build/<arch>/user)")
    parser.add_argument("--out", default="", help="输出路径 (默认 <src>/initramfs.cpio)")
    parser.add_argument("--self-test", action="store_true", help="跑生成器自测并退出")
    parser.add_argument(
        "--selftest-payload",
        action="store_true",
        help="收录全部测试夹具并注入 opt/edgine-test/share/selftest (仅测试打包使用)",
    )
    parser.add_argument(
        "--install-media",
        action="store_true",
        help="打包安装介质: 额外要求 /boot/kernel.bin 与 /boot/esp 标准 ESP 源树",
    )
    args = parser.parse_args(argv)

    if args.self_test:
        return self_test()

    src_dir = Path(args.src) if args.src else PROJECT_ROOT / "other/build" / args.arch / "user"
    out_path = Path(args.out) if args.out else src_dir / "initramfs.cpio"
    try:
        write_cpio(src_dir, out_path, args.arch, args.selftest_payload, args.install_media)
    except FileNotFoundError as e:
        print(f"[cpio] 错误: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
