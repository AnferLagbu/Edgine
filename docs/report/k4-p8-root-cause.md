# K-4 / P8 `vec=14 err=0x14 rip=0`：根因与协议级根治

> P8 的直接原因是 COW 破页与陈旧 TLB 竞态；协议级根治把 COW 标记从“立即清”改为“延迟到所有在线核 TLB 代追平后清”，并给 `fork` 的只读化补上远程失效，同时覆盖核态 `uaccess`。

## 1. 结论

P8 不是页表 UAF，也不是内核 `iretq` 坏帧。历史证据已经确认这条因果链：

1. `fork` 把父进程线程栈页 PTE 置只读，并给帧打 COW 待破标；
2. 一个核先破页，`cow_handle_fault` 复用旧帧、把 PTE 改回可写，并 `frame_cow_clear`；
3. 另一个核仍持有旧的只读 TLB 条目，写栈时收到 `#PF`；
4. 旧路径的 COW 准入条件是 `info.access.write && present && frame_cow_test(old)`。
   此时帧上的 COW 标已被第 2 步清掉，条件为假，代码落到 `page_fault.rs` 的
   **普通匿名页分配**，分配一页零页并覆盖线程栈；
5. 栈上的返回地址被清成 0，`ret` 弹出 0，取指在 VA 0 触发 `#PF`：
   `vec=14 err=0x14 rip=0 cr2=0`。

`rsp=0x40D040/0x40DFF0` 只是“栈还在、内容没了”，不是栈溢出；`[P8] tables`
显示 PML4/PDPT/PD/PT 全部 `ref=1`、无 free 记录，也排除了页表帧 UAF。

本轮不再只修 EL0 入口，而是把 COW 标记的生命周期改成与 TLB 代绑定：

- 标记扩展为四态，破页后先进入“已破、不可清”，释放 `VMM_LOCK` 后才 arm；
- arm 后由 `tlb_gen_min_online` 追平本次破页代，才允许清 0；
- `fork` 的只读化登记远程失效，由 `release_lock` 统一发布新代并发 IPI；
- 核态 `uaccess` 遇到“页表已可写但仍报写权限故障”时，按陈旧 TLB 刷本页重试，不再直接停机。

因此对 x86_64 的 EL0 与核态 `uaccess` 两条 COW 路径，标记被提前清掉的协议窗口已闭合。aarch64 共用同一套 COW/TLB 代码，已重新构建并通过 TLS/THREAD/TIDCLEAR/SIG/COW 与全量门禁（含 DHCPv6/TCP e2e）；但启动早期 `SYNC!` 仍未定位，不能宣称启动日志零异常。

## 2. 现场证据

修复前第 76 次 churn boot 的串口输出（原日志后被同编号 boot 覆盖）：

```text
[K4PF] va=0x40D000 w=true p=true i=false
[K4PF] va=0x40D000 w=true p=true i=false
[K4PF] anon va=0x40D000 w=true p=true i=false
[P8] fault rip=0 rsp=0x40DFF0 err=0x14 cr2=0
```

同一 boot 的定向 PTE 环显示：

```text
seq=0x11 k=0 a=0x800000001f92a005 b=0x000000001f92a007 c=0x... va=0x40D000
          at=vmm_x86_64.rs:0x378      # COW 复用：只读 005 -> 可写 007，帧不变
```

`seq=0x11` 是 `cow_handle_fault` 的复用支路：帧计数 `<=1`，直接恢复 WRITABLE，
随后 `frame_cow_clear`。紧接着同一 VA 再次写 fault（`w=true p=true`），但旧代码
因为 COW 标已清而走了匿名分配，`[K4PF] anon` 即该分支。

`[P8] stack` 中 `0xDFC8=0x405456` 仍在、`0xDFE8=0`，说明只丢失了部分栈字，
符合“整页被零页替换/部分被重分配”，而不是整页未映射。

## 3. 两条独立竞态

### 3.1 标记清得太早

