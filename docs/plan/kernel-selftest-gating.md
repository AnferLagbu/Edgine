# 内核启动期自测的闸门

> **定位**：真机启动会连带执行内核自测，最显眼的是 `display_init()` 无条件绘制的帧缓冲自检图案（色条/灰度/RGB 渐变/矩形/直线/圆/Wu 反走样）。本册把“测试是否进入出货镜像”从当前四套各自为政的控制面，收敛为一条**构建期政策**加一条**正负门禁断言**。
>
> **边界**：只处理启动期自测与用户态 init 探针的**门控形态**；不改探针本体、不改 `kernel_test` 整机单测路径、不把运行期总开关当默认机制、不引入 Kconfig 一类第二套构建配置语言（G2.5 以清单加对账替代）。

**基线**：`c564ba67`（`docs(agents): 记录用户授予的常设推送授权`）。

**出口定义**：

- 默认构建（`./ci/build.sh all`）的镜像里**不存在**四处启动期探针的代码；真机与 QEMU 默认腿都不再画自检图案。
- `KERNEL_FEATURES=kernel_selftest` 构建还原全部探针与读数，专项 QEMU 腿断言标记存在。
- 默认构建反向断言“标记不存在”，防止探针被重新无条件编入。

---

## G0 现状盘点（调研结论）

- **描述**：回答“当前有没有统一开关”。
- **方案**：不做代码改动；以源码为准列出四条控制面。
- **状态**：[X]
- **详情**：
  - **编译期**：`kernel_test`（整机单测镜像，跑完 `qemu_exit`，`src/kernel/lib.rs:505,516`）、`host-test`，以及 `egdf-testdev` / `dns-selftest` / `ahci-qd-probe` / `smp` / `preempt` / `kaslr` / `freg` 等诊断 feature。默认 features 只有 `lockdep`。
  - **内核启动期无条件探针（四处）**：
    1. `display_init()` → `framebuffer_self_test()`（`privileged/driver/display/mod.rs:801-807`）：纯色条、256 级灰度、对角 RGB 渐变、矩形/直线/圆/填充圆/Wu 反走样直线、调试文本，并做 `get_pixel` 读回校验。
    2. 帧缓冲 WC 写探针（同文件 `:120-175`）：`setup_framebuffer_wc()` 前后各写屏底 8 行（QEMU 800×600 实测 19,200 B）并打 TSC，结果只进日志。
    3. 跨核 TLB 探针 `tlb_probe_selftest()`（`src/kernel/lib.rs:1187`，位于 `boot_rootfs_and_probes`）：SMP 多核时分配两页、真打 IPI。
    4. NVMe MSIX-03 自测（`functions/driver/storage/mod.rs:350`）：`storage_scan_with(&devices, true)`（同文件 `:828`）启动期硬传 `true`，有 IRQ 时提交读命令并等 5 s。
  - **用户态 init**：`src/user/init/src/main.rs` 的文档注释是“fork / KPTI 隔离测试”；`_start` 顺序执行二十多个探针（`:112-160`、`:207-322`），只有 5 个用 `file_present(b"/bin/…")` 做载荷标记门控（`:136-148`，kbd / jc / js / ct / vt-ioctl）。
  - **图案为何留在屏上**：`gfx_console_init` 的 `resume` 在初始态只置位不重绘，注释明说“不会擦掉显示自检图案”（`privileged/console/mod.rs:68`）；后续只重绘脏行，图案长期留在背景。
  - **没有的东西**：内核没有启动命令行解析。`Multiboot1Info.cmdline` 字段存在（`privileged/boot/mod.rs:51`）但无消费者；MB2 tag 1 只在测试夹具里出现过（`arch/x86_64/acpi.rs:1771`）。今天无法用引导参数关任何探针。
  - **结论**：没有统一开关；四个面各自为政，图形自测是硬编码，且没有任何门禁消费 `[DISPLAY] self-test` 读数。

## G1 业界参照（Linux）

