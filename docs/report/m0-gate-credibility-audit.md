# M0 门禁可信度复核（R1-6）

日期：2026-12-08
关联：`docs/plan/v0.1-release-closure.md` R1-6、R1-7、R5-2
复核对象：`ci/audit.sh`、`scripts/*_test.sh`、`host-tests/tests/ci_entrypoint_unified_test.rs`

## 结论

R1-6 的四个复核对象均有可执行执法点，未发现“跳过即绿”的未收口通道。

1. 缺工具的腿由 `skip_leg` 记入独立台账；新增 `AUDIT_RELEASE=1` 发布证据模式后，
   台账非零即 `exit 1`，零读数腿不再能混进“全绿”。
2. QEMU 步骤的 12 个子腿各自把判据放在专项脚本内，`audit.sh` 只消费脚本退出码，
   不在聚合层二次 grep 日志；单一事实源成立。
3. 冷构建的缓存根是 `other/target`（`ci/build.sh --target-dir`），冷基线流程为
   `rm -rf other/target` 后 `./ci/build.sh all`；该流程由 R0-4 / R5-2 执行并记录，
   本项只确认路径与口径，不引用任何清缓存前的读数。
4. `full` 档的必需腿有两张单源清单（17 条 quick、11 条 full-only），并有文档反向
   对账；本次发布证据模式全量运行 `RC=0`，未执行腿 0 条。

## 1. 跳过腿的失败语义

`skip_leg` 的原始语义是“腿已进入但因环境缺失未执行”：只累加计数器与台账字符串，
打印黄字，不改变退出码。这一设计保证开发机缺 QEMU / Lockbud 时仍能跑其余腿，但也
意味着 `bash ci/audit.sh full` 的 `RC=0` 可能包含从未执行的腿，不能直接当发布证据。

现有调用点只有外部工具型腿：

- Lockbud：工具缺失、取证工具链缺失、缺 `rust-src`、工具与工具链版本不匹配，四种
  成因均走 `skip_leg`；
- UEFI：OVMF 固件缺失走 `skip_leg`；
- QEMU：`qemu-system-x86_64` / `qemu-system-aarch64` 不在 PATH 走 `skip_leg`。

Python 审计腿不走 `skip_leg`：缺 `python3` 或脚本不存在由 `audit_leg_missing` 直接
`exit 1`，属硬失败，不存在“缺脚本仍绿”的通道。

本轮把发布证据的口径机械化：`AUDIT_RELEASE=1` 时，`report_unexecuted_legs` 在打印
台账后检查计数，非零即 `err`（退出码 1）；计数为零则额外打印
“发布证据模式: 全部腿均有读数”。缺省 `AUDIT_RELEASE=0` 保持开发机行为不变。

结构锁 `test_r16_release_mode_rejects_skipped_legs` 锁三条：脚本头部必须给出
`AUDIT_RELEASE=1 ./ci/audit.sh full` 用法、模式变量必须有缺省值、台账函数必须把
模式与计数关联并在非零时 `err`。删掉任一环，host-tests 直接红。

## 2. QEMU e2e 断言单一事实源

`ci/audit.sh` 第 4 步包含 12 个子腿，全部采用同一形态：执行专项脚本、捕获真实退出
码、把全量输出写入 `other/build/log/audit_*.log`、终端只留尾部、按退出码打
`ok` / `err`。聚合层没有对启动日志再做一次 `grep` 判定，因此同一条断言不会出现
“脚本判过一次、audit.sh 又判一次”的双源。

