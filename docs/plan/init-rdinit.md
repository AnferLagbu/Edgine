# init 启动参数：`rdinit=` 与生产 init 净化

> 来源：`docs/plan/init-test-split.md` G7「测试钩子留在生产 init」的收口。
> 本册把“选哪个 init”从生产 init 的运行期判断上移到内核启动策略，对齐 Linux
> `rdinit=` 的语义；不引入 `init=` / 真实根回退链。

## G0 起点（实施前）

- 生产 `src/user/init` 曾有 3 行测试钩子：`file_present("/bin/selftest")` +
  `proc_exec("/bin/init-test")` + `[INIT] FAIL` 回退。探针代码已零链接，但生产
  二进制仍携带测试产物路径名。G6 已删除，当前生产入口零测试符号。
- 内核 `launch_first_user_process()` 固定 `load_init_from_initramfs()`，后者硬编码
  `"/init"`；`BootInfo` 没有“PID 1 路径”字段。
- x86_64 引导链是 GRUB `multiboot2` + `module2`，MB1/MB2 信息块都带 cmdline；
  aarch64 是 QEMU `-kernel Image -initrd`，DTB `/chosen/bootargs` 已用于解析
  `edgine.rtc_epoch=`。两条 cmdline 通道都在，但内核尚未解析 init 路径。
- 测试载荷由 `SELFTEST_PAYLOAD=1` 打包，cpio 含 `/bin/init-test` 与
  `/bin/selftest`；默认载荷两者都不含。

## G1 语义（D4 已裁：Linux `rdinit=` 最小集）

- 新增内核命令行键 `rdinit=`，值为 initramfs 内的绝对路径；缺省 `/init`。
- 只实现 `rdinit=`：不做 Linux 的 `init=`、`/sbin/init`、`/etc/init`、`/bin/init`、
  `/bin/sh` 回退链。本内核没有真实根，回退链无消费面。
- `rdinit=` 指向的文件不存在 / 装载失败时，回退 `/init` 并打印一条 WARN；
  不把测试载荷的路径错误升级成停机。
- 路径长度上限 63 字节；空格分隔，不支持带空格的路径；首个合法 `rdinit=` 生效。
- 生产默认镜像不传 `rdinit=`，PID 1 仍是 `init.bin`；测试载荷显式传
  `rdinit=/bin/init-test`，内核直接装载测试 init，生产 init 完全不执行。

## G2 `InitPath` 值对象

- 在 `boot` 模块新增 `InitPath`：`[u8; 64]` + 有效长度，`Copy`，默认 `/init`。
- 提供 `parse_cmdline(&[u8]) -> Option<Self>`、`as_bytes()`、`as_str()`；
  非 UTF-8 回退 `/init`（SIMPLIFIED，路径来自可信引导参数）。
- `BootInfo` 增加 `init_path: InitPath` 字段；`BootInfo::new()` 用默认值。

## G3 x86_64：MB1/MB2 cmdline

- MB1：`flags` bit 2 + `cmdline` 物理地址，按 NUL 结尾读取，上限 512 字节。
- MB2：遍历 tag，取 type 1（cmdline），去尾部 NUL 后解析。
- 解析在 `boot::init()` 内独立完成，不改 `parse_multiboot1` / `parse_multiboot2`
  的既有返回形状，避免波及 20 余处测试解构。
- 物理地址统一经 `boot_phys_ptr()` 高半区直射区读取；只读、不构造长生命周期引用。

## G4 aarch64：DTB `/chosen/bootargs`

- `DtbInfo` 增加 `init_path: Option<InitPath>`；`/chosen/bootargs` 分支同时解析
  `edgine.rtc_epoch=` 与 `rdinit=`。
- `entry.rs` 把 `info.init_path` 持久化到 `dtb` 的 `OnceLock`，`boot::init()`
  经 `dtb::init_path()` 取用。

## G5 PID 1 装载

- `load_init_from_initramfs(init_path: &str)`：解包一次，先按 `init_path` 读 ELF；
  失败且路径不是 `/init` 时打印 WARN，再用 `/init` 重试，返回 `(pid, 是否回退)`。
- 回退成功时，调用方按实际路径 `/init` 打印 `Entering ... (init from /init)`，
  避免负控制日志把请求路径误报成已装载路径。