旧实现破页成功后立即 `frame_cow_clear`。`tlb_gen_publish_and_shoot` 只发布代并发 IPI，不等待远程 ack；在远程核真正处理 IPI 之前，它仍可能拿旧只读条目写栈并收到 `#PF`。此时标记已清，`frame_cow_test` 为假，旧代码就把这次 fault 当成“普通匿名缺页”。

上一版修复在 `handle_vma_fault_with_mm` 中增加了“PTE 已可写 ⇒ 刷本页重试”的规则，闭合了 EL0 可写 VMA 入口；但其他仍以 `frame_cow_test` 为判据的消费者（尤其核态 `uaccess`）仍会看到“PTE 只读 + 标记已清”的撕裂状态。

最终实现把这条 EL0 “PTE 已可写 ⇒ 刷页重试”也删掉了：延迟清标已经保证标记在 TLB 代追平前不清，`frame_cow_test` 重新成为充分判据；保留该兜底反而会在“文件私有映射 PTE 已可写、TLB 仍只读”时直接重试写 page cache。实测该形态会把 glibc 的 GOT/stdio 页写脏，复现 D7 C1 的 `Fatal error: glibc detected an invalid stdio handle`，因此 EL0 最终只认“present + 写 fault + 帧带标”。

### 3.2 `fork` 的只读化没有远程失效

`clone_user_page_table_cow` 直接改写父/子 PTE 并只做 `tlb_flush_all()`，没有登记远程 shootdown。父线程在其他 CPU 上可能继续持有可写 TLB 条目，写共享帧时不触发 COW；子进程随后复制该帧时，父子隔离与预期不一致。这不是 P8 的直接签名，但属于同一个 COW/TLB 协议缺口，必须一起补。

## 4. 实现

### 4.1 COW 标记四态

`src/kernel/privileged/mm/pmm.rs` 把每帧的 COW 字节从 0/1 扩展为四态：

| 值 | 含义 | 可清 |
|---:|---|---|
| 0 | 无标记 | - |
| 1 | `fork` 已置只读，等待破 COW | 否 |
| 2 | 已破 COW，仍在 `VMM_LOCK` 内，破页代未发布 | 否 |
| 3 | 已释放锁并 arm，等待 `tlb_gen_min_online` 追平 | 是 |

`frame_cow_test` 对 2/3 都返回 true，所以核态 `uaccess` 仍能把“只读 + 带标”识别为 COW；延迟排空只清 3，绝不清 1/2。

### 4.2 延迟清标流程

`src/kernel/privileged/mm/cow.rs` 的 `cow_handle_fault` 改为：

1. 持 `VMM_LOCK` 调 `cow_handle_fault_locked`；
2. 就地复用支路不再 `frame_cow_clear`，而是 `frame_cow_defer_clear`，把 1 变 2，并返回本次破页的唯一 token；
3. `Vmm::release_lock` 释放锁、发布破页代、发 shootdown；
4. 释放后 `frame_cow_arm_clear(phys, token)` 把 2 变 3，并挂入待处理环；
5. `deferred_free::release_tail` 在释放锁后调用 `pmm::drain_cow_pending(min)`；排空函数在持 PMM 锁后读取 `tlb_gen_now()`，只有 `min >= now` 才清 3 变 0。

三个关键点：

- **arm 必须在释放锁之后**：释放动作才发布本次破页代；arm 之前挂 3 会被旧代排空路径提前清掉。
- **排空在 PMM 锁内重读 `now`**：任一已 armed 的项，其破页代都在 arm 之前发布；arm 又发生在排空取 `now` 之前（PMM 锁串行化），所以 `min >= now` 必然覆盖该项的破页代。arm 在取 `now` 之后发生的，会因等 PMM 锁而仍是 2，被跳过。
- **token 防止旧 arm 清新一代的 2**：同一帧可能在旧 arm 尚未执行时被重新 `fork`/再次破 COW。`frame_cow_defer_clear` 每次生成新 token 并覆盖表项；`frame_cow_arm_clear` 只有读到 2 且 token 匹配才转 3。旧 token 自然失效。

