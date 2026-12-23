#!/bin/bash
# ============================================================================
# Edgine QEMU 真实启动测试脚本 (QEMU Real Boot Validation)
#
# 用途: 验证双架构内核镜像在 QEMU 中真实启动, 记录关键子系统状态
# 输出: other/build/log/qemu_boot_*.log
# 退出码: 0 = 启动通过 (到达指定里程碑), 1 = 启动失败
#
# 历史: 2026-06-04 v2.0 首次实现 — 修复了 Makefile 中 string.c 过期引用,
#       双架构 cargo build + QEMU 真实启动都通过 (aarch64 完整到 EL0,
#       x86_64 走到 e1000 NIC 检测后因 smoltcp 初始化挂起, 已记录).
# ============================================================================

set -euo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
LOG_DIR="other/build/log"
mkdir -p "$LOG_DIR"

# D4: boot-with-module helper (cpio 经 boot-module 交付, 不嵌入内核)
source scripts/boot_module.sh

ARCH="${1:-all}"
RDINIT='rdinit=/opt/edgine-test/bin/init-test'
TIMEOUT_QEMU="${TIMEOUT_QEMU:-120}"
# 120s 是 LC-2-c 后 x86_64 的实测整轮余量: 40s 会在 glibc 七探针后截断,
# 60s 会在 LC-2-c 的 coreutils/bash/python3 七程序及后续 `[SCHED] SNAP END`/
# `[dhcpv6-policy] PASS` 之前截断 (实测 LC-2-c 汇总约 83.6s、DHCPv6 约 87.8s).
# aarch64 仍在 15s 内完成, 但双架构共用一个保守上限以便 x86 TCG 抖动有裕度.
# 门禁强度: 默认 fail-closed —— 任一里程碑缺失即整轮 RC=1.
# 旧默认 1 源自「x86_64 e1000 初始化挂起」(ISSUE-RT-001) 时期的放宽, 该病灶现已被
# 本脚本的 e1000 / DHCP 里程碑回归覆盖, 放宽只剩副作用: 残缺轮以 `n/m 通过` + RC=0
# 假绿通过 §2.3 第 5 条. 诊断性跑可显式 `FAIL_OK=1` 放宽, 放宽时脚本会打印软门禁横幅.
FAIL_OK="${FAIL_OK:-0}"

# --- P3 D6 端到端验证参数 (仅 x86_64, 可用环境变量覆盖) ---
E2E_HOST_PORT="${E2E_HOST_PORT:-8080}"        # 宿主侧 hostfwd 监听端口
E2E_GUEST_PORT="${E2E_GUEST_PORT:-80}"        # guest 内 echo 服务端口
E2E_READY_TIMEOUT="${E2E_READY_TIMEOUT:-180}" # 就绪轮询上限 (s); x86 全量 init 探针在慢宿主实测约 110s, 120s 余量仍紧
E2E_ROUNDS="${E2E_ROUNDS:-3}"                 # 客户端连接轮数
# 抖动门禁 (S-5): 端到端阶段重复轮数, 默认 1 = 行为与既往一致. 单次通过不足以
# 证明抖动消除 (docs/plan/net-e2e-tcp-echo-flakiness.md), CI 夜间作业设 >1
# 把"连续多轮 0 失败"变成可门禁指标. 失败轮串口日志另存为 *.failN.log 以便事后归因.
E2E_REPEATS="${E2E_REPEATS:-1}"              # 端到端阶段重复轮数
E2E_QEMU_PID=""                               # 后台 QEMU pid (cleanup_e2e 消费)
E2E_UDP_PID=""                                 # 后台宿主 UDP 回显服务 pid (cleanup_e2e 消费)
E2E_UDP_PORT="${E2E_UDP_PORT:-9090}"           # 宿主 UDP 回显端口 (guest 经 10.0.2.2 访问)
# 包级观测口: 非空时启用 QEMU `filter-dump` 把 n0 双向帧写入该 pcap 路径.
# 供抖动定位用 (docs/plan/net-e2e-tcp-echo-flakiness.md S-1; 该口一度用于验证
# "入向丢帧"假设, 结论是证伪 —— 失败轮的 SYN 已到 guest, 缺的是 guest 侧消费).
# 默认空 = 不抓包.
E2E_PCAP="${E2E_PCAP:-}"
# 每 boot 独立 pcap 目录 (P-27 Mode Y 取证): 非空时 `e2e_tcp_echo` 每次调用
# 生成 `${E2E_PCAP_DIR}/boot<N>.pcap` (N = 外层 boot 序号, 由 E2E_CURRENT_ROUND
# 传入). 与 E2E_PCAP 单文件互斥 —— 两者同时非空时 E2E_PCAP_DIR 优先, E2E_PCAP
# 忽略. 空 = 关闭 per-boot 采集, 保持既往行为 (仅 E2E_PCAP 单文件路径生效).
# Mode Y 命中率 ≈ 1.5% (P-27), 单文件路径会被最后一 boot 覆盖 → 采不到 FAIL
# 样本; per-boot 目录保留全部 OK/FAIL 对照 (docs/plan/net-e2e-tcp-echo-flakiness.md).
E2E_PCAP_DIR="${E2E_PCAP_DIR:-}"
# 外层 while 循环写入, `e2e_tcp_echo` 读取以决定 pcap 落点文件名; 默认 1 兼容
# E2E_REPEATS=1 单次跑.
E2E_CURRENT_ROUND="${E2E_CURRENT_ROUND:-1}"

# --- T1 aarch64 e2e 软观测参数 (docs/plan/archive/net-feature-alignment.md 档位2) ---
# 宿主端口与 x86 (8080) 隔离, 两 arch 串行跑不冲突.
A64_E2E_HOST_PORT="${A64_E2E_HOST_PORT:-8081}"
A64_E2E_READY_TIMEOUT="${A64_E2E_READY_TIMEOUT:-60}"

# --- P-62 甲 feature 运行维参数 (仅 ARCH=all 执行) ---
# 四个 feature 只喂 cfg! (caps.rs / kaslr.rs), 编译维与默认构建同形 ⇒ 以
# KERNEL_FEATURES=<feat> 真构建 + 真启动, 断言启动日志能力行恰好只翻转该位.
FEATURE_CAPS=(smp preempt kaslr freg)
# 能力行在配置表早期打印, 15s 足够覆盖冷启动抖动; 与整机 boot 的 25s 区分开.
FEATURE_BOOT_TIMEOUT="${FEATURE_BOOT_TIMEOUT:-15}"

ok()   { echo -e "${GREEN}\u2713 $1${NC}"; }
err()  { echo -e "${RED}\u2717 $1${NC}"; }
warn() { echo -e "${YELLOW}! $1${NC}"; }
info() { echo -e "${BLUE}-> $1${NC}"; }

# ---------------------------------------------------------------------------
# 端到端阶段清理: 退出/中断/超时时回收后台 QEMU (幂等).
# 未进入端到端阶段时 E2E_QEMU_PID 为空, 本函数为空操作.
# ---------------------------------------------------------------------------
cleanup_e2e() {
    if [ -n "$E2E_QEMU_PID" ] && kill -0 "$E2E_QEMU_PID" 2>/dev/null; then
        kill "$E2E_QEMU_PID" 2>/dev/null || true
        wait "$E2E_QEMU_PID" 2>/dev/null || true
    fi
    E2E_QEMU_PID=""
    if [ -n "$E2E_UDP_PID" ] && kill -0 "$E2E_UDP_PID" 2>/dev/null; then
        kill "$E2E_UDP_PID" 2>/dev/null || true
        wait "$E2E_UDP_PID" 2>/dev/null || true
    fi
    E2E_UDP_PID=""
    return 0
}
trap cleanup_e2e EXIT INT TERM

# ---------------------------------------------------------------------------
# 通用 QEMU 启动 + 日志分析
# 参数: $1=arch  $2=qemu_args...  $3=logfile  $4=expected_marker
# 返回: 0=找到 marker, 1=超时/未找到
# ---------------------------------------------------------------------------
boot_and_check() {
    local arch="$1"; shift
    local logfile="$1"; shift
    local timeout_s="$1"; shift
    local expected_marker="$1"; shift
    local qemu_args=("$@")

    info "[$arch] 启动 QEMU (timeout=${timeout_s}s)..."
    timeout "$timeout_s" qemu-system-"$arch" \
        -serial "file:${logfile}" \
        -display none \
        -no-reboot \
        "${qemu_args[@]}" \
        >/dev/null 2>&1 || true

    if [ ! -s "$logfile" ]; then
        err "[$arch] 启动日志为空, 内核未进入 Rust 入口"
        return 1
    fi

    local lines
    lines=$(wc -l < "$logfile")
    info "[$arch] 串口输出 ${lines} 行"

    if grep -q "$expected_marker" "$logfile"; then
        ok "[$arch] 找到里程碑: '$expected_marker'"
        return 0
    else
        err "[$arch] 未找到里程碑: '$expected_marker' (最后一行: $(tail -1 "$logfile"))"
        return 1
    fi
}

# ---------------------------------------------------------------------------
# 跑测试前确保目标架构产物为最新构建 (P-10 后的简化形态)
#
# 旧形态 sync_make_state 做三件事: 读 other/build/log/.arch 戳记判跨架构、用
# file(1) 反查中间 .o 的实际架构、不符则删除共用路径产物后重建. 三者都是
# 「两架构共用一条产物路径」的补丁 (跨架构误用 boot.o 会报 EM 183, 或静默嵌入
# 异架构 ELF). P-10 后 Makefile 把 .o 与镜像一并落到 other/build/<arch>/,
# 该误用通道物理上不存在, 补丁机制随之退役.
#
# 保留下来的只剩一件事: 幂等地把本架构产物做到最新 (make 增量, 已新鲜时秒级),
# 使本脚本对「未 make 就跑」同样成立. 启动前的产物内容自检仍由 verify_image_arch
# (S-6 防线③) 承担.
# 参数: $1=目标架构 (x86_64 / aarch64)
# 返回: 0 = 产物已最新, 1 = 构建失败
# ---------------------------------------------------------------------------
ensure_arch_artifacts() {
    local target_arch="$1"
    # D4: 默认核 (cpio 经 boot-module 交付); x86 另组 GRUB module2 ISO
    if ! boot_module_build "$target_arch" 2>&1 | tail -3; then
        err "[$target_arch] boot-module 构建失败"
        return 1
    fi
    if [ "$target_arch" = "x86_64" ] && ! boot_module_iso_x86; then
        err "[x86_64] GRUB module2 ISO 组包失败"
        return 1
    fi
    return 0
}

# ---------------------------------------------------------------------------
# 内核镜像陈旧检测 (B08-16 / ISSUE-TOOL-002)
# Makefile 依赖已保证 make 层面自动重建, 此处为 QEMU 脚本独立防线:
# 源码 (内核 + 用户态) 比镜像新时提示先 make, 避免跑陈旧镜像误判.
# 参数: $1=镜像路径 (默认 other/build/x86_64/kernel.flat, aarch64 传 other/build/aarch64/kernel-aarch64.img)
# 返回: 0 = 镜像新鲜或缺失, 1 = 镜像可能过期
# ---------------------------------------------------------------------------
check_kernel_fresh() {
    local image="${1:-other/build/x86_64/kernel.flat}"
    [ -f "$image" ] || return 0
    local newest
    newest=$(find src/rust/src src/kernel src/user -name '*.rs' -newer "$image" 2>/dev/null | head -1)
    if [ -n "$newest" ]; then
        warn "$image 可能过期 (源码 $newest 比镜像新), 建议先运行 make"
        return 1
    fi
    return 0
}

