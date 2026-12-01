; B07 MSI-X: vector 0x80-0x9F (irq80-127, MSI 第二段)
; =============================================================================
; isr.asm — x86_64 中断服务程序汇编 stub
;
; 为 IDT 初始化提供 32 ISR + 16 IRQ + syscall + recovery 入口。
; 栈帧布局与 InterruptFrame #[repr(C, packed)] 一致。
;
; ⚠ 教训 (TRACK-INIT-RING3): 绝对禁止在任何入口点 (syscall_entry,
; isr_common, irq_common) 的寄存器保存 (push) 之前插入修改通用寄存器
; 的调试代码 (如 out 0xe9, al)。入口点寄存器承载调用约定约定的值
; (syscall 号、异常码、中断向量), 修改即破坏, 不可恢复。
; 若需调试入口到达, 使用不修改寄存器的机制 (如内存写、LAPIC 调试)。
; =============================================================================

BITS 64

section .text

extern exception_handler
extern irq_handler
extern iretq_bad_frame
extern kpti_exit_trampoline

; B: 用户态入口帧搬迁与出口 trampoline.
;
; TSS.RSP0 固定指向 per-CPU entry stack：普通用户态中断/异常（非 IST 向量）
; 的硬件帧先落在该栈；IST 向量（NMI/#DF/#MC）仍落各自 IST 栈。入口在切到内核
; 页表后，无论帧来自哪个入口栈，都把完整帧 (15 regs + int_no/err + 5 硬件帧
; = 22 qword) 搬到当前任务内核栈，handler 因此始终在任务栈运行。
; 出口不切回用户 CR3 后从任务栈 iretq (任务栈不在用户页根中)，而是在 per-CPU
; trampoline 栈上重建 5 项 iretq 帧 + CR3，交给 `kpti_exit_trampoline` 切表并
; iretq。trampoline 栈顶页已由 KPTI 映射进每份用户页表。
ISR_USER_FRAME_QWORDS equ 22
ISR_USER_FRAME_BYTES  equ (ISR_USER_FRAME_QWORDS * 8)

; SyscallPerCpu 字段偏移 (与 gdt.rs 布局一致). 前移到入口宏之前: 入口帧搬迁与
; 出口 trampoline 在文件前部就要用 [gs:KERNEL_RSP_OFF] / [gs:USER_PML4_OFF].
KERNEL_RSP_OFF  equ 0
KERNEL_PML4_OFF equ 8
USER_PML4_OFF   equ 16
USER_RSP_OFF    equ 24
; TRAMPOLINE_TOP_OFF: 本文件出口 trampoline 构建帧前读取; 消费方还包括
; proc/switch.asm 的用户态出口. 三者偏移必须与 gdt.rs 字段顺序严格一致.
TRAMPOLINE_TOP_OFF equ 32
; SCRATCH_R12/R14/R15_OFF (SYSCALL-CLOBBER-R12R14R15): syscall 入口在切到内核栈
; 之前暂存用户 r12/r14/r15 的 per-CPU 槽位 (见 syscall_entry 入口注释).
SCRATCH_R12_OFF equ 40
SCRATCH_R14_OFF equ 48
SCRATCH_R15_OFF equ 56

; 保存用户 rax/rdi/rcx，建立帧基址 rax.
; 布局: [rax]=user rcx, [rax+8]=user rdi, [rax+16]=user rax,
;       [rax+24]=硬件 iretq 帧 (RIP/CS/RFLAGS/RSP/SS).
%macro SAVE_USER_AND_FRAME_BASE 0
    push rax
    push rdi
    push rcx
    mov rax, rsp
%endmacro

; 入参: rax = 上面的帧基址, rdi = 用户 CR3.
; 出参: rsp = trampoline 栈上的 [RIP,CS,RFLAGS,RSP,SS,CR3] 帧;
;       用户 rax/rdi/rcx 已恢复. 调用方负责最后的 swapgs.
%macro BUILD_TRAMPOLINE_FROM_BASE 0
    mov rsp, [gs:TRAMPOLINE_TOP_OFF]
    push rdi
    push qword [rax + 24 + 32]
    push qword [rax + 24 + 24]
    push qword [rax + 24 + 16]
    push qword [rax + 24 + 8]
    push qword [rax + 24 + 0]
    mov rcx, [rax + 0]
    mov rdi, [rax + 8]
    mov rax, [rax + 16]
%endmacro

; ── Phase 3: iretq 前最终帧校验 ─────────────────────────────────────
; stage: 1=isr_common, 2=syscall_entry, 3=irq_common.
; 正常路径只做比较; 非法帧把 rsp (RIP 槽) 传给 Rust 取证后 halt, 不改返回语义.
%macro FORENSIC_IRETQ_CHECK 1
    cmp word [rsp + 8], 0x23
    je %%user
    cmp word [rsp + 8], 0x08
    jne %%bad
    cmp qword [rsp], 0x1000
    jb %%bad
    jmp %%done
%%user:
    cmp qword [rsp], 0x400000
    jb %%bad
    jmp %%done
%%bad:
    mov rdi, %1
    mov rsi, rsp
    call iretq_bad_frame
    ud2
%%done:
%endmacro

; 用户态 CR3 临时保存 (KPTI: 汇编在切换到内核页表前写入, Rust page fault handler 读取)
section .bss
align 8
global USER_CR3_SAVE
USER_CR3_SAVE: resq 1

; F-A: 全局内核根表物理地址副本. 必须与 USER_CR3_SAVE 同页 —— 该页被 kpti
; 映射进每一份用户页表, 因此可在「GS 仍是用户 / CR3 仍是用户表」时无依赖读取.
; 用途: 入口先无条件换到内核表, 再 swapgs, 使中间态恒为「GS=用户 / CR3=内核」
; (可被 GS_BASE==0 分支正确识别), 彻底消除「GS=内核 / CR3=用户」窗口.
global KERNEL_ROOT_SAVE
KERNEL_ROOT_SAVE: resq 1

