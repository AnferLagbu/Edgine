ARCH ?= x86_64

# 临时/构建产物统一收敛到 other/ 下 (.gitignore 的 other/ 规则覆盖全部).
# 单一变量源: 迁移产物根目录只需改下面几处 (LOG_DIR/ARCH_BUILD_DIR/USER_BUILD_DIR
# 均由 BUILD_DIR 派生).
# 注: 变量赋值行不可写行内注释 — GNU make 会把 `#` 前的空格并入变量值,
#     使路径中出现多余空格 (曾引发 "mixed implicit and normal rules" 致命错误).
#   BUILD_DIR       - Makefile 中间/最终产物根目录 (含跨架构共享的 log/)
#   ARCH_BUILD_DIR  - **按架构分目录**的内核产物目录 (镜像 + 中间 .o)
#   ISODIR          - GRUB ISO 暂存目录
#   REPORT_DIR      - 运行期测试日志
BUILD_DIR := other/build
ISODIR := other/isodir
# 诊断介质 (纯文本 GRUB) 的暂存目录, 与默认 ISO 分开避免互相覆盖
ISODIR_TEXT := other/isodir-text
REPORT_DIR := other/tests-reports
LOG_DIR := $(BUILD_DIR)/log
# 内核产物按架构分目录 (S-6 防线① 的同构扩展; 登记见
# docs/plan/net-e2e-tcp-echo-flakiness.md §6 P-10): kernel.bin / kernel.flat /
# kernel-aarch64.img / kernel.map / 中间 .o / stage1.bin / kernel_test.bin 全部
# 落 other/build/$(ARCH)/.
#
# 为何必须分目录 (而不是继续加检测防线): 两架构共用 other/build/kernel.bin 一条
# 路径曾同时造成三件事 ——
#   ① FP-06 审计 (反汇编 aarch64 的 kernel.bin) 在 `./ci/build.sh all` 之后必然
#     读到 x86_64 产物而 fail-closed (`all` 末位只链接主架构);
#   ② `all` 模式因此**从不链接 aarch64**, aarch64 的链接期错误 (缺 .o /
#     ld script 失配) 在全量 CI 口径下完全不可见;
#   ③ 防跨架构误用 boot.o 需要三重补丁机制 (本文件旧 arch-switch-clean +
#     $(BUILD_DIR)/log/.arch 戳记, 以及 qemu_boot_test.sh 的 sync_make_state 用
#     file(1) 反查 .o 架构后强制重建).
# 分目录后这些通道物理上不存在, 上述补丁机制整体退役 (跨架构切换不再全量
# cargo clean, 构建也不需先清上架构产物).
ARCH_BUILD_DIR := $(BUILD_DIR)/$(ARCH)
# 用户态产物按架构分目录 (S-6 防线①): 旧写法两架构共用 other/build/user/ 同一路径
# 原地覆盖, `build.sh all` 特别是以 link_kernel x86_64 结尾时, 会将 aarch64 用户态
# ELF 当作 x86_64 产物交付且全程 0 error / 0 warning / rc=0 (无任何防线可拦).
# 分目录后跨架构构建不再相互覆盖; 内核侧校验见 elf::verify::EXPECTED_E_MACHINE.
# D4 起内核零嵌入, 产物只经 boot-module cpio 交付 (scripts/boot_module.sh).
# .bin 规则一律 --strip-all: 加载器只用 PT_LOAD, 符号表纯占体积 —— 未剥离的
# wasmrun 1.2 MiB 会顶穿 exec 整文件读的 ELF_MAX_SIZE (1 MiB) 上限而 ENOEXEC.
USER_BUILD_DIR := $(BUILD_DIR)/$(ARCH)/user

ifeq ($(ARCH),aarch64)
    CC = aarch64-linux-gnu-gcc
    LD = aarch64-linux-gnu-ld
    AS = aarch64-linux-gnu-as
    OBJCOPY = aarch64-linux-gnu-objcopy
    RUST_TARGET = aarch64-unknown-none
    # 内核与用户态目标分离: 内核走 softfloat (等效 -neon, 使 EL1 零 FP/SIMD,
    # 见 docs/plan/archive/aarch64-kernel-fp-free.md); 用户态保持 +neon (用户程序可用 FP/SIMD).
    RUST_TARGET_KERNEL = aarch64-unknown-none-softfloat
    QEMU = qemu-system-aarch64
    QEMU_MACHINE = virt
    QEMU_CPU := max
    LDSCRIPT = src/kernel/privileged/link/aarch64.ld
    ASFLAGS = -march=armv8-a
    CFLAGS_BASE = -std=c11 -Wall -Wextra -nostdinc -nostdlib -fPIC -fno-stack-protector \
                  -fno-asynchronous-unwind-tables -fno-ident \
                  -Wno-builtin-declaration-mismatch
else
    CC = x86_64-linux-gnu-gcc
    LD = x86_64-linux-gnu-ld
    AS = nasm
    OBJCOPY = objcopy
    RUST_TARGET = x86_64-unknown-none
    # x86_64 无 softfloat/neon 之分, 内核与用户态共用同一目标.
    RUST_TARGET_KERNEL = x86_64-unknown-none
    QEMU = qemu-system-x86_64
    QEMU_CPU ?= qemu64
    LDSCRIPT = src/kernel/privileged/link/x86_64.ld
    ASFLAGS = -f elf64 -w-zeroing
    CFLAGS_BASE = -std=c11 -m64 -Wall -Wextra -nostdinc -nostdlib -fPIC -fno-stack-protector \
                  -fno-asynchronous-unwind-tables -fno-ident -mcmodel=medium \
                  -Wno-builtin-declaration-mismatch
endif

CFLAGS = $(CFLAGS_BASE) \
         -Isrc/kernel/privileged/lib \
         -Isrc/kernel/privileged/net -Isrc/kernel/privileged/net/arch -Isrc/kernel/privileged/net/driver

# 构建模式显式化 (方案 B): 裸机构建显式注入 build-std (src/rust/.cargo/config.toml
# 已删全局 [unstable] build-std). 避免 cwd 隐式加载 — src/rust 目录内 host-target
# 构建会触发 E0152 双 alloc 冲突 (DECISION-021 同族). 详见主计划文档 §10.
BUILD_STD_CFG := --config 'unstable.build-std=["core","compiler_builtins","alloc"]' --config 'unstable.build-std-features=["compiler-builtins-mem"]'

# 内核 cargo 构建的附加 feature 注入钩子 (默认空 → 常规构建零改变).
# 用途: feature 维构建与诊断专用 boot (P-62 的 `smp` / `preempt` / `kaslr` / `freg`
# 各自真构建、`dns-selftest` 等), 避免为一次性取证改动构建主链路. `lockdep` 自
# A-1 (2026-11-08) 起在默认 features 里, 不再需要经本钩子点亮.
# 空值时 `--features` 不出现 (make if 展开).
KERNEL_FEATURES ?=

# 内核 cargo 构建的默认 features 关闭钩子 (默认空 → 常规构建零改变).
# 唯一使用点: liveness 探针 (`scripts/qemu_liveness_probe.sh` 经 boot_module_build_nolockdep)
# —— 关 lockdep 是为降低观测开销失真, 与镜像尺寸无关. 历史上 initramfs 载体腿也用它
# 绕 K-08 (内嵌 cpio 使 x86_64 镜像末尾达 0x413000 > USER_CODE_BASE=0x400000);
# D4 零嵌入后该理由消失, 载体腿已改跑出货默认配置 (D4-e). 取值须为 1 才生效.
KERNEL_NO_DEFAULT ?=

# P-62 甲: feature 值切换必须使 RUST_LIB 失效. RUST_LIB 规则只以源文件为前置,
# 特征切换不改任何源文件 mtime ⇒ 曾经静默复用上一次的库与镜像 (实测: 默认构建
# 后 `make KERNEL_FEATURES=smp all` 直接输出「无需做任何事」).
#
# 戳记边必须是**规则级**而非解析期 (实测缺陷, 反向更危险): 原实现把
# `cmp || 重写戳记` 放进解析期的 `$(shell ...)`, 于是**任何**一次 make 调用
# (哪怕目标与构建无关, 如 `make test-host`) 都在读取 Makefile 时消费掉「值已变化」
# 这个信号 —— 随后的构建腿看到 CHANGED 为空 ⇒ 不挂戳记前置 ⇒ cargo 不重跑 ⇒
# `make KERNEL_FEATURES=lockdep all` 之后 `./ci/build.sh all` 打印 "Passed: 6 /
# Failed: 0" 而 kernel.flat 仍是 lockdep 版 (strings 探针 circular=1、字节数与
# feature 构建完全一致). 门禁的「复原默认构建」由此整条失效.
# 现改为: 戳记文件恒为 $(RUST_LIB)/kernel.bin 的前置, 由自身规则做内容比较 ——
# 内容与当前 KERNEL_FEATURES 相同则不重写 (mtime 不变 ⇒ 增量语义不变),
# 不同则重写 (mtime 变新 ⇒ 库与镜像失效). 谁先读 Makefile 不再决定要不要重编.
KERNEL_FEATURES_STAMP := $(ARCH_BUILD_DIR)/.kernel_features

# 戳记内容 = features 值 + 默认 features 关闭标记. `KERNEL_NO_DEFAULT` 为空时与纯
# features 值逐字相同 (存量调用与既有契约测试不受影响); 置 1 时多一个 `|no-default`
# 后缀, 使「同 features、不同默认面」的两次构建互不命中对方制品.
KERNEL_STAMP_CONTENT := $(KERNEL_FEATURES)$(if $(filter 1,$(KERNEL_NO_DEFAULT)),|no-default)

# 戳记规则: 内容 == 当前 KERNEL_FEATURES 则保持文件不动 (mtime 不变 ⇒ 下游增量);
# 不同 (含文件不存在) 则重写 ⇒ mtime 变新 ⇒ $(RUST_LIB) 与 kernel.bin 失效重编.
# FORCE 保证每次都做这次内容比较, 比较本身开销 = 一次 cmp.
$(KERNEL_FEATURES_STAMP): FORCE
	@mkdir -p $(ARCH_BUILD_DIR)
	@printf '%s' '$(KERNEL_STAMP_CONTENT)' | cmp -s - $@ || printf '%s' '$(KERNEL_STAMP_CONTENT)' > $@

# 显式默认目标: 上一条戳记规则是本文件里最先出现的规则, 不钉这一行则 `make` (无
# 参数) 的默认目标变成戳记本身 —— 只写戳记不构建镜像, 外部脚本的裸 `make` 会静默
# 产出陈旧制品 (与本要修的缺陷同一族, 判据 = `make -n` 首行是否打印 all 的配方).
.DEFAULT_GOAL := all

.PHONY: FORCE
FORCE:

# ============================================================================
# 网络子系统已迁移至 smoltcp (纯 Rust)
# Network stack: smoltcp (Rust)
# ============================================================================

LDFLAGS = -T $(LDSCRIPT) -nostdlib -Map=$(ARCH_BUILD_DIR)/kernel.map -z noexecstack --no-warn-rwx-segments

# D-2 前置 (x86_64 高半区化): x86 内核切 large 代码模型 (见
# src/kernel/.cargo/config.toml) 后映像体积上浮, 配合 rustflags 的
# function/data-sections 以 `--gc-sections` 回收未引用代码, 使物理映像继续低于
# `USER_CODE_BASE` (D-1 fail-closed 护栏的用户装载基址, 恒等窗不得与用户 ELF 区
# 争用同一 VA). aarch64 未开 function-sections, 不启用 (且 .image_header 需原样保留).
ifeq ($(ARCH),x86_64)
LDFLAGS += --gc-sections
endif

# ── 架构条件 QEMU 标志 ────────────────────────────────────────────────
ifeq ($(ARCH),aarch64)
    # AArch64: QEMU virt 机器，无 ISA debug-exit，无 PCI 网络
    QEMU_FLAGS := -M $(QEMU_MACHINE),gic-version=3 -cpu $(QEMU_CPU) -m 512 -no-reboot
    QEMU_NET :=
    # 内核产出统一为 arm64 Image (内嵌 Image 头, 见 link/aarch64.ld):
    # QEMU -kernel 与 U-Boot booti / 真机引导共用同一制品.
    KERNEL_IMAGE := $(ARCH_BUILD_DIR)/kernel-aarch64.img
    QEMU_KERNEL_FLAG := -kernel
