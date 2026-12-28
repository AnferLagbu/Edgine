# 内核基线测试与故障注入根治修复

> 一句话说清为什么有这个计划：TM-3 收口时登记的两项既有基线问题并非生产缺陷，
> 而是测试自身的架构位判据错配与宽口径故障注入误伤全局分配器；单独立项修复后，
> 双架构内核测试套件首次能够完整跑到底。

## 工程计划 TB: 基线测试收口

### 背景

- **aarch64 PTE 位判定 FAIL**
  - 描述：`mm::cow::private_file_mapping_keeps_pcache_on_cow` 用 x86 逻辑位
    `PageFlags::WRITABLE.bits()`（bit1）判断 aarch64 原始 leaf PTE；aarch64 只读由
    AP[2]（bit7）置位表达，导致合法只读页被误判为"未清写"。
  - 方案：抽出共享的架构感知权限三元组 helper，统一 `test_mm.rs` 中 COW 相关测试
    的原始 PTE 判定；共享文件页测试也改用该 helper，避免其在 aarch64 上因 bit1
    恒为描述符类型位而空判。
  - 状态：[X]
- **`Proc::fork_cow_failure_rolls_back` 分配失败（误记为 512 MiB OOM）**
  - 描述：PMM 的 `arm_alloc_failure` 对所有 `alloc_page()` 计数，但
    `size_of::<Process>() == 2096 > PAGE_THRESHOLD(2048)`，子进程描述符经全局分配器
    走单页 PMM 分配并消耗一次注入；4 轮 `skip=1..4` 中最后一轮实际让四级页表帧
    全部成功，随后成功路径上的 `Box`/Vec 分配命中计数归零而触发
    `alloc_error_handler`（`Layout { size: 2096, align: 8 }`）halt 测试套件。
  - 方案：退役全局 PMM 计数注入；在 COW 子树克隆路径的四个结构帧分配点
    （child PML4/PDPT/PD/PT）增加仅 `kernel_test` 编译的按次失败钩子，测试以
    `skip=0..3` 逐一注入并断言 `sys_fork` 返回 0、父/数据帧引用计数不变、已建子树
    页表帧全部归还、无残留武装状态。
  - 状态：[X]
- **此前被 halt 掩盖的 ELF 测试**
  - 描述：套件原先停在 118/310（x86_64）与 118/281（aarch64）；修复后可跑到
    125/281，暴露 `elf::valid_minimal` 硬编码 x86_64 机器码 `0x3E`，在 aarch64
    裸机被 `EXPECTED_E_MACHINE` 拒绝。
  - 方案：测试使用编译期目标架构的 `EXPECTED_E_MACHINE`（host 未绑定架构时回退
    x86_64 机器码代表合法 ELF）。
  - 状态：[X]

### 目标

- **TB-1 aarch64 PTE 判据统一**：`test_mm.rs` 不再用 `PageFlags::WRITABLE.bits()`
  直接判原始 PTE；两个 COW 测试共用同一架构 helper。
- **TB-2 故障注入作用域限定**：删除 `PhysicalMemoryManager` 全局分配失败计数，
  COW 克隆失败注入只覆盖四个结构帧分配点，不拦截 `Process`/`Box`/Vec 等全局分配。
- **TB-3 全量内核测试跑到底**：双架构 `kernel_test` 完整结束并全部通过，暴露并
  收口被 halt 掩盖的测试问题。
- **TB-4 门禁收口**：构建、宿主/内核宿主测试、rustdoc、audit full 全部通过。

### 验证与收口判据

- `make test-host`：307 套 / 2072 passed / 0 failed。
- `make test-kernel-host`：12 + 913 + 801 = 1726 passed / 0 failed。
- x86_64 `make ARCH=x86_64 test-unit`：`ALL 307 TESTS PASSED (3 skipped)`。
- aarch64 `kernel_test.bin` QEMU（`-m 512 -smp 1`）：`ALL 265 TESTS PASSED
  (16 skipped)`；`fork_cow_failure_rolls_back` 与
  `private_file_mapping_keeps_pcache_on_cow` 均 PASS。
- `./ci/build.sh all`：`Passed: 6 / Failed: 0`。
- `make -f Makefile.ci ci-rustdoc`：x86_64 / aarch64 均 exit 0，0 源码级 link 错误 /
  0 私有项链接。
- `bash ci/audit.sh full`：`AUDIT_RC=0`，档位 full；未执行 2 腿仅缺
  `EGFS_INSTALLED_IMG_{X86_64,AARCH64}` 已安装盘镜像，与本工程无关。

状态：[X]（TB-1..TB-4 全部收口）。