- **描述**：同类问题在 Linux 的成熟形态，作为本册取舍依据。
- **方案**：只吸收其结构，不照搬实现。
- **状态**：[X]
- **详情**：
  - **构建期分家是主机制**。KUnit 每条测试一个 `*_KUNIT_TEST`，可编成模块：不 `modprobe` 就永远不跑；只有内建才在启动时自动执行。`CONFIG_KUNIT_ALL_TESTS` 是唯一的“一键全开”，默认 n；文档明确写 `CONFIG_KUNIT` 不该进生产（会关掉 KASLR）。GPU 驱动同理：`CONFIG_DRM_I915_SELFTEST` 默认 n，还要再传 `i915.selftest=1` 才跑，帮助文本是“Recommended for driver developers only”。
  - **运行期参数只是后门**。`kunit.enable=0`、`cryptomgr.notests`、`lockdep=0`、`debug_locks=0`、`rcupdate.rcu_self_test=1` 共用一套 `__setup` / `early_param` / `module_param` 解析，落到 `/proc/cmdline`；默认值在编译期定死，参数只做覆盖。
  - **probe 路径不许有可见副作用**。显示只由 fbcon 输出文字；固件画面默认原样保留（deferred takeover），`fbcon=nodefer` 才立刻接管。屏幕上唯一的图像是开机 logo，`logo.nologo` 或 `fbcon=logo-count:0` 关掉。要画测试图案的是用户态工具（modetest、kmscube、Plymouth），不是内核 probe；驱动自测跑在私有缓冲或 debugfs 里，不上屏。
  - **测试与出货走不同入口**。`init=` / `rdinit=` 选用户态；发行版 init 是生产程序，kselftest 放在 `tools/testing/selftests` 单独跑。
  - **显示路径的横向对照**（D1 裁定依据）：Linux fbdev/DRM 的 probe 只做格式匹配与模式设置（格式靠 firmware/DT/EDID 描述符，错了修描述符，不读回像素）；U-Boot 只在 sandbox 单测 `test/dm/video.c` 里比对软件缓冲，`video_sync` 只做同步；barebox 的 `fbtest` 是手动命令，其 selftest 框架明确不进正常 config（理由是撑大体积）；udlfb 在模式设置成功后画一块绿屏做人眼确认。四家的生产路径都没有像素读回。
  - **结论**：Linux 也没有一个运行期 `selftest=0` 总开关。它的“统一”是三件事：一个解析器、一套命名、一条构建期政策。

## G2 政策：`kernel_selftest` feature，默认关

- **描述**：把“测试代码进不进镜像”收到一个编译期总开关。
- **方案**：
  - `src/kernel/Cargo.toml` 新增 `kernel_selftest = ["kernel-privileged/kernel_selftest", "kernel-functions/kernel_selftest"]`，**不加入** `default`。
  - `kernel-privileged` / `kernel-functions` 各自声明同名 feature（转发惯例同 `egdf-testdev`）。
  - 与 `kernel_test` 正交：后者是整机单测启动路径，前者只决定探针是否编入正常启动路径。
- **状态**：[X]
- **详情**：这是 Linux `CONFIG_KUNIT_ALL_TESTS` / `CONFIG_DRM_I915_SELFTEST` 的同构物——默认 n，测试腿显式开。`cargo build` 绕过 Makefile 时默认面仍然关闭，门不在 Makefile。

## G2.5 开关总账：`config/features.toml` + 机器对账

