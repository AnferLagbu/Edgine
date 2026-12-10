# init 拆分：生产 init 与 init-test 分家

> 来源：`docs/plan/kernel-selftest-gating.md` 决策 D3 的**乙（终态）**。
> 本册只解决“init 本身就是测试程序”，不改变内核侧 `kernel_selftest` 政策。

## G0 现状盘点

- `src/user/init` 单 crate：`main.rs` 4987 行 + `bench.rs` 419 行，同一个 `init.bin`
  既是 PID 1 生产入口，也是全部用户态探针的载体。
- G6 丙已把探针调用挂到 `/bin/selftest` 标记后，生产启动不跑探针；但**探针代码仍
  链接进生产镜像**，`strings`、代码体积与地址空间都还在。
- 生产启动原语只有六项：`file_present` / `delay_ms` / `switch_root_probe` /
  `dev_mount` / `install_stdio` / `idle_reap`；其余约三十个 `fn` 全是探针。
- `init.bin` 在构建、打包、8 条 `verify_image_arch.py` 调用与盘装路径中被当作
  “PID 1 载体”引用；直接改产物名会外溢到 15 个文件、40 处引用。

## G1 拆分形态（D4 已裁：loader handoff）

- **甲（不做）**：cpio 按 `SELFTEST_PAYLOAD` 在 `init.bin` / `init-test.bin` 之间
  切换 `/init`。干净，但 8 条启动腿的架构自检、盘装路径与 `REQUIRED_SRC` 都要
  跟着分叉，回归面大于收益。
- **乙（采用）**：`/init` 恒为生产 `init.bin`；测试载荷额外带 `/bin/init-test`，
  生产 init 在**任何启动原语之前**检查 `/bin/selftest`，命中即 `execve` 交棒给
  `/bin/init-test`。PID 1 身份、进程组、fd 与根视图都由 execve 原样保留。
  - 生产 init 只剩启动原语 + 三行 handoff；探针代码**零链接**进生产镜像。
  - 既有 40 处 `init.bin` 引用、8 条架构自检、盘装路径全部不动。
  - handoff 失败（无 `/bin/init-test` 或 exec 返回）打印 FAIL 后继续走生产启动，
    不把测试载荷问题升级成停机。

## G2 启动原语 lib：`init-common`

- 新 crate `src/user/init-common`（`no_std` lib），承载 G0 列出的六项原语。
- `file_present` 与 `delay_ms` 同时被生产/测试两侧使用，一并下沉，避免复制。
- 文档注释随函数迁移，保持中文；两 bin 只 `use init_common::{…}`。

## G3 crate 拆分

- `git mv src/user/init src/user/init-test`，包名改 `init-test`，`main.rs` 与
  `bench.rs` 原样保留；删除六个原语定义，改从 lib 导入。
- 新建 `src/user/init`：`_start` = 标记 handoff + `switch_root_probe` +
  `dev_mount` + `install_stdio` + `idle_reap`。
- `src/user/Cargo.toml` members 增加 `init-common` 与 `init-test`，保留 `init`。

## G4 构建与打包

- Makefile 双架构各加 `$(USER_BUILD_DIR)/init-test.bin` 产物与 `objcopy` 规则；
  `USER_CPIO` 依赖它，保证打包前必新鲜。
- `make_initramfs_cpio.py` 布局增加可选条目 `bin/init-test`：仅在
  `--selftest-payload` 时收录；默认打包不出现，生产镜像不带测试二进制。
- `/bin/selftest` 标记语义不变：既作 init-test 的探针总闸，也作生产 init 的
  handoff 条件；两者同源，不会出现“交棒了但探针不跑”或反之。

## G5 验收

