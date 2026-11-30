# 编译产物级别名审计（D-2 前置②，go/no-go 正式判据）

日期：2026-11-30。对象：`other/build/x86_64/kernel.bin`（生产内核，`_kernel_end` 物理 0x328000）与 `other/build/aarch64/kernel.bin`。
背景：D-1 批次 1 回归实证「源码静态审计无法覆盖编译产物里的 RIP 相对寻址与汇编 thunk 取指面」，高半区化施工期又实证「别名基数二次施加」（IDT 门目标 bit47 折叠三连故障）。本审计在**链接产物**层面给出正式判定。

## 结论

**GO** —— 两个架构的链接产物均满足高半区化别名不变量，可进入 D-2 前置③（kview 恒等窗归零）与 D-2 本体。

## 不变量与核验结果

| # | 不变量 | x86_64 | aarch64 | 固化门禁 |
|---|--------|--------|---------|----------|
| 1 | 引导残留段之外一切 alloc 段 VMA 在高半区；引导残留段整体落在低半区窗口内 | ✓（6255 个可执行段全高半区；引导段 {`.multiboot1/.multiboot2/.boot.text/.bootbss`} ⊂ `[0x100000, 0x200000)`，与 kview 引导残留窗上界互锁） | ✓（引导段 {`.image_header/.text.boot/.bootbss`} ⊂ `[0x40080000, 0x40100000)`；其余全 ≥ `0xFFFF000000000000`） | `host-tests/tests/artifact_alias_audit_test.rs` |
| 2 | 非可执行 alloc 段无烘焙 LMA 指针（8 字节对齐字不得等于任一符号 LMA——静态指针必须已是运行时 VMA） | ✓ 零命中（豁免：`.multiboot1` 头部按规范携带物理装载地址 0x100000） | ✓ 零命中（豁免：`.image_header` 的 `text_offset` 等格式规范字段） | 同上 |
| 3 | `stub_addr!`/`stub_addrs` 源码形状锁：不得再叠加 `KERNEL_BASE`（三连故障 bug 直接回归锁） | ✓ | 同一源码 | 同上（`idt_stub_addr_helpers_have_no_double_alias`） |

补充核验（一次性人工复核，不在门禁内）：

- **反汇编立即数全量复核**：高半区代码中引用引导残留区 `[0x100000, 0x12e000)` 立即数的指令共 22 条，逐条归因——`read_elf_prefix_*`/`RamFsData::truncate`/`install_disk_root`/`deferred_free::*` 的 0x100000 系 1MiB 尺寸常量；`interrupt_late_init`/`cpu::init_msr` 的 0x100008 为 STAR MSR 高 32 位（`wrmsr` 操作数，非地址）；`calibrate_counter_hz` 的 0x1234de 为魔数；`CetSubsystem::init` 为 bit20 测试；`char::escape_debug_ext` 为 Unicode 区间算术；`RamFsData::get_or_alloc_block` 的 0x10040c 为上界比较常量。**真语义命中仅 2 处**，均为合法引导残留窗消费者：`check_boot_stack_canary`（`movabs $0x10d020` 读引导栈金丝雀）与 `sys_boot_install`/`boot::init`（内核物理基址 0x100000 语义）。
- **数据段低半区字全量扫描**：x86_64 八字节对齐字命中 `[0x100000, 0x400000)` 区间共 8 处（1 处 multiboot 头豁免 + 7 处 Unicode/浮点位集常量，均非 8 对齐值、非任何符号 LMA）；aarch64 同口径零命中。
- **运行时面**：QEMU boot 双架构 2/2（x86_64 'VFS ready' 里程碑）、reboot 双路径 R3、test-unit 285/285——IDT 门目标、LSTAR、GDT、KPTI 三别名均已在真实运行路径上验证。

## 残留风险（已知、已处置）

1. **源码级 `u32` 截断/别名二次施加**（本次三连故障的类别）：编译产物审计无法穷尽语义层截断（如 `as u32` 隐式收窄、错误的物理/虚拟换算）。结构性根治是 D-2③ 的 `UserReadPtr`/`UserWritePtr` 拷贝型 API 迁移（禁止地址裸算），本审计+形状锁是过渡期护栏。
2. **`.o` 重定位截断类**：`R_X86_64_32/32S` 对高半区符号会在链接期报 `relocation truncated`（aarch64 adrp 截断即此机制暴露），链接成功本身即证明无此残留。
3. **引导残留窗消费者的依赖面**：`check_boot_stack_canary` 等经恒等窗访问引导残留区，kview 恒等窗归零（#67）时必须同步改为 `phys_to_virt` 直射区路径——已列入 #67 验收清单。

## 复跑方式

```
make test-host        # artifact_alias_audit_test（3 用例）
```

产物缺失时测试 fail-closed panic，须先完成对应架构内核构建。