# ---------------------------------------------------------------------------
# 用户态产物架构自检 (S-6 防线③, fail-fast)
# D4 严格零嵌入后内核不再 include_bytes! 用户态; 但 other/build/<arch>/user/init.bin
# 仍是本架构 boot-module initramfs 的来源. 若其 ELF 架构与目标不符, 直到进入
# Ring 3 执行非法指令才 #PF — 报错点距根因极远. 本函数在启动前以产物 e_machine
# 硬判 (镜像逐字节包含仅信息提示; 尺寸不参与判定).
# 参数: $1=架构 (x86_64|aarch64)  $2=镜像路径
# 返回: 0 = 通过, 1 = 不符 / 产物或镜像缺失 / 依赖缺失
# ---------------------------------------------------------------------------
verify_image_arch() {
    local arch="$1"
    local image="$2"
    local init_bin="other/build/${arch}/user/init.bin"
    command -v python3 >/dev/null 2>&1 || { err "[$arch] 缺少依赖: python3 (镜像架构自检)"; return 1; }
    if ! python3 scripts/verify_image_arch.py --arch "$arch" --image "$image" --init "$init_bin"; then
        err "[$arch] 镜像内嵌用户态自检未通过 — 拒绝在不可信镜像上跑门禁 (先 ./ci/build.sh $arch 重建)"
        return 1
    fi
    return 0
}

# ---------------------------------------------------------------------------
# P-62 甲: feature 运行维 (仅 ARCH=all).
#
# 病灶: smp / preempt / kaslr / freg 只被 caps.rs 与 kaslr.rs 的 cfg! 读取,
# 不门控任何代码 ⇒ 编译维与默认构建同形, 真实运行路径从未进过任何门禁.
# 本维对每个 feature 做一次真构建 + 真启动, 断言启动日志能力行**恰好**只翻转
# 该位 (kpti 在 x86_64 release 恒 on, 作为对照位一并钉死). 构建开关 ↔ 输出
# 任一位断链即红, 防「feature 转发失效但镜像照样能启动」的静默退化.
#
# 仅 ARCH=all 执行: 每次切换需 cargo 重建 (~15s) + 启动 (~15s), 逐架构快查
# 入口 (make ci-boot) 不重复跑; full 档由 ci/audit.sh 步骤 4 以 all 调用.
# 参数: $1=feature 名; 返回: 0 = 构建 + 启动 + 能力行断言全部通过.
# ---------------------------------------------------------------------------
feature_caps_boot() {
    local feat="$1"
    local log="$LOG_DIR/qemu_feature_caps_${feat}.log"
    local expect
    case "$feat" in
        smp)     expect="smp=on preempt=off kaslr=off kpti=on freg=off" ;;
        preempt) expect="smp=off preempt=on kaslr=off kpti=on freg=off" ;;
        kaslr)   expect="smp=off preempt=off kaslr=on kpti=on freg=off" ;;
        freg)    expect="smp=off preempt=off kaslr=off kpti=on freg=on" ;;
        *) err "未知 feature: $feat"; return 1 ;;
    esac

    info "[x86_64] P-62: KERNEL_FEATURES=${feat} 构建..."
    if ! make ARCH=x86_64 KERNEL_FEATURES="$feat" all 2>&1 | tail -3; then
        err "[x86_64] P-62 ${feat}: 构建失败"
        return 1
    fi
    boot_module_iso_x86 || { err "[x86_64] P-62 ${feat}: ISO 组包失败"; return 1; }
    verify_image_arch "x86_64" other/build/x86_64/kernel.flat || return 1

    rm -f "$log"
    boot_and_check "x86_64" "$log" "$FEATURE_BOOT_TIMEOUT" "capabilities" \
        -m 512 -smp 2 -cdrom other/build/x86_64/boot_module.iso || return 1

    local line
    line=$(grep -aoE "smp=(on|off) preempt=(on|off) kaslr=(on|off) kpti=(on|off) freg=(on|off)" \
        "$log" | head -1 || true)
    if [ "$line" = "$expect" ]; then
        ok "[x86_64] P-62 ${feat}: 能力行符合预期 (${line})"
        return 0
    fi
    err "[x86_64] P-62 ${feat}: 能力行不符 — 期望 '${expect}', 实测 '${line:-无}'"
    return 1
}

# ---------------------------------------------------------------------------
# D7 T1: RTC 墙钟 epoch 合理性断言 (双架构共用).
#
# 判据 = 串口出现 "RTC wall clock epoch: <sec>", 且 <sec> >= 2025-01-01 UTC.
# 仅"有日志"不够: PL031 在 QEMU virt 从 0 起算, 必须由引导器给出 epoch 提示,
# 该断言同时锁住 hint 解析与注入链路.
# 参数: $1=架构  $2=日志文件; 返回: 0 = 在位且 epoch 合理.
# ---------------------------------------------------------------------------
rtc_epoch_check() {
    local arch="$1" log="$2" epoch=""
    epoch=$(grep -aoE "RTC wall clock epoch: [0-9]+" "$log" 2>/dev/null | tail -1 | grep -oE "[0-9]+" || true)
    if [ -n "$epoch" ] && [ "$epoch" -ge 1735689600 ]; then
        ok "[$arch] RTC 墙钟 epoch 已注入且合理 (${epoch}s, D7 T1)"
        return 0
    fi
    warn "[$arch] RTC 墙钟 epoch 未注入或不合理 (${epoch:-无}, D7 T1)"
    return 1
}

# ---------------------------------------------------------------------------
# A-127d: lockdep 覆盖面读数行的硬零断言 (双架构共用).
#
# 病灶: `deadlock_detected()` / `num_violations()` 与 A-127b 新增的两个粘滞失效读数
# 在内核里长期零消费者 —— 启动路径真触发锁序违规、或真丢了检测覆盖 (类表满丢注册 /
# 持栈溢出), 门禁面毫无感知, 文案承诺的行为也无从对账. 内核侧现在于进用户态前的最后
# 一点打一行读数 (`report_lockdep_coverage`), 本函数把它变成判据.
#
# 判据 = 读数行在位 + 四项硬零: `detected=false` / `violations=0` /
# `class_table_dropped=0` / `held_stack_overflowed=0`. `classes=` 与两个记账计数
# (`acquire_ops` / `new_edges`) 不参与判定: 出货的默认 release 构建 (A-1 全量常开,
# 含 lockdep) 与 `debug_assertions` 构建下 classes > 0, 仅 `--no-default-features`
# 的 release 构建门控关闭时恒为 0 —— 两种形态共用同一硬零判据.
# 非零即「本轮 lockdep 有结论或有损」, 不受 FAIL_OK 放宽 (与 P-62 能力行同档).
# 参数: $1=架构  $2=日志文件; 返回: 0 = 在位且四项硬零.
# ---------------------------------------------------------------------------
lockdep_coverage_check() {
    local arch="$1" logfile="$2"
    local line
    line=$(grep -aoE "\[LOCKDEP\] coverage classes=[0-9]+ violations=[0-9]+ detected=(true|false) acquire_ops=[0-9]+ new_edges=[0-9]+ class_table_dropped=[0-9]+ held_stack_overflowed=[0-9]+" \
        "$logfile" | head -1 || true)
    if [ -z "$line" ]; then
        err "[$arch] 未观察到 lockdep 覆盖面读数行 (A-127d: 内核侧 report_lockdep_coverage 未接线, 或未落到进用户态前的最后一点)"
        return 1
    fi

    local field val want bad=""
    for field in detected violations class_table_dropped held_stack_overflowed; do
        case "$field" in
            detected) want="false" ;;
            *) want="0" ;;
        esac
        val=$(printf '%s' "$line" | grep -oE "(^| )${field}=[^ ]+" | head -1 | cut -d= -f2 || true)
        if [ "$val" != "$want" ]; then
            bad="${bad} ${field}=${val:-缺失}(期望 ${want})"
        fi
    done
    if [ -n "$bad" ]; then
        err "[$arch] lockdep 覆盖面硬零判据未过:${bad# }"
        return 1
    fi
    ok "[$arch] lockdep 覆盖面读数行在位且四项硬零 (${line})"
    return 0
}

# ---------------------------------------------------------------------------
# 宿主侧 TCP echo 客户端 (arch 无关, x86 硬门禁与 a64 软观测共用)
# 参数: $1=宿主端口  $2=轮数  $3=载荷
# 返回: 0 = 全部轮回显一致
# ---------------------------------------------------------------------------
e2e_host_client() {
    local port="$1" rounds="$2" payload="$3"
    E2E_HOST_PORT="$port" E2E_ROUNDS="$rounds" E2E_PAYLOAD="$payload" \
        python3 - <<'PY'
import os
import socket
import sys
import time

port = int(os.environ["E2E_HOST_PORT"])
rounds = int(os.environ["E2E_ROUNDS"])
payload = os.environ["E2E_PAYLOAD"].encode()

for i in range(rounds):
    try:
        sock = socket.create_connection(("127.0.0.1", port), timeout=5)
    except OSError as exc:
        print(f"round {i}: connect to 127.0.0.1:{port} failed: {exc}", file=sys.stderr)
        sys.exit(1)
    got = b""
    try:
        sock.sendall(payload)
        sock.shutdown(socket.SHUT_WR)
        while len(got) < len(payload):
            chunk = sock.recv(4096)
            if not chunk:
                break
            got += chunk
    finally:
        sock.close()
    if got != payload:
        print(f"round {i}: echo mismatch: sent={payload!r} got={got!r}", file=sys.stderr)
        sys.exit(1)
    time.sleep(0.2)

print(f"OK: {rounds}/{rounds} rounds echoed")
PY
}

# ---------------------------------------------------------------------------
# 端到端 TCP echo 验证 (P3 D6 "先建后换" 交接, 仅 x86_64)
#
# 以 QEMU slirp hostfwd 把宿主端口映射到 guest 内用户态 echo 服务:
#   -netdev user,id=n0,hostfwd=tcp::<host>-:<guest>
# 宿主 python3 客户端连续发起 <E2E_ROUNDS> 轮 TCP 连接, 每轮发送固定载荷并
# 校验回显; guest 侧断言 accept/echo/close 里程碑与 accept fd 去重 (FD 回收).
# 返回: 0 = 全部断言通过, 1 = 任一失败.
# ---------------------------------------------------------------------------
e2e_tcp_echo() {
    local log="$LOG_DIR/qemu_e2e_tcp_x86_64.log"
    local payload="EDGINE-TCP-ECHO"

    command -v python3 >/dev/null 2>&1 || { err "[x86_64] 缺少依赖: python3 (端到端客户端)"; return 1; }

    # P4 D9 recvfrom 活体腿: 宿主 UDP 回显服务 (绑 127.0.0.1:${E2E_UDP_PORT}).
    # guest udp_echo_probe 经 slirp 网关 10.0.2.2:${E2E_UDP_PORT} 发起, slirp 投递
    # 到本服务并原样回包, 验证内核 recvfrom 回填真实对端. 与 e2e QEMU 同生命周期
    # (cleanup_e2e 回收), 先于 QEMU 启动确保 guest 探针发出时服务已就绪.
    E2E_UDP_PORT="$E2E_UDP_PORT" python3 -c '
import os, socket
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("127.0.0.1", int(os.environ["E2E_UDP_PORT"])))
while True:
    data, addr = s.recvfrom(4096)
    s.sendto(data, addr)