else
    QEMU_FLAGS := -m 512 -no-reboot -device isa-debug-exit,iobase=0xf4,iosize=0x04
    QEMU_NET := -device e1000,netdev=n0 \
                -netdev user,id=n0,hostfwd=tcp::8080-:80,hostname=edgine
    KERNEL_IMAGE := $(ARCH_BUILD_DIR)/kernel.flat
    QEMU_KERNEL_FLAG := -kernel
endif

# ── 架构条件构建对象 ─────────────────────────────────────────────────
# 注: $(BUILD_DIR)/lib/string.o 已废弃 — string.c 已被 string.rs (Rust) 取代,
#     string 符号由 $(RUST_LIB) 通过 --whole-archive 包含。
ifeq ($(ARCH),aarch64)
    KERNEL_OBJS = $(ARCH_BUILD_DIR)/boot.o
    KERNEL_TEST_OBJS = $(ARCH_BUILD_DIR)/boot.o
else
    KERNEL_OBJS = $(ARCH_BUILD_DIR)/boot.o $(ARCH_BUILD_DIR)/entry.o $(ARCH_BUILD_DIR)/isr.o $(ARCH_BUILD_DIR)/switch.o \
                  $(ARCH_BUILD_DIR)/arch/x86_64/trampoline.o
    # 测试入口由 Rust 端 kernel_test feature (lib.rs:343 kernel_test_main) 提供,
    # 不再依赖 C 桩文件. 2026-06-24 移除 kernel_test.o / test_main.o / test_hw_stubs.o.
    KERNEL_TEST_OBJS = $(ARCH_BUILD_DIR)/boot.o $(ARCH_BUILD_DIR)/entry.o $(ARCH_BUILD_DIR)/isr.o $(ARCH_BUILD_DIR)/switch.o \
                  $(ARCH_BUILD_DIR)/arch/x86_64/trampoline.o
endif

RUST_LIB = other/target/$(RUST_TARGET_KERNEL)/release/libkernel.a
RUST_LIB_TEST = other/target/test-release/$(RUST_TARGET_KERNEL)/release/libkernel.a
RUST_LIB_CHAOS = other/target/chaos-release/$(RUST_TARGET_KERNEL)/release/libkernel.a
RUST_LIB_TEST_DEBUG = other/target/test-debug/$(RUST_TARGET_KERNEL)/test-debug/libkernel.a

RUST_USER_DIR = src/user
RUST_USER_TARGET = other/target/$(RUST_TARGET)/release

# 用户程序前置依赖: 无前置依赖时目标文件一旦存在, make 便认为已最新 → recipe 永不执行,
# 用户态源码改动长期不生效 (与 $(RUST_LIB) 同族踩坑, 见 §L204 注释).
USER_SRCS := $(shell find $(RUST_USER_DIR) -name '*.rs' -not -path '*/target/*' 2>/dev/null) \
             $(RUST_USER_DIR)/Cargo.toml $(RUST_USER_DIR)/link.x $(RUST_USER_DIR)/link_aarch64.x

USER_INIT_ELF = $(RUST_USER_TARGET)/init
# D3 乙: 测试 init 独立成 crate; 生产 init 只含启动原语 + handoff.
USER_INIT_TEST_ELF = $(RUST_USER_TARGET)/init-test
USER_SHELL_ELF = $(RUST_USER_TARGET)/eash
USER_INSTALL_ELF = $(RUST_USER_TARGET)/install
USER_FBTERM_ELF = $(RUST_USER_TARGET)/fbterm
USER_HTTPSRV_ELF = $(RUST_USER_TARGET)/httpsrv
USER_TEST_ELF = $(RUST_USER_TARGET)/proctest
USER_EXECTEST_ELF = $(RUST_USER_TARGET)/exectest
# GFX-5: 测试专用 DRM/KMS UAPI 探针 (仅 selftest 载荷打包, 不进入生产 initramfs).
USER_GFX_PROBE_ELF = $(RUST_USER_TARGET)/gfx-probe
# R3: 真重启腿载荷 (scripts/qemu_reboot_test.sh 以它为 /init 打包专用 cpio);
# 不参与出货 initramfs 归档布局, 只在 cpio 规则里作构建依赖.
USER_REBOOTTEST_ELF = $(RUST_USER_TARGET)/reboottest
# P1: 用户态 wasmi 运行时 — exec 的 `\0asm` 派发唯一目标 (P4 退役内核解释器后)
USER_WASMRUN_ELF = $(RUST_USER_TARGET)/wasmrun

# initramfs 载体归档 (K-07b): 由 scripts/make_initramfs_cpio.py 从本架构 user/*.bin
# 打包成 cpio(newc). D4 严格零嵌入后内核**不嵌**它 —— 归档由引导器作 boot-module
# 交付 (x86_64 GRUB module2 / aarch64 -initrd), 见 scripts/boot_module.sh.
# 归档恒生成, 使全部启动腿共用同一条依赖链, 不会出现"起跑才发现归档缺失".
USER_CPIO = $(USER_BUILD_DIR)/initramfs.cpio
MK_CPIO_PY = scripts/make_initramfs_cpio.py

# G6 丙: init 启动期探针载荷开关 (docs/plan/kernel-selftest-gating.md).
#   SELFTEST_PAYLOAD=1 ⇒ 归档追加零字节标记 opt/edgine-test/share/selftest, init 才跑二十多个探针;
#   默认 0 ⇒ 生产启动只剩 switch_root / dev_mount / stdio. 只有测试腿显式打开
#   (ci/audit.sh 步骤 4 统一 export), 出货构建路径不带.
# 戳记与 KERNEL_FEATURES_STAMP 同构: 值变化即让 cpio 失效, 避免开关切换后
# make 认为归档"已是最新"而回放上一形态 (测试腿会因此读到无标记载荷).
SELFTEST_PAYLOAD ?= 0
SELFTEST_STAMP = $(USER_BUILD_DIR)/.selftest-payload

$(SELFTEST_STAMP): FORCE
	@mkdir -p $(USER_BUILD_DIR)
	@printf '%s' '$(SELFTEST_PAYLOAD)' | cmp -s - $@ || printf '%s' '$(SELFTEST_PAYLOAD)' > $@
# D5/D6 动态 musl 验收 fixture: 两架构各一份真实上游解释器与 libc.
# 主载荷按架构取: x86_64 用自建动态 hello；aarch64 暂用 Alpine busybox 作为
# 外部程序证明腿 (argv 见 init 的 dyn_probe).
DYN_MUSL_FIXTURE_DIR = scripts/fixtures/dynamic-musl-$(ARCH)
USER_DYNTEST = $(USER_BUILD_DIR)/dyntest.bin
USER_DYN_BAD = $(USER_BUILD_DIR)/dyntest_nointerp.bin
USER_DYN_BADFMT = $(USER_BUILD_DIR)/dyntest_badfmt.bin
USER_MUSL_PTHREAD = $(USER_BUILD_DIR)/musl_pthread.bin
USER_MUSL_DLOPEN = $(USER_BUILD_DIR)/musl_dlopen.bin
USER_MUSL_LIBDLPROBE = $(USER_BUILD_DIR)/libdlprobe-musl.so
USER_MUSL_BUSYBOX = $(USER_BUILD_DIR)/busybox.bin
USER_MUSL_LUA = $(USER_BUILD_DIR)/lua.bin
USER_MUSL_CHAIN = $(USER_BUILD_DIR)/musl_chain.bin
USER_MUSL_LIBONE = $(USER_BUILD_DIR)/libone-musl.so
USER_MUSL_LIBTWO = $(USER_BUILD_DIR)/libtwo-musl.so
USER_MUSL_LIBONE_OVERRIDE = $(USER_BUILD_DIR)/libone-override-musl.so
USER_MUSL_LIBTWO_OVERRIDE = $(USER_BUILD_DIR)/libtwo-override-musl.so
DYN_NEG_PY = scripts/make_dyn_negative_fixture.py
ifeq ($(ARCH),x86_64)
DYN_TEST_SRC = hello_dyn
DYN_BAD_SRC = badinterp_x86_64.dat
DYN_LOADER_SRC = ld-musl-x86_64.so.1
DYN_LIBC_SRC = libc.musl-x86_64.so.1
DYN_MUSL_PTHREAD_SRC = musl_pthread
DYN_MUSL_DLOPEN_SRC = musl_dlopen
DYN_MUSL_LIBDLPROBE_SRC = libdlprobe.so
DYN_MUSL_BUSYBOX_SRC = busybox
DYN_MUSL_LUA_SRC = lua
DYN_MUSL_CHAIN_SRC = musl_chain
DYN_MUSL_LIBONE_SRC = libone.so
DYN_MUSL_LIBTWO_SRC = libtwo.so
DYN_MUSL_LIBONE_OVERRIDE_SRC = libone_override.so
DYN_MUSL_LIBTWO_OVERRIDE_SRC = libtwo_override.so
DYN_LOADER_NAME = ld-musl-x86_64.so.1
DYN_LIBC_NAME = libc.musl-x86_64.so.1
else ifeq ($(ARCH),aarch64)
DYN_TEST_SRC = busybox
DYN_BAD_SRC = badinterp_aarch64.dat
DYN_LOADER_SRC = ld-musl-aarch64.so.1
DYN_LIBC_SRC = libc.musl-aarch64.so.1
DYN_MUSL_PTHREAD_SRC = musl_pthread
DYN_MUSL_DLOPEN_SRC = musl_dlopen
DYN_MUSL_LIBDLPROBE_SRC = libdlprobe.so
DYN_MUSL_BUSYBOX_SRC = busybox
DYN_MUSL_LUA_SRC = lua
DYN_MUSL_CHAIN_SRC = musl_chain
DYN_MUSL_LIBONE_SRC = libone.so
DYN_MUSL_LIBTWO_SRC = libtwo.so
DYN_MUSL_LIBONE_OVERRIDE_SRC = libone_override.so
DYN_MUSL_LIBTWO_OVERRIDE_SRC = libtwo_override.so
DYN_LOADER_NAME = ld-musl-aarch64.so.1
DYN_LIBC_NAME = libc.musl-aarch64.so.1
else
DYN_TEST_SRC =
DYN_BAD_SRC =
DYN_LOADER_SRC =
DYN_LIBC_SRC =
DYN_MUSL_PTHREAD_SRC =
DYN_MUSL_DLOPEN_SRC =
DYN_MUSL_LIBDLPROBE_SRC =
DYN_MUSL_BUSYBOX_SRC =
DYN_MUSL_LUA_SRC =
DYN_MUSL_CHAIN_SRC =
DYN_MUSL_LIBONE_SRC =
DYN_MUSL_LIBTWO_SRC =
DYN_MUSL_LIBONE_OVERRIDE_SRC =
DYN_MUSL_LIBTWO_OVERRIDE_SRC =
DYN_LOADER_NAME =
DYN_LIBC_NAME =
endif
USER_DYN_LOADER = $(USER_BUILD_DIR)/$(DYN_LOADER_NAME)
USER_DYN_LIBC = $(USER_BUILD_DIR)/$(DYN_LIBC_NAME)
DYN_CPIO_DEPS = $(USER_DYNTEST) $(USER_DYN_BAD) $(USER_DYN_BADFMT) $(USER_DYN_LOADER) $(USER_DYN_LIBC) $(USER_MUSL_PTHREAD) $(USER_MUSL_DLOPEN) $(USER_MUSL_LIBDLPROBE) $(USER_MUSL_BUSYBOX) $(USER_MUSL_LUA) $(USER_MUSL_CHAIN) $(USER_MUSL_LIBONE) $(USER_MUSL_LIBTWO) $(USER_MUSL_LIBONE_OVERRIDE) $(USER_MUSL_LIBTWO_OVERRIDE)
# D7 G0/G1/G2/G3/G4/C1/L1 glibc fixture: x86_64 跑真实 glibc `true`/`hello`、启动 syscall、
# 时间路径、pthread/TLS、clone3 与 dlopen 探针，aarch64 暂无载体 (探针打印 SKIP).
GLIBC_FIXTURE_DIR = scripts/fixtures/dynamic-glibc-$(ARCH)
# LC-2-c: 双架构发行版 glibc 小型用户态载荷（coreutils/bash/python3 最小 stdlib）.
# 单独成树（bin/lib64|lib/usr），构建时整体复制到 $(USER_BUILD_DIR)/lc2c,
# 由 cpio 布局按源相对路径 lc2c/... 收录；不混入上面的扁平夹具目录.
LC2C_FIXTURE_DIR = scripts/fixtures/lc2c-glibc-$(ARCH)
LC2C_FIXTURE_FILES := $(shell find $(LC2C_FIXTURE_DIR) -type f 2>/dev/null)
# D7 A1: aarch64 与 x86_64 的 loader 文件名不同；其余七件同名。
ifeq ($(ARCH),x86_64)
GLIBC_LOADER_SRC = ld-linux-x86-64.so.2
else ifeq ($(ARCH),aarch64)
GLIBC_LOADER_SRC = ld-linux-aarch64.so.1
else
GLIBC_LOADER_SRC =
endif
GLIBC_LOADER_NAME = $(GLIBC_LOADER_SRC)
# 预编译 fixture 显式声明为无源依赖目标，阻止 make 内置 `%: %.c` 用
# x86_64-linux-gnu-gcc 在宿主重编（该交叉编译器在开发机不存在）。
GLIBC_PREBUILT = $(addprefix $(GLIBC_FIXTURE_DIR)/,glibc_true glibc_hello glibc_g2 \
	glibc_time glibc_pthread glibc_clone3 glibc_dlopen glibc_static libdlprobe.so \
	libdlglobal.so libdlconsumer.so libdlctor_dep.so libdlctor.so libdltls.so \
	libdlmissing.so libdlmutuala.so libdlmutualb.so glibc_search glibc_runpath \
	glibc_rpath glibc_cache libm.so.6 libz.so.1 liblc2d_leaf.so liblc2d_mid.so \
	liblc2d_top.so liblc2d_route.so liblc2d_route_runpath.so \
	liblc2d_route_override.so liblc2d_cache.so \
	$(GLIBC_LOADER_SRC))