`frame_cow_mark`、`frame_cow_clear`、`frame_cow_reset_locked` 都会撤销延迟清标：mark 遇到 3 会写回 1 并移除 token，旧环条目留给下一次排空消费；clear/reset 会移除 token 表项并清 0；`do_alloc`/`do_free` 统一走 reset，保证新持有者不继承旧标记。`COW_PENDING_COUNT` 计的是环条目而不是状态 3 的帧数，避免“重新 fork 把 3 改成 1 后计数与环长度脱节”。

环满或计数不一致时，`frame_cow_drain_pending` 退回全量扫描 COW 字节区，只清值为 3 的项；1/2 承载新一代语义，绝不清。常量：`COW_PENDING_CAP = 1024`、`COW_DEFER_SLOTS = 256`。

### 4.3 `fork` 补远程失效

`clone_user_page_table_cow_inner` 用 `cow_protected` 记录本轮是否真的清过可写位；若有且 SMP 在线核多于 1，调用 `deferred_free::mark_remote_shootdown()`。`Vmm::release_lock` 随后的 `tlb_gen_publish_and_shoot` 会把新代发给其他核，父线程不再长期持有可写旧条目。

### 4.4 核态 `uaccess`

`src/kernel/privileged/mm/page_fault.rs` 的 `break_cow_for_kernel_page` 增加前置分支：

```rust
if leaf.writable {
    // 页表已可写、本核仍收到写权限故障 ⇒ 他核破 COW 后本核 TLB 陈旧
    crate::privileged::mm::arch::tlb_flush_page(...);
    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    return true;
}
```

之后才是“只读 + `frame_cow_test` → `cow_handle_fault`”。这覆盖 aarch64 的 `AP[2]` 核态 `uaccess` 路径：以前 leaf 已可写但本地 TLB 仍只读时，函数会因“不是只读”直接返回 false，进而落入内核同步异常/停机；现在刷本页重试。

### 4.5 代码落点

- `src/kernel/privileged/mm/pmm.rs`：四态、环、token 表、`frame_cow_defer_clear`/`arm_clear`/`drain_pending`/`reset_locked`、`drain_cow_pending(min)`。
- `src/kernel/privileged/mm/cow.rs`：`cow_handle_fault` 释放锁后 arm；`cow_handle_fault_locked` 返回 `(phys, token)`；`fork` 侧 `cow_protected` + `mark_remote_shootdown`。
- `src/kernel/privileged/mm/deferred_free.rs`：`release_tail` 调 `pmm::drain_cow_pending(min)`。
- `src/kernel/privileged/mm/page_fault.rs`：EL0 恢复“present + 写 fault + `frame_cow_test`”单判据（删除 PTE 已可写刷页兜底，避免写脏 page cache）；核态 `break_cow_for_kernel_page` 保留 `leaf.writable` 刷 TLB 分支。
- `src/kernel/privileged/tests/test_mm.rs`：新增“就地复用后标记保留”“代未追平不清”“追平后清”三条断言。

## 5. 验证

### 5.1 x86_64 干净镜像

最终干净镜像由移除临时 `[COW] deferred clear observed` 打印后的内核重新组包；`strings kernel.bin` 对该字符串计数为 0。

同一 churn 负载（70 轮、每 10 轮 `fork`、SMP 2）：

| 构建 | boots | P8 | fails | 说明 |
|---|---:|---:|---:|---|
| 修复前 | 300 | 7 | - | 约 2.3% |
| 旧修复（仅 EL0 陈旧 TLB 分支） | 约 223 | 2 | - | i=63、i=76；未跑满 300，单靠该分支不够 |
| 旧修复（加 COW 准入，900 boots） | 900 | 0 | - | 单侧 Fisher `p≈5.8e-5`，95% 上界约 0.33%/boot |
| 本轮协议级，临时观测镜像（中间版本） | 300 | 0 | 0 | 宽 EL0 判据；后证实会写脏 page cache，已废弃，不能作为最终读数 |
| 本轮协议级，干净镜像 | 300 | 0 | 0 | 最终口径：`SUMMARY n=300 snap=300 p8=0 fails=0` |