; ── V9 定向注入器 (仅验收用, 默认全 0 = 完全不生效) ──────────────────
; 与上面两个槽同页, 因此在「CR3 仍是用户表」时也能读写.
; 用 `int 2` 在精确指令边界触发 NMI 向量: 不受 IF 屏蔽, 走真实 NMI 处理路径,
; 且原样复刻当时的 (CS, GS, CR3) 组合 —— 这是把概率压测换成确定性判据的手段.
global INJ_ARMED
INJ_ARMED: resq 1
global INJ_DEPTH
INJ_DEPTH: resq 1
global INJ_LEFT
INJ_LEFT: resq 1
global INJ_C1
INJ_C1: resq 1
global INJ_C2
INJ_C2: resq 1
global INJ_C3
INJ_C3: resq 1
global INJ_C4
INJ_C4: resq 1
; 逐点使能掩码: bit0=P1 bit1=P2 bit2=P3 bit3=P4. 用于单点 A/B 定位.
global INJ_MASK
INJ_MASK: resq 1
; V9-b: syscall 入口窗口注入点 (SW) 的命中计数 —— 见 INJECT_POINT_SW 宏注释.
global INJ_C6
INJ_C6: resq 1


; 切换回 .text 段, 后续代码必须在 .text 段 (不能在 .bss)
section .text

; ── V9 注入宏: 纯内存操作, 不动任何寄存器 (rdx 此刻存着实际 CR3) ──────
; 参数 1 = 点号(1..4), 参数 2 = 本帧 int_no 相对 rsp 的偏移.
; 必须排除「外层本身就是 NMI」: NMI 用 IDT IST=2, 再 int 2 会复用同一条 IST
; 栈, 把外层 NMI 的帧覆盖掉 —— 那是注入器伪影, 不是被测缺陷.
%macro INJECT_POINT 2
    cmp qword [rel INJ_ARMED], 0
    je %%skip
    cmp qword [rsp + %2], 2
    je %%skip
    test qword [rel INJ_MASK], (1 << (%1 - 1))
    jz %%skip
    cmp qword [rel INJ_LEFT], 0
    je %%skip
    ; 原子占位: 非原子 cmp+inc 在两核并发时会漏掉 dec, 使门控永久卡住.
    lock bts qword [rel INJ_DEPTH], 0
    jc %%skip
    cmp qword [rel INJ_LEFT], 0
    je %%release
    dec qword [rel INJ_LEFT]
    inc qword [rel INJ_C%1]
    int 2
%%release:
    lock btr qword [rel INJ_DEPTH], 0
%%skip:
%endmacro

; ── V9-b 注入宏: syscall 窗口专用 (纯内存操作 + int 2, 不动任何寄存器) ──
; 与 INJECT_POINT 的差别: 此处没有中断帧 (int_no 不在栈上), 且目标状态固定为
; 「GS=内核 / CR3=用户」—— 正是 F-A2 要收口的窗口。参数 1 = 点号 (仅支持 6,
; 即 syscall 入口窗口; INJ_MASK bit5 = 0x20 使能)。注入的 int 2 走 NMI 门
; (IST=2), 进 isr_common 的 F-A2 分支, 返回后 syscall 入口继续执行 ——
; 修复生效判据: 系统存活、INJ_C6 增长、注入预算耗尽后 [SCHED] SNAP END 仍达成;
; 未修复判据: 本轮 25s 超时静默停摆 (与生产停摆同形态)。
%macro INJECT_POINT_SW 1
    cmp qword [rel INJ_ARMED], 0
    je %%skip
    test qword [rel INJ_MASK], (1 << (%1 - 1))
    jz %%skip
    cmp qword [rel INJ_LEFT], 0
    je %%skip
    ; 原子占位: 防止注入窗口内嵌套重入 (与 INJECT_POINT 同一机制).
    lock bts qword [rel INJ_DEPTH], 0
    jc %%skip
    cmp qword [rel INJ_LEFT], 0
    je %%release
    dec qword [rel INJ_LEFT]
    inc qword [rel INJ_C%1]
    int 2
%%release:
    lock btr qword [rel INJ_DEPTH], 0
%%skip:
%endmacro

; ── 通用 ISR stub (无 CPU 错误码) ───────────────────────────────────────
%macro isr_noerr 1
global isr%1
isr%1:
    cli
    push 0
    push %1
    jmp isr_common
%endmacro

; ── ISR stub (CPU 已推入错误码: 8,10-14,17) ────────────────────────────
%macro isr_err 1
global isr%1
isr%1:
    cli
    push %1
    jmp isr_common
%endmacro

; ── 通用 IRQ stub ───────────────────────────────────────────────────────
%macro irq_stub 2
global irq%1
irq%1:
    cli
    push 0
    push %2
    jmp irq_common
%endmacro

; ── 通用入口: 保存寄存器 → exception_handler ────────────────────────────
; 栈布局 (进入 isr_common 时):
;   [rsp+0]  = int_no
;   [rsp+8]  = err_code
;   [rsp+16] = RIP      (CPU 推入)
;   [rsp+24] = CS       (CPU 推入)
;   [rsp+32] = RFLAGS   (CPU 推入)
;   [rsp+40] = RSP      (CPU 推入)
;   [rsp+48] = SS       (CPU 推入)
isr_common:
    ; ── DF 归一 (静默抖动根因): 异常入口必须 cld ────────────────────
    ; 用户态 memmove/memcpy 的反向复制窗口会 std; 若异常正好落在
    ; std 与 cld 之间, 内核继承 DF=1. 此后任何 rep movs*/rep stos*
    ; 反向执行 → 冲掉自身返回槽 → ret 跳到 1/栈地址 → #UD.
    ; 只影响内核方向标志; 用户 RFLAGS 由 CPU 压栈, iretq 原样恢复.
    cld
    ; ── F-C 护栏: 内核态取指 #PF 立即停机留现场 ────────────────────
    ; 实测依据 (qint_fail_2.log 尾段 3000 条记录中 2946 条): 停摆自旋环的
    ; 唯一 RIP 是 IdtManager::instance, 错误码 e=0010 (supervisor 取指 +
    ; not-present), 且 CR2 == RIP. 该环**从未进入** Rust 的 PageFaultHandler
    ; —— 因为 `call instance` 这条指令自身取指就缺页, 而 instance 在 entry
    ; 页之外. 所以 Rust 侧已有的 `PageNotPresent => Panic` 分支不可达,
    ; 护栏必须放在汇编入口, 且满足三个硬条件:
    ;   ① 代码位于 entry 页内 (用户页表唯一映射的内核 text 页);
    ;   ② 不读 GS —— 此刻 GS base 可能仍为 0;
    ;   ③ 不访问任何全局内存 —— 此刻 CR3 可能仍是用户页表.
    ; 判据: vector==14 且被打断 CS==0x08 且 CR2==被打断 RIP.
    ; 内核 text 恒映射且内核不执行用户地址, 故该组合不存在可恢复情形.
    ; 现场存寄存器 (HMP `info registers` 可直读), 不做内存写.
    cmp qword [rsp], 14
    jne .isr_runaway_checked
    cmp word [rsp+24], 0x08
    jne .isr_runaway_checked
    push rax
    mov rax, cr2
    cmp rax, [rsp+24]           ; push 后 RIP 槽位移到 +24
    pop rax                     ; pop 不影响标志位, 下面的 jne 仍用 cmp 结果
    jne .isr_runaway_checked
    mov r13, cr2                ; 取指失败地址
    mov r14, cr3                ; 当时的页表根
    mov r15, 0x14141414         ; 停机标记, 供外部一眼识别
    cli
