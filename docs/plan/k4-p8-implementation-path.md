# K-4 P8 实现路径

> **历史归档（2026-12-09，R2-1）**：本册记录 K-4/P8 当时的实现路径与取证；K-4/P8 的根因与处置已由 `docs/report/k4-p8-root-cause.md` 记录，后续按触发式观察收口。册内 6 个 `[]` 已统一改为 `[~]` 归档，不再作为当前施工项。保留原文以便追溯，不删除证据；这不改写“P8 已修复”的结论，K-4 仍按触发式观察。

> P8 的失败签名是用户态取指缺页：`vec=14 err=0x14 rip=0x0 cr2=0x0`。已有证据排除了“内核 iret 投递 0 帧”和“线程入口指针为 0”，但还没有证明“哪条指令把控制流送到 0”。本册只定实现路径，不把 0/200 当作已修复。

## 已知事实

- **失败现场**
  - 描述：历史失败轮时间线约 8ms：`migrate pid=11 -> cpu=1`、`[IDT] user exception: vec=14 err=0x14 rip=0x0 rsp=0x40CFF0 cr2=0x0`、`exit: pid=13 code=13`、`[THREAD] FAIL: child-settid code=0`。`exit code == pid` 说明用户态缺页走了 `TerminateProcess(pid)`，不是超时或正常退出。
  - 方案：把该签名作为 P8 的唯一失败指纹，后续取样器不得用 `child-settid` 单键判因（P9 已证明它会被 CLEARTID 污染）。
  - 状态：[X]
  - 详情：`rsp=0x40CFF0` 落在第三片线程栈 `[0x40C050,0x40D050)`，距栈顶 `0x60`；文档 §20.2 的 `nm`/`readelf` 几何已确认不是栈溢出。

- **已排除项**
  - 描述：父线程的 `THREAD_PROGRESS >= 3` 检查先于 `child-settid`，失败 tag 仍是 `child-settid`，说明三个子线程都进过 `THREAD_PROGRESS.fetch_add`；`FORENSIC_IRETQ_CHECK` 在全部 5 个 `iretq` 前守卫，200 轮从未打印坏帧，且失败轮日志在 1.171s 后继续推进到 `[TIDCLEAR] PASS`/`[SIG] PASS`。
  - 方案：不再重复验证“入口指针为 0”和“iret 坏帧”；把取证聚焦到用户态控制流和用户栈。
  - 状态：[X]
  - 详情：`err=0x14` = 用户态 + 取指 + 页不存在，`cr2=0` 表明在地址 0 取指；剩下两种等价可能：(a) `call`/`jmp` 经一个读出 0 的槽；(b) `ret` 弹出 0 的返回地址。

- **线程启动 ABI**
  - 描述：`clone_thread` 的子分支在汇编内 `sub rsp, 8` 后 `jmp thread_trampoline`；这个 8 字节槽是 SysV 入口对齐垫片（代码注释称“伪返回地址槽”），不是 `thread_body` 的真实返回地址；`thread_body` 的真实返回地址由 `thread_trampoline` 的 `call entry` 压入。`thread_body` 返回后 `thread_trampoline` 调 `proc_exit(0)`。
  - 方案：把对齐垫片、`call entry` 压入的真实返回地址槽、以及 `thread_body` 的栈帧边界都纳入取证：若异常前最后一条用户控制流是 `ret` 且 `[rsp]` 为 0，先判断弹出的是真实返回地址槽、对齐垫片还是更外层槽，再决定查 trampoline 还是查 thread_body 栈帧；若最后一条是 `call`/`jmp`，检查被调用寄存器/函数指针来源。
  - 状态：[~]
  - 详情：见 [src/user/lib/src/sys.rs](../../src/user/lib/src/sys.rs) 的 `clone_thread` 子分支与 `thread_trampoline`，以及 [src/user/init/src/main.rs](../../src/user/init/src/main.rs) 的 `thread_body`。`sub rsp,8` 维持 SysV 入口对齐（栈顶 16 对齐，减 8 后 `rsp % 16 == 8`），但该槽内容没有任何初始化；它不是 `ret` 的正常目标，不能把“该槽为 0”直接等同于根因。

## 实现路径

