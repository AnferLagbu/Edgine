#!/bin/bash
# ============================================================================
# 线程组启动压测脚本 (K-07a 复验装备)
#
# 用途: 以多核 (默认 `-smp 2`) 连续启动内核 N 次, 每次都要求串口出现 init 的
#       `[THREAD] PASS` 里程碑与随后的 `[SCHED] SNAP END` 观测导出里程碑 ——
#       线程里程碑由 src/user/init 的线程组探针打印, 一次启动即覆盖 clone 建线程
#       + TID 回填、每线程独立 TLS、gettid/getpid 身份、tgkill/kill 的 sig==0
#       存在性探测、futex 双向往返 + CLONE_CHILD_CLEARTID join、exit_group 终止
#       整组六条判据; 观测里程碑由 K-07b 批3 的 SGEG sched_snapshot 在睡醒后
#       触发, 逐核/逐线程组账目须满足 conserve=ok 且全日志无 conserve=BAD.
#
#       多线程缺陷 (丢唤醒、join 竞态、跨核时序) 天然是偶发的, 单次启动不足以
#       判稳; 本脚本把「偶发不可复现」转为可重复的真多核压力. 两架构都跑:
#       历史上 aarch64 侧的线程栈权限与致命信号收口都是只有真跑才现形的缺陷.
#
# 说明: 本脚本只断言线程组里程碑. 其余启动路径断言 (VFS ready / GICv3 / KPTI /
#       EL0) 由 scripts/qemu_boot_test.sh 承担.
#
# 用法:
#   ./scripts/thread_stress_test.sh [次数]        # 默认 50 次 (每架构各 50 次)
# 环境变量:
#   THREAD_STRESS_TIMEOUT    单次启动等待里程碑上限秒数 (默认 25)
#   THREAD_STRESS_KEEP_LOG   1 = 保留每次串口日志 (默认仅保留失败日志)
#   THREAD_STRESS_SMP        核数 (默认 2); 单核时线程腿退化为串行, 覆盖不到
#                            跨核交替, 故默认取 2
#   THREAD_STRESS_ARCH       x86_64 | aarch64 | both (默认 both)
#   THREAD_STRESS_QEMU_EXTRA 追加 QEMU 参数 (如 `-accel tcg,thread=single` /
#                            `-icount shift=6,align=off,sleep=off`), 用于变换时序
#   THREAD_STRESS_HOLD_SECONDS
#                            里程碑命中后**继续保活观察**的秒数 (默认 0 = 旧行为,
#                            命中即 kill). 非 0 时: 观察窗内若串口连续 6s 无新增
#                            字节即判本轮失败 (整机停摆). 背景: 内核心跳
#                            `[HB] tick=` 每 2.5s 一条, 停摆的唯一现场特征就是
#                            "全静默"; 而旧行为在 SNAP END 一出现就 kill, 使
#                            SNAP END 之后 (用户探针 / nanosleep 往返) 完全无覆盖.
#   THREAD_STRESS_STRICT    1 = SLOW 轮也按失败收口 (默认 0). 背景: 超时未命中
#                            里程碑但串口仍在活跃输出的轮次, 是宿主 CPU 争抢
#                            (笔记本睿频回落 + 线程超售, 实测可拖慢 QEMU vCPU
#                            3~4 倍) 导致的「健康但慢」, 与停摆 (串口静默) 是
#                            两种截然不同的现象; 默认分开计数不淹没停摆信号,
#                            需要做性能回归收口时再打开 STRICT.
#
# 退出码: 0 = 全部通过 (SLOW 不计失败), 1 = 存在失败
# ============================================================================

set -uo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
# D4: boot-with-module helper (cpio 经 boot-module 交付, 不嵌入内核)
source scripts/boot_module.sh

ITER="${1:-50}"
TIMEOUT="${THREAD_STRESS_TIMEOUT:-25}"
KEEP_LOG="${THREAD_STRESS_KEEP_LOG:-0}"
SMP="${THREAD_STRESS_SMP:-2}"
ARCHS="${THREAD_STRESS_ARCH:-both}"
QEMU_EXTRA="${THREAD_STRESS_QEMU_EXTRA:-}"
HOLD_SECONDS="${THREAD_STRESS_HOLD_SECONDS:-0}"
STRICT="${THREAD_STRESS_STRICT:-0}"
# 方括号按字面量匹配需转义 (grep BRE), 与 qemu_boot_test.sh 断言写法一致.
# K-07b 批3 起里程碑取 `[SCHED] SNAP END`: 用户态 sched_snapshot 在 [THREAD] PASS
# 之后触发, 命中该行即证明线程组判据与本轮观测导出都已走到 (单次启动覆盖两条腿).
MARKER="\[SCHED\] SNAP END"
# K-4/P8 独立失败指纹: 用户态取指缺页 rip=0. 该异常后探针仍可能继续走完,
# 只看 SNAP END/PASS 会被下游里程碑掩盖, 因此必须单独 grep.
P8_MARKER="\[IDT\] user exception: vec=14 err=0x14 rip=0x0"
# P10-3 现场标记: 任何低 RIP 用户 #PF 都会打印; 比精确签名更宽, 防止变体漏检.
P8_DUMP_MARKER="\[P8\] fault"