.isr_runaway_halt:
    hlt
    jmp .isr_runaway_halt
.isr_runaway_checked:
    ; ── F-A: 入口状态建立移到寄存器保存之后 ────────────────────────
    ; 原实现在 push 之前用「被打断现场的 CS」判断要不要 swapgs / 换 CR3.
    ; 该代理变量不成立: 内核态 CS 恒 0x08, 无法表达「已进内核但 GS/CR3 仍是
    ; 用户」这一中间态 (W1). NMI 落进该窗口即带用户页表调 exception_handler,
    ; 第一条 call 取指 #PF, 再走同一分支 → 无限自旋.
    ; 改用 IA32_GS_BASE(0xC0000101) 精确判定: 用户 GS base 恒 0, 三条事实保证
    ; (CR4.FSGSBASE 未开 / ARCH_SET_GS 返回 EINVAL / 用户选择子 base=0).
    ; rdmsr 破坏 rax/rdx, 故必须放在 15 个 push 之后.
.isr_no_kpti_enter:

    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    ; ── F-A 入口: GS_BASE==0 ⇒ 当前是用户 GS, 需建立内核状态 ────────
    ; 此刻 rax/rdx/rcx 已压栈, 可自由使用. 栈本身在用户页表下可达
    ; (用户根表 PML4[256] 有独立受限 PDPT, 实测 0x1ee21027 ≠ 全局 0x104023,
    ;  内核栈与 entry 页在其中, 其余内核 text 不在).
    mov ecx, 0xC0000101         ; IA32_GS_BASE
    rdmsr                       ; edx:eax = 当前 GS base
    test eax, eax
    jnz .isr_state_ok
    test edx, edx
    jnz .isr_state_ok           ; 非 0 ⇒ 内核 GS 已激活, 一律不动 (含内核线程)
    mov rdx, cr3                ; 先存实际 CR3 (换表后就取不到了)
    INJECT_POINT 1, 120              ; P1: GS=用户 / CR3=用户 / CS=0x08 (原致命三元组)
    ; ① 无条件换到全局内核表: 来源是与 USER_CR3_SAVE 同页的常映射槽,
    ;    不依赖 GS. 于是中间态恒为「GS=用户 / CR3=内核」, 落进 NMI 也会被
    ;    本分支 (GS_BASE==0) 正确识别 ——「GS=内核 / CR3=用户」窗口彻底消失.
    mov rax, [rel KERNEL_ROOT_SAVE]
    mov cr3, rax
    INJECT_POINT 2, 120              ; P2: GS=用户 / CR3=内核
    ; ② 再换 GS; 此后 GS=内核 / CR3=内核, 任何嵌套都安全
    swapgs
    INJECT_POINT 3, 120              ; P3: GS=内核 / CR3=内核(全局)
    ; ③ 精化为本任务 kview (与旧实现取同一个槽, 语义不变)
    mov rax, [gs:KERNEL_PML4_OFF]
    mov cr3, rax
    ; 以下已在内核页表下, 访问全局安全
    ; USER_CR3_SAVE 语义不变: 仅当被打断现场确为用户态时才写
    cmp word [rsp+144], 0x23    ; 15 个 push 后 CS 槽 = 24+120
    jne .isr_skip_u_save
    mov [rel USER_CR3_SAVE], rdx
.isr_skip_u_save:
    ; 记账: 把实际 CR3 编进本帧 CS 槽的高 48 位 (页对齐, 右移 12 位后存放).
    ; CS 槽低 16 位是真选择子; is_user_mode() 只看 cs&3, 校验宏只用 cmp word,
    ; 故高位空闲. 每帧自带记账 ⇒ 嵌套安全, 不用全局槽 (跨 CPU/嵌套会串).
    shr rdx, 12
    shl rdx, 16
    and qword [rsp+144], 0xFFFF
    or  qword [rsp+144], rdx