- **P10-1：syscall 入口 per-CPU 环**
  - 描述：在 `syscall_dispatch_from_frame` 入口记录最近 8 次 `(pid, syscall_nr, user_rip, user_rsp)`；数据来自已构建的 `InterruptFrame`，不额外解引用用户指针。
  - 方案：per-CPU 固定数组 + 原子 head，禁止分配、禁止拿会睡眠的锁；只在用户态异常且 `rip < 0x10000` 时由异常打印路径读取本核环。记录点放在 `src/kernel/privileged/syscall/dispatch.rs` 的 `syscall_dispatch_from_frame` 开头，syscall 号取 `frame.rax` 的入口值（在 dispatch 改写返回值之前）。
  - 状态：[X]
  - 详情：`syscall_entry` 已在 [src/kernel/privileged/boot/isr.asm](../../src/kernel/privileged/boot/isr.asm) 构建 `InterruptFrame` 并调用 `syscall_dispatch_from_frame`；P10 不需要改入口汇编，避免破坏 `SYSCALL-CLOBBER-R12R14R15` 的寄存器契约。实现复用既有 P13 `forensic::syscall_note` 的 per-CPU 8 槽环，只增加 `SW_NR` 维度，记录点仍为 `dispatch.rs` 入口的 `f.rax`。

- **P10-2：退出清理 CLEARTID 环**
  - 描述：在 `robust::exit_cleanup` 记录最近 8 次 `(pid, clear_tid)`；用于一次性排除/坐实“CLEARTID 写到了线程栈”。
  - 方案：记录点放在读取 `clear_child_tid` 之后、`write_u32_user` 之前；只记录原始用户地址，不读该地址。异常打印时与 P10-1 的 `(rip, rsp)` 对齐展示。
  - 状态：[X]
  - 详情：`robust::exit_cleanup` 已按 `api::process_with` 取 `clear_child_tid`，并在写成功后才 futex 唤醒；见 [src/kernel/privileged/proc/robust.rs](../../src/kernel/privileged/proc/robust.rs)。`clear_tid` 与 `THREAD_TID`（`0x40A004`）或栈范围重叠时，直接指向 CLEARTID 假设。

- **P10-3：异常现场打印**
  - 描述：在 `idt/table.rs` 的 `[IDT] user exception` 打印点增加 P8 专用 dump：异常帧 `rip/rsp/cr2/err`、本核 P10-1/P10-2 环、以及 `[rsp-64, rsp+64)` 的 16 个 qword。
  - 方案：仅在 `vector == 14 && is_user_mode() && rip < 0x10000` 时触发；栈 qword 分 `below`/`above` 两段用 `copy_from_user` 有界读取，失败填 `NA`，禁止裸解引用。打印后仍走原 `TerminateProcess`，不改变控制流。
  - 状态：[X]
  - 详情：现有打印点在 [src/kernel/privileged/idt/table.rs](../../src/kernel/privileged/idt/table.rs) 的 `[IDT] user exception` 分支；该分支已经在 `Recovered` 时跳过，P8 属未恢复，位置正确。

- **P10-4：1000 轮取样器**
  - 描述：固定镜像、固定 `-smp 2`，跑 1000 轮 x86_64；取样器必须把 `[IDT] user exception: vec=14 err=0x14 rip=0x0` 作为独立失败指纹，不能只看 `[SCHED] SNAP END`。
  - 方案：复用 `scripts/thread_stress_test.sh` 的启动/超时/保活骨架，增加 P8 指纹 grep；每轮保留日志，至少保留命中轮和最后 20 轮。命中即停止长跑并转入 P10-5；1000 轮零命中按 rule of three 记录上界，不关闭 K-4。
  - 状态：[~]
  - 详情：现有脚本已检查 `[THREAD] PASS` / `[TIDCLEAR] PASS` / `conserve=ok`，但 P8 异常后仍可能继续走完后续探针；独立指纹可避免“下游 PASS 掩盖上游异常”。`THREAD_STRESS_HOLD_SECONDS` 用于覆盖 `SNAP END` 之后的窗口。