干净镜像 smoke 已到 `[SCHED] SNAP END cpus=2 tasks=2 tg=5 conserve=ok`，同轮 `[K4-CHURN] done ok=70 cycles=70`。

### 5.2 回归中修正的 EL0 误判

最终收口前，`handle_vma_fault_with_mm` 一度保留“PTE 已可写 ⇒ 刷本页重试”的兜底。该兜底在 x86 干净镜像的 QEMU 回归里稳定复现 D7 C1 的 `Fatal error: glibc detected an invalid stdio handle`：glibc GOT/stdio 文件私有页的 PTE 已可写、TLB 仍旧时，刷页重试把 page cache 帧写脏。把 EL0 判据收回“present + 写 fault + `frame_cow_test`”后，clone3 连续 3/3 通过；aarch64 的 TLS 后线程腿也由挂起变为 `[THREAD] PASS`。因此最终代码不再保留该兜底，P8 的保证完全由延迟清标承担。

300 次长跑的实际读数是 `SUMMARY n=300 snap=300 p8=0 fails=0`：300 次 boot 全部跑到 `[SCHED] SNAP END`，`[K4-CHURN] done ok=70 cycles=70` 全出现，P8 签名 0 次，无 churn 自身失败。

读数所用镜像含 churn 探针；出货镜像是同一内核代码去掉探针后重建的（`other/build/k4_root_build10.log`），并另做 3/3 clone3 回归确认探针移除不改变结论。

裸机单元测试：`make test-unit` 输出 `RESULT: ALL 300 TESTS PASSED (0 skipped)`（`other/build/k4_test_unit6.log`），含新增的三条 COW 延迟清标断言。

host 测试：`make test-kernel-host` 通过，663 passed / 0 failed（`other/build/k4_kernel_host_final2.log`）；全量 `make test-host` 也通过（`other/build/k4_test_host2.log`）。

### 5.3 aarch64

aarch64 与 x86_64 共用：

- `arch/aarch64/exception.rs` 的 EL0 同步异常直接调用 `handle_user_page_fault`；
- 同一个 `handle_vma_fault_with_mm`、同一个 `cow_handle_fault`；
- TLB shootdown 走 SGI 13，`tlb_gen_publish_and_shoot` 同样“发布代 + 发 IPI，不等待 ack”。

所以本轮延迟清标与核态 `uaccess` 修复对 aarch64 的 EL0 与 EL1 路径同源生效。本轮新增 `pmm/cow/deferred_free/page_fault` 改动后已用 `make ARCH=aarch64 all` 重新构建，rc=0（`other/build/k4_arm_build6.log`）。

aarch64 运行期实证在本轮末取得突破（`other/build/log/k4_arm_smoke6.log`）：

- `[TLS] PASS`、`[THREAD] PASS`、`[TIDCLEAR] PASS`、`[SIG] PASS`、`[SCHED] SNAP END cpus=2 tasks=2 tg=5 conserve=ok` 全部出现；`[COW] PASS: cow-copy+cow-reuse+stack-grow` 也通过。此前“TLS 后挂起”的直接原因在最终 EL0 判据收敛后消失，说明宽口径“PTE 已可写 ⇒ 刷页”分支不仅写脏 x86 的 page cache，也拖死了 aarch64 线程腿。
- 独立冒烟镜像未挂 virtio-net，`[tcp] socket()=-22` 是“无网卡”环境的 `sm_socket` EINVAL，不是网络协议回归；全量 audit 的 aarch64 e2e 挂了 virtio-net，DHCPv6 运行时策略与 3/3 回显均通过（`other/build/log/audit_qemu_boot_all.log`）。
- 仍有一个独立异常：启动早期 `SYNC! ESR=0x92000006 FAR=0xFFFF000040080000 ELR=0x400988` 仍在，之后能继续进用户态、未被门禁判为失败，但尚未定位。
- churn 探针只进入 x86_64 的取证镜像，未进入 aarch64；出货 init 已把探针整体移除。aarch64 没有 70 轮线程 churn 的零命中样本，因此只能报“线程/TLS/COW 冒烟通过”，不能报“与 x86 同强度的 300 次竞态零命中”。