$(GLIBC_PREBUILT):
	@test -e "$@" || { echo "缺少预编译 glibc fixture: $@" >&2; exit 1; }

ifneq ($(filter x86_64 aarch64,$(ARCH)),)
USER_GLIBC_TEST = $(USER_BUILD_DIR)/glibc_true.bin
USER_GLIBC_HELLO = $(USER_BUILD_DIR)/glibc_hello.bin
USER_GLIBC_G2 = $(USER_BUILD_DIR)/glibc_g2.bin
USER_GLIBC_TIME = $(USER_BUILD_DIR)/glibc_time.bin
USER_GLIBC_PTHREAD = $(USER_BUILD_DIR)/glibc_pthread.bin
USER_GLIBC_CLONE3 = $(USER_BUILD_DIR)/glibc_clone3.bin
USER_GLIBC_DLOPEN = $(USER_BUILD_DIR)/glibc_dlopen.bin
USER_GLIBC_STATIC = $(USER_BUILD_DIR)/glibc_static.bin
USER_LIBDLPROBE = $(USER_BUILD_DIR)/libdlprobe.so
USER_LIBDLGLOBAL = $(USER_BUILD_DIR)/libdlglobal.so
USER_LIBDLCONSUMER = $(USER_BUILD_DIR)/libdlconsumer.so
USER_LIBDLCTOR_DEP = $(USER_BUILD_DIR)/libdlctor_dep.so
USER_LIBDLCTOR = $(USER_BUILD_DIR)/libdlctor.so
USER_LIBDLTLS = $(USER_BUILD_DIR)/libdltls.so
USER_LIBDLMISSING = $(USER_BUILD_DIR)/libdlmissing.so
USER_LIBDLMUTUALA = $(USER_BUILD_DIR)/libdlmutuala.so
USER_LIBDLMUTUALB = $(USER_BUILD_DIR)/libdlmutualb.so
USER_GLIBC_SEARCH = $(USER_BUILD_DIR)/glibc_search.bin
USER_GLIBC_RUNPATH = $(USER_BUILD_DIR)/glibc_runpath.bin
USER_GLIBC_RPATH = $(USER_BUILD_DIR)/glibc_rpath.bin
USER_GLIBC_CACHE = $(USER_BUILD_DIR)/glibc_cache.bin
USER_GLIBC_LIBM = $(USER_BUILD_DIR)/libm.so.6
USER_GLIBC_LIBZ = $(USER_BUILD_DIR)/libz.so.1
USER_LIBLC2D_LEAF = $(USER_BUILD_DIR)/liblc2d_leaf.so
USER_LIBLC2D_MID = $(USER_BUILD_DIR)/liblc2d_mid.so
USER_LIBLC2D_TOP = $(USER_BUILD_DIR)/liblc2d_top.so
USER_LIBLC2D_ROUTE = $(USER_BUILD_DIR)/liblc2d_route.so
USER_LIBLC2D_ROUTE_RUNPATH = $(USER_BUILD_DIR)/liblc2d_route_runpath.so
USER_LIBLC2D_ROUTE_OVERRIDE = $(USER_BUILD_DIR)/liblc2d_route_override.so
USER_LIBLC2D_CACHE = $(USER_BUILD_DIR)/liblc2d_cache.so
USER_GLIBC_LD_CACHE = $(USER_BUILD_DIR)/ld.so.cache
USER_GLIBC_LOADER = $(USER_BUILD_DIR)/$(GLIBC_LOADER_NAME)
USER_GLIBC_LIBC = $(USER_BUILD_DIR)/libc.so.6
USER_LC2C_STAMP = $(USER_BUILD_DIR)/lc2c/.copied
LC2C_CPIO_DEPS = $(USER_LC2C_STAMP)
GLIBC_CPIO_DEPS = $(USER_GLIBC_TEST) $(USER_GLIBC_HELLO) $(USER_GLIBC_G2) $(USER_GLIBC_TIME) $(USER_GLIBC_PTHREAD) $(USER_GLIBC_CLONE3) $(USER_GLIBC_DLOPEN) $(USER_GLIBC_STATIC) $(USER_LIBDLPROBE) $(USER_LIBDLGLOBAL) $(USER_LIBDLCONSUMER) $(USER_LIBDLCTOR_DEP) $(USER_LIBDLCTOR) $(USER_LIBDLTLS) $(USER_LIBDLMISSING) $(USER_LIBDLMUTUALA) $(USER_LIBDLMUTUALB) $(USER_GLIBC_SEARCH) $(USER_GLIBC_RUNPATH) $(USER_GLIBC_RPATH) $(USER_GLIBC_CACHE) $(USER_GLIBC_LIBM) $(USER_GLIBC_LIBZ) $(USER_LIBLC2D_LEAF) $(USER_LIBLC2D_MID) $(USER_LIBLC2D_TOP) $(USER_LIBLC2D_ROUTE) $(USER_LIBLC2D_ROUTE_RUNPATH) $(USER_LIBLC2D_ROUTE_OVERRIDE) $(USER_LIBLC2D_CACHE) $(USER_GLIBC_LD_CACHE) $(USER_GLIBC_LOADER) $(USER_GLIBC_LIBC)
else
USER_GLIBC_TEST =
USER_GLIBC_HELLO =
USER_GLIBC_G2 =
USER_GLIBC_TIME =
USER_GLIBC_PTHREAD =
USER_GLIBC_CLONE3 =
USER_GLIBC_DLOPEN =
USER_GLIBC_STATIC =
USER_LIBDLPROBE =
USER_LIBDLGLOBAL =
USER_LIBDLCONSUMER =
USER_LIBDLCTOR_DEP =
USER_LIBDLCTOR =
USER_LIBDLTLS =
USER_LIBDLMISSING =
USER_LIBDLMUTUALA =
USER_LIBDLMUTUALB =
USER_GLIBC_SEARCH =
USER_GLIBC_RUNPATH =
USER_GLIBC_RPATH =
USER_GLIBC_CACHE =
USER_GLIBC_LIBM =
USER_GLIBC_LIBZ =
USER_LIBLC2D_LEAF =
USER_LIBLC2D_MID =
USER_LIBLC2D_TOP =
USER_LIBLC2D_ROUTE =
USER_LIBLC2D_ROUTE_RUNPATH =
USER_LIBLC2D_ROUTE_OVERRIDE =
USER_LIBLC2D_CACHE =
USER_GLIBC_LD_CACHE =
USER_GLIBC_LOADER =
USER_GLIBC_LIBC =
USER_LC2C_STAMP =
LC2C_CPIO_DEPS =
GLIBC_CPIO_DEPS =
endif
# exec 魔数派发探针载荷 (确定性最小 wasm 模块 `_start: () -> ()`), 由 initramfs 打为
# opt/edgine-test/share/hello.wasm; 经用户态 wasmi (bin/wasmrun) 执行, 退出码 0 即通过.
USER_PROBE_WASM = $(USER_BUILD_DIR)/hello.wasm
MK_PROBE_WASM_PY = scripts/make_probe_wasm.py
# P1 wasmi stdio demo 载荷 (wasi-sdk 真产物 fixture, 架构无关), 打为 opt/edgine-test/share/hello_wasi.wasm;
# 仅 wasm_userspace feature 腿消费. fixture 预编译入库 (无 wasi-sdk 构建期依赖),
# 再生成见 scripts/make_wasi_demo.py.
USER_WASI_DEMO = $(USER_BUILD_DIR)/hello_wasi.wasm
WASI_DEMO_FIXTURE = scripts/fixtures/hello_wasi.wasm
# P3 WASI 覆盖探针 (wasi-sdk 真产物 fixture, 架构无关), 打为 opt/edgine-test/share/wasi_p3.wasm;
# 专打 P2 未在真机载荷覆盖的 fd_allocate/fd_advise/fd_renumber/fd_dup/
# path_filestat_set_times/fd_prestat_* 与错误分支. 生成见 scripts/make_wasi_p3_probe.py.
USER_WASI_P3 = $(USER_BUILD_DIR)/wasi_p3.wasm
WASI_P3_FIXTURE = scripts/fixtures/wasi_p3_probe.wasm

STAGE1_BIN = $(ARCH_BUILD_DIR)/stage1.bin
DISK_IMAGE = $(ARCH_BUILD_DIR)/edgine.img

# ── UEFI 原生引导 (UKI): EFI stub + 内核/initrd/cmdline 打包 ─────────────
# 产物: other/build/<arch>/edgine.efi (PE32+ UKI) 与 ESP 树.
UEFI_DIR := src/boot/uefi
UEFI_SRCS := $(UEFI_DIR)/main.rs $(UEFI_DIR)/common.rs
UEFI_STUB := $(ARCH_BUILD_DIR)/edgine-stub.efi
UKI_IMAGE := $(ARCH_BUILD_DIR)/edgine.efi
UKI_CMDLINE_FILE := $(ARCH_BUILD_DIR)/uki-cmdline.txt
UKI_DTB := $(ARCH_BUILD_DIR)/uefi-qemu-virt.dtb
UKI_DTB_META := $(ARCH_BUILD_DIR)/uefi-qemu-virt.dtbmeta
ESP_DIR := $(ARCH_BUILD_DIR)/esp
UEFI_DISK_IMAGE := $(ARCH_BUILD_DIR)/edgine-uefi.img

ifeq ($(ARCH),aarch64)
    UEFI_TARGET := aarch64-unknown-uefi
    UEFI_SRCS += $(UEFI_DIR)/aarch64.rs
    UEFI_BOOT_NAME := BOOTAA64.EFI
    UKI_CMDLINE_DEFAULT := console=ttyAMA0 rdinit=/opt/edgine-test/bin/init-test
    UKI_DTB_DEPS := $(UKI_DTB) $(UKI_DTB_META)
    UKI_EXTRA_SECTIONS := --section .dtb=$(UKI_DTB) --section .dtbmeta=$(UKI_DTB_META)
    UKI_QEMU_ARGS := -device virtio-net-device,netdev=n0 -netdev user,id=n0
    UKI_FIRMWARE := AAVMF
else
    UEFI_TARGET := x86_64-unknown-uefi
    UEFI_SRCS += $(UEFI_DIR)/x86_64.rs
    UEFI_BOOT_NAME := BOOTX64.EFI
    UKI_CMDLINE_DEFAULT := console=ttyS0 rdinit=/opt/edgine-test/bin/init-test
    UKI_DTB_DEPS :=
    UKI_EXTRA_SECTIONS :=
    UKI_QEMU_ARGS := -device e1000,netdev=n0 -netdev user,id=n0
    UKI_FIRMWARE := OVMF