- ELF 读取 / PT_INTERP / 双映像装载抽成内部 helper，避免解包两次。
- 日志增加 `[USER] init path: ...` 与回退提示，供启动门禁读。

## G6 生产 init 与测试载荷

- 删除生产 init 的 `file_present` / `proc_exec` / `[INIT] FAIL` 三行钩子与相关
  import；生产 `_start` 只保留 `print_char` + 四原语。
- `SELFTEST_PAYLOAD=1` 时，`scripts/boot_module.sh` 统一给 x86 GRUB 加
  `rdinit=/bin/init-test`、给 aarch64 QEMU 加 `-append rdinit=/bin/init-test`；
  默认构建不传。
- `initramfs_boot_test.sh` 与 `qemu_boot_test.sh` 的自定义 GRUB / QEMU 参数同步
  补 `rdinit`；其余测试腿经 helper 自动获得。

## G7 验收

| 腿 | 判据 | 实测 |
|---|---|---|
| 默认镜像 | 无 `rdinit=`；PID 1 为生产 init；无探针行、无 `[tcp] Listening` | 双架构 `PID 1 path: /init`、`init from /init`、`[DEVMNT] PASS`、`[STDIO] PASS`；探针行为空 |
| 测试镜像 | 有 `rdinit=/bin/init-test`；PID 1 直接为 init-test；探针全量复现 | 双架构 `init from /bin/init-test`，`[TIMERFD]/[UACCESS]/[THREAD]/[MSYNC]/[EXEC]/[WASM]` 全 PASS |
| `rdinit` 缺失回退 | 测试归档删 `bin/init-test` 后仍传 `rdinit`：WARN + 回退 `/init`，生产启动继续 | 双架构 `rdinit /bin/init-test failed (-3); falling back to /init`，随后 `init from /init` + `[DEVMNT]/[STDIO] PASS`，无探针行 |
| 单测 | `InitPath` 解析、MB2 tag 1、DTB bootargs 三组单测 | 已加；`make test-kernel-host` 771 passed / 0 failed |
| 七门槛 | AGENTS §2.3 全绿 | 见 G7.1 |

### G7.1 实测读数

- `bash ci/build.sh x86_64`：`RC=0`（Passed 2 / Failed 0）。
- `bash ci/build.sh aarch64`：`RC=0`（Passed 2 / Failed 0）。
- `make test-host`：`RC=0`；新增 `init_rdinit_shape_test` 3 项、`InitPath`/MB2/DTB 单测并入门禁。
- `make test-kernel-host`：`RC=0`，771 passed / 0 failed。
- `./scripts/initramfs_boot_test.sh all`：`RC=0`，双架构测试载荷均 `init from /bin/init-test`，解包 32 条目，timerfd/uaccess/thread/msync/exec/wasm 全 PASS。
- 负控制（手工组包，双架构）：测试归档删 `bin/init-test`、保留 `bin/selftest`，仍传 `rdinit=/bin/init-test`；串口见 WARN 与 `init from /init`，随后 `[DEVMNT] PASS`、`[STDIO] PASS`，无 `[TIMERFD]` / `[THREAD]` / `[tcp] Listening`。
- 生产默认镜像（`SELFTEST_PAYLOAD` 未设，双架构）：`PID 1 path: /init`、`init from /init`，无 `rdinit` 日志、无测试探针行；默认 cpio 不含 `init-test` / `selftest`。
- `AUDIT_RELEASE=1 bash ci/audit.sh full`：`AUDIT_RC=0`（双架构 check + clippy pedantic + fmt + full 档 QEMU）。
- `make -f Makefile.ci ci-rustdoc`：`RC=0`（x86_64 + aarch64 两腿各 0 链接错误）。

## G8 风险

- **路径容量**：63 字节；超长/空值按“未指定”处理，回退 `/init`。
- **cmdline 信任域**：`rdinit=` 与内核命令行同域，能改 cmdline 的人本来就能换
  initramfs；本册不新增权限边界。
- **aarch64 DTB 解析**：`bootargs` 可能被引导器截断；只接受完整 `rdinit=` token，
  截断值按未指定处理。
- **测试腿遗漏**：未走 `boot_module.sh` helper 的脚本必须显式补 `rdinit`，由
  `initramfs_boot_test.sh` / `qemu_boot_test.sh` 两处自定义参数覆盖；新增腿复用
  helper 即可。