- **描述**：给构建期开关一份单源清单。三个 crate 的 `[features]` 现有 52 条（kernel 24 含 `default`、privileged 18、functions 10），散在 `Cargo.toml` 里，没有一处能回答“有哪些开关、默认开哪些、谁负责、哪些只该出现在测试腿”。
- **方案**：
  - 新增 `config/features.toml`，每条记 `name` / `crate` / `default`（bool）/ `kind`（`prod` | `debug` | `test`）/ `owner` / `summary` / `in_p62`（bool，是否已进 P-62 能力维）。
  - 新增 `scripts/audit_features.py`（纯文本解析，不需编译）：与三个 `Cargo.toml` 的 `[features]` 双向对账——Cargo 有而清单无 ⇒ 红（未登记）；清单有而 Cargo 无 ⇒ 红（陈旧条目）；`default` 数组与清单 `default = true` 的集合不一致 ⇒ 红；`kind = "test"` 出现在 `default` ⇒ 红。
  - 新增 `make config-help`：读同一份 toml 打表（name / crate / default / kind / 摘要），作为唯一的可视入口。
  - 对账腿接入 `ci/audit.sh` 的 quick 档早退分支之前（纯文本、秒级，不新增构建维度）。
- **状态**：[X]
- **详情**：
  - **不引 Kconfig**。Kconfig 是 kbuild 的前端，产物是 `autoconf.h` 的 `CONFIG_*` 宏；Cargo 工程的执行器是 feature，Kconfig 只能当第二套真源再投影成 feature 列表，两套 `depends on` 一旦不一致就没有裁判。EG 全历史没有 Kconfig（`git log --all -- '*Kconfig*'` 为空），仓库里唯一的 `Kconfig` 在参考树 `other/reference/Uinxed-Kernel-0.4.0/`。将来真要菜单，加一层读同一份 toml 的 TUI，不引第二种语法。
  - `kernel_selftest` 是清单的第一个用户：`kind = "test"`、`default = false`、`in_p62 = false`。G5 的负向腿管“默认镜像里没有探针串”，本册这条对账腿管“测试 feature 不进默认面”，两者判据不同，不互相替代。
  - **范围只到构建期**：`privileged/config/` 与 `functions/config/` 是运行期配置中心（常量集中、能力位、`/proc/sys/config`、sysctl），回答“当前内核是什么配置”，不并入本清单。
  - 清单只描述、不生成构建参数：`Cargo.toml` 仍是唯一生效源，脚本只做一致性裁判，避免造出“改了清单却没进编译”的假绿。

## G3 机制：四处探针按 feature 编入

- **描述**：默认构建**不编入**，而不是运行期 `if` 跳过。
- **方案**：
  - 显示两处：`display_init()` 内把 `framebuffer_self_test()` 调用包 `#[cfg(feature = "kernel_selftest")]`；`setup_framebuffer_wc()` 的 MTRR 设置本体保留（性能策略），只把前后两次 `probe_framebuffer_write()` 包进 feature。
  - TLB：`boot_rootfs_and_probes` 里的 `if !tlb_probe_selftest()` 段包 `#[cfg(all(feature = "kernel_selftest", target_arch = "x86_64"))]`。
  - NVMe：`storage_scan_with(&devices, true)` 的实参改为 `cfg!(feature = "kernel_selftest")`；`probe_nvme` 的 `run_selftest` 形参保留（热插拔重枚举仍传 `false`，`storage/mod.rs:488`）。
- **状态**：[X]
- **详情**：**D1 已裁乙**——默认构建不保留任何静默写读校验，`display_init` 里只留 `[DISPLAY] OK: WxHxBpp @ addr` 一行日志。理由两条：① `set_pixel` / `get_pixel` 共用同一个 `pixel_offset` 与同一套 `PixelFormat` 编解码（`framebuffer.rs:353-430`），写回读在 pitch 或 format 标错时**依然自洽通过**，只能证“这段内存可写可读”，补不了几何与格式这两个真正的花屏来源；② Linux fbdev/DRM、U-Boot、barebox 的生产 probe 都不做像素读回，写图案读回只出现在 POST / 产线 / 单测（G1 已列）。真机格式错由这行日志加人眼点屏发现；将来要自动验，走用户态读 `/dev/fb0` 比对基准，不进内核 probe。

## G4 入口：Makefile 传参，戳记防陈旧

