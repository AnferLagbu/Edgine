# 地址空间生命周期（Edgine 现状）

> 面向维护 `privileged/` 的开发者与排查 `fork`/`exec`/退出泄漏的人：说明一个用户地址空间从装载到回收由谁持有、谁注销，以及 mm 与页表两套计数为什么必须分层。工程口径见 [mm-lifecycle-project.md](../plan/mm-lifecycle-project.md) 的 M5，cr3 侧先例见 [cr3-lifetime-ownership.md](../plan/archive/cr3-lifetime-ownership.md)。

## 一条地址空间的两半

| 半边 | 载体 | 计数 | 归零动作 |
|---|---|---|---|
| 页表 | `Process.cr3`（x86 `CR3` / aarch64 `TTBR0`） | PMM 帧持有计数 `frame_inc` / `frame_dec` | `frame_dec` 归零才 `vmm_destroy_page_table`，按 leaf 归还数据页 |
| 描述符 | `Process.mm: AtomicPtr<MmStruct>` | `MmStruct.ref_count`（`mm_retain` / `mm_release`） | `mm_release` 归零才 `Box::from_raw` 回收 VMA 容器与 brk/mlock 元数据 |

二者不是一一对应：`fork` 走 COW **克隆出一棵新页表**（新 cr3、新帧计数）并**复制独立的 `MmStruct`/VMA 描述符**（TM-5/MM-02），父子各自持有 `ref_count = 1` 的描述符；`CLONE_VM` 线程则同时共享页表根与同一 `MmStruct` 并按指针 `mm_retain`。因此不能用 cr3 计数代替 mm 计数——否则共享同一描述符的一端退出时会拆掉另一端仍在用的 VMA 列表。

## 四个时点

1. **装载**：`load_elf_from_memory_with_interp` 建 `MmStruct`（`ref_count = 1`，创建者引用），按 PT_LOAD 建 VMA，写 `start_brk` / `brk` / `mmap_base`，最后 `Box::into_raw(mm)` 交给 `Process.mm`；失败时局部 `Box` 自行回收，不重复归还。
2. **继承**：`fork` 走 `Process::fork_mm_from` —— 读父槽位、经 `MmStruct::dup_for_fork` 克隆 VMA 列表与 brk/mmap/mlock 元数据（`Arc<AnonShared>` 仅加引用）、新对象 `ref_count = 1` 并分配独立 per-mm `mm_cid`，写入子槽位；`CLONE_VM` 走 `Process::inherit_mm_from` —— 读父槽位、写子槽位、`mm_retain` 共享同一描述符。functions 子树禁止 unsafe，裸指针与计数登记都收在 privileged 层。
3. **换表（exec）**：临时进程装载新 mm 后，`replace_user_space` 把新 cr3/mm 交给当前 PID；旧 mm 的这份引用在此注销。新 mm 是**所有权转移**（临时进程 → 当前进程），源槽位只清空、不 release。
4. **退出**：`Process::drop` 先按 `frame_dec(cr3)` 归零门销毁页表，再 `mm_release` 注销本进程那份 mm 引用；最后一个持有者归零时回收 VMA 容器。

## 为什么 `get_current_mm` 可以返回 `&'static`

缺页与 VMA 系统调用经当前任务的 `Process.mm` 取 mm。该借用成立的依据是：**当前任务自身持有一份 mm 引用**，只要任务还在运行，计数就不会归零，对象不会被 `mm_release` 回收。`fork` 子进程持有独立的新描述符（不与父共享）；`CLONE_VM` 线程共享同一描述符并各自持有一份引用，先退出的一方只减计数。

## 匿名共享映射（0.1）

`mmap(MAP_SHARED | MAP_ANONYMOUS)` 不再 fail-closed，而是绑定一个 `AnonShared` 对象：

- **对象**：`AnonShared { len, pages: BTreeMap<页内偏移, PhysAddr> }`，按需分配零页；对象自身对每页持一份 PMM 引用，每个用户页表 leaf 另持一份。
- **缺页**：按 `VMA.offset + (fault_va - VMA.start)` 取对象页；首次访问分配并清零，后续父子/多进程命中同一物理页；不复制、不标 COW。
- **fork**：TM-5 后父子各有独立 `MmStruct` 与 VMA 列表，但两个 VMA 指向同一个 `Arc<AnonShared>`（只加引用计数）；页表克隆对匿名共享区间只 `frame_inc` 子 leaf，跳过 COW 只读化。父子写读可见依赖同一物理页，不依赖 VMA 列表共享。
- **释放**：任一侧 `munmap`/进程退出只移除自己的 VMA 描述符并拆除自己的页表 leaf；最后一个 `Arc<AnonShared>` 归零时对象归还自身那份页引用，各页表 leaf 拆除时再各归还一份。QEMU 探针以 `sysinfo(2)` 的 `freeram`（真实 PMM 空闲帧）做前后计数，解除两页共享映射后读数回升 12 KiB（两页数据 + 页表 leaf）。
- **合并**：相邻匿名 VMA 只有 `shared` 与 `anon_shared` 对象都一致才合并；同 flags 的私有段不得吞掉共享段，否则缺页会误走 COW。
- **边界**：无 swap、无文件后端；`msync` 对匿名共享是合法 no-op（校验范围后返回 0）；`mremap` 扩容显式 `ENOTSUP`；fork 后父子 VMA 描述符独立，独立 `munmap`/`mprotect` 语义已由 TM-5 关闭 `MM-02`。

## 边界（不在本层解决）

- **`CLONE_VM` 仍按设计共享描述符**：线程组内 `mmap`/`munmap`/`brk` 互相可见；fork 后的进程则拥有独立 VMA 列表（各自 `munmap`/`mprotect` 不影响对方）。
- **没有 per-mm 激活集合**：mm 释放只保证无 Process 持有引用，不表达「哪些 CPU 仍驻留在该地址空间」；后者由 cr3 销毁路径的 TLB 协议与 per-mm 激活集合议题分别承担（见 [tlb-shootdown-epoch.md](../plan/archive/tlb-shootdown-epoch.md)）。
- **页面内容归页表**：`mm_release` 只回收描述符，不归还任何数据页；页帧由 `destroy_page_table` 的 leaf 遍历与帧计数负责。