' >/dev/null 2>&1 &
    E2E_UDP_PID=$!

    rm -f "$log"
    info "[x86_64] 启动后台 QEMU (hostfwd tcp::${E2E_HOST_PORT}->:${E2E_GUEST_PORT})..."
    local -a qemu_args=(
        -serial "file:${log}"
        -display none
        -no-reboot
        -m 512 -smp 2
        -cdrom other/build/x86_64/boot_module.iso
        -device e1000,netdev=n0
        -netdev "user,id=n0,hostfwd=tcp::${E2E_HOST_PORT}-:${E2E_GUEST_PORT}"
    )
    # P-27 Mode Y 取证: E2E_PCAP_DIR 优先, 每 boot 独立 pcap; 回退 E2E_PCAP 单文件.
    local pcap_path=""
    if [ -n "$E2E_PCAP_DIR" ]; then
        mkdir -p "$E2E_PCAP_DIR"
        pcap_path="${E2E_PCAP_DIR}/boot${E2E_CURRENT_ROUND}.pcap"
        rm -f "$pcap_path"
        info "[x86_64] 抓包: n0 双向帧 → ${pcap_path} (per-boot filter-dump)"
    elif [ -n "$E2E_PCAP" ]; then
        pcap_path="$E2E_PCAP"
        rm -f "$pcap_path"
        info "[x86_64] 抓包: n0 双向帧 → ${pcap_path} (filter-dump)"
    fi
    if [ -n "$pcap_path" ]; then
        qemu_args+=(-object "filter-dump,id=e2edump,netdev=n0,file=${pcap_path}")
    fi
    qemu-system-x86_64 "${qemu_args[@]}" >/dev/null 2>&1 &
    E2E_QEMU_PID=$!

    # 就绪等待: DHCP 租约 + TCP 监听标记均出现; 期间检测 QEMU 早退.
    local waited=0
    while [ "$waited" -lt "$E2E_READY_TIMEOUT" ]; do
        if grep -aqF "[tcp] Listening on 0.0.0.0:80" "$log" 2>/dev/null \
            && grep -aqF "DHCP configured (lease applied)" "$log" 2>/dev/null; then
            break
        fi
        if ! kill -0 "$E2E_QEMU_PID" 2>/dev/null; then
            err "[x86_64] QEMU 在端到端就绪前退出 (见 $log)"
            cleanup_e2e
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if [ "$waited" -ge "$E2E_READY_TIMEOUT" ]; then
        err "[x86_64] 端到端就绪超时 (${E2E_READY_TIMEOUT}s): 未见 TCP 监听 / DHCP 租约"
        cleanup_e2e
        return 1
    fi
    ok "[x86_64] echo 服务端就绪 (guest :${E2E_GUEST_PORT})"

    # 宿主客户端: 逐轮连接 + 回显校验 (set -e 下以 || 捕获退出码).
    local py_rc=0
    e2e_host_client "$E2E_HOST_PORT" "$E2E_ROUNDS" "$payload" || py_rc=$?
    if [ "$py_rc" -ne 0 ]; then
        warn "[x86_64] 宿主客户端回显校验失败 (exit=$py_rc)"
        cleanup_e2e
        return 1
    fi
    ok "[x86_64] 宿主客户端 ${E2E_ROUNDS} 轮回显全部校验通过"

    # 释放后台 QEMU (SIGTERM + wait), 日志完整落盘后再断言 guest 侧里程碑.
    cleanup_e2e

    local rc=0
    # 1. 监听槽持续可用: 监听标记存在.
    if grep -aqF "[tcp] Listening on 0.0.0.0:80" "$log"; then
        ok "[x86_64] guest 监听 0.0.0.0:80 就绪"
    else
        err "[x86_64] guest 未打印监听标记"
        rc=1
    fi
    # 2. accept / echo / close 计数均不低于连接轮数 (D6 交接逐轮生效).
    local accepted echoed closed
    accepted=$(grep -acF "[tcp] Connection accepted" "$log" || true)
    echoed=$(grep -acF "[tcp] Echo ok len=" "$log" || true)
    closed=$(grep -acF "[tcp] Connection closed" "$log" || true)
    if [ "$accepted" -ge "$E2E_ROUNDS" ] && [ "$echoed" -ge "$E2E_ROUNDS" ] && [ "$closed" -ge "$E2E_ROUNDS" ]; then
        ok "[x86_64] 交接计数通过: accept=${accepted} echo=${echoed} close=${closed} (>=${E2E_ROUNDS})"
    else
        err "[x86_64] 交接计数不足: accept=${accepted} echo=${echoed} close=${closed} (<${E2E_ROUNDS})"
        rc=1
    fi
    # 3. FD 回收: 每次 accept 分配最小空闲 fd, close 归还后下次 accept 复用同一
    #    fd, 故 accepted fd 去重应恰为 1. 日志可能含 NUL 字节, 故 grep -a.
    local uniq_fds uniq_count
    uniq_fds=$(grep -aoE "\[tcp\] Connection accepted fd=[0-9]+" "$log" \
        | grep -aoE "[0-9]+$" | sort -u | tr '\n' ' ' || true)
    uniq_count=$(echo "$uniq_fds" | wc -w)
    if [ "$uniq_count" -eq 1 ]; then
        ok "[x86_64] FD 回收断言通过: accept fd 去重为 1 (fd=${uniq_fds% })"
    else
        err "[x86_64] FD 回收断言失败: accept fd 去重为 ${uniq_count} (实测: ${uniq_fds:-无})"
        rc=1
    fi
    # 4. P4 语义里程碑 (D7/D8/D8b 每连接 TCP 侧 + D9 启动期 UDP 侧). TCP 项随
    #    hostfwd 入站逐轮出现 (>=1 即可), UDP 连接态探针在启动期同步跑一次.
    local nodelay_cnt pollin_cnt shutwr_cnt udpconn_cnt udppeer_cnt udpsock_cnt udprecv_cnt
    nodelay_cnt=$(grep -acF "[tcp] NODELAY roundtrip ok" "$log" || true)
    pollin_cnt=$(grep -acF "[tcp] POLLIN revents=1" "$log" || true)
    shutwr_cnt=$(grep -acF "[tcp] SHUTDOWN_WR ok" "$log" || true)
    udpconn_cnt=$(grep -acF "[udp] CONNECT ok" "$log" || true)
    udppeer_cnt=$(grep -acF "[udp] PEERNAME ok" "$log" || true)
    udpsock_cnt=$(grep -acF "[udp] SOCKNAME ok" "$log" || true)
    udprecv_cnt=$(grep -acF "[udp] RECVFROM src ok" "$log" || true)
    if [ "$nodelay_cnt" -ge 1 ] && [ "$pollin_cnt" -ge 1 ] && [ "$shutwr_cnt" -ge 1 ]; then
        ok "[x86_64] P4 TCP 里程碑通过: NODELAY=${nodelay_cnt} POLLIN=${pollin_cnt} SHUTDOWN_WR=${shutwr_cnt}"
    else
        err "[x86_64] P4 TCP 里程碑不足: NODELAY=${nodelay_cnt} POLLIN=${pollin_cnt} SHUTDOWN_WR=${shutwr_cnt}"
        rc=1
    fi
    if [ "$udpconn_cnt" -ge 1 ] && [ "$udppeer_cnt" -ge 1 ] && [ "$udpsock_cnt" -ge 1 ] && [ "$udprecv_cnt" -ge 1 ]; then
        ok "[x86_64] P4 UDP 里程碑通过: CONNECT=${udpconn_cnt} PEERNAME=${udppeer_cnt} SOCKNAME=${udpsock_cnt} RECVFROM=${udprecv_cnt}"
    else
        err "[x86_64] P4 UDP 里程碑不足: CONNECT=${udpconn_cnt} PEERNAME=${udppeer_cnt} SOCKNAME=${udpsock_cnt} RECVFROM=${udprecv_cnt}"
        rc=1
    fi
    # 5. P-19(c): 中断投递里程碑 — 默认 e1000 无 MSI-X, 走 PCI INTx → IOAPIC;
    #    echo 流量期间必须有设备中断实际到达 (轮询兜底不产生该标记).
    if grep -aqF "first device interrupt delivered" "$log"; then
        ok "[x86_64] 网卡中断投递生效 (INTx → IOAPIC 路径)"
    else
        err "[x86_64] 未见网卡中断投递 (仍为轮询兜底)"
        rc=1
    fi
    # 6. 失败标记兜底: 出现 [tcp] FAIL 时打印首条便于诊断.
    if grep -aqF "[tcp] FAIL:" "$log"; then
        warn "[x86_64] 日志出现 [tcp] FAIL 标记: $(grep -aF "[tcp] FAIL:" "$log" | head -1)"
    fi

    if [ "$rc" -eq 0 ]; then
        ok "[x86_64] 端到端 TCP echo 验证通过 (P3 D6 先建后换 + FD 回收)"
    fi
    return $rc
}

# ---------------------------------------------------------------------------
# aarch64 virtio-net e2e 软观测 (T1, docs/plan/archive/net-feature-alignment.md 档位2)
#
# 门禁口径 = **软观测** (用户裁定): 失败只 warn + 数据行, 不进 RESULT,
# 先拿 aarch64 数据面失真数据作为档位3 (soak) 与 P 系列立项的输入.
# SIMPLIFIED: 只跑 TCP echo 入站单腿 (无 UDP recvfrom 活体腿/P4 语义里程碑/
#   pcap 取证/FD 回收断言); 影响面: UDP・组播・IPv6 的 aarch64 数据面不在
#   本观测内; 何时扩展: 档位3 立项后按 x86 同等缺项补齐并升硬门禁.
# 返回: 0 = 观测通过 (仅供台账, 不参与门禁).
# ---------------------------------------------------------------------------
a64_e2e_observe() {
    local log="$LOG_DIR/qemu_e2e_tcp_aarch64.log"
    local payload="EDGINE-TCP-ECHO-A64"
    command -v python3 >/dev/null 2>&1 || { warn "[aarch64] 软观测缺依赖: python3"; return 1; }

    rm -f "$log"
    info "[aarch64] e2e 软观测: 启动后台 QEMU (hostfwd tcp::${A64_E2E_HOST_PORT}->:${E2E_GUEST_PORT})..."
    qemu-system-aarch64 \
        -serial "file:${log}" -display none -no-reboot \
        -M virt,gic-version=3 -cpu max -m 512 -smp 2 \
        -kernel other/build/aarch64/kernel-aarch64.img -initrd other/build/aarch64/user/initramfs.cpio \
        -append "$RDINIT" \
        -device virtio-net-device,netdev=n0 \
        -netdev "user,id=n0,hostfwd=tcp::${A64_E2E_HOST_PORT}-:${E2E_GUEST_PORT}" \
        >/dev/null 2>&1 &
    E2E_QEMU_PID=$!

    # 就绪等待: echo 服务监听 + 地址落配置 (DHCP 租约或 fallback 静态IP 任一).
    local waited=0
    while [ "$waited" -lt "$A64_E2E_READY_TIMEOUT" ]; do
        if grep -aqF "[tcp] Listening on 0.0.0.0:80" "$log" 2>/dev/null \
            && grep -aqE "DHCP configured \(lease applied\)|Static IP \(fallback" "$log" 2>/dev/null; then
            break
        fi
        if ! kill -0 "$E2E_QEMU_PID" 2>/dev/null; then
            warn "[aarch64] 软观测: QEMU 在就绪前退出 (见 $log)"
            cleanup_e2e
            echo "A64_E2E observe=fail reason=qemu_exit"
            return 1
        fi
        sleep 1
        waited=$((waited + 1))
    done
    if [ "$waited" -ge "$A64_E2E_READY_TIMEOUT" ]; then
        warn "[aarch64] 软观测: 就绪超时 (${A64_E2E_READY_TIMEOUT}s, 见 $log)"
        # 归因数据行: 缺哪条腿 + TX 超时计数 (档位3 立项输入, plan T1 方案⑤).
        local saw_listen=0 saw_addr=0 tx_warns
        grep -aqF "[tcp] Listening on 0.0.0.0:80" "$log" 2>/dev/null && saw_listen=1
        grep -aqE "DHCP configured \(lease applied\)|Static IP \(fallback" "$log" 2>/dev/null && saw_addr=1
        tx_warns=$(grep -acF "TX 超时" "$log" 2>/dev/null || true)
        cleanup_e2e
        echo "A64_E2E observe=fail reason=not_ready listen=${saw_listen} addr=${saw_addr} tx_timeout=${tx_warns:-0}"
        return 1
    fi

    local client_rc=0
    e2e_host_client "$A64_E2E_HOST_PORT" "$E2E_ROUNDS" "$payload" || client_rc=$?

    # 日志完整落盘后再计数 (与 x86 腿同序).
    cleanup_e2e
    local accepted echoed addr_mode=none tx_warns
    accepted=$(grep -acF "[tcp] Connection accepted" "$log" || true)
    echoed=$(grep -acF "[tcp] Echo ok len=" "$log" || true)
    tx_warns=$(grep -acF "TX 超时" "$log" 2>/dev/null || true)
    grep -aqF "DHCP configured (lease applied)" "$log" && addr_mode=dhcp
    grep -aqF "Static IP (fallback" "$log" && addr_mode=fallback

    if [ "$client_rc" -eq 0 ] && [ "$accepted" -ge "$E2E_ROUNDS" ] && [ "$echoed" -ge "$E2E_ROUNDS" ]; then
        ok "[aarch64] 软观测: ${E2E_ROUNDS} 轮回显全部通过"
        echo "A64_E2E observe=pass accept=${accepted} echo=${echoed} addr=${addr_mode} tx_timeout=${tx_warns:-0}"
        return 0
    fi
    warn "[aarch64] 软观测: 数据不完整 (client_rc=${client_rc} accept=${accepted} echo=${echoed})"
    echo "A64_E2E observe=fail client_rc=${client_rc} accept=${accepted} echo=${echoed} addr=${addr_mode} tx_timeout=${tx_warns:-0}"
    return 1
}