| 子腿 | 判据载体 |
|---|---|
| 双架构启动 + P-62 feature 运行维 | `scripts/qemu_boot_test.sh all`（`FAIL_OK=0`） |
| VT 键盘 / 生产 `/dev` / `/dev/tty` | `scripts/qemu_vt_test.sh` |
| 线程组多轮压力 | `scripts/thread_stress_test.sh` |
| initramfs 载体 | `scripts/initramfs_boot_test.sh all` |
| wasmi stdio + mmap | `scripts/wasmi_boot_test.sh all` |
| WASI P3 覆盖 | `scripts/wasmi_wasi_test.sh all` |
| lockdep 构建面 | `scripts/lockdep_feature_probe.sh all` |
| aarch64 缺页 / COW | `scripts/aarch64_cow_boot_test.sh` |
| UEFI(OVMF) 引导 | `scripts/uefi_boot_test.sh`（先 `--probe` 再真跑） |
| x86_64 带盘切根 / devmnt | `scripts/x86_64_ahci_qd_boot_test.sh devmnt` |
| aarch64 EGFS 带盘 | `scripts/aarch64_egfs_disk_boot_test.sh aarch64` |
| reboot 双路径 | `scripts/qemu_reboot_test.sh all` |

边界：每个脚本内部仍各自解析自己的串口日志，因为它们观测的是不同里程碑；这不构成
同一断言的双源，但也不存在跨脚本的统一日志 oracle。新增 QEMU 腿必须继续遵守
“脚本内判定、聚合层只读退出码”的形态，否则本项的单源性质失效。

## 3. 冷构建基线

`ci/build.sh` 的内核构建显式使用 `--target-dir ../../other/target`，因此 cargo 的
默认 `target/` 不是本项目的构建缓存根；只删仓库根 `target/` 不构成冷构建。冷基线
流程必须删 `other/target`：

```bash
rm -rf other/target
./ci/build.sh all
```

R1-6 复核的是这条路径与“不得引用清缓存前读数”的口径；真正的冷构建耗时、warning
计数与测试读数属 R0-4 干净基线 / R5-2 全量门禁的发布证据，不在本报告里冒充已完成。
`other/target` 之外，`other/build/<arch>/` 保存的是引导与镜像产物，不是 cargo 缓存，
冷构建流程不要求删除它们；若发布证据要排除陈旧镜像，需按 R5-2 的镜像重出步骤单独
处理。

## 4. full 档必需腿

两张清单是单源：

- `AUDIT_REQUIRED_LEGS`：17 条，覆盖 quick 档全部审计腿，由 0.5n 的
  “期望清单 == 实际到位”断言逐条比对；
- `AUDIT_REQUIRED_LEGS_FULL`：11 条 full-only 存量审计腿，由 2e 段到位断言比对。

清单本身可能被整体摘腿而运行时仍自洽，故另有 P-69 反向对账：从 `AGENTS.md` §2.2
反引号点名的 `audit_*` / `scan_*` 脚本出发，要求每条都出现在两张清单之一；文档点名
而清单没有，直接 `exit 1`。本次运行读到“25 条文档点名腿全部在册”。

2026-12-08 发布证据模式全量运行读数：

- `AUDIT_RELEASE=1 bash ci/audit.sh full`，`RC=0`；
- 审计腿到位 17/17，P-49 存量腿到位 11/11，文档点名腿 25/25；
- 本轮因环境缺失未执行腿数 0；
- Lockbud 实编并分析 4/4 crate，零发现；
- QEMU 双架构启动 2/2，P-62 feature 运行维 4/4，线程压力 6/6；
- 全量输出 `/tmp/r16_audit_full.log`，各子腿证据在 `other/build/log/audit_*.log`。

边界：P-69 只对“文档点名过的腿”做反向对账。一条既未被 §2.2 点名、又未进两张清单
的新腿仍可能被静默摘除；这是文档与清单共同的覆盖边界，不是本次新增的缺口。新增
强制腿时必须同时改 §2.2 与清单，否则 P-69 不会替它兜底。

## 5. 对 G1 发布证据的影响

G1 的技术腿报告（`docs/report/g1-external-static-musl.md`）记录的是 R1-6 收口前的
运行；其脚本自身 fail-closed（`[G1] PASS >= 2`、无 `[G1] FAIL`、无 panic），不依赖
`ci/audit.sh` 的 skip 语义。但按发布计划，G1 作为 0.1 发布证据必须在 R1-2–R1-6 之后
以发布证据模式重跑，故 R1-7 仍保留 `[]`；本报告不把技术腿通过写成发布证据已完成。