- **描述**：Makefile 只做入口与产物一致性，不当唯一防线。
- **方案**：沿用现有 `KERNEL_FEATURES` 与 `.kernel_features` 戳记；测试脚本显式 `KERNEL_FEATURES=kernel_selftest`。不新增 Makefile 目标，不改戳记逻辑。
- **状态**：[X]
- **详情**：戳记已根治“切 feature 后静默复用旧库”（`Makefile:101-127`）。本册只增加一个 feature 名；现有 `KERNEL_FEATURES_STAMP` 的内容比较会自动让新旧构建互不命中。

## G5 防假绿：正负断言

- **描述**：默认构建断言“没有”，测试构建断言“有”。
- **方案**：
  - 正向（`KERNEL_FEATURES=kernel_selftest` 的 QEMU 腿）：日志必须含 `[DISPLAY] self-test: ALL PASSED`（失败形态 `[DISPLAY] self-test: N FAILURES` 也算探针真跑）、`[SMP] TLB probe`，有 NVMe 时含 `[MSIX-03]`。
  - 负向（默认构建）：`strings other/build/x86_64/kernel.flat | grep -c "Framebuffer Self-Test"` 必须为 `0`；默认 QEMU 日志不得出现 `[DISPLAY] self-test`。
  - 缺陷注入：临时删掉 G3 的 `#[cfg]`，默认构建的 strings 计数变 `1`，负向腿必须红；恢复实现后同一命令真绿，读数记入提交说明。
- **状态**：[X]
- **详情**：**D2 已裁甲**——新建 `scripts/kernel_selftest_test.sh`（模板 `scripts/egdf_user_driver_test.sh`，80 行），腿内三件事：默认构建 `strings` 计数断言 `0`、`KERNEL_FEATURES=kernel_selftest` 构建并断言日志、跑完复原默认构建。接入 `ci/audit.sh` full 档步骤 4，形态同 #108 丙（独立脚本腿，不改 `qemu_boot_test.sh` 既有判据）。不并入 P-62 能力维：`kernel_selftest` 不是能力位，`feature_caps_boot` 的 capabilities 行断言不适用。
  - **既有腿适配**：`scripts/uefi_boot_test.sh` 硬断言 `[SMP] TLB probe PASS`，腿内构建改为显式 `KERNEL_FEATURES=kernel_selftest`，跑完 trap 复原默认面——断言探针的腿必须自己构建含探针的面，不能靠上一条腿留下的镜像。
  - **落地读数**：默认面与 `--features kernel_selftest` 两面 x86_64 `cargo check --release` 均 0 error / 0 warning（仅 core/sha2 既有 future-incompat 提示）。`scripts/kernel_selftest_test.sh` 双侧真跑：默认 strings 计数 `0`、自测面 `1`；默认启动无 `[DISPLAY] self-test` / 无 `[SMP] TLB probe`，自测面 `-smp 2` 下 `ALL PASSED` 与 `TLB probe PASS` 同现。缺陷注入（拆掉模块 cfg 与调用/结论两对 cfg）后默认 strings 由 `0` 变 `1`，负向腿以「默认镜像仍含自检串（计数 1）」判红，恢复后真绿。

## G6 init：先行为门控，终态拆分

- **描述**：内核关掉后，用户态 init 仍会跑二十多个探针；根因是 `init` 本身就是测试程序。
- **方案（D3 已裁丙）**：
  - 丙（本期）：不拆代码，把二十多个探针的**调用**统一挂在一个全局标记后面，测试打包才注入该标记。标记在 `switch_root` 之前取（同 `vt_probe_enabled` 的理由：切根后 `/bin` 指向磁盘根，会被同名文件误触发）。`scripts/make_initramfs_cpio.py` 已有“包内路径 → 源文件”表，加一行加一个测试开关即可，**不得**进默认打包。
  - 乙（终态，另册）：拆成“启动原语 lib + `init` bin + `init-test` bin”。已另立 `docs/plan/init-test-split.md` 并落地（loader handoff 形态，`init.bin` 引用面不动）。
  - 甲（不做）：Rust 的 bin 各自独立编译，共享代码仍要先抽 lib，重构量与乙相当却没有边界收益，被乙支配。