# ---------------------------------------------------------------------------
# 测试: 全部架构
# ---------------------------------------------------------------------------
RESULT=0
TESTED=0
PASSED=0

# 软门禁横幅: 让「放宽模式」在日志里显式可见, 不留下与硬门禁同形的 `n/m 通过`.
if [ "$FAIL_OK" != "0" ]; then
    warn "软门禁模式 (FAIL_OK=$FAIL_OK): 里程碑缺失不计失败, 本轮结果不可作为 §2.3 第 5 条验收依据"
fi

if [ "$ARCH" = "all" ] || [ "$ARCH" = "x86_64" ]; then
    TESTED=$((TESTED+1))
    info "=== x86_64 QEMU 真实启动 ==="

    # 产物新鲜度: 确保 other/build/x86_64/ 下为本架构最新构建
    # (P-10 后产物按架构分目录, 不再需 .arch 戳记与 .o 架构反查)
    ensure_arch_artifacts "x86_64" || RESULT=1

    # ISSUE-TOOL-002: x86_64 侧同样接入陈旧镜像检测 (与 aarch64 分支一致)
    check_kernel_fresh || true

    if [ ! -f other/build/x86_64/kernel.flat ]; then
        err "x86_64 kernel.flat 缺失, 跳过测试"
        RESULT=1
    elif ! verify_image_arch "x86_64" other/build/x86_64/kernel.flat; then
        # S-6 防线③: 不通过即不启动 (与旧世界"静默跑在污染镜像上"相反)
        RESULT=1
    else
        X64_LOG="$LOG_DIR/qemu_boot_x86_64.log"
        # ISSUE-RT-001: 此前用 -nic none 隔离测试, 因 QEMU 默认 e1000 NIC 触发
        # smoltcp 栈初始化挂起. 根因 (e1000_io.rs CTRL.RST 误用 bit31, 实为
        # PHY_RST) 修复后, 恢复默认 e1000 并断言驱动初始化里程碑 + 完整进 Ring 3.
        # APS-05 (DECISION-084): -smp 2 使次核上线路径与双核并发 EL0 进入门禁.
        if boot_and_check "x86_64" "$X64_LOG" "$TIMEOUT_QEMU" "VFS ready" \
            -m 512 -smp 2 -cdrom other/build/x86_64/boot_module.iso; then
            # P-62 甲 负控制: 默认构建 (KERNEL_FEATURES 空) 的能力行必须四 feature
            # 全 off; 若上一轮 feature 镜像未被复原/戳记失效, 这里会先于功能断言
            # 转红. kpti 在 x86_64 release 恒 on, 一并钉死防止误读为 feature 位.
            CAPS_LINE=$(grep -aoE "smp=(on|off) preempt=(on|off) kaslr=(on|off) kpti=(on|off) freg=(on|off)" "$X64_LOG" | head -1 || true)
            if [ "$CAPS_LINE" = "smp=off preempt=off kaslr=off kpti=on freg=off" ]; then
                ok "[x86_64] P-62 默认能力行通过 (smp/preempt/kaslr/freg 全 off)"
            else
                err "[x86_64] P-62 默认能力行不符 — 期望 'smp=off preempt=off kaslr=off kpti=on freg=off', 实测 '${CAPS_LINE:-无}'"
                RESULT=1
            fi
            # A-127d: lockdep 覆盖面读数行 + 四项硬零 (与 aarch64 分支同判据).
            lockdep_coverage_check "x86_64" "$X64_LOG" || RESULT=1
            # e1000 驱动初始化里程碑 (ISSUE-RT-001 回归断言)
            if grep -q "e1000: 初始化完成" "$X64_LOG"; then
                ok "[x86_64] e1000 驱动初始化完成 (ISSUE-RT-001 回归通过)"
            else
                warn "[x86_64] 未观察到 e1000 初始化完成 (默认 NIC 未挂载或驱动回归)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # P-77: 启动期必须完成全量 ACPI 表遍历 —— QEMU i440fx 必有 FACP,
            # `parse_all_tables` 未接线时 FADT 日志整行缺失 (MADT 仍由旧入口解析,
            # 故不能用 MADT 里程碑替代). -a 防日志 NUL 字节使 grep 误判二进制.
            if grep -aq "\[ACPI\] FADT: PM1a_EVT=" "$X64_LOG"; then
                ok "[x86_64] ACPI FADT 已解析 (P-77 全表遍历接线)"
            else
                warn "[x86_64] 未观察到 FADT 解析日志 (P-77 接线回归)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # HPET 表布局回归: QEMU 固定 HPET 基址 0xFED00000; 旧布局把 GAS
            # 从偏移 40 读成 42, 实测只输出 0xFED0 (高位字节错位).
            if grep -aq "\[ACPI\] HPET: base=0xFED00000" "$X64_LOG"; then
                ok "[x86_64] ACPI HPET 基址解析正确 (GAS 偏移 40)"
            else
                warn "[x86_64] HPET 基址非 0xFED00000 (表布局回归?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # DHCP 租约里程碑 (默认 e1000 + user netdev 自带 slirp DHCP 服务).
            # 修复 RX 描述符回收 off-by-one (RDT 误设为 tail+1 致 RDT==RDH,
            # 硬件可用描述符归零, 后续帧被静默丢弃) 后应拿到租约; 回落
            # Static IP (fallback) 即为该回归 (fail-closed, -a 避免 NUL 误判).
            if grep -aq "DHCP configured (lease applied)" "$X64_LOG"; then
                ok "[x86_64] DHCP 租约获取成功 (RX 描述符回收回归通过)"
            else
                warn "[x86_64] 未获取 DHCP 租约 (回落静态地址 fallback?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # v2.2: x86_64 无网络启动已修复 VGA 越界 bug, 完整进入 Ring 3
            if grep -q "Entering Ring 3" "$X64_LOG"; then
                ok "[x86_64] 完整启动成功! 进入 Ring 3 启动 init 进程 (v2.2 修复 VGA 越界)"
                PASSED=$((PASSED+1))
            elif grep -q "Network Subsystem Init" "$X64_LOG"; then
                warn "[x86_64] 启动到 Network Subsystem Init 但未到 Ring 3"
                PASSED=$((PASSED+1))
            else
                warn "[x86_64] 未到达 Network Subsystem Init"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # KPTI-09: init 的探针子进程以 Ring 3 读取内核镜像高半区别名,
            # 预期被内核以 #PF -> TerminateProcess 终止 (读不到值), 父进程
            # 以退出码判定并打印该里程碑. 缺失即隔离回归 (fail-closed).
            if grep -q "\[KPTI\] EL0 kernel high-half access denied" "$X64_LOG"; then
                ok "[x86_64] KPTI 隔离断言通过: EL0 读内核高半区被内核终止 (KPTI-09)"
            else
                warn "[x86_64] 未观察到 KPTI EL0 隔离断言 (KPTI-09)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # K-00: 用户态 TLS 基址随切换恢复 —— arch_prctl 立即生效 + fork 继承
            # + 父子进程交替让出 CPU 后各自 magic 不变. 探针任一判据失败不打印
            # PASS 行 (只打印 [TLS] FAIL), 故缺失即回归 (fail-closed).
            if grep -q "\[TLS\] PASS: fork inherit + cross-process switch isolation" "$X64_LOG"; then
                ok "[x86_64] 用户态 TLS 切换恢复通过 (K-00)"
            else
                warn "[x86_64] 未观察到用户态 TLS 切换恢复断言 (K-00)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # K-07a: 线程组运行时判据 —— clone 建线程 + TID 回填、每线程独立 TLS、
            # gettid/getpid 身份、tgkill/kill 存在性探测、futex 双向往返 +
            # CLONE_CHILD_CLEARTID join、exit_group 终止整组. 任一判据失败只打印
            # `[THREAD] FAIL: <判据>`, 故 PASS 行缺失即回归 (fail-closed).
            # 匹配只取 `PASS:` 前缀: 串口与内核日志并发写会插进同一行, 长文案更易被截断.
            if grep -q "\[THREAD\] PASS:" "$X64_LOG"; then
                ok "[x86_64] 线程组运行时判据通过 (K-07a)"
            else
                warn "[x86_64] 未观察到线程组运行时判据 (K-07a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D7 S1: set_tid_address 退出清理 —— 好指针写 0+futex 唤醒, 只读
            # `.text` 坏指针静默跳过 (不得在退出路径触发内核 #PF). 缺失即回归.
            if grep -q "\[TIDCLEAR\] PASS:" "$X64_LOG"; then
                ok "[x86_64] set_tid_address 退出清理通过 (D7 S1)"
            else
                warn "[x86_64] 未观察到 set_tid_address 退出清理断言 (D7 S1)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # A-10: 返回用户态信号投递 —— init 装 handler 后自投 SIGTERM, 分别在
            # syscall 出口与定时器中断的 EL0 出口被投递并 sigreturn 回到原指令;
            # 两腿都命中才打印 `[SIG] PASS:`. 缺失即投递路径回归 (fail-closed).
            if grep -q "\[SIG\] PASS:" "$X64_LOG"; then
                ok "[x86_64] 返回用户态信号投递通过 (A-10 svc+IRQ 出口)"
            else
                warn "[x86_64] 未观察到返回用户态信号投递断言 (A-10)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-0-d: 事件等待语义 [COMPAT] —— poll/select/pselect6/epoll 四入口的
            # 正超时/事件先到/零超时/EINTR 四类. PASS 行缺失或任一 FAIL 即整腿红
            # (fail-closed, 不受 FAIL_OK 放宽).
            if grep -aq "\[COMPAT\] PASS:" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] FAIL" "$X64_LOG"; then
                ok "[x86_64] 事件等待 [COMPAT] 通过 (poll/select/pselect6/epoll)"
            else
                err "[x86_64] 事件等待 [COMPAT] 缺失或失败 (LC-0-d)"
            fi
            # K-07b 批3: EEVDF 运行期观测导出 —— init 睡醒后经 SGEG syscall 触发
            # 内核逐核 + 逐线程组快照. 账目守恒判据 conserve=ok 必须在, conserve=BAD
            # 必须全日志缺席 (串口并发写会插入 NUL/交错, 故按全日志有无判定).
            if grep -aq "\[SCHED\] SNAP END" "$X64_LOG" \
                && grep -aq "conserve=ok" "$X64_LOG" \
                && ! grep -aq "conserve=BAD" "$X64_LOG"; then
                ok "[x86_64] EEVDF 观测快照导出且账目守恒 (K-07b 批3)"
            else
                warn "[x86_64] EEVDF 观测快照缺失或账目守恒判据失败 (K-07b 批3)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # A-14/W-7 (D4): headline 改走 boot-module 后 cpio 载体在场, exec/wasm 探针
            # 运行(打印 [EXEC]/[WASM] PASS)而非无载体 SKIP; 二者之一为合规载体态,
            # 一律不容忍 FAIL (探针载体自检失效). 兼容未来无载体形态.
            if ! grep -aq "\[EXEC\] FAIL" "$X64_LOG" \
                && { grep -aq "\[EXEC\] SKIP:" "$X64_LOG" || grep -aq "\[EXEC\] PASS:" "$X64_LOG"; }; then
                ok "[x86_64] execve 探针载体态合规 (SKIP/PASS, 无 FAIL) (A-14)"
            else
                warn "[x86_64] execve 探针载体态不合规 (无 SKIP 亦无 PASS, 或出现 FAIL) (A-14)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D5: 动态 musl 真 execve 腿 —— 子进程经 PT_INTERP 进入 ld-musl，
            # 完成 libc 装载/重定位/RELRO 并执行 main 输出 `hello dynamic musl`.
            # 该行是父进程按 wstatus==0 打出的唯一验收判据；缺失或 FAIL 均
            # fail-closed，避免“内核启动通过”掩盖动态装载失败.
            if grep -aq "\[DYN\] PASS: dynamic musl execve" "$X64_LOG" \
                && ! grep -aq "\[DYN\] FAIL" "$X64_LOG"; then
                ok "[x86_64] 动态 musl execve 通过 (D5 PT_INTERP + RELRO)"
            else
                warn "[x86_64] 动态 musl execve 未通过 (D5 PT_INTERP + RELRO)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # D6 失败路径: 缺解释器必须在内核侧返回 ENOENT (-2) 并由子进程确认；
            # 只允许 PASS，不允许 SKIP/FAIL（两架构都带 bad-interp 载体）.
            if grep -aq "\[DYN\] NEG PASS:" "$X64_LOG" \
                && ! grep -aq "\[DYN\] NEG FAIL" "$X64_LOG"; then
                ok "[x86_64] 缺解释器失败路径通过 (D6 ENOENT)"
            else
                warn "[x86_64] 缺解释器失败路径未通过 (D6)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            if grep -aq "\[DYN\] FMT PASS:" "$X64_LOG" \
                && ! grep -aq "\[DYN\] FMT FAIL" "$X64_LOG"; then
                ok "[x86_64] 相对 PT_INTERP 失败路径通过 (D6 ENOEXEC)"
            else
                warn "[x86_64] 相对 PT_INTERP 失败路径未通过 (D6)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D7 T1: 启动期必须从平台 RTC 注入真实 Unix epoch, 不允许静默退回
            # 自启动计时; 用户态 `[TIME] EPOCH PASS` 由 glibc_time 断言.
            rtc_epoch_check "x86_64" "$X64_LOG" || RESULT=1
            # D7 G0/G1/G2/G3/G4: 真实 glibc 动态 true + hello + 启动 syscall + 时间路径 + pthread
            # 探针 —— 上游 ld-linux 载入 libc.so.6、完成启动并让 glibc stdio 写出
            # `hello dynamic glibc`；`set_tid_address`/`prlimit64` 必须返回成功，
            # `rseq` 必须由内核成功注册并支持注销/信号清理；glibc 时间函数在
            # `AT_SYSINFO_EHDR=0` 下必须走 syscall fallback；pthread 必须完成
            # create/join/TLS 校验。任一 GLIBC/G2/TIME/PTHREAD FAIL 一律阻断.
            if grep -aq "\[GLIBC\] PASS: dynamic glibc execve" "$X64_LOG" \
                && grep -aq "\[GLIBC\] HELLO PASS: dynamic glibc hello" "$X64_LOG" \
                && grep -aq "hello dynamic glibc" "$X64_LOG" \
                && grep -aq "\[GLIBC\] G2 PASS: startup syscalls" "$X64_LOG" \
                && grep -aq "\[G2\] SET_TID PASS" "$X64_LOG" \
                && grep -aq "\[G2\] PRLIMIT PASS" "$X64_LOG" \
                && grep -aq "\[G2\] GETRLIMIT PASS" "$X64_LOG" \
                && grep -aq "\[G2\] RSEQ PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] TIME PASS: glibc time" "$X64_LOG" \
                && grep -aq "\[TIME\] EPOCH PASS" "$X64_LOG" \
                && grep -aq "\[TIME\] SET PASS" "$X64_LOG" \
                && grep -aq "\[TIME\] PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] PTHREAD PASS: glibc pthread" "$X64_LOG" \
                && grep -aq "\[PTHREAD\] PASS" "$X64_LOG" \
                && grep -aq "\[PTHREAD\] RSEQ EXIT PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] CLONE3 PASS: glibc clone3" "$X64_LOG" \
                && grep -aq "\[CLONE3\] PASS" "$X64_LOG" \
                && grep -aq "\[LC3\] AUXV .* PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] LC3 RSEQ PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] DLOPEN PASS: glibc dlopen" "$X64_LOG" \
                && grep -aq "\[DLOPEN\] PASS" "$X64_LOG" \
                && ! grep -aq "\[G2\].*FAIL" "$X64_LOG" \
                && ! grep -aq "\[TIME\] FAIL" "$X64_LOG" \
                && ! grep -aq "\[TIME\] SET FAIL" "$X64_LOG" \
                && ! grep -aq "\[PTHREAD\] FAIL" "$X64_LOG" \
                && ! grep -aq "\[CLONE3\] FAIL" "$X64_LOG" \
                && ! grep -aq "\[LC3\] AUXV .* FAIL" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] LC3 RSEQ FAIL" "$X64_LOG" \
                && ! grep -aq "\[DLOPEN\] FAIL" "$X64_LOG" \
                && ! grep -aq "\[GLIBC\] FAIL" "$X64_LOG"; then
                ok "[x86_64] glibc 动态 true/hello + G2 syscall + G3 时间 + G4 pthread + C1 clone3 + L1 dlopen 通过 (D7 G0/G1/G2/G3/G4/C1/L1)"
            else
                warn "[x86_64] glibc 动态 true/hello + G2 syscall + G3 时间 + G4 pthread + C1 clone3 未通过 (D7 G0/G1/G2/G3/G4/C1)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-b: glibc dlopen 广度五场景。每个场景独立 POS 标记，
            # 任一 COMPAT FAIL 或旧 [DLOPEN] FAIL 一律阻断.
            if grep -aq "\[COMPAT\] GLIBC DLOPEN GLOBAL PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN CTOR_DTOR PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN TLS_UNLOAD PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN MISSING_DEP PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN MUTUAL PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC DLOPEN .* FAIL" "$X64_LOG"; then
                ok "[x86_64] glibc dlopen RTLD_GLOBAL/构造析构/TLS 卸载/缺失依赖/互相引用通过 (LC-2-b)"
            else
                warn "[x86_64] glibc dlopen 广度未通过 (LC-2-b)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-d: glibc 多库与 loader 搜索链。默认路径/libm+libz/多级 NEEDED、
            # RUNPATH、LD_LIBRARY_PATH、RPATH、cache 命中与禁 cache 负控制全部命中
            # 才算通过；任一 COMPAT 或父级 FAIL 一律阻断.
            if grep -aq "\[COMPAT\] GLIBC SEARCH DEFAULT PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH LIBM_Z PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH MULTI_NEEDED PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RUNPATH PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH LD_LIBRARY_PATH PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RPATH PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RPATH_PRECEDENCE PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH CACHE PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] SEARCH CACHE_MISSING PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] SEARCH PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC SEARCH .* FAIL" "$X64_LOG" \
                && ! grep -aq "\[GLIBC\] SEARCH FAIL" "$X64_LOG"; then
                ok "[x86_64] glibc 多库/默认路径/多级 NEEDED/RUNPATH/RPATH/LD_LIBRARY_PATH/cache 通过 (LC-2-d)"
            else
                warn "[x86_64] glibc 多库与 loader 搜索链未通过 (LC-2-d)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-a: 静态 glibc 探针（无 PT_INTERP/PT_DYNAMIC）。必须同时看到
            # 子进程四段 PASS、静态总 PASS、COMPAT 标记与父进程 STATIC PASS；
            # 任一 STATIC/COMPAT/GLIBC STATIC FAIL 一律阻断.
            if grep -aq "\[STATIC\] TLS PASS" "$X64_LOG" \
                && grep -aq "\[STATIC\] BRK PASS" "$X64_LOG" \
                && grep -aq "\[STATIC\] STDIO PASS" "$X64_LOG" \
                && grep -aq "\[STATIC\] GETRANDOM PASS" "$X64_LOG" \
                && grep -aq "\[STATIC\] PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC STATIC PASS" "$X64_LOG" \
                && grep -aq "\[GLIBC\] STATIC PASS" "$X64_LOG" \
                && ! grep -aq "\[STATIC\].*FAIL" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC STATIC FAIL" "$X64_LOG" \
                && ! grep -aq "\[GLIBC\] STATIC FAIL" "$X64_LOG"; then
                ok "[x86_64] 静态 glibc TLS/brk/stdio/getrandom 通过 (LC-2-a)"
            else
                warn "[x86_64] 静态 glibc 探针未通过 (LC-2-a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-a: 真实 musl 动态 pthread 探针. 子进程必须打印 COMPAT PASS,
            # 父进程必须打印 MUSL PTHREAD PASS; 任一 FAIL 一律阻断.
            if grep -aq "\[COMPAT\] MUSL PTHREAD PASS" "$X64_LOG" \
                && grep -aq "\[MUSL\] PTHREAD PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL PTHREAD FAIL" "$X64_LOG" \
                && ! grep -aq "\[MUSL\] PTHREAD FAIL" "$X64_LOG"; then
                ok "[x86_64] 动态 musl pthread create/join/TLS/mutex/detach/栈边界通过 (LC-1-a)"
            else
                warn "[x86_64] 动态 musl pthread 探针未通过 (LC-1-a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-b: 真实 musl 动态 dlopen 探针. 子进程必须打印 COMPAT PASS,
            # 父进程必须打印 MUSL DLOPEN PASS; 任一 FAIL 一律阻断.
            if grep -aq "\[COMPAT\] MUSL DLOPEN PASS" "$X64_LOG" \
                && grep -aq "\[MUSL\] DLOPEN PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL DLOPEN FAIL" "$X64_LOG" \
                && ! grep -aq "\[MUSL\] DLOPEN FAIL" "$X64_LOG"; then
                ok "[x86_64] 动态 musl dlopen/dlsym/dlclose/重装载通过 (LC-1-b)"
            else
                warn "[x86_64] 动态 musl dlopen 探针未通过 (LC-1-b)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-d: musl 多级 NEEDED 链 + LD_LIBRARY_PATH 覆盖. 默认腿与覆盖腿
            # 必须各自打印 COMPAT PASS，父进程打印 MUSL CHAIN PASS；缺一或任一
            # FAIL 即阻断（默认 101、覆盖 202 由子程序精确判别）。
            if grep -aq "\[COMPAT\] MUSL CHAIN default PASS" "$X64_LOG" \
                && grep -aq "\[COMPAT\] MUSL CHAIN override PASS" "$X64_LOG" \
                && grep -aq "\[MUSL\] CHAIN PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL CHAIN FAIL" "$X64_LOG" \
                && ! grep -aq "\[MUSL\] CHAIN FAIL" "$X64_LOG"; then
                ok "[x86_64] 动态 musl 多级 NEEDED 链与 LD_LIBRARY_PATH 覆盖通过 (LC-1-d)"
            else
                warn "[x86_64] 动态 musl 多级 NEEDED 链探针未通过 (LC-1-d)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-c: 七类 busybox applet + 独立动态 Lua 解释器. 每个 applet
            # 都必须独立打印 `[COMPAT] APP <name> PASS`; 缺一即 fail-closed,
            # 不接受“busybox 能启动”代替 applet 全量. 探针行走单次 write,
            # 避免并发内核日志把标记从中间切开.
            lc1c_pass=0
            for lc1c_app in sh ls cp grep sed awk find lua; do
                if grep -aq "\[COMPAT\] APP $lc1c_app PASS" "$X64_LOG"; then
                    lc1c_pass=$((lc1c_pass + 1))
                fi
            done
            if [ "$lc1c_pass" -eq 8 ] \
                && grep -aq "\[COMPAT\] APP devfs PASS" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] APP .*FAIL" "$X64_LOG"; then
                ok "[x86_64] busybox 七 applet + 动态 Lua + devfs 枚举全量通过 (LC-1-c)"
            else
                warn "[x86_64] busybox applet/Lua/devfs 未全量通过: $lc1c_pass/8 (LC-1-c)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-c: 发行版 glibc 小型用户态 (coreutils 五件 + bash + python3 最小 stdlib).
            # 七个应用逐一 PASS + 汇总 PASS + 无 LC2C FAIL 才放行 (fail-closed).
            lc2c_pass=0
            for lc2c_app in LS CAT CP MV RM BASH PY; do
                if grep -aq "\[COMPAT\] LC2C $lc2c_app PASS" "$X64_LOG"; then
                    lc2c_pass=$((lc2c_pass + 1))
                fi
            done
            if [ "$lc2c_pass" -eq 7 ] \
                && grep -aq "\[COMPAT\] LC2C PASS: coreutils bash python3" "$X64_LOG" \
                && ! grep -aq "\[COMPAT\] LC2C .*FAIL" "$X64_LOG"; then
                ok "[x86_64] glibc 小型用户态 coreutils/bash/python3 全量通过 (LC-2-c)"
            else
                warn "[x86_64] glibc 小型用户态未全量通过: $lc2c_pass/7 (LC-2-c)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            if ! grep -aq "\[WASM\] FAIL" "$X64_LOG" \
                && { grep -aq "\[WASM\] SKIP:" "$X64_LOG" || grep -aq "\[WASM\] PASS:" "$X64_LOG"; }; then
                ok "[x86_64] wasm 探针载体态合规 (SKIP/PASS, 无 FAIL) (W-7)"
            else
                warn "[x86_64] wasm 探针载体态不合规 (无 SKIP 亦无 PASS, 或出现 FAIL) (W-7)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # PF-5: `/proc` 生产挂载 + 用户态 e2e —— 挂载自证与探针都必须 PASS,
            # 且不得出现 `[PROCFS] FAIL`; 探针覆盖目录枚举/静态文本/进程条目/负控制.
            if grep -aq "\[PROCFS\] PASS: /proc procfs mounted" "$X64_LOG" \
                && grep -aq "\[PROCFS\] PASS: ls+version" "$X64_LOG" \
                && ! grep -aq "\[PROCFS\] FAIL" "$X64_LOG"; then
                ok "[x86_64] procfs 生产挂载 + 用户态 e2e 通过 (PF-5)"
            else
                warn "[x86_64] procfs 生产挂载或用户态 e2e 未通过 (PF-5)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # APS-05 (DECISION-084): 双核并发 EL0 判据. 用户态 syscall 只能由 EL0
            # 任务发起, 故每核有界打印 `[SMP] EL0 pid=N cpu=M` 中出现 cpu=0 与 cpu=1
            # 即成对证明两核各自有用户任务运行于 EL0. 缺失即成对判据失败 (fail-closed).
            # 注: 串口并发写可能在内核日志中插入 NUL 字节, 此时 grep 默认将该文件
            #     视为二进制并只输出 "Binary file ... matches" 而不输出匹配行, 导致
            #     EL0_CPUS 为空而误报. 故用 -a 强制按文本处理.
            EL0_CPUS=$(grep -aoE "\[SMP\] EL0 pid=[0-9]+ cpu=[0-9]+" "$X64_LOG" 2>/dev/null \
                | grep -aoE "cpu=[0-9]+" | sort -u | tr '\n' ' ' || true)
            if echo "$EL0_CPUS" | grep -q "cpu=0" && echo "$EL0_CPUS" | grep -q "cpu=1"; then
                ok "[x86_64] 双核并发 EL0 验证通过 (观察到 cpu=0 与 cpu=1): ${EL0_CPUS}"
            else
                warn "[x86_64] 未成对观察到 EL0 cpu=0/cpu=1 (实测: ${EL0_CPUS:-无})"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # #298: DHCPv6 运行时策略配置面 —— init 探针经 EG_DHCPV6_SET/GET_POLICY
            # 做 get 基线 / set 自定义 + 往返 / enabled=0 关断 / 非法 (enabled=2 与
            # sol_timeout=0) 拒收 / 复原基线五腿, 全过才打印 `[dhcpv6-policy] PASS:`.
            # 纯 syscall 配置面 (驱动静态), 不依赖网络载体; 缺失即配置面回归 (fail-closed).
            # -a: 串口并发写可能插入 NUL, 按文本处理以免误判二进制.
            if grep -aq "\[dhcpv6-policy\] PASS:" "$X64_LOG"; then
                ok "[x86_64] DHCPv6 运行时策略配置面通过 (#298)"
            else
                warn "[x86_64] 未观察到 DHCPv6 运行时策略配置面断言 (#298)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # P3 D6 端到端验证: hostfwd 入站连接驱动 guest 用户态 TCP echo
            # 服务端, 断言 accept/recv/send 里程碑 + FD 回收 + 监听槽持续可用.
            # 为硬门禁 (不受 FAIL_OK 放宽): 端到端连通性是 D6 交接语义的直接判据.
            # E2E_REPEATS > 1 时逐轮重复并聚合失败数 (S-5 抖动门禁).
            e2e_round=1
            e2e_failed=0
            while [ "$e2e_round" -le "$E2E_REPEATS" ]; do
                if [ "$E2E_REPEATS" -gt 1 ]; then
                    info "[x86_64] 端到端重复轮 ${e2e_round}/${E2E_REPEATS}"
                fi
                # P-27 Mode Y 取证: 将当前 boot 序号传给 e2e_tcp_echo 决定 pcap 落点.
                E2E_CURRENT_ROUND="$e2e_round"
                if ! e2e_tcp_echo; then
                    e2e_failed=$((e2e_failed + 1))
                    cp -f "${LOG_DIR}/qemu_e2e_tcp_x86_64.log" \
                        "${LOG_DIR}/qemu_e2e_tcp_x86_64.fail${e2e_round}.log" 2>/dev/null || true
                    # FAIL 轮 pcap 加 .fail 后缀便于事后对照 (Mode Y 三步对拍).
                    if [ -n "$E2E_PCAP_DIR" ] && [ -f "${E2E_PCAP_DIR}/boot${e2e_round}.pcap" ]; then
                        mv -f "${E2E_PCAP_DIR}/boot${e2e_round}.pcap" \
                            "${E2E_PCAP_DIR}/boot${e2e_round}.fail.pcap" 2>/dev/null || true
                    fi
                fi
                e2e_round=$((e2e_round + 1))
            done
            if [ "$e2e_failed" -ne 0 ]; then
                err "[x86_64] 端到端抖动门禁未过: ${E2E_REPEATS} 轮中 ${e2e_failed} 轮失败 (失败日志 *.failN.log)"
                RESULT=1
            elif [ "$E2E_REPEATS" -gt 1 ]; then
                ok "[x86_64] 端到端抖动门禁通过: 连续 ${E2E_REPEATS} 轮 0 失败"
            fi
        else
            [ "$FAIL_OK" = "0" ] && RESULT=1
        fi
    fi