endif
UKI_CMDLINE ?= $(UKI_CMDLINE_DEFAULT)

.PHONY: all clean run run-net debug log log-net iso iso-text run-iso disk run-disk user test test-host test-kernel-host test-kernel-host-release-compile test-kernel-feature-release-compile test-unit \
         test-all test-chaos test-smp test-smp-multicore uki esp uefi-disk

ifeq ($(ARCH),aarch64)
# aarch64: 内核产出统一为 arm64 Image ($(ARCH_BUILD_DIR)/kernel-aarch64.img), 供 QEMU -kernel
# 与 U-Boot booti / 真机引导共用; 不再产出无 Image 头语义的 kernel.flat.
all: $(ARCH_BUILD_DIR)/kernel.bin $(ARCH_BUILD_DIR)/kernel-aarch64.img
else
# x86_64: 同时构建 kernel.flat (qemu 直接使用的 raw 镜像),
# 避免外部脚本在 make 完成后还需要二次 objcopy.
all: $(ARCH_BUILD_DIR)/kernel.bin $(ARCH_BUILD_DIR)/kernel.flat
endif

# 跨架构产物隔离: 已由 ARCH_BUILD_DIR 在目录层面完成 (见文件头注释) ——
# boot.o / entry.o / isr.o / switch.o / trampoline.o / kernel.bin / kernel.flat /
# kernel-aarch64.img / kernel.map 均落在 other/build/$(ARCH)/ 下, 两架构不可能互相
# 误用. 旧机制 (log/.arch 戳记 + arch-switch-clean 强制清理 + 跨架构全量 cargo
# clean) 是为共用路径设计的补丁, 共用路径消失后整体退役:
#   - Rust 静态库本就按 target 分目录 (x86_64-unknown-none /
#     aarch64-unknown-none-softfloat, 见 RUST_LIB), 无需 cargo clean;
#   - 运行期脚本的对等防线 (qemu_boot_test.sh 的 sync_make_state) 同步退役,
#     启动前仍保留 verify_image_arch (S-6 防线③) 作为产物内容的自检.
$(shell mkdir -p $(LOG_DIR) $(ARCH_BUILD_DIR))

# ====== x86_64 Rust user programs ======
ifeq ($(ARCH),x86_64)
# `user` 的产物拷贝由下方 $(USER_BUILD_DIR)/%.bin 文件规则承担 (原 phony recipe 内联
# cp 无法被 make 排序: cpio 需按 .bin 产物建依赖, 内联 cp 会让归档静默少产物).
user: $(USER_BUILD_DIR)/init.bin $(USER_BUILD_DIR)/init-test.bin \
      $(USER_BUILD_DIR)/eash.bin $(USER_BUILD_DIR)/install.bin \
      $(USER_BUILD_DIR)/fbterm.bin $(USER_BUILD_DIR)/httpsrv.bin \
      $(USER_BUILD_DIR)/proctest.bin $(USER_BUILD_DIR)/exectest.bin \
      $(USER_BUILD_DIR)/gfx-probe.bin \
      $(USER_BUILD_DIR)/wasmrun.bin \
      $(USER_BUILD_DIR)/reboottest.bin $(USER_PROBE_WASM) $(USER_CPIO)
	@echo "User programs built successfully (Rust)"

$(USER_INIT_ELF) $(USER_INIT_TEST_ELF) $(USER_SHELL_ELF) $(USER_INSTALL_ELF) \
$(USER_FBTERM_ELF) $(USER_HTTPSRV_ELF) $(USER_TEST_ELF) $(USER_EXECTEST_ELF) \
$(USER_GFX_PROBE_ELF) $(USER_WASMRUN_ELF) $(USER_REBOOTTEST_ELF): $(USER_SRCS)
	@echo "Building Rust user programs..."
	cd $(RUST_USER_DIR) && RUSTFLAGS="-C link-arg=-T$$(pwd)/link.x -C link-arg=-nostdlib -C link-arg=-no-pie" cargo build --release --target $(RUST_TARGET)

$(USER_BUILD_DIR)/init.bin: $(USER_INIT_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/init-test.bin: $(USER_INIT_TEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/eash.bin: $(USER_SHELL_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/install.bin: $(USER_INSTALL_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/fbterm.bin: $(USER_FBTERM_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/httpsrv.bin: $(USER_HTTPSRV_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/proctest.bin: $(USER_TEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/exectest.bin: $(USER_EXECTEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/gfx-probe.bin: $(USER_GFX_PROBE_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/wasmrun.bin: $(USER_WASMRUN_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/reboottest.bin: $(USER_REBOOTTEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@
endif

# $(LDSCRIPT) 入依赖: 链接脚本按文件名点名 .o (boot.o / isr.o, 见 x86_64.ld 注释),
# 改脚本必须重链 —— 否则旧镜像与新布局静默共存 (ld 对失配模式不报错).
# 末尾 $(KERNEL_FEATURES_STAMP) = P-62 甲 的第二条边: cargo 命中 feature 缓存时会把 .a 硬链成
# 旧 mtime, make 因此认为 kernel.bin 尚新而跳过重链 ⇒ 镜像滞留默认构建.
# 戳记规则每次调用都做内容比较: 值变化则重写 ⇒ 戳记新于 kernel.bin ⇒ 强制重链;
# 值不变则不重写 ⇒ 不触发无谓重链 (与改造前只挂 $(if ...) 时的增量语义一致).
$(ARCH_BUILD_DIR)/kernel.bin: $(KERNEL_OBJS) $(RUST_LIB) $(LDSCRIPT) $(KERNEL_FEATURES_STAMP)
	@mkdir -p $(ARCH_BUILD_DIR)
	@echo "[LINK] Linking kernel..."
	$(LD) $(LDFLAGS) --allow-multiple-definition -o $@ --whole-archive $(RUST_LIB) --no-whole-archive $(KERNEL_OBJS)

$(ARCH_BUILD_DIR)/kernel.flat: $(ARCH_BUILD_DIR)/kernel.bin
	$(OBJCOPY) -O binary $< $@

# aarch64: objcopy 出 arm64 Image (内含 .image_header, 见 link/aarch64.ld).
ifeq ($(ARCH),aarch64)
$(ARCH_BUILD_DIR)/kernel-aarch64.img: $(ARCH_BUILD_DIR)/kernel.bin
	$(OBJCOPY) -O binary $< $@
endif

# AArch64 用户程序: 使用 Cargo 编译 Rust 用户程序
ifeq ($(ARCH),aarch64)
# 与 x86_64 侧同形: 产物拷贝走 $(USER_BUILD_DIR)/%.bin 文件规则, 便于 cpio 建依赖.
# aarch64 也产出 proctest.bin —— 两架构的 initramfs 载体内容集需一致.
user: $(USER_BUILD_DIR)/init.bin $(USER_BUILD_DIR)/init-test.bin \
      $(USER_BUILD_DIR)/eash.bin $(USER_BUILD_DIR)/install.bin \
      $(USER_BUILD_DIR)/fbterm.bin $(USER_BUILD_DIR)/httpsrv.bin \
      $(USER_BUILD_DIR)/proctest.bin $(USER_BUILD_DIR)/exectest.bin \
      $(USER_BUILD_DIR)/gfx-probe.bin \
      $(USER_BUILD_DIR)/wasmrun.bin \
      $(USER_BUILD_DIR)/reboottest.bin $(USER_PROBE_WASM) $(USER_CPIO)
	@echo "User programs built (Rust aarch64)"

$(USER_INIT_ELF) $(USER_INIT_TEST_ELF) $(USER_SHELL_ELF) $(USER_INSTALL_ELF) \
$(USER_FBTERM_ELF) $(USER_HTTPSRV_ELF) $(USER_TEST_ELF) $(USER_EXECTEST_ELF) \
$(USER_GFX_PROBE_ELF) $(USER_WASMRUN_ELF) $(USER_REBOOTTEST_ELF): $(USER_SRCS)
	@echo "Building Rust user programs (aarch64)..."
	cd $(RUST_USER_DIR) && RUSTFLAGS="-C link-arg=-T$$(pwd)/link_aarch64.x -C link-arg=-nostdlib" cargo build --release --target $(RUST_TARGET)

$(USER_BUILD_DIR)/init.bin: $(USER_INIT_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/init-test.bin: $(USER_INIT_TEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/eash.bin: $(USER_SHELL_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/install.bin: $(USER_INSTALL_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/fbterm.bin: $(USER_FBTERM_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/httpsrv.bin: $(USER_HTTPSRV_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/proctest.bin: $(USER_TEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/exectest.bin: $(USER_EXECTEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/gfx-probe.bin: $(USER_GFX_PROBE_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/wasmrun.bin: $(USER_WASMRUN_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

$(USER_BUILD_DIR)/reboottest.bin: $(USER_REBOOTTEST_ELF)
	@mkdir -p $(USER_BUILD_DIR)
	@$(OBJCOPY) --strip-all $< $@

# aarch64 侧同样需 kernel 源码前置依赖 (与下方 x86_64 规则 / RUST_LIB_TEST 的 E-06 教训同因):
# 缺它则 .a 已存在时 make 跳过 cargo 重建, 静默沿用陈旧二进制.
# 末尾 $(KERNEL_FEATURES_STAMP) = P-62 甲 的 feature 戳记边 (规则级, 见文件顶部说明):
# 恒挂前置, 由戳记规则自己做内容比较 —— 值不变则不重写, 增量行为与改造前一致.
$(RUST_LIB): $(USER_BUILD_DIR)/init.bin $(USER_CPIO) $(shell find src/kernel -name '*.rs' 2>/dev/null) $(KERNEL_FEATURES_STAMP)
	@echo "Building Rust kernel module..."
	@cd src/kernel && cargo build --release --target $(RUST_TARGET_KERNEL) $(BUILD_STD_CFG) $(if $(filter 1,$(KERNEL_NO_DEFAULT)),--no-default-features) $(if $(KERNEL_FEATURES),--features "$(KERNEL_FEATURES)") --target-dir ../../other/target
else
# x86_64: 用 Cargo 构建 Rust 用户程序 + 内核
# include_bytes! 编译时需要 init.bin 存在，确保用户程序先构建

$(RUST_LIB): $(STAGE1_BIN) $(USER_BUILD_DIR)/init.bin $(USER_CPIO) $(shell find src/kernel -name '*.rs' 2>/dev/null) $(KERNEL_FEATURES_STAMP)
	@echo "Building Rust kernel module..."
	@cd src/kernel && cargo build --release --target $(RUST_TARGET_KERNEL) $(BUILD_STD_CFG) $(if $(filter 1,$(KERNEL_NO_DEFAULT)),--no-default-features) $(if $(KERNEL_FEATURES),--features "$(KERNEL_FEATURES)") --target-dir ../../other/target
endif

# initramfs 载体归档 (K-07b): 两架构共用一条规则, 归档名按本架构目录落盘, 由引导器
# 作 boot-module 交付给内核 (D4 零嵌入, 内核侧不再有 include_bytes! 同源点).
$(USER_PROBE_WASM): $(MK_PROBE_WASM_PY)
	@mkdir -p $(USER_BUILD_DIR)
	@python3 $(MK_PROBE_WASM_PY) --out $@

# P1 wasmi demo 载荷: 架构无关 fixture, 两架构各复制一份进本架构 user 目录供 cpio 打包.
$(USER_WASI_DEMO): $(WASI_DEMO_FIXTURE)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $(WASI_DEMO_FIXTURE) $@

# P3 WASI 覆盖探针: 架构无关 fixture, 两架构各复制一份供 cpio 打包.
$(USER_WASI_P3): $(WASI_P3_FIXTURE)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $(WASI_P3_FIXTURE) $@

# D5/D6 动态 fixture 复制规则 (两架构共用变量, 源名按 ARCH 选择).
$(USER_DYNTEST): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_TEST_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_DYN_BAD): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_BAD_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# D6 扩展失败路径夹具：从当前架构主载荷派生，避免把两份大二进制副本入库.
$(USER_DYN_BADFMT): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_TEST_SRC) $(DYN_NEG_PY)
	@mkdir -p $(USER_BUILD_DIR)
	@python3 $(DYN_NEG_PY) --base $< --out $@

$(USER_DYN_LOADER): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_LOADER_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_DYN_LIBC): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_LIBC_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# LC-1-a: 真实 musl 动态 pthread 探针; 只复制预编译 fixture, 不在构建期拉 Zig.
ifneq ($(filter x86_64 aarch64,$(ARCH)),)
$(USER_MUSL_PTHREAD): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_PTHREAD_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# LC-1-b: 真实 musl dlopen 主程序与单级 libc 依赖的共享对象.
$(USER_MUSL_DLOPEN): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_DLOPEN_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LIBDLPROBE): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LIBDLPROBE_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# LC-1-c: 真实 busybox applet 组与独立 Lua 解释器；只复制预编译夹具.
$(USER_MUSL_BUSYBOX): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_BUSYBOX_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LUA): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LUA_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# LC-1-d: 多级 NEEDED 链（主程序 → libone.so → libtwo.so）与 LD_LIBRARY_PATH 覆盖副本.
$(USER_MUSL_CHAIN): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_CHAIN_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LIBONE): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LIBONE_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LIBTWO): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LIBTWO_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LIBONE_OVERRIDE): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LIBONE_OVERRIDE_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_MUSL_LIBTWO_OVERRIDE): $(DYN_MUSL_FIXTURE_DIR)/$(DYN_MUSL_LIBTWO_OVERRIDE_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@
endif

# D7 G0/G1 glibc: x86_64 与 aarch64 均有载体; 其他架构变量为空且规则不生成.
ifneq ($(filter x86_64 aarch64,$(ARCH)),)
$(USER_GLIBC_TEST): $(GLIBC_FIXTURE_DIR)/glibc_true
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_HELLO): $(GLIBC_FIXTURE_DIR)/glibc_hello
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_G2): $(GLIBC_FIXTURE_DIR)/glibc_g2
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_TIME): $(GLIBC_FIXTURE_DIR)/glibc_time
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_PTHREAD): $(GLIBC_FIXTURE_DIR)/glibc_pthread
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_CLONE3): $(GLIBC_FIXTURE_DIR)/glibc_clone3
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_DLOPEN): $(GLIBC_FIXTURE_DIR)/glibc_dlopen
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_STATIC): $(GLIBC_FIXTURE_DIR)/glibc_static
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLPROBE): $(GLIBC_FIXTURE_DIR)/libdlprobe.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLGLOBAL): $(GLIBC_FIXTURE_DIR)/libdlglobal.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLCONSUMER): $(GLIBC_FIXTURE_DIR)/libdlconsumer.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLCTOR_DEP): $(GLIBC_FIXTURE_DIR)/libdlctor_dep.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLCTOR): $(GLIBC_FIXTURE_DIR)/libdlctor.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLTLS): $(GLIBC_FIXTURE_DIR)/libdltls.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLMISSING): $(GLIBC_FIXTURE_DIR)/libdlmissing.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLMUTUALA): $(GLIBC_FIXTURE_DIR)/libdlmutuala.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBDLMUTUALB): $(GLIBC_FIXTURE_DIR)/libdlmutualb.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_SEARCH): $(GLIBC_FIXTURE_DIR)/glibc_search
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_RUNPATH): $(GLIBC_FIXTURE_DIR)/glibc_runpath
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_RPATH): $(GLIBC_FIXTURE_DIR)/glibc_rpath
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_CACHE): $(GLIBC_FIXTURE_DIR)/glibc_cache
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_LIBM): $(GLIBC_FIXTURE_DIR)/libm.so.6
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_LIBZ): $(GLIBC_FIXTURE_DIR)/libz.so.1
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_LEAF): $(GLIBC_FIXTURE_DIR)/liblc2d_leaf.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_MID): $(GLIBC_FIXTURE_DIR)/liblc2d_mid.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_TOP): $(GLIBC_FIXTURE_DIR)/liblc2d_top.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_ROUTE): $(GLIBC_FIXTURE_DIR)/liblc2d_route.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_ROUTE_RUNPATH): $(GLIBC_FIXTURE_DIR)/liblc2d_route_runpath.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_ROUTE_OVERRIDE): $(GLIBC_FIXTURE_DIR)/liblc2d_route_override.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_LIBLC2D_CACHE): $(GLIBC_FIXTURE_DIR)/liblc2d_cache.so
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_LD_CACHE): $(GLIBC_FIXTURE_DIR)/ld.so.cache
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_LOADER): $(GLIBC_FIXTURE_DIR)/$(GLIBC_LOADER_SRC)
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