- **P10-5：按环判读根因**
  - 描述：用 P10-1 最后一条 syscall 的 `rsp` 与异常 `rsp` 的差值、P10-2 的 `clear_tid`、以及 `[rsp-64, rsp+64)` 内容分流，不再靠猜测。
  - 方案：
    - 最后 syscall `rsp == fault rsp` 或相差 8：优先查 syscall 返回路径/`ret` 槽，结合 `[rsp-8]`（`ret` 弹出的返回地址）与 `[rsp]` 是否为 0 区分 (b) `ret` 与 (a) 间接跳转。
    - `clear_tid` 落在故障线程栈范围：查 `CLONE_CHILD_CLEARTID` 的登记/回填是否把栈地址当 TID 槽，修登记校验或 clone 参数路径。
    - 最后 syscall `rsp` 明显高于 fault `rsp` 且中间有 `call`：查被调用函数指针/寄存器来源，重点看 `thread_trampoline` 的 `entry` 与 `thread_body` 的间接调用。
    - 最近无 syscall：纯用户态控制流，优先查 `thread_body` 栈帧与 `sub rsp,8` 伪返回槽。
  - 状态：[~]
  - 详情：P10 环只记录“进入内核瞬间”的用户 `rip/rsp`，无法覆盖纯用户态指令；因此 P10-3 的栈 qword 和用户态汇编检查仍是必要补充。不得用 P10 环单独证明内核无责。

- **P10-6：修复与回归锁**
  - 描述：根因确定后只做外科手术式修复，并留下能在无复现样本时也守住的回归锁。
  - 方案：候选修复按证据选择——① 在线程栈调用帧边界加 canary，并在 `thread_trampoline` 的 `call entry` 返回后校验；若 `ret` 链路被破坏，转为可归因 abort 而不是 RIP=0；对齐垫片只写诊断 sentinel，不冒充真实返回地址；② 若 CLEARTID 命中，收紧 clone 的 `child_tid` 校验或写入路径；③ 若 syscall 返回帧命中，修对应 usercopy/返回路径；④ 若确认 `thread_body` 栈帧被写坏，再定位具体写入者，不先用 canary “盖住”现场。回归锁优先做 host 形状测试 + kernel_test 环边界测试，不依赖 1000 轮长跑才能发现回归。
  - 状态：[~]
  - 详情：guard/canary 只能把“静默 RIP=0”变成“可归因 abort”，不等于根因修复；K-4 关闭仍要求根因 + 回归锁，或长跑有界结论并保留观察项。

## 验收与边界

- **验收**
  - 描述：P10 取证装置落地并通过双架构构建、host/kernel-host、QEMU 与审计；1000 轮 x86 长跑完成并留下逐轮日志/统计。
  - 方案：标准七门槛照跑；长跑单独记录命中数、失败签名、日志路径和 rule of three 上界。若命中，附 P10 dump 与根因分类；若零命中，K-4 保持 `[]`，不写成 `[X]`。
  - 状态：[~]
  - 详情：P10 是诊断代码，不是安全修复；不得用“加了诊断后不复现”证明插桩压制或缺陷已修。

- **边界**
  - 描述：P8 是触发式缺陷，不设固定工期；任何同签名复现立即插队当前窗口。
  - 方案：P10-1/P10-2 的记录面必须保持常量开销、无分配、无睡眠锁；若对启动时延有可见影响，改为专用 `p8-forensic` feature 构建并在报告中注明“插桩版/原始版”差异。
  - 状态：[~]
  - 详情：现有 0/200 的 95% 上界 ≤1.5%，1000 轮零命中只能把上界压到约 0.3%，仍不能证明不存在；关闭条件不放宽。

## 关联

- K-4 条目：[decision-d-kview-retirement.md](./decision-d-kview-retirement.md) 的「K-4：P8 用户线程 control flow 落到 RIP=0」。
- 既有证据：[tick-stall-architecture-verdict.md](./tick-stall-architecture-verdict.md) §十九/§二十。
- 归档插桩：[patches/p8-sampling/README.md](./patches/p8-sampling/README.md)。
- 线程启动：[src/user/lib/src/sys.rs](../../src/user/lib/src/sys.rs) `clone_thread` / `thread_trampoline`。
- 线程体：[src/user/init/src/main.rs](../../src/user/init/src/main.rs) `thread_body`。
- syscall 入口：[src/kernel/privileged/syscall/dispatch.rs](../../src/kernel/privileged/syscall/dispatch.rs) `syscall_dispatch_from_frame`。
- 异常打印：[src/kernel/privileged/idt/table.rs](../../src/kernel/privileged/idt/table.rs) `[IDT] user exception`。
- CLEARTID：[src/kernel/privileged/proc/robust.rs](../../src/kernel/privileged/proc/robust.rs) `exit_cleanup`。