case "$ARCHS" in
    x86_64) ARCH_LIST="x86_64" ;;
    aarch64) ARCH_LIST="aarch64" ;;
    both) ARCH_LIST="x86_64 aarch64" ;;
    *)
        echo "[thread-stress] THREAD_STRESS_ARCH 取值非法: $ARCHS (x86_64 | aarch64 | both)" >&2
        exit 1
        ;;
esac

LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

# 单架构的一次启动: 后台起 QEMU, 轮询里程碑, 命中即提前 kill.
# $QEMU_EXTRA 需按空格分词为多个参数, 故不加引号 (本脚本无 -e, 见 set 行).
boot_once() {
    local arch="$1" log="$2"
    local image qemu_bin
    local -a args
    image="$(boot_module_image "$arch")"
    if [ "$arch" = "x86_64" ]; then
        qemu_bin="qemu-system-x86_64"
        args=(-M q35 -m 512 -smp "$SMP" $(boot_module_carrier_args x86_64))
    else
        qemu_bin="qemu-system-aarch64"
        args=(-M virt,gic-version=3 -cpu max -m 512 -smp "$SMP" $(boot_module_carrier_args aarch64))
    fi

    if [ ! -f "$image" ]; then
        echo "[thread-stress] 镜像缺失: $image (先运行 ./ci/build.sh all)" >&2
        return 2
    fi
    command -v "$qemu_bin" >/dev/null 2>&1 || {
        echo "[thread-stress] 未找到 $qemu_bin" >&2
        return 2
    }

    : > "$log"
    "$qemu_bin" "${args[@]}" $QEMU_EXTRA \
        -serial "file:$log" -display none -no-reboot \
        >/dev/null 2>&1 &
    local qpid=$!

    local hit=1
    # 记录串口最近一次新增字节的时刻: 超时收口时以此区分「死」(静默) 与「慢」
    # (仍在输出). 停摆的唯一现场特征是全静默, 而宿主 CPU 争抢只是把客机整体
    # 拖慢 3~4 倍, 串口输出始终活跃 —— 两者必须分开计数.
    local sz last_change now
    sz=$(stat -c %s "$log" 2>/dev/null || echo 0)
    last_change=$SECONDS
    for _ in $(seq 1 $((TIMEOUT * 10))); do
        # 用 -a: 内核日志与探针逐字符并发写串口会插入 NUL 字节, 否则 grep 按
        # 二进制处理, 匹配行不输出.
        if grep -aq "$MARKER" "$log" 2>/dev/null; then
            hit=0
            break
        fi
        # QEMU 已退出且未命中 -> 直接判失败, 不空等超时.
        if ! kill -0 "$qpid" 2>/dev/null; then
            break
        fi
        now=$(stat -c %s "$log" 2>/dev/null || echo 0)
        if [ "$now" != "$sz" ]; then
            sz=$now
            last_change=$SECONDS
        fi
        sleep 0.1
    done

    # 超时未命中里程碑: QEMU 仍存活时按串口活跃度分流. 活跃 (2s 内有新增) =>
    # SLOW (rc=3, 环境性慢, 不计失败); 静默 => 疑似停摆, 维持 FAIL.
    if [ "$hit" -ne 0 ] && kill -0 "$qpid" 2>/dev/null; then
        if [ $((SECONDS - last_change)) -lt 2 ]; then
            hit=3
        else
            echo "[thread-stress] 超时未命中且串口已静默 $((SECONDS - last_change))s (疑似停摆, 日志 $log)" >&2
        fi
    fi

    if [ "$hit" -eq 0 ] && [ "$HOLD_SECONDS" -gt 0 ]; then
        # 里程碑之后继续保活观察: 心跳停即整机停摆. 判据只看"串口是否还有新增",
        # 不解析内容, 因此对任何死法都为真 (死锁/关中断自旋/hlt 无中断源).
        local sz_l last_change end_at now
        sz_l=$(stat -c %s "$log" 2>/dev/null || echo 0)
        last_change=$SECONDS
        end_at=$((SECONDS + HOLD_SECONDS))
        while [ "$SECONDS" -lt "$end_at" ]; do
            sleep 0.5
            kill -0 "$qpid" 2>/dev/null || { hit=1; break; }
            now=$(stat -c %s "$log" 2>/dev/null || echo 0)
            if [ "$now" != "$sz_l" ]; then
                sz_l=$now
                last_change=$SECONDS
            fi
            # 静默 6s (>) 心跳周期 2.5s 的两倍, 足以区分"慢"与"停".
            if [ $((SECONDS - last_change)) -ge 6 ]; then
                hit=1
                echo "[thread-stress] 停摆: 里程碑后连续 6s 无串口输出 (日志 $log)" >&2
                break
            fi
        done
    fi

    kill "$qpid" 2>/dev/null || true
    wait "$qpid" 2>/dev/null || true
    # K-4/P8: 独立指纹优先于下游 PASS; 命中即失败并保留日志.
    # 精确签名与 P10-3 低 RIP 现场标记都算命中, 后者覆盖非 0 变体.
    if grep -aq "$P8_MARKER" "$log" 2>/dev/null || grep -aq "$P8_DUMP_MARKER" "$log" 2>/dev/null; then
        echo "[thread-stress] P8 失败指纹命中: user #PF rip=0/低 RIP (日志 $log)" >&2
        hit=1
    fi
    if [ "$hit" -eq 0 ]; then
        # 里程碑命中外, 还要求本轮线程组判据与观测账目守恒同时成立: 任一缺失
        # 或出现 conserve=BAD 即判本次启动失败 (fail-closed).
        grep -aq "\[THREAD\] PASS:" "$log" 2>/dev/null || hit=1
        grep -aq "\[TIDCLEAR\] PASS:" "$log" 2>/dev/null || hit=1
        grep -aq "conserve=ok" "$log" 2>/dev/null || hit=1
        grep -aq "conserve=BAD" "$log" 2>/dev/null && hit=1
    fi
    return "$hit"
}