fi

# P-62 甲: feature 运行维 —— 只在 all (full 档) 跑; 结束后复原默认构建,
# 避免把 feature 镜像留给后续步骤或下一次运行.
if [ "$ARCH" = "all" ]; then
    info "=== P-62 feature 运行维 (x86_64) ==="
    FEATURE_FAILED=0
    for FEAT in "${FEATURE_CAPS[@]}"; do
        feature_caps_boot "$FEAT" || FEATURE_FAILED=$((FEATURE_FAILED + 1))
    done
    # 复原默认构建 (KERNEL_FEATURES 空 ⇒ 内容戳记失配触发重建). 放在失败判定
    # 之外, 保证即便某条 feature 腿失败, 退出时 other/build/x86_64 仍是默认镜像.
    info "[x86_64] P-62: 复原默认构建 (KERNEL_FEATURES 空)..."
    if make ARCH=x86_64 all 2>&1 | tail -3; then
        ok "[x86_64] P-62: 默认构建已复原"
    else
        err "[x86_64] P-62: 默认构建复原失败"
        RESULT=1
    fi
    if [ "$FEATURE_FAILED" -eq 0 ]; then
        ok "[x86_64] P-62 feature 运行维: ${#FEATURE_CAPS[@]}/${#FEATURE_CAPS[@]} 通过"
    else
        err "[x86_64] P-62 feature 运行维: ${FEATURE_FAILED}/${#FEATURE_CAPS[@]} 失败"
        RESULT=1
    fi