- **状态**：[X]
- **详情**：Linux 的对应物是 `init=` 与 `tools/testing/selftests` 分离。丙是**行为门控**而非构建门控，与本册主政策不同构：它让生产启动不再跑探针（含 fork 忙等子进程占核），但探针代码仍随镜像。本期取丙，是因为 G6 属第二期、`init/main.rs` 已有 4939 行，用 5000 行重构换几十 KB 不划算；乙登记为终态，等独立施工窗口。
  - **落地形态**：`probe_if_selftest!(selftest, …)` 宏逐条挂门控（宏体内 `if`，探针本体与启动序列缩进不动）；两段 fork/KPTI/忙等/EEVDF/网络簇整段抽成 `vm_lifecycle_probes` / `runtime_probes`，门控在函数入口（`_start` 因宏包裹涨到 105 行、越过 clippy pedantic 百行上限，本仓禁用 allow 抑制，故以抽函数守线）。`switch_root_probe` / `dev_mount` / `install_stdio` 保持无条件——它们是生产启动原语，不属于探针。
  - **收尾补丁（本批追加）**：G6 首版把 TCP echo 服务与 `_start` 末尾 `busy_wait(b'+')` 留在无条件面。二者都不是生产语义：echo 只是 `qemu_boot_test.sh` 的 hostfwd 端到端靶子（该脚本头部已 `export SELFTEST_PAYLOAD=1`），忙等是 EL0 纯自旋、真机白烧一核。现改为 ① echo 的 fork 段整段进 `probe_if_selftest!`，生产启动不监听任何端口；② 末尾改 `idle_reap()`：`wait_pid(-1)` 走内核 `scheduler_block(WaitingForChild)` 真阻塞收割，无子进程时 `nanosleep(1s)` 让出 CPU。`busy_wait` 本体保留，仅由探针（APS-05 忙等子进程 / echo 失败驻留）使用。`scripts/qemu_liveness_probe.sh` 的就绪判据随之从 `[tcp] Listening` 改为生产必打的 `[DEVMNT] PASS`（兼容保留 echo 行），否则默认镜像每 boot 空等 30 秒；`echo_ok` 在默认镜像恒为 0，FROZEN 判据本就不依赖它。
  - **打包开关**：`make_initramfs_cpio.py --selftest-payload` 追加零字节 `bin/selftest`（不做成源文件，默认打包无从误带）；Makefile 新增 `SELFTEST_PAYLOAD`（默认 `0`）与 `.selftest-payload` 戳记（值变即让 cpio 失效，防切开关后回放旧载荷）。12 条断言 init 探针的 QEMU 腿在脚本头 `export SELFTEST_PAYLOAD=1`，`ci/audit.sh` full 档步骤 4 再统一 export 兜底；`qemu_vt_test.sh` / `x86_64_ahci_qd_boot_test.sh` 的自行重打处显式带 `--selftest-payload`。
  - **复原口径**：`qemu_vt_test.sh` / `x86_64_ahci_qd_boot_test.sh` 退出时重打 cpio，按当前 `SELFTEST_PAYLOAD` 决定是否带 `--selftest-payload`——测试链保留标记，否则会把后续腿需要的探针一起洗掉；出货构建（变量未开）复原的仍是无标记载荷。
  - **负向读数**：`scripts/kernel_selftest_test.sh` 两条腿都显式 `SELFTEST_PAYLOAD=0`，默认启动日志无 `[MSYNC]` / `[TIMERFD]` / `[COMPAT]`，但 `[DEVMNT]` 在 ⇒ init 走的是生产路径而非没启动。正向由 `scripts/initramfs_boot_test.sh x86_64` 验证：带标记后 `[TIMERFD]` / `[UACCESS]` / `[MSYNC]` / `[THREAD]` / `[EXEC]` 全量复现。

## G7 可先后门：`edgine.selftest=0/1`