$(USER_GLIBC_LIBC): $(GLIBC_FIXTURE_DIR)/libc.so.6
	@mkdir -p $(USER_BUILD_DIR)
	@cp $< $@

# LC-2-c: 将发行版小型用户态夹具整树复制到 user/lc2c，保留 FHS 子目录.
$(USER_LC2C_STAMP): $(LC2C_FIXTURE_FILES)
	@test -d $(LC2C_FIXTURE_DIR) || { echo "缺少 LC-2-c 夹具目录: $(LC2C_FIXTURE_DIR)" >&2; exit 1; }
	@rm -rf $(USER_BUILD_DIR)/lc2c
	@mkdir -p $(USER_BUILD_DIR)/lc2c
	@cp -a $(LC2C_FIXTURE_DIR)/. $(USER_BUILD_DIR)/lc2c/
	@touch $@
endif

$(USER_CPIO): $(USER_BUILD_DIR)/init.bin $(USER_BUILD_DIR)/init-test.bin \
              $(USER_BUILD_DIR)/eash.bin $(USER_BUILD_DIR)/install.bin \
              $(USER_BUILD_DIR)/fbterm.bin $(USER_BUILD_DIR)/httpsrv.bin \
              $(USER_BUILD_DIR)/proctest.bin $(USER_BUILD_DIR)/exectest.bin \
              $(USER_BUILD_DIR)/gfx-probe.bin \
              $(USER_BUILD_DIR)/wasmrun.bin \
              $(USER_BUILD_DIR)/reboottest.bin \
              $(USER_PROBE_WASM) $(USER_WASI_DEMO) $(USER_WASI_P3) $(DYN_CPIO_DEPS) $(GLIBC_CPIO_DEPS) $(LC2C_CPIO_DEPS) $(MK_CPIO_PY) \
              $(SELFTEST_STAMP)
	@mkdir -p $(USER_BUILD_DIR)
	@python3 $(MK_CPIO_PY) --arch $(ARCH) --src $(USER_BUILD_DIR) --out $@ \
	    $(if $(filter 1,$(SELFTEST_PAYLOAD)),--selftest-payload)


# RUST_LIB_TEST 需源文件前置依赖 (kernel 源码经 #[path="../../kernel"] 引入, 须一并搜索):
# 否则 .a 已存在时 make 跳过 cargo 重建, kernel_test.bin 长期使用陈旧二进制 (E-06 验证踩坑, 2026-09-07)
$(RUST_LIB_TEST): $(shell find src/kernel -name '*.rs' 2>/dev/null)
	@echo "Building Rust test kernel..."
	cd src/kernel && cargo build --release --target $(RUST_TARGET_KERNEL) $(BUILD_STD_CFG) --features kernel_test --target-dir ../../other/target/test-release

$(RUST_LIB_CHAOS):
	@echo "Building Rust chaos kernel (fault_injection enabled)..."
	cd src/kernel && cargo build --release --target $(RUST_TARGET_KERNEL) $(BUILD_STD_CFG) --features "kernel_test fault_injection" --target-dir ../../other/target/chaos-release

# 2026-06-29 新增: 调试构建 (LTO=false + debug info + opt-level=0), 用于排查 OnceLock 静态初始化 hang
$(RUST_LIB_TEST_DEBUG):
	@echo "Building Rust test kernel (debug profile)..."
	cd src/kernel && cargo build --profile test-debug --target $(RUST_TARGET_KERNEL) $(BUILD_STD_CFG) --features kernel_test --target-dir ../../other/target/test-debug

$(ARCH_BUILD_DIR)/%.o: src/kernel/privileged/%.asm
	@mkdir -p $(dir $@)
	$(AS) $(ASFLAGS) $< -o $@

$(UEFI_STUB): $(UEFI_SRCS)
	@mkdir -p $(ARCH_BUILD_DIR)
	rustc --edition 2024 --target $(UEFI_TARGET) -O $(UEFI_DIR)/main.rs -o $@

$(UKI_CMDLINE_FILE): FORCE
	@mkdir -p $(ARCH_BUILD_DIR)
	@printf '%s' '$(UKI_CMDLINE)' | cmp -s - $@ || printf '%s' '$(UKI_CMDLINE)' > $@

ifeq ($(ARCH),aarch64)
$(UKI_DTB) $(UKI_DTB_META): scripts/make_uefi_dtb.py
	@mkdir -p $(ARCH_BUILD_DIR)
	python3 scripts/make_uefi_dtb.py --out $(UKI_DTB) --meta $(UKI_DTB_META) \
		--cmdline "$(UKI_CMDLINE)" --smp 2 --mem-base 0x40000000 --mem-size 0x20000000

$(UKI_IMAGE): $(UEFI_STUB) $(ARCH_BUILD_DIR)/kernel.bin $(USER_CPIO) $(UKI_CMDLINE_FILE) $(UKI_DTB) $(UKI_DTB_META)
	@mkdir -p $(ARCH_BUILD_DIR)
	python3 scripts/make_uki.py --stub $(UEFI_STUB) --out $@ \
		--section .linux=$(ARCH_BUILD_DIR)/kernel.bin \
		--section .initrd=$(USER_CPIO) \
		--section .cmdline=$(UKI_CMDLINE_FILE) $(UKI_EXTRA_SECTIONS)
else
$(UKI_IMAGE): $(UEFI_STUB) $(ARCH_BUILD_DIR)/kernel.bin $(USER_CPIO) $(UKI_CMDLINE_FILE)
	@mkdir -p $(ARCH_BUILD_DIR)
	python3 scripts/make_uki.py --stub $(UEFI_STUB) --out $@ \
		--section .linux=$(ARCH_BUILD_DIR)/kernel.bin \
		--section .initrd=$(USER_CPIO) \
		--section .cmdline=$(UKI_CMDLINE_FILE)
endif

# UKI 目标: 生产/测试构建出的内核 + initramfs + 标准 EFI 应用.
uki: all user $(UKI_IMAGE)

$(ESP_DIR)/EFI/Linux/edgine.efi: $(UKI_IMAGE)
	@mkdir -p $(dir $@)
	cp $< $@

$(ESP_DIR)/EFI/BOOT/$(UEFI_BOOT_NAME): $(UKI_IMAGE)
	@mkdir -p $(dir $@)
	cp $< $@

$(ESP_DIR)/loader/entries/edgine.conf: $(UKI_IMAGE)
	@mkdir -p $(dir $@)
	@printf '%s\n' 'title Edgine' 'sort-key edgine' 'linux /EFI/Linux/edgine.efi' > $@

esp: $(ESP_DIR)/EFI/Linux/edgine.efi $(ESP_DIR)/EFI/BOOT/$(UEFI_BOOT_NAME) $(ESP_DIR)/loader/entries/edgine.conf

# UB-5: GPT + ESP 磁盘镜像 (标准分区类型 + UKI/BLS 文件).
uefi-disk: uki esp
	./scripts/make_uefi_disk.sh $(ARCH)