.isr_state_ok:

    ; ── F-A2: 「GS=内核 / CR3=用户」窗口收口 (2026-11-29 静默停摆残余根因) ──
    ; F-A 只识别 GS_BASE==0 (用户 GS) 一种待建立状态; 但 syscall_entry 的入口
    ; (swapgs → mov cr3 之间) 存在「GS=内核 / CR3=用户」中间态: syscall 指令经
    ; IA32_SFMASK 清 IF, 可屏蔽中断进不去, 唯有 NMI/#DB/#MC 能落进窗口。
    ; 落进窗口的非屏蔽向量走到本标签 (GS_BASE≠0) 后不换表, 紧接的
    ; `call exception_handler` 在用户页表下取指 #PF (CR2==RIP) → F-C 护栏
    ; 静默停机; 且 NMI 永不 IRET ⇒ NMI 阻塞 (QEMU: HF2_NMI_MASK, 真机: NMI
    ; shadow), 之后一切 NMI (含 P15 poke) 均不兑现 —— 正是「零指令执行 +
    ; poke 全 MISS」的停摆形态 (0.25% 复现, 只打 BSP: RTC 2Hz NMI 唯一常态源)。
    ; 判据: GS=内核激活时内核态 CR3 恒 ∈ {全局内核根表, 本核 kview}
    ; (probe_cr3 只读断言背书); 二者皆不中 ⇒ CR3 是用户表: 换到本核 kview,
    ; 并在帧 CS 槽高位记账「只还原 CR3, 不 swapgs」(bit63 标志; 入口 GS 本就是
    ; 内核, 出口不得再 swapgs)。读 [gs:KERNEL_PML4_OFF] 安全: GS 已是内核,
    ; 且 per-cpu 页在用户页表有映射 (syscall_entry 切表前读它依赖同一性质)。
    mov rax, cr3
    mov rdx, [rel KERNEL_ROOT_SAVE]
    cmp rax, rdx
    je .isr_cr3_kernel           ; 全局内核根表 (含 F-A 自身中间态)
    mov rdx, [gs:KERNEL_PML4_OFF]
    cmp rax, rdx
    je .isr_cr3_kernel           ; 本核 kview
    ; 都不是 ⇒ 用户页表 (syscall 窗口): 换到本核 kview 并记账
    mov cr3, rdx
    mov rdx, rax
    shr rdx, 12
    shl rdx, 16
    ; bit63 = 出口只还原 CR3, 不 swapgs. 不得用 64 位立即数 (NASM 会静默
    ; 截断成 imm32 —— 曾因此把标志位编成 0, 出口误 swapgs 反转用户 GS 对),
    ; 用 bts 置位.
    bts rdx, 63
    and qword [rsp+144], 0xFFFF  ; 15 push 后 CS 槽高位清零, 留给记账
    or [rsp+144], rdx
.isr_cr3_kernel:

    ; ── V9-P5: 核态故意解引用用户地址 (确定性验证, 默认惰性) ──────────
    ; 目的: 直接验证 handlers.rs 的 `PageNotPresent => Panic` 分支
    ; → IdtManager::kernel_panic → [PANIC] 打印链路**可达**。
    ; 依据: 到达此处时 CR3 必为内核表 (用户态来向已由 F-A 装上 kview;
    ; 内核态来向本就是内核表), 故用户半区地址必然 not-present;
    ; 且 CS=0x08 ⇒ 错误码 e=0010 (supervisor, not-present) ⇒ 必走 Panic 分支。
    ; 一次性: 命中即 panic 停机, 故不计数, 只清 ARMED 防止嵌套重复。
    ; 触发条件: INJ_MASK bit4 (0x10) 置位 —— 仅本实验使用, 压测默认全 0。
    cmp qword [rel INJ_ARMED], 0
    je .isr_p5_done
    test qword [rel INJ_MASK], 0x10
    jz .isr_p5_done
    mov qword [rel INJ_ARMED], 0
    mov rax, 0x00007FFFF0000000     ; 用户半区未映射地址
    mov rax, [rax]                  ; 故意 #PF: supervisor 读 not-present
.isr_p5_done:

    ; ── B: 用户硬件帧搬到当前任务内核栈 ──────────────────────────────
    ; TSS.RSP0 指向 per-CPU entry stack: 普通用户态中断/异常的硬件帧落在入口
    ; 栈上, IST 向量仍落各自 IST 栈. 切到内核页表/内核 GS 后, 无论帧来自哪个
    ; 入口栈, 都把完整帧 (15 regs + int_no/err + 5 硬件帧 = 22 qword) 搬到
    ; [gs:KERNEL_RSP_OFF] 指向的任务内核栈, 使 handler 在任务栈运行.
    cmp word [rsp+144], 0x23    ; 15 push 后 CS 槽 = 24+120
    jne .isr_frame_on_task_stack
    mov rsi, rsp
    mov rdi, [gs:KERNEL_RSP_OFF]
    sub rdi, ISR_USER_FRAME_BYTES
    mov rcx, ISR_USER_FRAME_QWORDS
    cld
    rep movsq
    sub rdi, ISR_USER_FRAME_BYTES
    mov rsp, rdi
.isr_frame_on_task_stack:
    mov rdi, rsp
    call exception_handler

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16

    ; ── B: 用户帧统一走 trampoline 出口 ─────────────────────────────
    ; 任务内核栈不再映射进用户页表, 不能在切回用户 CR3 后从任务栈 iretq.
    ; 用户帧改建 trampoline 帧, 由 `kpti_exit_trampoline` 切表并 iretq.
    cmp word [rsp+8], 0x23
    je .isr_user_exit

    ; ── F-A 出口: 按本帧记账还原, 不再用 CS 猜 ──────────────────────
    ; 记账非 0 ⇒ 入口做过 swapgs + 换表, 必须原样还回去.
    ; 旧实现用 cmp word [rsp+8],0x23 决定是否还原, 对 W1 (CS=0x08 但入口
    ; 确实换过) 会漏还原, 把内核 GS/内核表留给被打断的入口代码.
    push rax
    mov rax, [rsp+16]           ; push 后 CS 槽位移到 +16
    shr rax, 16
    jz .isr_no_acct
    ; 有记账: 最终帧校验会 call 内核例程, 必须在换回用户表之前做
    pop rax
    FORENSIC_IRETQ_CHECK 1
    push rax
    mov rax, [rsp+16]
    shr rax, 16
    ; ── F-A2: 记账 bit63 (shr 16 后落在 bit47) = 入口 GS 已是内核
    ; (syscall 窗口), 只还原 CR3, 不 swapgs. 标志用 bt 取 (CF, 其后的
    ; shl/shr/and 会覆盖 CF, 分支必须紧跟 bt); 掩码用 shl/shr 17 ——
    ; 不得用 64 位立即数 (NASM 静默截断, 见入口注释). ──
    bt rax, 47
    jnc .isr_swapgs_restore     ; 无标志: 原 F-A 路径 (swapgs + 还表)
    shl rax, 17                 ; 丢掉 bit47 标志 (及更高位)
    shr rax, 17                 ; 只留实际 CR3>>12
    shl rax, 12
    and qword [rsp+16], 0xFFFF  ; 清记账位, 交回干净 CS 槽
    mov cr3, rax                ; 有标志: 入口 GS=内核, 只还原 CR3
    pop rax
    jmp .isr_acct_done          ; 已按记账还原, 不得再走旧 CS 分支 (会二次还原)