- **描述**：运行期单点开关，只在确有现场排障需求时做。
- **方案**：MB2 tag 1 与 DTB `/chosen/bootargs` 两路解析，落到一个 `selftest::enabled(Kind)`；**默认值仍由 G2 的编译期政策决定**，参数只能覆盖。
- **状态**：[]
- **详情**：明确不作为默认机制。没有 G2 的默认关，这个参数只是给“已经全编进去”的镜像补救。

## G8 不做什么

- **描述**：本册明确排除的形态，避免施工时顺手扩大。
- **方案**：
  - 不把运行期总开关当默认机制（G7 只是后门）。
  - 不改 `kernel_test` 语义与 `make test-unit` 路径。
  - 不删探针本体，只改门控。
  - 不做生产期像素读回校验（D1 裁乙）；`probe_framebuffer_write` 保持原样（只测 TSC，不读回）。
  - 本期不拆 init crate（D3 裁丙，乙 另册）。
  - 不动 `lockdep` 默认常开（它是诊断，不是自测）。
  - 不把 PS/2 键盘的 `ps2_self_test` 纳入（`privileged/driver/input/keyboard.rs:336`，那是控制器 bring-up 复位，Linux 同样在 probe 里做）。
- **状态**：[X]

## 决策记录（已裁）

- **D1 显示静默校验**（已裁）
  - 描述：默认构建是否保留一次不上屏的单像素写读校验。
  - 方案：甲 保留 1 像素写读；乙 **采用**——完全不做，只依赖控制台日志与人眼可视检查。
  - 状态：[X] 裁乙。依据：自洽回读只证内存可写，抓不到 pitch / format；业界生产 probe 一致不做。
- **D2 正向腿位置**（已裁）
  - 描述：`kernel_selftest` 构建的断言放在哪条脚本。
  - 方案：甲 **采用**——新建 `scripts/kernel_selftest_test.sh`，形态对齐 `egdf_user_driver_test.sh`，接 `ci/audit.sh` full 档步骤 4；乙 并入 `qemu_boot_test.sh`。
  - 状态：[X] 裁甲。依据：`qemu_boot_test.sh` 的 feature 维只断言 capabilities 行，`kernel_selftest` 不是能力位；#108 丙已立“独立脚本腿接 full 档”的先例。
- **D3 init 拆分形态**（已裁）
  - 描述：生产 init 与测试 init 如何分家。
  - 方案：甲 同 crate 双 bin（不做）；乙 独立 crate（终态，另册）；丙 **采用**——全局标记门控探针调用，本期止血。
  - 状态：[X] 裁丙。依据：`init/main.rs` 4939 行、约 30 个探针函数、`init.bin` 40 处引用；丙约 20–30 行即可让生产启动不跑探针。

## 施工记录（读数）

- **G2/G3**：三处 `Cargo.toml` 登记（`kernel_selftest` 不进 `default`）；显示两处、TLB、NVMe 四处探针按 `#[cfg]` 编入，默认面调用点保留成对空实现（日志仍在帧缓冲锁外）。x86_64 双面 `cargo check --release` 0 error / 0 warning。
- **G2.5**：`config/features.toml` 52 条（kernel 24 / privileged 18 / functions 10），`scripts/audit_features.py` 双向 PASSED；负控制（临时删 `kernel-functions` 的 `kernel_selftest` 登记）报「Cargo 有但清单未登记 -> ['kernel_selftest']」并 rc=1，恢复后复跑 PASSED。`make config-help` 打表正常，`ci/audit.sh` quick 档早退前插 2c2 腿。
- **G5**：`scripts/kernel_selftest_test.sh` 双侧真跑通过（读数见 G5 详情）；接入 full 档步骤 4，排在 lockdep feature 腿之后、#108 丙 COW 腿之前，退出时复原默认镜像。
- **G6**：默认打包 31 条目、无 `bin/selftest`；`SELFTEST_PAYLOAD=1` 重打后 31 条目、含零字节 `bin/selftest`（归档 5134168 → 5134296 字节）。负向 QEMU 见 G6 详情；正向 `initramfs_boot_test.sh x86_64` 全绿。
- **G6 收尾（echo/终态）**：默认镜像启动日志 `[tcp] Listening` 计数 `0`，`[DEVMNT] PASS` / `[STDIO] PASS` 正常，心跳持续；`SELFTEST_PAYLOAD=1` 的 `initramfs_boot_test.sh x86_64` 全绿（timerfd / uaccess / msync / thread / exec / wasm 全量复现）。`kernel_selftest_test.sh` 双侧仍绿，生产路径到 `[DEVMNT]` 后无探针行。
- **七门槛**：本轮施工后统一跑 `AUDIT_RELEASE=1 bash ci/audit.sh full`，读数记入提交说明。