| 腿 | 判据 |
|---|---|
| 默认打包 | 条目不增、无 `bin/init-test` / `bin/selftest`；`init.bin` 为生产入口 |
| 默认启动 | 无任何用户态探针行；`[DEVMNT] PASS` / `[STDIO] PASS` 正常；无 `[tcp] Listening` |
| 测试打包 | 条目 +1（`bin/init-test`）且含 `bin/selftest`；PID 1 交棒后探针全量复现 |
| 交棒失败回退 | 标记在而 `bin/init-test` 缺失时打印 `[INIT] FAIL` 并继续生产启动 |
| 体积 | `init.bin` 相对拆分前显著下降；`init-test.bin` 承接原体积 |
| 七门槛 | AGENTS §2.3 全绿 |

## G6 施工记录（读数）

- `init-common` 下沉六项原语；`init-test` 由原 `src/user/init` 整目录 `git mv` 而来，
  `main.rs` 只删原语定义（-177 行），探针与 `bench.rs` 原样。
- 产物体积：x86_64 `init.bin` 12656 字节 / `init-test.bin` 78296 字节；
  aarch64 `init.bin` 70544 字节 / `init-test.bin` 111032 字节。
- 默认 cpio 双架构均 31 条目，无 `bin/init-test` / `bin/selftest`；测试打包 33 条目，
  两者都在。默认启动无 `[tcp] Listening`、无探针行，`[DEVMNT] PASS` 正常。
- `initramfs_boot_test.sh x86_64` 交棒后探针全量复现（TIMERFD / UACCESS / MSYNC /
  THREAD / EXEC / WASM 全绿）；`qemu_boot_test.sh x86_64` 与 `aarch64` 均通过
  （APS-05 双核 EL0、D6 echo 3 轮、FD 回收、P4 里程碑）。
- 生成器自测补三条：默认不含测试 init、源产物在场默认仍跳过、测试打包收录
  `bin/init-test` 与 `bin/selftest`。
- host-tests 形状锁重指 10 处：9 个探针类形状锁读 `src/user/init-test/src/main.rs`，
  `ci_aarch64_egfs_disk_leg_test.rs` 的 `[SWROOT]` 读 `init-common/src/lib.rs`；
  `make test-host` `RC=0`。
- 负控制（交棒失败回退）：测试归档保留 `bin/selftest`、删 `bin/init-test` 后真启动，
  串口依次出现 `[INIT] FAIL: exec /bin/init-test` → `[DEVMNT] PASS` →
  `[STDIO] PASS`，无停机、无 `[tcp] Listening`，回退路径成立。
  （G7 起交棒钩子已删除，该负控制改由内核 `rdinit` 回退承担，见
  `docs/plan/init-rdinit.md`；上述为 D3 乙历史读数。）
- 终态门禁：`AUDIT_RELEASE=1 bash ci/audit.sh full` → `AUDIT_RC=0`；`make test-host`、
  `make test-kernel-host`、`make -f Makefile.ci ci-rustdoc` 均 `RC=0`。

## G7 风险

> G7 收口：本册的“测试钩子留在生产 init”已由后续
> `docs/plan/init-rdinit.md`（G7 `rdinit=`）解决；生产 init 现为零测试符号，
> 测试载荷由引导器 `rdinit=/bin/init-test` 直接选中。以下保留拆分当时的风险记录。

- **测试钩子留在生产 init**：三行 `file_present` + `proc_exec`。它只在引导载荷
  自带标记时生效，信任域与内核镜像相同；若将来要求生产 init 零测试符号，可把
  handoff 上移到引导器（另册）。
- **双 panic handler / 双链接脚本**：两 bin 各自 `#![no_main]` + 同一 `link.x`，
  构建期即暴露重复符号；不引入运行期分叉。
- **execve 语义**：PID 1 交棒依赖内核 exec 保留 pid/进程组/fd；`execve` 已有
  独立门禁腿（`[EXEC]` / `[DYN]` / `[WASM]`），本册新增的是“从 PID 1 发起”。
- **标记泄漏**：默认打包仍由 `--selftest-payload` 单一入口注入；负向腿断言默认
  镜像无探针行，误带即红。