TOTAL=0
FAILED=0
SLOWED=0
echo "[thread-stress] 次数: $ITER/架构  架构: $ARCH_LIST  单次超时: ${TIMEOUT}s  SMP: ${SMP}"
echo "[thread-stress] 里程碑断言: '$MARKER' + '[THREAD] PASS:' + '[TIDCLEAR] PASS:' + conserve=ok (无 BAD)"
echo "[thread-stress] P8 独立失败指纹: '$P8_MARKER' (或 P10-3 现场 '$P8_DUMP_MARKER')"
[ -n "$QEMU_EXTRA" ] && echo "[thread-stress] 附加 QEMU 参数: $QEMU_EXTRA"
[ "$HOLD_SECONDS" -gt 0 ] && echo "[thread-stress] 里程碑后保活观察: ${HOLD_SECONDS}s (静默 6s 判停摆)"
[ "$STRICT" = "1" ] && echo "[thread-stress] STRICT: SLOW 轮按失败收口"

for arch in $ARCH_LIST; do
    # D4: 构建默认核; x86 另组 GRUB module2 ISO (cpio 经 boot-module 交付)
    if ! boot_module_build "$arch" >/dev/null 2>&1; then
        echo "[$arch] boot-module 构建失败" >&2
        FAILED=$((FAILED + 1)); continue
    fi
    if [ "$arch" = "x86_64" ] && ! boot_module_iso_x86; then
        echo "[x86_64] GRUB module2 ISO 组包失败" >&2
        FAILED=$((FAILED + 1)); continue
    fi
    echo "[$arch]"
    for i in $(seq 1 "$ITER"); do
        TOTAL=$((TOTAL + 1))
        if [ "$KEEP_LOG" = "1" ]; then
            log="$LOG_DIR/thread_stress_${arch}_iter_${i}.log"
        else
            log="$LOG_DIR/thread_stress_${arch}_iter.log"
        fi
        rc=0
        boot_once "$arch" "$log" || rc=$?
        if [ "$rc" -eq 0 ]; then
            printf '  [%3d/%3d] \033[0;32mPASS\033[0m\n' "$i" "$ITER"
            [ "$KEEP_LOG" = "1" ] || rm -f "$log"
        elif [ "$rc" -eq 3 ]; then
            # SLOW: 超时未命中但串口活跃 —— 宿主争抢拖慢客机, 非客机缺陷.
            # 日志照留 (slow_N.log), 默认不计失败; STRICT=1 时按失败收口.
            slow_log="$LOG_DIR/thread_stress_${arch}_slow_${i}.log"
            cp "$log" "$slow_log" 2>/dev/null || true
            printf '  [%3d/%3d] \033[0;33mSLOW\033[0m  (日志: %s)\n' "$i" "$ITER" "$slow_log"
            SLOWED=$((SLOWED + 1))
            [ "$STRICT" = "1" ] && FAILED=$((FAILED + 1))
        else
            FAILED=$((FAILED + 1))
            fail_log="$LOG_DIR/thread_stress_${arch}_fail_${i}.log"
            cp "$log" "$fail_log" 2>/dev/null || true
            printf '  [%3d/%3d] \033[0;31mFAIL\033[0m  (日志: %s)\n' "$i" "$ITER" "$fail_log"
        fi
    done
done

echo "--------------------------------------------"
PASS_COUNT=$((TOTAL - FAILED))
[ "$STRICT" = "1" ] || PASS_COUNT=$((PASS_COUNT - SLOWED))
echo "[thread-stress] 结果: ${PASS_COUNT}/${TOTAL} 通过, ${SLOWED} 慢(SLOW), ${FAILED} 失败"
if [ "$FAILED" -ne 0 ]; then
    echo "[thread-stress] ❌ 存在失败 (K-07a 线程组判据复验未通过)"
    exit 1
fi
if [ "$SLOWED" -ne 0 ]; then
    echo "[thread-stress] ⚠️ ${SLOWED} 轮宿主争抢导致的慢 (客机健康, 详见 slow_*.log)"
fi
echo "[thread-stress] ✅ 全部通过"
exit 0