## 验收

| 腿 | 命令 | 判据 |
|---|---|---|
| 默认构建负向 | `SELFTEST_PAYLOAD=0 make ARCH=x86_64 all` + `strings other/build/x86_64/kernel.flat \| grep -c "Framebuffer Self-Test"` | `0` |
| 默认启动负向 | `SELFTEST_PAYLOAD=0 scripts/kernel_selftest_test.sh` | 日志无 `[DISPLAY] self-test` / `[SMP] TLB probe`；无 `[MSYNC]`/`[TIMERFD]`/`[COMPAT]`，`[DEVMNT]` 在 |
| 测试构建正向 | `scripts/kernel_selftest_test.sh`（内含 feature 构建 + QEMU） | `[DISPLAY] self-test: ALL PASSED` 与 `[SMP] TLB probe` 同时出现 |
| 缺陷注入 | 删 G3 的 `#[cfg]` 后重跑默认构建负向 | 计数变 `1`，腿红 |
| 开关对账 | `python3 scripts/audit_features.py`（quick 档内） | 三个 `Cargo.toml` 与 `config/features.toml` 双向一致；`kind = "test"` 不在 `default` |
| init 行为门控（G6 丙） | 默认构建 QEMU 启动日志 | 无 `[MSYNC]` / `[TIMERFD]` / `[UACCESS]` / `[COMPAT]` 等探针行；测试打包腿仍全量 |
| init 收尾（echo/忙等） | 默认构建启动日志 + `initramfs_boot_test.sh x86_64` | 默认无 `[tcp] Listening`、无忙等；测试打包腿 echo 端到端仍由 `qemu_boot_test.sh` 覆盖 |
| 七门槛 | AGENTS §2.3 全部 | 全绿 |

## 风险

- **失去全屏读回**（D1 裁乙的代价）：真机 pitch / format 错误只能靠 `[DISPLAY] OK` 日志与人眼点屏发现；自动验证留给将来的用户态帧缓冲回归腿，不在内核 probe 里补。
- **测试腿漏开**：G5 正负双向断言兜底；缺席判红，不读成“全绿”。
- **标记泄漏**（G6 丙的风险）：默认打包若误带 `/bin/selftest`，生产启动会跑全量探针。现状：标记不做成源文件，只能由 `--selftest-payload` 注入；`SELFTEST_PAYLOAD` 戳记保证开关切换必重打；负向 QEMU 腿断言探针行缺席，误带即红。
- **测试腿漏带标记**：任一条腿内部重建镜像却漏 `SELFTEST_PAYLOAD=1`，会把无标记载荷留给后续腿。现状：12 条腿脚本头显式 export，full 档步骤 4 再统一 export 兜底；漏带表现为断言「探针行缺失」直接红，不会被读成通过。
- **feature 组合膨胀**：只增加一个，且不进 P-62 能力维；构建矩阵不新增维度。清单的 `in_p62` 字段是这条的机器凭据。
- **清单漂移**：对账脚本双向判红（未登记 / 陈旧 / `default` 不一致），并接在 quick 档，不靠人记。
- **清单变成第二真源**：只描述不生成；`Cargo.toml` 仍是唯一生效源，脚本只当裁判。
- **init 拆分面大**：G6 独立成册，不与 G2/G3 同批。