.isr_swapgs_restore:
    shl rax, 17                 ; 无标志时 bit47 本就是 0, 掩码无害
    shr rax, 17
    shl rax, 12
    and qword [rsp+16], 0xFFFF  ; 清记账位, 交回干净 CS 槽
    swapgs                      ; 先还 GS, 再换表 (避免留 GS=内核/CR3=用户 窗口)
    INJECT_POINT 4, -8              ; P4: 出口 GS=用户 / CR3=内核
    mov cr3, rax                ; 还原入口当时的实际 CR3
    pop rax
    jmp .isr_acct_done          ; 已按记账还原, 不得再走旧 CS 分支 (会二次还原)
.isr_no_acct:
    pop rax

    FORENSIC_IRETQ_CHECK 1
    iretq

; ── B: 用户帧出口 (trampoline) ─────────────────────────────────────────
; 入栈时 rsp 指向任务栈上的 5 项硬件帧. 帧 CS 槽高 48 位带入口记账:
;   非 0: 高 12 位是 user CR3; bit63=1 表示入口 GS 已是内核, 出口不 swapgs.
;   为 0: 无记账 (窗口内 NMI 等), 退回本核 USER_PML4_OFF 并 swapgs.
; 用户 rax/rdi/rcx 由宏保存/恢复; 其余寄存器在 pop 后已是用户值.
.isr_user_exit:
    FORENSIC_IRETQ_CHECK 1
    SAVE_USER_AND_FRAME_BASE
    mov rdi, [rax + 24 + 8]     ; CS 槽 + 记账
    shr rdi, 16
    jz .isr_user_no_acct
    bt rdi, 47
    jc .isr_user_no_swapgs
    ; 有记账, 且入口做过 swapgs
    shl rdi, 17
    shr rdi, 17
    shl rdi, 12
    and qword [rax + 24 + 8], 0xFFFF
    BUILD_TRAMPOLINE_FROM_BASE
    swapgs
    jmp kpti_exit_trampoline
.isr_user_no_swapgs:
    ; 有记账, 但入口 GS 已是内核 (syscall 窗口), 出口不再 swapgs
    shl rdi, 17
    shr rdi, 17
    shl rdi, 12
    and qword [rax + 24 + 8], 0xFFFF
    BUILD_TRAMPOLINE_FROM_BASE
    jmp kpti_exit_trampoline
.isr_user_no_acct:
    ; 无记账: 入口未换表; 当前 GS 为内核, 用本核用户根并 swapgs
    mov rdi, [gs:USER_PML4_OFF]
    and qword [rax + 24 + 8], 0xFFFF
    BUILD_TRAMPOLINE_FROM_BASE
    swapgs
    jmp kpti_exit_trampoline

.isr_acct_done:
    iretq

; ── SYSCALL 指令入口 (替代 int 0x80) ─────────────────────────────────────
; 控制流：
;   1. 用户态执行 syscall 指令
;   2. CPU 保存 RIP→RCX, RFLAGS→R11, 加载 CS=STAR[47:32], SS=STAR[47:32]+8
;   3. swapgs → GS 指向 per-CPU SyscallPerCpu 数据
;   4. 用户 R12/R14/R15 存入 per-CPU 暂存槽; 用户 RSP 存入 [gs:USER_RSP_OFF]
;   5. 切 CR3 到内核页表 → 从 [gs:KERNEL_RSP_OFF] 切 RSP 到内核栈
;   6. 构建 InterruptFrame, 调用 syscall_dispatch_from_frame
;   7. 返回: 切用户页表 → iretq 返回用户态 (内核栈为高半区 VA, 无需别名)
;
; SMP 安全: 每个 CPU 有独立的 SyscallPerCpu, 其 kernel_rsp 由
; `cpu::arch::set_kernel_stack` (经 gdt_set_kernel_rsp) 在每次上下文切换时
; 更新为**当前任务内核栈顶 (高半区 VA)** —— 任务因而在 syscall 中让出 CPU
; 后仍保有私有内核栈 (D5 统一内核栈契约). IA32_KERNEL_GS_BASE 在
; gdt_init/gdt_init_ap 中分别设置。

; SyscallPerCpu 字段偏移已在文件前部定义 (入口帧搬迁 / 出口 trampoline 使用).