# 安装介质 (v2): 独立安装器 initramfs — 根 `/init` 为 install.bin,
# `/payload/rootfs` + `/payload/manifest` 为目标根载荷与校验清单,
# `/boot/esp` 为目标系统 ESP 源树; 由安装器自身 UKI 启动, 与目标 UKI 分离.
INSTALL_CPIO = $(USER_BUILD_DIR)/initramfs-install.cpio
INSTALL_STAGE_DIR = $(ARCH_BUILD_DIR)/install-root
TARGET_CMDLINE := $(if $(filter aarch64,$(ARCH)),console=ttyAMA0 rdinit=/init,console=ttyS0 rdinit=/init)
TARGET_CMDLINE_FILE = $(ARCH_BUILD_DIR)/target-cmdline.txt
TARGET_DTB = $(ARCH_BUILD_DIR)/uefi-target.dtb
TARGET_DTB_META = $(ARCH_BUILD_DIR)/uefi-target.dtbmeta
TARGET_UKI_EXTRA_SECTIONS = $(if $(filter aarch64,$(ARCH)),--section .dtb=$(TARGET_DTB) --section .dtbmeta=$(TARGET_DTB_META),)
INSTALLER_DTB = $(ARCH_BUILD_DIR)/uefi-installer.dtb
INSTALLER_DTB_META = $(ARCH_BUILD_DIR)/uefi-installer.dtbmeta
INSTALLER_UKI_EXTRA_SECTIONS = $(if $(filter aarch64,$(ARCH)),--section .dtb=$(INSTALLER_DTB) --section .dtbmeta=$(INSTALLER_DTB_META),)
INSTALLER_CMDLINE := $(if $(filter aarch64,$(ARCH)),console=ttyAMA0 rdinit=/init egfs.memory=1,console=ttyS0 rdinit=/init egfs.memory=1)
INSTALLER_CMDLINE_FILE = $(ARCH_BUILD_DIR)/installer-cmdline.txt
INSTALLER_UKI = $(ARCH_BUILD_DIR)/edgine-installer.efi
INSTALLER_DISK_IMAGE = $(ARCH_BUILD_DIR)/edgine-installer.img
install-media: all user $(UEFI_STUB)
	@rm -rf $(INSTALL_STAGE_DIR)
	@mkdir -p $(INSTALL_STAGE_DIR)/boot/esp/EFI/Linux $(INSTALL_STAGE_DIR)/boot/esp/EFI/BOOT $(INSTALL_STAGE_DIR)/boot/esp/loader/entries
	@cp $(USER_BUILD_DIR)/init.bin $(USER_BUILD_DIR)/install.bin \
		$(USER_BUILD_DIR)/eash.bin $(USER_BUILD_DIR)/fbterm.bin \
		$(USER_BUILD_DIR)/httpsrv.bin $(USER_BUILD_DIR)/wasmrun.bin \
		$(INSTALL_STAGE_DIR)/
	@cp $(ARCH_BUILD_DIR)/kernel.bin $(INSTALL_STAGE_DIR)/boot/kernel.bin
	@printf '%s' '$(TARGET_CMDLINE)' > $(TARGET_CMDLINE_FILE)
ifeq ($(ARCH),aarch64)
	@python3 scripts/make_uefi_dtb.py --out $(TARGET_DTB) --meta $(TARGET_DTB_META) \
		--cmdline '$(TARGET_CMDLINE)' --smp 2 --mem-base 0x40000000 --mem-size 0x20000000
	@python3 scripts/make_uefi_dtb.py --out $(INSTALLER_DTB) --meta $(INSTALLER_DTB_META) \
		--cmdline '$(INSTALLER_CMDLINE)' --smp 2 --mem-base 0x40000000 --mem-size 0x20000000
endif
	@python3 scripts/make_uki.py --stub $(UEFI_STUB) --out $(INSTALL_STAGE_DIR)/boot/esp/EFI/Linux/edgine.efi \
		--section .linux=$(ARCH_BUILD_DIR)/kernel.bin \
		--section .initrd=$(USER_CPIO) \
		--section .cmdline=$(TARGET_CMDLINE_FILE) $(TARGET_UKI_EXTRA_SECTIONS)
	@cp $(INSTALL_STAGE_DIR)/boot/esp/EFI/Linux/edgine.efi $(INSTALL_STAGE_DIR)/boot/esp/EFI/BOOT/$(UEFI_BOOT_NAME)
	@printf '%s\n' 'title Edgine' 'sort-key edgine' 'linux /EFI/Linux/edgine.efi' > $(INSTALL_STAGE_DIR)/boot/esp/loader/entries/edgine.conf
	@python3 $(MK_CPIO_PY) --arch $(ARCH) --src $(INSTALL_STAGE_DIR) \
		--out $(INSTALL_CPIO) --install-media
	@printf '%s' '$(INSTALLER_CMDLINE)' > $(INSTALLER_CMDLINE_FILE)
	@python3 scripts/make_uki.py --stub $(UEFI_STUB) --out $(INSTALLER_UKI) \
		--section .linux=$(ARCH_BUILD_DIR)/kernel.bin \
		--section .initrd=$(INSTALL_CPIO) \
		--section .cmdline=$(INSTALLER_CMDLINE_FILE) $(INSTALLER_UKI_EXTRA_SECTIONS)
	@python3 scripts/make_uefi_disk.py $(ARCH) --uki $(INSTALLER_UKI) \
		--out $(INSTALLER_DISK_IMAGE) --disk-mib 128

$(STAGE1_BIN): src/kernel/privileged/boot/stage1.asm
	@mkdir -p $(ARCH_BUILD_DIR)
	$(AS) -f bin $< -o $@

$(ARCH_BUILD_DIR)/%.o: src/kernel/privileged/boot/%.asm
	@mkdir -p $(ARCH_BUILD_DIR)
	$(AS) $(ASFLAGS) $< -o $@

# AArch64 启动汇编 (GNU as)
ifeq ($(ARCH),aarch64)
$(ARCH_BUILD_DIR)/boot.o: src/kernel/privileged/boot/aarch64/start.S
	@mkdir -p $(ARCH_BUILD_DIR)
	$(AS) $(ASFLAGS) $< -o $@
endif

$(ARCH_BUILD_DIR)/gdt_asm.o: src/kernel/privileged/gdt.asm
	@mkdir -p $(ARCH_BUILD_DIR)
	$(AS) $(ASFLAGS) $< -o $@

$(ARCH_BUILD_DIR)/switch.o: src/kernel/privileged/proc/switch.asm
	@mkdir -p $(ARCH_BUILD_DIR)
	$(AS) $(ASFLAGS) $< -o $@

# 磁盘镜像 — 仅 x86_64
ifeq ($(ARCH),x86_64)
$(DISK_IMAGE): $(ARCH_BUILD_DIR)/kernel.flat user
	@echo "Creating disk image..."
	@mkdir -p $(ARCH_BUILD_DIR)
	@dd if=/dev/zero of=$@ bs=1M count=4 2>/dev/null
	@dd if=$(STAGE1_BIN) of=$@ bs=512 seek=0 conv=notrunc 2>/dev/null
	@dd if=$(ARCH_BUILD_DIR)/kernel.flat of=$@ bs=512 seek=1 conv=notrunc 2>/dev/null
	@echo "Disk image created: $@ (4MB)"

disk: $(DISK_IMAGE)

run-disk: $(DISK_IMAGE)
	$(QEMU) -drive file=$(DISK_IMAGE),format=raw -serial stdio
endif

# 真机介质 (x86_64 GRUB ISO): D4 严格零嵌入后用户态内容只经 boot-module 交付 ——
# cpio 作 `module2` (MB2 tag 3) 交出, 与 scripts/boot_module.sh 的 CI 载体同形.
# 内核不读 ISO9660, 故不再往 isodir/bin 拷裸二进制 (拷了也进不了 VFS).
iso: all user
	@mkdir -p $(ISODIR)/boot/grub
	cp $(ARCH_BUILD_DIR)/kernel.bin $(ISODIR)/boot/kernel.bin
	cp $(USER_CPIO) $(ISODIR)/boot/initramfs.cpio
	printf '%s\n' \
	  'set timeout=0' \
	  'set default=0' \
	  'insmod all_video' \
	  'insmod gfxterm' \
	  'set gfxmode=auto' \
	  'terminal_output console gfxterm' \
	  '' \
	  'menuentry "Edgine" {' \
	  '    set gfxpayload=keep' \
	  '    multiboot2 /boot/kernel.bin' \
	  '    module2 /boot/initramfs.cpio initramfs' \
	  '}' \
	  > $(ISODIR)/boot/grub/grub.cfg
	grub2-mkrescue -o $(ARCH_BUILD_DIR)/edgine.iso $(ISODIR)

# 真机诊断介质: GRUB 全程文本终端, **不设置任何图形模式**.
#
# 为什么单出一张: GRUB 2.12 的 multiboot2 装载器不消费 `gfxpayload` (实测显式请求
# `1024x768x32` 与 `text` 都沿用菜单模式), 所以"菜单里加一条文本条目"做不到切换
# 视频模式; 唯一能让内核拿到文本模式的办法是 GRUB 根本不设图形模式. 由此:
#   - 引导后无 MB2 tag 8 -> `display_init` 走无帧缓冲分支 -> 内核使用 VGA 文本控制台
#     (privileged/console/vga_text.rs), 屏幕直接显示从 `Edgine starting` 起的全部日志;
#   - 无串口也能看出内核跑到哪一行, 用于定位"黑屏是崩了还是显示关了".
# 仅对 BIOS/VGA 文本模式有效; UEFI 无文本模式, 该介质在 UEFI 上仍走同一无帧缓冲分支
# (屏幕无输出, 但行为可预期).
iso-text: all user
	@mkdir -p $(ISODIR_TEXT)/boot/grub
	python3 scripts/mb2_strip_fb_request.py $(ARCH_BUILD_DIR)/kernel.bin $(ISODIR_TEXT)/boot/kernel.bin
	cp $(USER_CPIO) $(ISODIR_TEXT)/boot/initramfs.cpio
	printf '%s\n' \
	  'set timeout=0' \
	  'set default=0' \
	  'terminal_output console' \
	  '' \
	  'menuentry "Edgine (VGA text console)" {' \
	  '    multiboot2 /boot/kernel.bin' \
	  '    module2 /boot/initramfs.cpio initramfs' \
	  '}' \
	  > $(ISODIR_TEXT)/boot/grub/grub.cfg
	grub2-mkrescue -o $(ARCH_BUILD_DIR)/edgine-text.iso $(ISODIR_TEXT)

clean:
	rm -rf $(BUILD_DIR)/ $(ISODIR)/ $(ISODIR_TEXT)/
	cd src/kernel && cargo clean
	cd $(RUST_USER_DIR) && cargo clean

# QEMU CPU 模型配置 (用于硬件仿真测试)
# 可选值: qemu64 (默认), host (使用宿主机CPU特性), Haswell-noTSX, Skylake-Client
QEMU_CPU ?= qemu64

# 运行模式配置
# mode-interactive: 需要图形界面，适合开发调试
# mode-headless: 无头模式，适合 CI/CD 和服务器环境
ifeq ($(QEMU_MODE),headless)
	QEMU_DISPLAY := -display none -nographic -serial file:$(LOG_DIR)/serial.log
else
	QEMU_DISPLAY := -serial stdio -display gtk
endif

run: all $(KERNEL_IMAGE)
	@mkdir -p $(LOG_DIR)
	$(QEMU) $(QEMU_FLAGS) $(QEMU_KERNEL_FLAG) $(KERNEL_IMAGE) $(QEMU_DISPLAY)

# 网络 QEMU — 仅 x86_64 (依赖 e1000 PCI 设备)
ifeq ($(ARCH),x86_64)
run-net: all user $(ARCH_BUILD_DIR)/kernel.flat
	@mkdir -p $(LOG_DIR)
	$(QEMU) $(QEMU_FLAGS) -kernel $(ARCH_BUILD_DIR)/kernel.flat $(QEMU_NET) $(QEMU_DISPLAY)
else
run-net:
	@echo "run-net is not supported on aarch64 (no PCI/e1000)"
endif

run-headless: all $(KERNEL_IMAGE)
	@$(MAKE) QEMU_MODE=headless run
	@echo "✓ Kernel output saved to $(LOG_DIR)/serial.log"
	@cat $(LOG_DIR)/serial.log | head -100

# ISO — 仅 x86_64 (依赖 GRUB + BIOS)
ifeq ($(ARCH),x86_64)
run-iso: iso
	@mkdir -p $(LOG_DIR)
	$(QEMU) $(QEMU_FLAGS) -cdrom $(ARCH_BUILD_DIR)/edgine.iso $(QEMU_DISPLAY)
else
run-iso:
	@echo "run-iso is not supported on aarch64 (BIOS/GRUB only)"
endif

debug: all $(KERNEL_IMAGE)
	$(QEMU) $(QEMU_FLAGS) $(QEMU_KERNEL_FLAG) $(KERNEL_IMAGE) -serial stdio -s -S

log: all $(KERNEL_IMAGE)
	@mkdir -p $(LOG_DIR)
	timeout 30 $(QEMU) $(QEMU_FLAGS) $(QEMU_KERNEL_FLAG) $(KERNEL_IMAGE) \
		-serial file:$(LOG_DIR)/serial.log \
		-display none \
		-d cpu_reset,guest_errors 2>&1 | tee $(LOG_DIR)/qemu_stderr.log || true