### 5.4 全量门禁

`ci/audit.sh full` 于 16:45–16:52 跑完：`→ 档位: full —— 覆盖步骤 0.5a–4 全部腿`、`本轮因环境缺失未执行腿数: 0`、`QEMU 真实启动测试: 2/2 通过 (门禁模式: FAIL_OK=0)`，日志无 `✗`，最终 `audit (full) 完成`（`other/build/k4_audit_full2.log`）。x86_64 侧覆盖 glibc G0/G1/G2/G3/G4/C1/L1，aarch64 侧覆盖 A1/G0/G1/G2/G3/G4/C1/L1 与 DHCPv6/TCP e2e。

## 6. 边界与后续

- **`COW_DEFER_SLOTS = 256` 满时 fail-closed**：`frame_cow_defer_clear` 保留 1/2/3 原状态，不提前清标；极端情况下标记可能长期滞留。是否扩容量或改可增长结构，需要按真实并发破页峰值再定。
- **环容量 1024，溢出退全量扫描**：`COW_PENDING_COUNT` 与实际环不一致时，`frame_cow_drain_pending` 扫全部物理页找状态 3；正确性由“只清 3”保证，最坏延迟是 O(total_pages)。
- **`MAP_SHARED` 可写映射**：若 PTE 被置只读，当前 EL0 规则仍可能走 COW 复制而非写回 page cache；该内核 ABI 是否支持 `MAP_SHARED` 尚未确认，需单列。
- **核态 `uaccess` 的“已可写 leaf”分支没有重试计数**：若某类非 COW 的内核写故障也表现为“用户 leaf 可写 + 写权限 fault”（例如 SMAP/PAN 未关），会刷页后重复 fault。当前路径只在 uaccess 恢复点内、且 x86 直接用户写基本走 HHDM，风险窄；但应在后续项里加“同 RIP/同地址连续恢复次数”上限，把非 COW 情况重新落回 fail-stop。
- **aarch64 启动早期 `SYNC!` 未定位**：`ESR=0x92000006 FAR=0xFFFF000040080000 ELR=0x400988`，之后系统继续进 EL0，线程/TLS/COW 与全量门禁均通过。它不再阻塞 K-4，但不能说 aarch64 启动日志零异常，需单列排查。
- **`COW_PENDING_COUNT` 的计数语义不能回退**：它现在计环条目，不是“状态 3 的帧数”。若改回后者，一个 3 被重新 fork 成 1 时计数递减但旧环条目仍在，计数归零会让排空提前返回，旧条目长期不消费并最终撑满环。
- **churn 探针已从 `init` 移除**：300 次读数用的是临时取证镜像；后续若要复跑，应把探针做成独立测试程序或补丁，不要常驻普通启动。

## 7. 交付

- 代码：`pmm.rs`、`cow.rs`、`deferred_free.rs`、`page_fault.rs` 及双架构注释同步；未提交，工作树可直接审阅。
- 补丁：`other/build/k4-p8-fix.patch`。
- 证据：`other/build/k4_clean_300.out`、`other/build/log/k4_clean_smoke3.log`、`other/build/k4_audit_full2.log`、`other/build/log/audit_qemu_boot_all.log`、`other/build/k4_clean_300.console`、`other/build/log/k4_clean_churn_*.log`、`other/build/k4_test_unit6.log`、`other/build/k4_kernel_host_final2.log`。
- aarch64：`other/build/k4_arm_build6.log`；boot 日志 `other/build/log/k4_arm_smoke6.log`。

一句话：**x86_64 的 P8 已从“入口绕过”推进到“标记生命周期与 TLB 代绑定”的协议级修复；干净镜像 300 次 churn 全部 PASS、P8=0（`SUMMARY n=300 snap=300 p8=0 fails=0`）。aarch64 线程/TLS/TIDCLEAR/SIG/COW 与全量门禁（含 DHCPv6/TCP e2e）已通过，但启动早期 `SYNC!` 仍未定位，不能宣称启动日志零异常。**