global syscall_entry
syscall_entry:
    ; ═══════════════════════════════════════════════════════════════════
    ; 教训 (TRACK-INIT-RING3): 入口处绝对禁止修改任何通用寄存器
    ; 在 push/pop 保存上下文之前. 此前曾在此处插入调试代码
    ;   mov al, 0x53          ; 'S' → 破坏 RAX 低字节
    ;   out 0xe9, al
    ; 导致 RAX 中的 syscall 号被覆盖 (write=1 → 0x53=83=mkdir),
    ; 使 write syscall 被误判为 mkdir, 且因 mkdir 恰好也是 83
    ; 而未被发现. 入口点修改寄存器 = 破坏调用约定 = 不可恢复.
    ; ═══════════════════════════════════════════════════════════════════

    ; ── DF 归一 (静默抖动根因): syscall 入口必须 cld ────────────────
    ; IA32_SFMASK 只清了 IF, DF 会从用户态带入内核 (Linux 的
    ; SFMASK 同时清 DF/TF/AC/NT). 在动任何寄存器之前先清 DF;
    ; cld 不触碰通用寄存器, 用户 RFLAGS 由 R11 保存, 返回时原样恢复.
    cld

    swapgs
    ; 此前流程: 先切内核栈 (mov rsp, r14) → push rax → 页错误.
    ; 根因: 内核栈 (syscall_stack) 不在用户页表中, 但此时 CR3 仍指向
    ; 用户页表, push 触发 #PF. 正确顺序: 先切 CR3 (mov cr3, r12)
    ; → 再切 RSP (mov rsp, r14), 确保 push 在内核页表保护下执行.
    ; ═══════════════════════════════════════════════════════════════════

    ; ── 保存用户 R12/R14/R15 ────────────────────────────────────────────
    ; 教训 (SYSCALL-CLOBBER-R12R14R15): 下方 KPTI 切 CR3 窗口无可用栈
    ; (内核栈此时尚未映射可用), 需借通用寄存器作临时量. 但 r12/r14/r15 是
    ; 用户态 callee-saved 寄存器: 若先用它们暂存再压入 InterruptFrame, 用户值
    ; 已被内核值覆盖 —— syscall 返回后用户 r12=内核 PML4 物理地址, r14=内核栈顶,
    ; r15=0. 曾导致用户把 &ts 存于 r12 的 nanosleep 收到 0x102000 指针, 睡眠
    ; 立即返回, 进而网络 recv 重试窗口塌缩. 入口在切到内核栈前无栈可用, 故
    ; 先存 per-CPU 暂存槽 ([gs:...] 所指页在用户页表中已映射, 未切 CR3 也可写).
    mov [gs:SCRATCH_R12_OFF], r12
    mov [gs:SCRATCH_R14_OFF], r14
    mov [gs:SCRATCH_R15_OFF], r15

    mov [gs:USER_RSP_OFF], rsp       ; 保存用户 RSP (切栈前, 即原始值)
    ; 注: 保存到独立字段 USER_RSP_OFF, 不覆盖 [gs:KERNEL_RSP_OFF] (kernel_rsp),
    ; 否则首次 syscall 后 kernel_rsp 丢失, 后续 syscall 用错内核栈
    ; (TRACK-INIT-RING3-SYSCALL-RET).

    ; ── V9-b: 「GS=内核 / CR3=用户」窗口注入点 (默认惰性, 仅验收用) ──────
    ; 此刻 swapgs 已执行而 CR3 仍是用户表 —— F-A2 收口的唯一残余窗口。
    ; 槽位 (INJ_*) 与 USER_CR3_SAVE 同页, 在用户页表下可读。
    INJECT_POINT_SW 6

    mov r12, cr3                    ; R12 = 用户 CR3 (暂存, 用户值已存 per-CPU)
    mov [rel USER_CR3_SAVE], r12        ; 保存用户 CR3 (USER_CR3_SAVE 在用户页表中已映射)
    mov r12, [gs:KERNEL_PML4_OFF]   ; R12 = 内核 PML4 物理地址
    mov cr3, r12                    ; ← 切换到内核页表 (此后所有访存走内核页表)

    mov rsp, [gs:KERNEL_RSP_OFF]    ; 切到内核 RSP (切 CR3 后 [gs:] 仍可达)

    ; 构建 InterruptFrame (与 int 0x80 中断帧布局一致)
    push 0x1B                         ; SS = 用户数据段 (0x18|3)

    push qword [gs:USER_RSP_OFF]      ; 用户 RSP (入口时已存入独立字段)

    push r11                          ; RFLAGS

    push 0x23                         ; CS = 用户代码段 (0x20|3)

    push rcx                          ; RIP

    push 0                            ; err_code

    push 0x80                         ; int_no

    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push qword [gs:SCRATCH_R12_OFF]   ; 用户 R12 (入口暂存, 见上)
    push r13
    push qword [gs:SCRATCH_R14_OFF]   ; 用户 R14
    push qword [gs:SCRATCH_R15_OFF]   ; 用户 R15

    mov rdi, rsp
    cld
    call syscall_dispatch_from_frame

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax

    add rsp, 16                       ; 跳过 int_no + err_code

    FORENSIC_IRETQ_CHECK 2

    ; ── B: 用户出口改走 per-CPU trampoline 栈 ──────────────────────
    ; 任务内核栈不再映射进用户页表, 不能切回用户 CR3 后从任务栈 iretq.
    ; 帧布局 (add rsp,16 后): [rsp+0]=RIP [rsp+8]=CS [rsp+16]=RFLAGS
    ; [rsp+24]=RSP [rsp+32]=SS. 在 trampoline 栈上重建 5 项帧 + CR3.
    cli
    SAVE_USER_AND_FRAME_BASE
    mov rdi, [gs:USER_PML4_OFF]
    BUILD_TRAMPOLINE_FROM_BASE
    swapgs                             ; 先还用户 GS; 中间态 GS=用户/CR3=内核
    jmp kpti_exit_trampoline           ; 切用户 CR3 并从 trampoline 栈 iretq