# 网络日志 — 仅 x86_64
ifeq ($(ARCH),x86_64)
log-net: all user $(ARCH_BUILD_DIR)/kernel.flat
	@mkdir -p $(LOG_DIR)
	timeout 60 $(QEMU) $(QEMU_FLAGS) -kernel $(ARCH_BUILD_DIR)/kernel.flat \
		$(QEMU_NET) \
		-serial file:$(LOG_DIR)/serial.log \
		-display none \
		-d cpu_reset,guest_errors 2>&1 | tee $(LOG_DIR)/qemu_stderr.log || true
	@echo ""
	@echo "=== Network Log ==="
	@grep -E "NETWORK|DRIVER.*E1000|Ping|HTTP|DNS|DHCP|ISR" $(LOG_DIR)/serial.log | head -30
else
log-net:
	@echo "log-net is not supported on aarch64 (no PCI/e1000)"
endif
	@echo ""
	@echo "=== HTTP Test ==="
	@curl -s --max-time 3 http://localhost:8080/ 2>/dev/null && echo "OK" || echo "FAIL (no response)"
	@echo ""
	@echo "╔══════════════════════════════════════════╗"
	@echo "║  Serial log: $(LOG_DIR)/serial.log       ║"
	@echo "║  QEMU stderr: $(LOG_DIR)/qemu_stderr.log ║"
	@echo "╚══════════════════════════════════════════╝"
	@if [ -f $(LOG_DIR)/serial.log ]; then \
		echo "--- Last 50 lines of serial output ---"; \
		tail -50 $(LOG_DIR)/serial.log; \
	fi

run-iso-debug: iso
	@mkdir -p $(LOG_DIR)
	@timestamp=$$(date +%Y%m%d_%H%M%S); \
	timeout 30 $(QEMU) $(QEMU_FLAGS) \
		-cdrom $(ARCH_BUILD_DIR)/edgine.iso \
		-serial file:$(LOG_DIR)/serial_$${timestamp}.log \
		-display none \
		-no-reboot \
		-d int,cpu_reset,unimp,guest_errors,in_asm \
		-D $(LOG_DIR)/qemu_debug_$${timestamp}.log || true
	@echo ""
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║  Debug logs saved:                          ║"
	@echo "║  Serial:  $(LOG_DIR)/serial_$${timestamp}.log    ║"
	@echo "║  QEMU:    $(LOG_DIR)/qemu_debug_$${timestamp}.log ║"
	@echo "╚══════════════════════════════════════════════╝"
	@if [ -f $(LOG_DIR)/qemu_debug_$${timestamp}.log ]; then \
		echo "--- QEMU Debug Output (last 50 lines) ---"; \
		tail -50 $(LOG_DIR)/qemu_debug_$${timestamp}.log; \
	fi

debug-iso: iso
	@mkdir -p $(LOG_DIR)
	$(QEMU) $(QEMU_FLAGS) \
		-cdrom $(ARCH_BUILD_DIR)/edgine.iso \
		-serial stdio \
		-no-reboot \
		-s -S &
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║  QEMU started in debug mode on port 1234     ║"
	@echo "╚══════════════════════════════════════════════╝"
	@echo "Connect with:"
	@echo "  gdb -ex 'target remote localhost:1234' \\"
	@echo "      -ex 'symbol-file $(ARCH_BUILD_DIR)/kernel.bin'"

$(ARCH_BUILD_DIR)/main.o: src/kernel/main.c
	@mkdir -p $(ARCH_BUILD_DIR)
	$(CC) $(CFLAGS) -c $< -o $@

test: test-host test-unit

$(ARCH_BUILD_DIR)/kernel_test.bin: $(KERNEL_TEST_OBJS) $(RUST_LIB_TEST) $(LDSCRIPT)
	@mkdir -p $(ARCH_BUILD_DIR)
	$(LD) -T $(LDSCRIPT) -nostdlib -Map=$(ARCH_BUILD_DIR)/kernel_test.map --allow-multiple-definition -o $(ARCH_BUILD_DIR)/kernel_test.bin $(KERNEL_TEST_OBJS) $(RUST_LIB_TEST)

# 单元测试（优化版）
test-host:
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║     Running Host-Side Unit Tests             ║"
	@echo "╚══════════════════════════════════════════════╝"
	@mkdir -p $(CURDIR)/$(REPORT_DIR)
	@cd host-tests && { log=$(CURDIR)/$(REPORT_DIR)/host_test_$$(date +%Y%m%d_%H%M%S).log; cargo test --quiet > "$$log" 2>&1; status=$$?; cat "$$log"; exit $$status; }
	@echo ""

# 内核单元测试（host 侧）: 执行 src/kernel 源文件内 `#[cfg(test)]` 内联用例.
# 与 test-host 独立 (后者跑 host-tests/ 集成套件); 必须在 src/kernel 目录内执行,
# 以便加载该目录 .cargo/config.toml 的 target-dir 与 curve25519 后端固化.
# P-71: privileged 已拆为独立 crate, 故用 --workspace 让 kernel + kernel-privileged
# 两个测试目标都执行 (否则 privileged 的内联用例静默不跑).
# 详见 docs/plan/archive/kernel-unit-test-harness-unification.md.
test-kernel-host:
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║   Running Kernel Host-Side Unit Tests        ║"
	@echo "╚══════════════════════════════════════════════╝"
	@mkdir -p $(CURDIR)/$(REPORT_DIR)
	@cd src/kernel && { log=$(CURDIR)/$(REPORT_DIR)/kernel_host_test_$$(date +%Y%m%d_%H%M%S).log; cargo test --workspace --features host-test --lib > "$$log" 2>&1; status=$$?; cat "$$log"; exit $$status; }
	@echo ""

# 内核单元测试 release 维检查 (P-44): 只编译 + 本 crate 零告警两条判据, 判据与实现在
# scripts/check_kernel_test_release_dim.sh 顶部. **门槛 6 的判据仍是上面的 debug 配方** ——
# 本目标不产出用例读数 (release 维的用例集合与 debug 维不同), 只拦
# 「测试侧 cfg 与被测代码掩码不同形」一类回归 (P-43 病灶).
# 已接入 ci/audit.sh full 步骤 2d; 本目标供单独复跑.
test-kernel-host-release-compile:
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║   Kernel release-dim test build (--no-run)   ║"
	@echo "╚══════════════════════════════════════════════╝"
	@mkdir -p $(CURDIR)/$(REPORT_DIR)
	@{ log=$(CURDIR)/$(REPORT_DIR)/kernel_host_test_release_$$(date +%Y%m%d_%H%M%S).log; bash $(CURDIR)/scripts/check_kernel_test_release_dim.sh > "$$log" 2>&1; status=$$?; cat "$$log"; exit $$status; }
	@echo ""

# 内核 feature 构建维 (P-51): lockdep 与 e1000-real-hw 两条 release + feature 组合的
# compile-only 检查, 判据与实现在 scripts/check_kernel_feature_release_dims.sh 顶部.
# lockdep 自 A-1 (2026-11-08) 常开起与默认构建同形, 该维保留作转发链断链的显式复跑.
# 只证明「该组合可编译且本 crate 零告警」, 不产出运行/覆盖读数 (e1000-real-hw 无真硬件
# 不可运行). 已接入 ci/audit.sh full 步骤 2d; 本目标供单独复跑.
test-kernel-feature-release-compile:
	@echo "╔══════════════════════════════════════════════════╗"
	@echo "║   Kernel release feature dims (check, P-51)      ║"
	@echo "╚══════════════════════════════════════════════════╝"
	@mkdir -p $(CURDIR)/$(REPORT_DIR)
	@{ log=$(CURDIR)/$(REPORT_DIR)/kernel_feature_release_$$(date +%Y%m%d_%H%M%S).log; bash $(CURDIR)/scripts/check_kernel_feature_release_dims.sh > "$$log" 2>&1; status=$$?; cat "$$log"; exit $$status; }
	@echo ""

test-unit: $(ARCH_BUILD_DIR)/kernel_test.bin user
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║     Building & Running Unit Tests             ║"
	@echo "╚══════════════════════════════════════════════╝"
	@mkdir -p $(ISODIR)/boot/grub
	@cp $(ARCH_BUILD_DIR)/kernel_test.bin $(ISODIR)/boot/kernel.bin
	@mkdir -p $(ISODIR)/bin
	@cp $(USER_BUILD_DIR)/init.bin $(ISODIR)/bin/init
	@cp $(USER_BUILD_DIR)/eash.bin $(ISODIR)/bin/eash
	@cp $(USER_BUILD_DIR)/install.bin $(ISODIR)/bin/install
	@cp $(USER_BUILD_DIR)/fbterm.bin $(ISODIR)/bin/fbterm
	@cp $(USER_BUILD_DIR)/httpsrv.bin $(ISODIR)/bin/httpsrv
	@echo 'set timeout=0' > $(ISODIR)/boot/grub/grub.cfg
	@echo 'set default=0' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'insmod all_video' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'insmod gfxterm' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'set gfxmode=auto' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'terminal_output gfxterm' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'menuentry "Edgine Test" {' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '    set gfxpayload=keep' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '    multiboot2 /boot/kernel.bin' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '}' >> $(ISODIR)/boot/grub/grub.cfg
	@grub2-mkrescue -o $(ARCH_BUILD_DIR)/edgine_test.iso $(ISODIR) 2>/dev/null
	@echo ""
	@echo "▶ Starting QEMU (timeout: 300s, memory: 512MB)..."
	@mkdir -p $(REPORT_DIR)
	@timestamp=$$(date +%Y%m%d_%H%M%S); \
	timeout 300 $(QEMU) $(QEMU_FLAGS) \
		-m 512 \
		-cdrom $(ARCH_BUILD_DIR)/edgine_test.iso \
		$(QEMU_NET) \
		-serial file:$(REPORT_DIR)/unit_test_$${timestamp}.log \
		-display none \
		-d cpu_reset 2>$(REPORT_DIR)/qemu_stderr_$${timestamp}.log; \
	exit_code=$$?; \
	if [ $$exit_code -eq 33 ]; then \
		echo ""; \
		echo "╔══════════════════════════════════════════════╗"; \
		echo "║  ✅ ALL TESTS PASSED (QEMU exit: $$exit_code)   ║"; \
		echo "╚══════════════════════════════════════════════╝"; \
	elif [ $$exit_code -eq 35 ]; then \
		echo ""; \
		echo "╔══════════════════════════════════════════════╗"; \
		echo "║  ❌ TESTS FAILED (QEMU exit: $$exit_code)        ║"; \
		echo "╚══════════════════════════════════════════════╝"; \
	elif [ $$exit_code -eq 0 ]; then \
		echo ""; \
		echo "╔══════════════════════════════════════════════╗"; \
		echo "║  ⚠️  QEMU exited normally (no isa-debug-exit)    ║"; \
		echo "╚══════════════════════════════════════════════╝"; \
	else \
		echo ""; \
		echo "╔══════════════════════════════════════════════╗"; \
		echo "║  ⚠️  QEMU exited with code $$exit_code (timeout/crash) ║"; \
		echo "╚══════════════════════════════════════════════╝"; \
	fi
	@echo "  Report: $(REPORT_DIR)/unit_test_$${timestamp}.log"
	@if [ -f $(REPORT_DIR)/unit_test_$${timestamp}.log ]; then \
		echo "--- Serial Output (last 80 lines) ---"; \
		tail -80 $(REPORT_DIR)/unit_test_$${timestamp}.log; \
	fi

test-all: test-host test-unit
	@echo ""
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     🎉 All Tests Complete!                            ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@echo "  执行的测试套件:"
	@echo "    1. Quick Test (60s)"
	@echo "    2. QEMU Hardware Simulation (150s)"
	@echo "    3. Unit Tests (120s)"
	@echo "    4. Comprehensive Tests (180s)"
	@echo "  总计: ~510 秒 (~8.5 分钟)"
	@echo ""

FAULT_RATE ?= 50

$(ARCH_BUILD_DIR)/kernel_chaos.bin: $(KERNEL_TEST_OBJS) $(RUST_LIB_CHAOS) $(LDSCRIPT)
	@mkdir -p $(ARCH_BUILD_DIR)
	$(LD) -T $(LDSCRIPT) -nostdlib -Map=$(ARCH_BUILD_DIR)/kernel_chaos.map --allow-multiple-definition -o $(ARCH_BUILD_DIR)/kernel_chaos.bin $(KERNEL_TEST_OBJS) $(RUST_LIB_CHAOS)