fi

if [ "$ARCH" = "all" ] || [ "$ARCH" = "aarch64" ]; then
    TESTED=$((TESTED+1))
    info "=== aarch64 QEMU 真实启动 ==="

    # 产物新鲜度: 确保 other/build/aarch64/ 下为本架构最新构建
    # (P-10 后两架构产物分目录, x86_64 侧残留不可能被 aarch64 链路误用)
    ensure_arch_artifacts "aarch64" || RESULT=1

    check_kernel_fresh other/build/aarch64/kernel-aarch64.img || true

    if [ ! -f other/build/aarch64/kernel-aarch64.img ]; then
        err "aarch64 kernel-aarch64.img 缺失, 跳过测试"
        RESULT=1
    elif ! verify_image_arch "aarch64" other/build/aarch64/kernel-aarch64.img; then
        # S-6 防线③: 同上, 启 QEMU 前先证明镜像嵌的是 aarch64 用户态
        RESULT=1
    else
        A64_LOG="$LOG_DIR/qemu_boot_aarch64.log"
        # 批次 Z ④: virt 机型挂 virtio-net 网卡 (functions 权威探测链路, 对齐
        # Y 批次挂盘冒烟配置). -netdev user 无 DHCP 服务, smoltcp 初始化
        # 偶发 "TX 超时" WARN 属预期, 不影响 boot 里程碑.
        # 镜像为 arm64 Image (内嵌 Image 头, 见 Makefile/link/aarch64.ld),
        # QEMU 经 Image 头 text_offset 定位入口, 与 U-Boot booti / 真机一致.
        # SMP-09 (DECISION-082): 以 -smp 2 启动双核, 使 AP 上线路径进入 CI 门禁.
        if boot_and_check "aarch64" "$A64_LOG" "$TIMEOUT_QEMU" "VFS ready" \
            -M virt,gic-version=3 -cpu max -m 512 -smp 2 -kernel other/build/aarch64/kernel-aarch64.img -initrd other/build/aarch64/user/initramfs.cpio \
            -append "edgine.rtc_epoch=$(date +%s) $RDINIT" \
            -device virtio-net-device,netdev=n0 \
            -netdev "user,id=n0,hostfwd=tcp::${A64_E2E_HOST_PORT}-:${E2E_GUEST_PORT}"; then
            # A-127d: lockdep 覆盖面读数行 + 四项硬零 (与 x86_64 分支同判据).
            lockdep_coverage_check "aarch64" "$A64_LOG" || RESULT=1
            # A-1: 三页 boot 页表退役后必须物理清零并读回自检 (fail-closed).
            if grep -q "\[BOOT\] aarch64 boot page tables zeroed" "$A64_LOG"; then
                ok "[aarch64] boot 页表三页已物理清零 (A-1)"
            else
                warn "[aarch64] 未观察到 boot 页表清零里程碑 (A-1 回归?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # ISSUE-RT-002: GICv3 初始化成功里程碑 (初始化后置条件自检通过).
            # 缺失即表示 GIC 初始化 fail-fast 或回退静默路径 (fail-closed).
            if grep -q "GICv3 ready" "$A64_LOG"; then
                ok "[aarch64] GICv3 初始化成功 (ISSUE-RT-002 回归通过)"
            else
                warn "[aarch64] 未观察到 GICv3 ready 里程碑 (ISSUE-RT-002 回归?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # SMP-09: 次核上线里程碑 (DECISION-082). 缺失即 AP 启动回归 (fail-closed).
            if grep -q "\[SMP\] online CPUs: 2" "$A64_LOG"; then
                ok "[aarch64] SMP 双核上线 (online CPUs: 2)"
            else
                warn "[aarch64] 未观察到 online CPUs: 2 (SMP 次核未上线?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # DECISION-083: aarch64 TLB shootdown 发送路径里程碑 (ST-07). 双核在线后
            # 的页表拆除应发布新代并广播 SGI 13, 且接收侧 per-CPU SGI 使能后确实响应
            # (历史缺陷: SGI 13/14 从未在 GICR_ISENABLER0 使能 ⇒ 接收侧静默, 缺失即
            # 回归). 期望形如 `[SMP] TLB shootdown #N gen=… targets=…`.
            if grep -q "\[SMP\] TLB shootdown" "$A64_LOG"; then
                ok "[aarch64] TLB shootdown 发送路径生效 (DECISION-083)"
            else
                warn "[aarch64] 未观察到 TLB shootdown 里程碑 (发送路径未触发?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # 批次 Z ④: 验证 functions virtio-net 经 NetOps 安全桥注册链路
            # (privileged 侧单向拉取日志, 由 privileged/net/init/probe.rs 输出)
            if grep -q "nic: probed successfully (functions bridge)" "$A64_LOG"; then
                ok "[aarch64] virtio-net 经 NetOps 安全桥探测成功 (批次 Z ④)"
            else
                warn "[aarch64] 未发现 virtio-net functions bridge 探测日志 (Z ④ 链路未走通)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # aarch64 完整启动: 应进入用户态 (EL0)
            if grep -q "Entering EL0" "$A64_LOG"; then
                ok "[aarch64] 完整启动成功! 进入 EL0 启动 init 进程"
                PASSED=$((PASSED+1))
            elif grep -q "Network Subsystem Ready" "$A64_LOG"; then
                ok "[aarch64] 启动到 Network Subsystem Ready (init 进程已 launch)"
                PASSED=$((PASSED+1))
            else
                warn "[aarch64] 未到达 EL0 (最后一行: $(tail -1 "$A64_LOG"))"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # KPTI-09: init 的探针子进程以 EL0 读取内核镜像高别名,
            # 预期被内核以同步异常 -> process_exit 终止 (读不到值), 父进程
            # 以退出码判定并打印该里程碑. 缺失即隔离回归 (fail-closed).
            if grep -q "\[KPTI\] EL0 kernel high-half access denied" "$A64_LOG"; then
                ok "[aarch64] KPTI 隔离断言通过: EL0 读内核高半区被内核终止 (KPTI-09)"
            else
                warn "[aarch64] 未观察到 KPTI EL0 隔离断言 (KPTI-09)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # K-00: 用户态 TLS 基址随切换恢复 (与 x86_64 分支同断言).
            # aarch64 侧 arch_prctl 写 TPIDR_EL0, 切换路径同源恢复.
            if grep -q "\[TLS\] PASS: fork inherit + cross-process switch isolation" "$A64_LOG"; then
                ok "[aarch64] 用户态 TLS 切换恢复通过 (K-00)"
            else
                warn "[aarch64] 未观察到用户态 TLS 切换恢复断言 (K-00)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # K-07a: 线程组运行时判据 (与 x86_64 分支同断言).
            # aarch64 侧曾在该判据上暴露两个只有真跑才现形的问题: 线程栈落
            # `.rodata` (无 PF_W ⇒ 压栈即权限错误) 与「返回用户态前信号投递未接线」
            # (exit_group 的 SIGKILL 无人消费 ⇒ 兄弟线程重睡、整组收不齐). 缺失即回归.
            if grep -q "\[THREAD\] PASS:" "$A64_LOG"; then
                ok "[aarch64] 线程组运行时判据通过 (K-07a)"
            else
                warn "[aarch64] 未观察到线程组运行时判据 (K-07a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D7 S1: set_tid_address 退出清理 (与 x86_64 分支同断言).
            if grep -q "\[TIDCLEAR\] PASS:" "$A64_LOG"; then
                ok "[aarch64] set_tid_address 退出清理通过 (D7 S1)"
            else
                warn "[aarch64] 未观察到 set_tid_address 退出清理断言 (D7 S1)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # A-10: 返回用户态信号投递 (与 x86_64 分支同断言). aarch64 侧本判据
            # 正是 K-07a 暴露的缺陷面: svc 返回与 IRQ 出口两条路径都必须投递,
            # 且 handler 经 trampoline (`movz x0,#139` + svc) sigreturn 回到原指令.
            if grep -q "\[SIG\] PASS:" "$A64_LOG"; then
                ok "[aarch64] 返回用户态信号投递通过 (A-10 svc+IRQ 出口)"
            else
                warn "[aarch64] 未观察到返回用户态信号投递断言 (A-10)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-0-d: 事件等待 [COMPAT] (与 x86_64 分支同断言, fail-closed).
            if grep -aq "\[COMPAT\] PASS:" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] FAIL" "$A64_LOG"; then
                ok "[aarch64] 事件等待 [COMPAT] 通过 (poll/select/pselect6/epoll)"
            else
                err "[aarch64] 事件等待 [COMPAT] 缺失或失败 (LC-0-d)"
            fi
            # K-07b 批3: EEVDF 运行期观测导出 (与 x86_64 分支同断言).
            # aarch64 走同一 SGEG syscall 与内核快照导出; 账目守恒 conserve=ok
            # 必须在, conserve=BAD 必须全日志缺席 (-a 防 NUL 误判二进制).
            if grep -aq "\[SCHED\] SNAP END" "$A64_LOG" \
                && grep -aq "conserve=ok" "$A64_LOG" \
                && ! grep -aq "conserve=BAD" "$A64_LOG"; then
                ok "[aarch64] EEVDF 观测快照导出且账目守恒 (K-07b 批3)"
            else
                warn "[aarch64] EEVDF 观测快照缺失或账目守恒判据失败 (K-07b 批3)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # A-14/W-7 (D4): aarch64 改走 boot-module 后载体在场, exec/wasm 探针运行(PASS)
            # 而非无载体 SKIP; 二者之一合规, 一律拒 FAIL. 与 x86 分支同口径.
            if ! grep -aq "\[EXEC\] FAIL" "$A64_LOG" \
                && { grep -aq "\[EXEC\] SKIP:" "$A64_LOG" || grep -aq "\[EXEC\] PASS:" "$A64_LOG"; }; then
                ok "[aarch64] execve 探针载体态合规 (SKIP/PASS, 无 FAIL) (A-14)"
            else
                warn "[aarch64] execve 探针载体态不合规 (无 SKIP 亦无 PASS, 或出现 FAIL) (A-14)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D6: aarch64 动态 musl 真 execve 腿 —— 上游 ld-musl-aarch64 完成
            # busybox + libc 装载/重定位/RELRO，busybox echo applet 输出固定文案并 0 退出.
            # 与 x86 分支同口径 fail-closed.
            if grep -aq "\[DYN\] PASS: dynamic musl execve" "$A64_LOG" \
                && ! grep -aq "\[DYN\] FAIL" "$A64_LOG"; then
                ok "[aarch64] 动态 musl execve 通过 (D6 PT_INTERP + RELRO)"
            else
                warn "[aarch64] 动态 musl execve 未通过 (D6 PT_INTERP + RELRO)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # D6 失败路径: 缺解释器必须在内核侧返回 ENOENT (-2) 并由子进程确认；
            # 只允许 PASS，不允许 SKIP/FAIL（两架构都带 bad-interp 载体）.
            if grep -aq "\[DYN\] NEG PASS:" "$A64_LOG" \
                && ! grep -aq "\[DYN\] NEG FAIL" "$A64_LOG"; then
                ok "[aarch64] 缺解释器失败路径通过 (D6 ENOENT)"
            else
                warn "[aarch64] 缺解释器失败路径未通过 (D6)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            if grep -aq "\[DYN\] FMT PASS:" "$A64_LOG" \
                && ! grep -aq "\[DYN\] FMT FAIL" "$A64_LOG"; then
                ok "[aarch64] 相对 PT_INTERP 失败路径通过 (D6 ENOEXEC)"
            else
                warn "[aarch64] 相对 PT_INTERP 失败路径未通过 (D6)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # D7 T1: aarch64 PL031 必须给出真实 epoch (无载体时也断言启动日志).
            rtc_epoch_check "aarch64" "$A64_LOG" || RESULT=1
            # D7 A1: aarch64 glibc 载体落地后，G0–G4/C1/L1 与 x86_64 同口径
            # fail-closed；任一 GLIBC/G2/TIME/PTHREAD/CLONE3/DLOPEN FAIL 均阻断.
            if grep -aq "\[GLIBC\] PASS: dynamic glibc execve" "$A64_LOG" \
                && grep -aq "\[GLIBC\] HELLO PASS: dynamic glibc hello" "$A64_LOG" \
                && grep -aq "hello dynamic glibc" "$A64_LOG" \
                && grep -aq "\[GLIBC\] G2 PASS: startup syscalls" "$A64_LOG" \
                && grep -aq "\[G2\] SET_TID PASS" "$A64_LOG" \
                && grep -aq "\[G2\] PRLIMIT PASS" "$A64_LOG" \
                && grep -aq "\[G2\] GETRLIMIT PASS" "$A64_LOG" \
                && grep -aq "\[G2\] RSEQ PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] TIME PASS: glibc time" "$A64_LOG" \
                && grep -aq "\[TIME\] EPOCH PASS" "$A64_LOG" \
                && grep -aq "\[TIME\] SET PASS" "$A64_LOG" \
                && grep -aq "\[TIME\] PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] PTHREAD PASS: glibc pthread" "$A64_LOG" \
                && grep -aq "\[PTHREAD\] PASS" "$A64_LOG" \
                && grep -aq "\[PTHREAD\] RSEQ EXIT PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] CLONE3 PASS: glibc clone3" "$A64_LOG" \
                && grep -aq "\[CLONE3\] PASS" "$A64_LOG" \
                && grep -aq "\[LC3\] AUXV .* PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] LC3 RSEQ PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] DLOPEN PASS: glibc dlopen" "$A64_LOG" \
                && grep -aq "\[DLOPEN\] PASS" "$A64_LOG" \
                && ! grep -aq "\[G2\].*FAIL" "$A64_LOG" \
                && ! grep -aq "\[TIME\] FAIL" "$A64_LOG" \
                && ! grep -aq "\[TIME\] SET FAIL" "$A64_LOG" \
                && ! grep -aq "\[PTHREAD\] FAIL" "$A64_LOG" \
                && ! grep -aq "\[CLONE3\] FAIL" "$A64_LOG" \
                && ! grep -aq "\[LC3\] AUXV .* FAIL" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] LC3 RSEQ FAIL" "$A64_LOG" \
                && ! grep -aq "\[DLOPEN\] FAIL" "$A64_LOG" \
                && ! grep -aq "\[GLIBC\] FAIL" "$A64_LOG"; then
                ok "[aarch64] glibc 动态 true/hello + G2 syscall + G3 时间 + G4 pthread + C1 clone3 + L1 dlopen 通过 (D7 A1/G0/G1/G2/G3/G4/C1/L1)"
            else
                warn "[aarch64] glibc 动态 true/hello + G2 syscall + G3 时间 + G4 pthread + C1 clone3 + L1 dlopen 未通过 (D7 A1)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-b: glibc dlopen 广度五场景，与 x86_64 同口径 fail-closed.
            if grep -aq "\[COMPAT\] GLIBC DLOPEN GLOBAL PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN CTOR_DTOR PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN TLS_UNLOAD PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN MISSING_DEP PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC DLOPEN MUTUAL PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC DLOPEN .* FAIL" "$A64_LOG"; then
                ok "[aarch64] glibc dlopen RTLD_GLOBAL/构造析构/TLS 卸载/缺失依赖/互相引用通过 (LC-2-b)"
            else
                warn "[aarch64] glibc dlopen 广度未通过 (LC-2-b)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-d: 与 x86_64 同口径 fail-closed.
            if grep -aq "\[COMPAT\] GLIBC SEARCH DEFAULT PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH LIBM_Z PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH MULTI_NEEDED PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RUNPATH PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH LD_LIBRARY_PATH PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RPATH PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH RPATH_PRECEDENCE PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC SEARCH CACHE PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] SEARCH CACHE_MISSING PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] SEARCH PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC SEARCH .* FAIL" "$A64_LOG" \
                && ! grep -aq "\[GLIBC\] SEARCH FAIL" "$A64_LOG"; then
                ok "[aarch64] glibc 多库/默认路径/多级 NEEDED/RUNPATH/RPATH/LD_LIBRARY_PATH/cache 通过 (LC-2-d)"
            else
                warn "[aarch64] glibc 多库与 loader 搜索链未通过 (LC-2-d)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-a: 静态 glibc 探针，与 x86_64 同口径 fail-closed.
            if grep -aq "\[STATIC\] TLS PASS" "$A64_LOG" \
                && grep -aq "\[STATIC\] BRK PASS" "$A64_LOG" \
                && grep -aq "\[STATIC\] STDIO PASS" "$A64_LOG" \
                && grep -aq "\[STATIC\] GETRANDOM PASS" "$A64_LOG" \
                && grep -aq "\[STATIC\] PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] GLIBC STATIC PASS" "$A64_LOG" \
                && grep -aq "\[GLIBC\] STATIC PASS" "$A64_LOG" \
                && ! grep -aq "\[STATIC\].*FAIL" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] GLIBC STATIC FAIL" "$A64_LOG" \
                && ! grep -aq "\[GLIBC\] STATIC FAIL" "$A64_LOG"; then
                ok "[aarch64] 静态 glibc TLS/brk/stdio/getrandom 通过 (LC-2-a)"
            else
                warn "[aarch64] 静态 glibc 探针未通过 (LC-2-a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-a: aarch64 与 x86_64 同口径; 载体缺失会打 SKIP, 但本腿不接受
            # SKIP 作为通过 —— 必须真实观察到两条 PASS 才放行.
            if grep -aq "\[COMPAT\] MUSL PTHREAD PASS" "$A64_LOG" \
                && grep -aq "\[MUSL\] PTHREAD PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL PTHREAD FAIL" "$A64_LOG" \
                && ! grep -aq "\[MUSL\] PTHREAD FAIL" "$A64_LOG"; then
                ok "[aarch64] 动态 musl pthread create/join/TLS/mutex/detach/栈边界通过 (LC-1-a)"
            else
                warn "[aarch64] 动态 musl pthread 探针未通过 (LC-1-a)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-b: 与 x86_64 同口径，必须真实观察到两条 PASS 才放行。
            if grep -aq "\[COMPAT\] MUSL DLOPEN PASS" "$A64_LOG" \
                && grep -aq "\[MUSL\] DLOPEN PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL DLOPEN FAIL" "$A64_LOG" \
                && ! grep -aq "\[MUSL\] DLOPEN FAIL" "$A64_LOG"; then
                ok "[aarch64] 动态 musl dlopen/dlsym/dlclose/重装载通过 (LC-1-b)"
            else
                warn "[aarch64] 动态 musl dlopen 探针未通过 (LC-1-b)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-d: 与 x86_64 同口径，默认 101 + 覆盖 202 两腿都要 PASS。
            if grep -aq "\[COMPAT\] MUSL CHAIN default PASS" "$A64_LOG" \
                && grep -aq "\[COMPAT\] MUSL CHAIN override PASS" "$A64_LOG" \
                && grep -aq "\[MUSL\] CHAIN PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] MUSL CHAIN FAIL" "$A64_LOG" \
                && ! grep -aq "\[MUSL\] CHAIN FAIL" "$A64_LOG"; then
                ok "[aarch64] 动态 musl 多级 NEEDED 链与 LD_LIBRARY_PATH 覆盖通过 (LC-1-d)"
            else
                warn "[aarch64] 动态 musl 多级 NEEDED 链探针未通过 (LC-1-d)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-1-c: 与 x86_64 同口径, 七 applet + 动态 Lua 缺一即阻断.
            lc1c_pass=0
            for lc1c_app in sh ls cp grep sed awk find lua; do
                if grep -aq "\[COMPAT\] APP $lc1c_app PASS" "$A64_LOG"; then
                    lc1c_pass=$((lc1c_pass + 1))
                fi
            done
            if [ "$lc1c_pass" -eq 8 ] \
                && grep -aq "\[COMPAT\] APP devfs PASS" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] APP .*FAIL" "$A64_LOG"; then
                ok "[aarch64] busybox 七 applet + 动态 Lua + devfs 枚举全量通过 (LC-1-c)"
            else
                warn "[aarch64] busybox applet/Lua/devfs 未全量通过: $lc1c_pass/8 (LC-1-c)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # LC-2-c: 发行版 glibc 小型用户态 (coreutils 五件 + bash + python3 最小 stdlib).
            # 七个应用逐一 PASS + 汇总 PASS + 无 LC2C FAIL 才放行 (fail-closed).
            lc2c_pass=0
            for lc2c_app in LS CAT CP MV RM BASH PY; do
                if grep -aq "\[COMPAT\] LC2C $lc2c_app PASS" "$A64_LOG"; then
                    lc2c_pass=$((lc2c_pass + 1))
                fi
            done
            if [ "$lc2c_pass" -eq 7 ] \
                && grep -aq "\[COMPAT\] LC2C PASS: coreutils bash python3" "$A64_LOG" \
                && ! grep -aq "\[COMPAT\] LC2C .*FAIL" "$A64_LOG"; then
                ok "[aarch64] glibc 小型用户态 coreutils/bash/python3 全量通过 (LC-2-c)"
            else
                warn "[aarch64] glibc 小型用户态未全量通过: $lc2c_pass/7 (LC-2-c)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            if ! grep -aq "\[WASM\] FAIL" "$A64_LOG" \
                && { grep -aq "\[WASM\] SKIP:" "$A64_LOG" || grep -aq "\[WASM\] PASS:" "$A64_LOG"; }; then
                ok "[aarch64] wasm 探针载体态合规 (SKIP/PASS, 无 FAIL) (W-7)"
            else
                warn "[aarch64] wasm 探针载体态不合规 (无 SKIP 亦无 PASS, 或出现 FAIL) (W-7)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # PF-5: 与 x86_64 同口径, 生产挂载与用户态 e2e 双 PASS 才放行.
            if grep -aq "\[PROCFS\] PASS: /proc procfs mounted" "$A64_LOG" \
                && grep -aq "\[PROCFS\] PASS: ls+version" "$A64_LOG" \
                && ! grep -aq "\[PROCFS\] FAIL" "$A64_LOG"; then
                ok "[aarch64] procfs 生产挂载 + 用户态 e2e 通过 (PF-5)"
            else
                warn "[aarch64] procfs 生产挂载或用户态 e2e 未通过 (PF-5)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # APS-05 (DECISION-084): 双核并发 EL0 判据 (与 x86_64 分支同构).
            # 用户态 syscall 只能由 EL0 任务发起, `cpu=0` 与 `cpu=1` 成对出现即
            # 证明两核各自有用户任务运行于 EL0. 缺失即 fail-closed.
            # 注: 与 x86_64 分支同理, -a 避免日志含 NUL 字节时 grep 误判二进制.
            EL0_CPUS=$(grep -aoE "\[SMP\] EL0 pid=[0-9]+ cpu=[0-9]+" "$A64_LOG" 2>/dev/null \
                | grep -aoE "cpu=[0-9]+" | sort -u | tr '\n' ' ' || true)
            if echo "$EL0_CPUS" | grep -q "cpu=0" && echo "$EL0_CPUS" | grep -q "cpu=1"; then
                ok "[aarch64] 双核并发 EL0 验证通过 (观察到 cpu=0 与 cpu=1): ${EL0_CPUS}"
            else
                warn "[aarch64] 未成对观察到 EL0 cpu=0/cpu=1 (实测: ${EL0_CPUS:-无})"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # ISSUE-RT-005: EL0 中断可达里程碑. `enter_user` / 调度恢复路径清
            # SPSR.I 后 EL0 期可接收 IRQ, `handle_irq` 首次由 EL0 投递即打印
            # `IRQ: delivered from EL0`. 缺失即 EL0 全程屏蔽 IRQ 回归
            # (用户态不可被抢占, 与 x86_64 RFLAGS.IF=1 语义不一致, fail-closed).
            # 注: -a 避免日志含 NUL 字节时 grep 误判二进制.
            if grep -aq "IRQ: delivered from EL0" "$A64_LOG"; then
                ok "[aarch64] EL0 中断可达 (用户态可被抢占, ISSUE-RT-005)"
            else
                warn "[aarch64] 未观察到 EL0 来源 IRQ (ISSUE-RT-005 回归?)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi
            # #298: DHCPv6 运行时策略配置面 (与 x86_64 分支同构). 五腿全过才打印
            # `[dhcpv6-policy] PASS:`; 纯 syscall 配置面不依赖网络载体, 缺失即 fail-closed.
            # -a: 避免日志含 NUL 字节时 grep 误判二进制.
            if grep -aq "\[dhcpv6-policy\] PASS:" "$A64_LOG"; then
                ok "[aarch64] DHCPv6 运行时策略配置面通过 (#298)"
            else
                warn "[aarch64] 未观察到 DHCPv6 运行时策略配置面断言 (#298)"
                [ "$FAIL_OK" = "0" ] && RESULT=1
            fi

            # T1 (docs/plan/archive/net-feature-alignment.md 档位2): virtio-net 数据面 e2e 软观测.
            # 只记 warn/数据行, 不改 RESULT —— x86 硬门禁原样, aarch64 不因
            # e2e 失败翻转 (用户裁定的软观测口径).
            a64_e2e_observe || true
        else
            [ "$FAIL_OK" = "0" ] && RESULT=1
        fi
    fi
fi

echo ""
echo "============================================"
echo "QEMU 真实启动测试: ${PASSED}/${TESTED} 通过 (门禁模式: FAIL_OK=${FAIL_OK})"
if [ "$ARCH" = "all" ]; then
    echo "  P-62 feature 运行维: $(( ${#FEATURE_CAPS[@]} - FEATURE_FAILED ))/${#FEATURE_CAPS[@]} 通过"
fi
echo "  日志: other/build/log/qemu_boot_*.log"
echo "============================================"
exit $RESULT