; ── 通用入口: 保存寄存器 → irq_handler ──────────────────────────────────
; 栈布局同 isr_common
irq_common:
    ; ── DF 归一 (静默抖动根因): 中断入口必须 cld ────────────────────
    ; 同 isr_common: timer IRQ 落在用户 std..cld 窗口时, 内核会带着
    ; DF=1 跑到 poll_network/acquire, PendingReports::new 的 rep movsb
    ; 反向覆盖自身返回槽, ret 落到 1 → rip=3 #UD. 用户 RFLAGS 由
    ; CPU 压栈, iretq 恢复, 用户态 DF 不被改写.
    cld
    ; ── KPTI: 如果来自用户态, 切换到内核页表 ──────────────────────
    cmp word [rsp+24], 0x23
    jne .irq_no_kpti_enter
    swapgs

    ; 保护用户 RAX: 下方读 CR3 借 RAX 作暂存, 否则中断返回后用户 RAX 被
    ; 覆盖成 PML4 值 —— 这是 fork 子进程误判返回值/用户态寄存器错乱的根因.
    push rax

    ; 保存用户 CR3
    mov rax, cr3

    mov [rel USER_CR3_SAVE], rax

    ; 切换到内核页表
    ; 教训 (TRACK-INIT-RING3-IRQ): 此处必须从 [gs:KERNEL_PML4_OFF] 加载内核
    ; PML4, 而非 mov cr3, rax (rax 是刚保存的用户 CR3). 原实现写回用户 CR3,
    ; 导致用户态中断在用户页表下运行 IRQ 处理器 → 访问内核静态数据 #PF →
    ; 嵌套 #PF → #DF → Triple Fault (init 首个 syscall 前静默崩溃).
    ; 与 syscall_entry 的 KPTI 切换模式保持一致.
    mov rax, [gs:KERNEL_PML4_OFF]
    mov cr3, rax
    ; 恢复用户 RAX (内核页表下, 内核栈直接映射可读写)
    pop rax
    ; 不 swapgs 回来: irq_handler 在内核 GS 下运行 (syscall_entry 模式).
    ; 原实现在此再次 swapgs, 导致 handler 在用户 GS 下访问 per-CPU 错乱
    ; (tick 等写入低物理地址, 可能破坏用户页表 → 用户态取指 #PF).
.irq_no_kpti_enter:

    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    ; ── B: 用户 IRQ 硬件帧搬到任务内核栈 ────────────────────────────
    ; TSS.RSP0 指向 per-CPU entry stack; 用户态 IRQ 的硬件帧先落在入口栈.
    ; 切到内核页表/内核 GS 后, 把完整帧搬到 [gs:KERNEL_RSP_OFF] 指向的任务
    ; 内核栈, irq_handler 在任务栈运行.
    cmp word [rsp+144], 0x23    ; 15 push 后 CS 槽 = 24+120
    jne .irq_frame_on_task_stack
    mov rsi, rsp
    mov rdi, [gs:KERNEL_RSP_OFF]
    sub rdi, ISR_USER_FRAME_BYTES
    mov rcx, ISR_USER_FRAME_QWORDS
    cld
    rep movsq
    sub rdi, ISR_USER_FRAME_BYTES
    mov rsp, rdi
.irq_frame_on_task_stack:
    mov rdi, rsp
    call irq_handler

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16

    FORENSIC_IRETQ_CHECK 3

    ; ── B: 用户 IRQ 出口走 per-CPU trampoline 栈 ────────────────────
    ; 任务内核栈不在用户页根中, 不能切回用户 CR3 后从任务栈 iretq.
    cmp word [rsp+8], 0x23
    jne .irq_no_kpti_exit
    cli
    SAVE_USER_AND_FRAME_BASE
    mov rdi, [gs:USER_PML4_OFF]
    BUILD_TRAMPOLINE_FROM_BASE
    swapgs                             ; 先还用户 GS; 中间态 GS=用户/CR3=内核
    jmp kpti_exit_trampoline           ; 切用户 CR3 并从 trampoline 栈 iretq
.irq_no_kpti_exit:
    iretq

; ── 实例化 ──────────────────────────────────────────────────────────────
isr_noerr 0
isr_noerr 1
isr_noerr 2
isr_noerr 3
isr_noerr 4
isr_noerr 5
isr_noerr 6
isr_noerr 7
isr_err   8
isr_noerr 9
isr_err   10
isr_err   11
isr_err   12
isr_err   13
isr_err   14
isr_noerr 15
isr_noerr 16
isr_err   17
isr_noerr 18
isr_noerr 19
isr_noerr 20
isr_noerr 21
isr_noerr 22
isr_noerr 23
isr_noerr 24
isr_noerr 25
isr_noerr 26
isr_noerr 27
isr_noerr 28
isr_noerr 29
isr_noerr 30
isr_noerr 31

irq_stub 0,  32
irq_stub 1,  33
irq_stub 2,  34
irq_stub 3,  35
irq_stub 4,  36
irq_stub 5,  37
irq_stub 6,  38
irq_stub 7,  39
irq_stub 8,  40
irq_stub 9,  41
irq_stub 10, 42
irq_stub 11, 43
irq_stub 12, 44
irq_stub 13, 45
irq_stub 14, 46
irq_stub 15, 47

; ── 本地向量 (0x30-0x3F) ──────────────────────────────────────────────
; 每核本地中断源 (当前仅 LAPIC 定时器 tick), 不经 8259/IOAPIC: 投递由本核 LVT
; 编程决定, EOI 由 handle_irq 的 irq>=16 分支走 LAPIC. stub 序号 128 与 MSI 段
; (16-127) 不重叠; 向量号 48 = IRQ_BASE(32) + TICK_IRQ(16), 单源定义在
; privileged/idt/types.rs.
irq_stub 128, 48

; ── MSI 向量 (0x40-0x7F) ─────────────────────────────────────────────
; 64 个 MSI 向量 stub, 使用 irq_common 入口 → irq_handler FFI
irq_stub 16, 64
irq_stub 17, 65
irq_stub 18, 66
irq_stub 19, 67
irq_stub 20, 68
irq_stub 21, 69
irq_stub 22, 70
irq_stub 23, 71
irq_stub 24, 72
irq_stub 25, 73
irq_stub 26, 74
irq_stub 27, 75
irq_stub 28, 76
irq_stub 29, 77
irq_stub 30, 78
irq_stub 31, 79
irq_stub 32, 80
irq_stub 33, 81
irq_stub 34, 82
irq_stub 35, 83
irq_stub 36, 84
irq_stub 37, 85
irq_stub 38, 86
irq_stub 39, 87
irq_stub 40, 88
irq_stub 41, 89
irq_stub 42, 90
irq_stub 43, 91
irq_stub 44, 92
irq_stub 45, 93
irq_stub 46, 94
irq_stub 47, 95
irq_stub 48, 96
irq_stub 49, 97
irq_stub 50, 98
irq_stub 51, 99
irq_stub 52, 100
irq_stub 53, 101
irq_stub 54, 102
irq_stub 55, 103
irq_stub 56, 104
irq_stub 57, 105
irq_stub 58, 106
irq_stub 59, 107
irq_stub 60, 108
irq_stub 61, 109
irq_stub 62, 110
irq_stub 63, 111
irq_stub 64, 112
irq_stub 65, 113
irq_stub 66, 114
irq_stub 67, 115
irq_stub 68, 116
irq_stub 69, 117
irq_stub 70, 118
irq_stub 71, 119
irq_stub 72, 120
irq_stub 73, 121
irq_stub 74, 122
irq_stub 75, 123
irq_stub 76, 124
irq_stub 77, 125
irq_stub 78, 126
irq_stub 79, 127
irq_stub 80, 128
irq_stub 81, 129
irq_stub 82, 130
irq_stub 83, 131
irq_stub 84, 132
irq_stub 85, 133
irq_stub 86, 134
irq_stub 87, 135
irq_stub 88, 136
irq_stub 89, 137
irq_stub 90, 138
irq_stub 91, 139
irq_stub 92, 140
irq_stub 93, 141
irq_stub 94, 142
irq_stub 95, 143
irq_stub 96, 144
irq_stub 97, 145
irq_stub 98, 146
irq_stub 99, 147
irq_stub 100, 148
irq_stub 101, 149
irq_stub 102, 150
irq_stub 103, 151
irq_stub 104, 152
irq_stub 105, 153
irq_stub 106, 154
irq_stub 107, 155
irq_stub 108, 156
irq_stub 109, 157
irq_stub 110, 158
irq_stub 111, 159
irq_stub 112, 160
irq_stub 113, 161
irq_stub 114, 162
irq_stub 115, 163
irq_stub 116, 164
irq_stub 117, 165
irq_stub 118, 166
irq_stub 119, 167
irq_stub 120, 168
irq_stub 121, 169
irq_stub 122, 170
irq_stub 123, 171
irq_stub 124, 172
irq_stub 125, 173
irq_stub 126, 174
irq_stub 127, 175

; ── IPI 向量 (0xFD TLB 失效 / 0xFE reschedule) ─────────────────────────
; 符号名按向量号命名 (irq253/irq254), 避开既有 irq0-irq127;
; 沿用 irq_common 入口, 由 handle_irq 前置分支处理.
irq_stub 253, 0xFD
irq_stub 254, 0xFE

; ── syscall / recovery ─────────────────────────────────────────────────
extern syscall_dispatch_from_frame

global syscall_handler
syscall_handler:
    cli
    ; DF 归一: 与 irq_common/isr_common 同一不变量 —— cld 必须在任何 `rep`
    ; 之前. 原先放在寄存器保存之后 (mov rdi,rsp 处) 虽暂无 rep 在中间,
    ; 但一旦后续在此段加入 rep 就会重新引入 DF 漏入.
    cld
    push 0
    push 0x80

    ; ── KPTI: 如果来自用户态, 切换到内核页表 ──────────────────────
    cmp word [rsp+24], 0x23
    jne .syscall_handler_no_kpti_enter
    swapgs
    ; 保护用户 RAX (读 CR3 借 RAX 暂存, 否则保存的帧 RAX 被污染)
    push rax
    ; 保存用户 CR3
    mov rax, cr3
    mov [rel USER_CR3_SAVE], rax
    mov rax, [gs:KERNEL_PML4_OFF]
    mov cr3, rax
    pop rax
    swapgs
.syscall_handler_no_kpti_enter:

    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    mov rdi, rsp
    call syscall_dispatch_from_frame

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16

    ; ── KPTI: 如果返回用户态, 切换到用户页表 ──────────────────────
    ; add rsp, 16 后栈布局: [rsp+0]=RIP, [rsp+8]=CS, [rsp+16]=RFLAGS
    ; CS 在 [rsp+8], 不是 [rsp+24]
    cmp word [rsp+8], 0x23
    jne .syscall_handler_no_kpti_exit
    swapgs
    ; 保护 RAX (否则返回值被用户 PML4 物理地址覆盖)
    push rax
    mov rax, [gs:USER_PML4_OFF]
    mov cr3, rax
    pop rax
    swapgs
.syscall_handler_no_kpti_exit:

    ; Phase 3b 覆盖缺口补齐: syscall 返回 iretq 前也做最终帧校验.
    FORENSIC_IRETQ_CHECK 2
    iretq

global isr0x82
isr0x82:
    cli
    ; DF 归一: 同 syscall_handler —— cld 前移到入口第一条可执行指令之后.
    cld
    push 0
    push 0x82

    ; ── KPTI: 如果来自用户态, 切换到内核页表 ──────────────────────
    cmp word [rsp+24], 0x23
    jne .isr0x82_no_kpti_enter
    swapgs
    ; 保护用户 RAX (读 CR3 借 RAX 暂存, 否则保存的帧 RAX 被污染)
    push rax
    ; 保存用户 CR3
    mov rax, cr3
    mov [rel USER_CR3_SAVE], rax
    mov rax, [gs:KERNEL_PML4_OFF]
    mov cr3, rax
    pop rax
    swapgs
.isr0x82_no_kpti_enter:

    push rax
    push rbx
    push rcx
    push rdx
    push rbp
    push rsi
    push rdi
    push r8
    push r9
    push r10
    push r11
    push r12
    push r13
    push r14
    push r15

    mov rdi, rsp
    call exception_handler

    pop r15
    pop r14
    pop r13
    pop r12
    pop r11
    pop r10
    pop r9
    pop r8
    pop rdi
    pop rsi
    pop rbp
    pop rdx
    pop rcx
    pop rbx
    pop rax
    add rsp, 16

    ; ── KPTI: 如果返回用户态, 切换到用户页表 ──────────────────────
    ; add rsp, 16 后栈布局: [rsp+0]=RIP, [rsp+8]=CS, [rsp+16]=RFLAGS
    ; CS 在 [rsp+8], 不是 [rsp+24]
    cmp word [rsp+8], 0x23
    jne .isr0x82_no_kpti_exit
    swapgs
    ; 保护 RAX (否则返回值被用户 PML4 物理地址覆盖)
    push rax
    mov rax, [gs:USER_PML4_OFF]
    mov cr3, rax
    pop rax
    swapgs
.isr0x82_no_kpti_exit:

    ; Phase 3b 覆盖缺口补齐: isr0x82 返回 iretq 前也做最终帧校验.
    FORENSIC_IRETQ_CHECK 6
    iretq