test-chaos: $(ARCH_BUILD_DIR)/kernel_chaos.bin user
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     Chaos/Fault Injection Tests (fault_injection=on)   ║"
	@echo "║     FAULT_RATE=$(FAULT_RATE)/1000                        ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@mkdir -p $(ISODIR)/boot/grub
	@cp $(ARCH_BUILD_DIR)/kernel_chaos.bin $(ISODIR)/boot/kernel.bin
	@mkdir -p $(ISODIR)/bin
	@cp $(USER_BUILD_DIR)/init.bin $(ISODIR)/bin/init
	@cp $(USER_BUILD_DIR)/eash.bin $(ISODIR)/bin/eash
	@cp $(USER_BUILD_DIR)/install.bin $(ISODIR)/bin/install
	@cp $(USER_BUILD_DIR)/fbterm.bin $(ISODIR)/bin/fbterm
	@cp $(USER_BUILD_DIR)/httpsrv.bin $(ISODIR)/bin/httpsrv
	@echo 'set timeout=0' > $(ISODIR)/boot/grub/grub.cfg
	@echo 'set default=0' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'insmod all_video' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'insmod gfxterm' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'set gfxmode=auto' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'terminal_output gfxterm' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '' >> $(ISODIR)/boot/grub/grub.cfg
	@echo 'menuentry "Edgine Chaos Test" {' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '    set gfxpayload=keep' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '    multiboot2 /boot/kernel.bin' >> $(ISODIR)/boot/grub/grub.cfg
	@echo '}' >> $(ISODIR)/boot/grub/grub.cfg
	@grub2-mkrescue -o $(ARCH_BUILD_DIR)/edgine_chaos.iso $(ISODIR) 2>/dev/null
	@mkdir -p $(REPORT_DIR)
	@timestamp=$$(date +%Y%m%d_%H%M%S); \
	echo "▶ Starting QEMU with fault injection (rate=$(FAULT_RATE)/1000, timeout: 120s)..."; \
	timeout 120 $(QEMU) $(QEMU_FLAGS) \
		-m 512 \
		-cdrom $(ARCH_BUILD_DIR)/edgine_chaos.iso \
		-serial file:$(REPORT_DIR)/chaos_test_$${timestamp}.log \
		-display none \
		-d cpu_reset 2>$(REPORT_DIR)/qemu_chaos_stderr_$${timestamp}.log || true
	@echo ""
	@timestamp=$$(ls -t $(REPORT_DIR)/chaos_test_*.log 2>/dev/null | head -1 | sed 's/.*chaos_test_//;s/\.log//'); \
	if [ -n "$$timestamp" ]; then \
		echo "╔══════════════════════════════════════════════╗"; \
		echo "║  Chaos Test Report                           ║"; \
		echo "╚══════════════════════════════════════════════╝"; \
		echo ""; \
		echo "--- Last 80 lines of serial output ---"; \
		tail -80 $(REPORT_DIR)/chaos_test_$${timestamp}.log; \
	fi

# SMP 测试核数 (S-9): 默认 2 核, 可用 make test-smp SMP_CORES=N 覆盖
SMP_CORES ?= 2

test-smp: all user $(KERNEL_IMAGE)
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     SMP Tests ($(SMP_CORES) cores)                                 ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@mkdir -p $(REPORT_DIR)
	@timestamp=$$(date +%Y%m%d_%H%M%S); \
	smp_log=$(REPORT_DIR)/smp_test_$${timestamp}.log; \
	timeout 60 $(QEMU) $(QEMU_FLAGS) \
		-m 512 -smp $(SMP_CORES) \
		$(QEMU_KERNEL_FLAG) $(KERNEL_IMAGE) \
		-serial file:$${smp_log} \
		-display none \
		-d cpu_reset 2>$(REPORT_DIR)/qemu_smp_stderr_$${timestamp}.log || true; \
	echo ""; \
	echo "--- SMP Test Output (last 60 lines) ---"; \
	tail -60 "$${smp_log}"; \
	if ! grep -q "\[SMP\] online CPUs: $(SMP_CORES)" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 '[SMP] online CPUs: $(SMP_CORES)' ($(SMP_CORES) 核未全部上线)"; \
		exit 1; \
	fi; \
	if ! grep -qE "\[SMP\] first user syscall from pid=[0-9]+([^0-9]|$$)" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 '[SMP] first user syscall from pid=N'"; \
		echo "  含义: 用户态从未真正执行 (无任何来自 Ring 3/CPL3 的 syscall);"; \
		echo "  注: 'Entering Ring 3' 打印在 iretq 之前, 不构成用户态已执行的证据."; \
		exit 1; \
	fi; \
	if ! grep -q "\[SMP\] TLB shootdown #" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 '[SMP] TLB shootdown #' (跨核 TLB 失效路径未触发)"; \
		exit 1; \
	fi; \
	if ! grep -qE "\[SMP\] TLB shootdown #[0-9]+ gen=[0-9]+ targets=$(SMP_CORES)([^0-9]|$$)" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 'targets=$(SMP_CORES)' 的 TLB shootdown (TLB shootdown 未覆盖全部 $(SMP_CORES) 核)"; \
		exit 1; \
	fi; \
	if ! grep -qE "\[VMM\] deferred-free admitted_total=[1-9][0-9]* released_total=[1-9][0-9]* pending=false" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 '[VMM] deferred-free admitted_total=N released_total=M pending=false'"; \
		echo "  含义: 延迟释放的帧未真正归还 PMM —— 入链后滞留 pending (代永远追不平),"; \
		echo "        或销毁路径从未被走到 (released_total 恒 0); 'pending=false' 必须同时成立,"; \
		echo "        否则 'released_total 非零' 可能只是滞留批次里漏还的少数几帧."; \
		echo "  对应 docs/plan/archive/tlb-shootdown-epoch.md S-10 的运行覆盖判据."; \
		exit 1; \
	fi; \
	if ! grep -q "\[SMP\] TLB probe PASS" "$${smp_log}"; then \
		echo "SMP TEST FAILED: 未在 $${smp_log} 中找到 '[SMP] TLB probe PASS' (运行期跨核 TLB 失效探针未通过)"; \
		echo "  对应 docs/plan/archive/tlb-shootdown-epoch.md §5 注入 3 的运行覆盖判据."; \
		exit 1; \
	fi; \
	if grep -q "\[SMP\] TLB probe FAIL" "$${smp_log}"; then \
		echo "SMP TEST FAILED: $${smp_log} 中出现 '[SMP] TLB probe FAIL' (跨核 TLB 失效未跨核传播)"; \
		echo "  含义: flush_tlb_remote 未登记远程失效 / 定向 IPI 未送达 / tlb_flush_all 退化为空."; \
		exit 1; \
	fi; \
	echo "SMP TEST PASSED: online CPUs = $(SMP_CORES), 且用户态已实际执行 (收到 Ring 3 syscall), 且 TLB shootdown 已覆盖全部核, 且延迟释放帧确有归还 (admitted/released 非零且 pending=false), 且运行期跨核 TLB 失效探针通过"

# 一次性覆盖 2/3/4 核 (S-9): 按核数循环调用 test-smp, 任一核数未达
# 「全部上线 + 用户态实际执行 (Ring 3 syscall)」即 exit 1 (fail-closed)
SMP_MULTICORE_CORES := 2 3 4

test-smp-multicore: all user $(KERNEL_IMAGE)
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     SMP Tests (cores: $(SMP_MULTICORE_CORES))                            ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@for n in $(SMP_MULTICORE_CORES); do \
		echo ""; \
		$(MAKE) --no-print-directory test-smp SMP_CORES=$$n || exit 1; \
	done; \
	echo ""; \
	echo "SMP MULTICORE TEST PASSED: 核数 $(SMP_MULTICORE_CORES) 全部通过"

# ============================================================================
# QEMU 调试脚本支持 (QEMU Debug Script Support)
# ============================================================================

.PHONY: qemu-debug qemu-debug-gdb qemu-headless qemu-network driver-test qemu-boot-test

# 使用 QEMU 调试脚本启动 (正常模式)
qemu-debug:
	@chmod +x scripts/qemu_debug.sh
	@./scripts/qemu_debug.sh -k $(ARCH_BUILD_DIR)/kernel.flat

# 使用 QEMU 调试脚本启动 (GDB 调试模式)
qemu-debug-gdb:
	@chmod +x scripts/qemu_debug.sh
	@./scripts/qemu_debug.sh -k $(ARCH_BUILD_DIR)/kernel.flat -d
	@echo ""
	@echo "╔══════════════════════════════════════════════╗"
	@echo "║  GDB Debug Session                           ║"
	@echo "╠══════════════════════════════════════════════╣"
	@echo "║  In another terminal, run:                   ║"
	@echo "║  gdb -x .gdbinit.edgine                      ║"
	@echo "╚══════════════════════════════════════════════╝"

# 无头模式 (Headless mode)
qemu-headless:
	@chmod +x scripts/qemu_debug.sh
	@./scripts/qemu_debug.sh -k $(ARCH_BUILD_DIR)/kernel.flat -D none

# 网络模式 (Network mode)
qemu-network:
	@chmod +x scripts/qemu_debug.sh
	@./scripts/qemu_debug.sh -k $(ARCH_BUILD_DIR)/kernel.flat -n

# QEMU 真实启动测试 (双架构门禁)
# 用法: make qemu-boot-test [ARCH=x86_64|aarch64|all]
qemu-boot-test:
	@chmod +x scripts/qemu_boot_test.sh
	@./scripts/qemu_boot_test.sh $(ARCH)

# ============================================================================
# 驱动测试 (Driver Tests)
# ============================================================================

driver-test: all $(ARCH_BUILD_DIR)/kernel.flat
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     Hardware Driver Tests                                ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@mkdir -p $(REPORT_DIR)
	@timestamp=$$(date +%Y%m%d_%H%M%S); \
	echo "[TEST] Starting driver tests in QEMU..."; \
	timeout 30 $(QEMU) $(QEMU_FLAGS) \
		-kernel $(ARCH_BUILD_DIR)/kernel.flat \
		-serial file:$(REPORT_DIR)/driver_test_$${timestamp}.log \
		-display none \
		-d cpu_reset,guest_errors,unimp 2>$(REPORT_DIR)/qemu_driver_stderr_$${timestamp}.log || true
	@echo ""
	@driver_log=$$(ls -t $(REPORT_DIR)/driver_test_*.log 2>/dev/null | head -1); \
	if [ -n "$$driver_log" ]; then \
		echo "--- Driver Test Output ---"; \
		cat "$$driver_log"; \
		echo ""; \
		echo "--- QEMU Warnings (if any) ---"; \
		qemu_err=$$(ls -t $(REPORT_DIR)/qemu_driver_stderr_*.log 2>/dev/null | head -1); \
		if [ -f "$$qemu_err" ] && [ -s "$$qemu_err" ]; then \
			cat "$$qemu_err"; \
		else \
			echo "No warnings."; \
		fi \
	fi

# ============================================================================
# 帮助信息更新 (Updated Help)
# ============================================================================

.PHONY: help-drivers

# 构建期开关总账（docs/plan/kernel-selftest-gating.md G2.5）:
# 只读展示 config/features.toml；生效源仍是三个 Cargo.toml，
# 一致性由 scripts/audit_features.py 在 ci/audit.sh quick 档对账。
.PHONY: config-help
config-help:
	@python3 scripts/audit_features.py --table

help-drivers:
	@echo ""
	@echo "╔══════════════════════════════════════════════════════════╗"
	@echo "║     Hardware Driver Commands                             ║"
	@echo "╚══════════════════════════════════════════════════════════╝"
	@echo ""
	@echo "  QEMU Debug Commands:"
	@echo "    make qemu-debug        - Start QEMU with VGA display"
	@echo "    make qemu-debug-gdb    - Start QEMU in GDB debug mode"
	@echo "    make qemu-headless     - Start QEMU in headless mode"
	@echo "    make qemu-network      - Start QEMU with network"
	@echo ""
	@echo "  Driver Test Commands:"
	@echo "    make driver-test       - Run hardware driver tests"
	@echo ""
	@echo "  Available Drivers:"
	@echo "    - VGA Text Mode (80x25)"
	@echo "    - Serial Port (COM1-COM4, UART 16550)"
	@echo "    - PIT Timer (8254)"
	@echo "    - PS/2 Keyboard"
	@echo "    - ATA/IDE Disk"
	@echo "    - PCI Bus"
	@echo ""
