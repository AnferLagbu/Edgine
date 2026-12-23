#!/bin/bash
# ============================================================================
# Edgine VT 键盘切换真跑测试 (QEMU x86_64)
#
# 验证: Ctrl+Alt+F2 从 VT 1 切到按需创建的 VT 2, Ctrl+Alt+F1 切回 VT 1;
#       Alt+Right 再进入 VT 2/3, Alt+Left 回到 VT 2/1.
# 另加 P1 真实用户态腿 (默认开启, VT_USER_PROBE=0 可退回纯键盘):
#       生产 init 启动步骤把 devfs 挂到最终根 `/dev` (`[DEVMNT] PASS`), 探针自身
#       不挂载; open `/dev/tty` 绑定 VT2 → ioctl(VT_ACTIVATE, 1) 切回 →
#       close 回收 VT2 → 再 VT_ACTIVATE(2) 得 ENXIO.
# 判据: 串口出现 `[DEVMNT] PASS`、`[VT] switch: active=2`、`active=3` 与
#       `active=1`, 以及 `[VT-USER] PASS`; 写路径分流: `[VT-WR] PASS` 且
#       `CONOUT-OK` 在串口、`TTYBG-SECRET` 不在串口 (tty 不镜像串口).
#
# 依赖: qemu-system-x86_64、python3、grub2-mkrescue、make.
# 用法: ./scripts/qemu_vt_test.sh
# ============================================================================

set -euo pipefail
# G6 丙: init 探针门控 — 测试腿显式要求打包注入 /opt/edgine-test/share/selftest 标记;
# 出货构建路径不带该变量, 生产启动不跑探针 (docs/plan/kernel-selftest-gating.md).
export SELFTEST_PAYLOAD=1

PROJECT_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$PROJECT_ROOT"
source scripts/boot_module.sh

ISO="other/build/x86_64/edgine.iso"
TEST_ISO="other/build/x86_64/edgine-vt-test.iso"
LOG="other/build/log/qemu_vt_x86_64.log"
MON="/tmp/edgine_vt_${$}.mon"
QEMU_PID=""
USER_PROBE="${VT_USER_PROBE:-1}"
CPIO="other/build/x86_64/user/initramfs.cpio"
FLAG="other/build/x86_64/user/vt-ioctl.flag"
FLAG_KBD="other/build/x86_64/user/kbd-in.flag"
FLAG_JC="other/build/x86_64/user/jc.flag"
FLAG_JS="other/build/x86_64/user/js.flag"
FLAG_CT="other/build/x86_64/user/ct.flag"
CPIO_DIRTY=0

restore_cpio() {
    if [ "$CPIO_DIRTY" = 1 ]; then
        rm -f "$FLAG" "$FLAG_KBD" "$FLAG_JC" "$FLAG_JS" "$FLAG_CT"
        # 复原时保留本腿的全局自测标记口径: 测试链里后续腿仍需要 init 探针;
        # 出货构建（SELFTEST_PAYLOAD 未开）复原出来的自然是不带标记的载荷.
        local st_flag=""
        [ "${SELFTEST_PAYLOAD:-0}" = 1 ] && st_flag="--selftest-payload"
        python3 scripts/make_initramfs_cpio.py --arch x86_64 \
            --src other/build/x86_64/user --out "$CPIO" $st_flag >/dev/null 2>&1 || true
        CPIO_DIRTY=0
    fi
}

cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    restore_cpio
    rm -f "$MON" "$TEST_ISO"
}
trap cleanup EXIT INT TERM

if [ "$USER_PROBE" = 1 ]; then
    # 测试 ISO 不覆盖出货 edgine.iso: 用 boot_module.sh 的独立 ISO 路径,
    # 并在打包后立刻把 cpio 恢复成不含探针标记的版本.
    echo "-> 构建含用户态 VT 探针的测试 ISO"
    if ! make ARCH=x86_64 all user >/tmp/edgine_vt_build.log 2>&1; then
        echo "构建失败; 见 /tmp/edgine_vt_build.log" >&2
        tail -20 /tmp/edgine_vt_build.log >&2
        exit 1
    fi
    mkdir -p other/build/x86_64/user
    : > "$FLAG"
    : > "$FLAG_KBD"
    : > "$FLAG_JC"
    : > "$FLAG_JS"
    : > "$FLAG_CT"
    CPIO_DIRTY=1
    if ! python3 scripts/make_initramfs_cpio.py --arch x86_64 --selftest-payload \
        --src other/build/x86_64/user --out "$CPIO" >/tmp/edgine_vt_cpio.log 2>&1; then
        echo "重打 cpio 失败; 见 /tmp/edgine_vt_cpio.log" >&2
        exit 1
    fi
    if ! boot_module_iso_x86 "$TEST_ISO"; then
        echo "测试 ISO 组包失败" >&2
        exit 1
    fi
    ISO="$TEST_ISO"
    restore_cpio
fi

if [ ! -f "$ISO" ]; then
    echo "缺少 $ISO; 先跑 make ARCH=x86_64 iso" >&2
    exit 1
fi
command -v qemu-system-x86_64 >/dev/null || { echo "缺少 qemu-system-x86_64" >&2; exit 1; }
command -v python3 >/dev/null || { echo "缺少 python3" >&2; exit 1; }

mkdir -p "$(dirname "$LOG")"
rm -f "$LOG" "$MON"

wait_marker() {
    local marker="$1"
    local timeout_s="$2"
    for _ in $(seq 1 $((timeout_s * 10))); do
        if grep -q "$marker" "$LOG" 2>/dev/null; then
            return 0
        fi
        if ! kill -0 "$QEMU_PID" 2>/dev/null; then
            echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_vt_qemu.out" >&2
            return 1
        fi
        sleep 0.1
    done
    echo "等待 '$marker' 超时 (${timeout_s}s)" >&2
    return 1
}

echo "-> 启动 QEMU (VT 键盘切换 + 用户态 tty/ioctl)"
# 串口不能走 `-serial file:`: QEMU 对文件 chardev 用 stdio 全缓冲, 输出要等
# 4/64 KiB 攒满或进程退出才落盘, wait_marker 会对着空文件空转到超时 ——
# 实测同一镜像 10 次里 3~5 次假红 (日志事后完整, 判定时读不到).
# `-serial stdio` + stdbuf -o0 让每次 write(1) 直接落盘.
stdbuf -o0 qemu-system-x86_64 \
    -serial stdio \
    -display none \
    -no-reboot \
    -m 512 -smp 2 \
    -cdrom "$ISO" \
    -monitor "unix:${MON},server,nowait" \
    > "$LOG" 2>/tmp/edgine_vt_qemu.out &
QEMU_PID=$!

marker_count() {
    local marker="$1"
    grep -c "$marker" "$LOG" 2>/dev/null || true
}

# 单次 QEMU monitor 按键. 每次重连是幂等的; 连接失败直接返回 1.
send_key() {
    python3 - "$MON" "$1" <<'PY'
import socket
import sys
import time

path, key = sys.argv[1], sys.argv[2]
for _ in range(200):
    try:
        s = socket.socket(socket.AF_UNIX)
        s.connect(path)
        break
    except OSError:
        time.sleep(0.05)
else:
    raise SystemExit("连接 QEMU monitor 超时")
s.sendall((key + "\n").encode())
time.sleep(0.2)
s.close()
PY
}

# 发一个键并等**新增**的 active=N 日志; 固定 sleep 在 loaded CI 上会丢键,
# 这里以日志计数为握手, 未出现就重发 (同目标键重发在已切换后是 no-op).
send_key_wait() {
    local key="$1"
    local marker="$2"
    local timeout_s="${3:-8}"
    local attempts="${4:-5}"
    local baseline
    baseline=$(marker_count "$marker")
    local attempt=0
    while [ "$attempt" -lt "$attempts" ]; do
        if ! send_key "$key"; then
            echo "发送 $key 失败" >&2
            return 1
        fi
        local waited=0
        while [ "$waited" -lt $((timeout_s * 10)) ]; do
            if [ "$(marker_count "$marker")" -gt "$baseline" ]; then
                return 0
            fi
            if ! kill -0 "$QEMU_PID" 2>/dev/null; then
                echo "QEMU 提前退出; 见 $LOG 与 /tmp/edgine_vt_qemu.out" >&2
                return 1
            fi
            sleep 0.1
            waited=$((waited + 1))
        done
        attempt=$((attempt + 1))
        echo "  重发 $key (未观察到 $marker)" >&2
    done
    return 1
}

if [ "$USER_PROBE" = 1 ]; then
    # 档 B: 键盘 → active VT 输入环 → read(0) 的端到端. init 在打印 `[KBD-IN] wait`
    # 后**阻塞**在 read(0), 必须先送这一键, 否则后面的用户态探针永远不会启动.
    wait_marker "\[KBD-IN\] wait" 30
    send_key_wait "sendkey h" "\[KBD-IN\] n=1 ch=h" 10 5 || {
        echo "键盘输入未送达 read(0):" >&2
        grep -a "\[KBD-IN\]\|\[STDIO\]" "$LOG" >&2 || true
        exit 1
    }
    # C2a: 作业控制. 子进程已另立进程组并撞到后台读 (`bg n=-4`), 父进程随后
    # 把前台交给它; 此时送键, 只有"前台"那次读能拿到字符.
    wait_marker "\[JC\] bg n=-4" 25
    send_key_wait "sendkey j" "\[JC\] fg n2=1 ch=j" 10 5 || {
        echo "作业控制前台读未取到按键:" >&2
        grep -a "\[JC\]" "$LOG" >&2 || true
        exit 1
    }
    # 用户态探针先等 host 看到 ready 再送键, 避免 IRQ1 尚未接线时按键丢失.
    wait_marker "\[VT-USER\] ready" 30
    send_key_wait "sendkey ctrl-alt-f2" "\[VT\] switch: active=2" 8 5 || {
        echo "用户态探针前 Ctrl+Alt+F2 未能激活 VT2" >&2
        grep -a "\[VT" "$LOG" >&2 || true
        exit 1
    }
    wait_marker "\[VT-USER\] PASS" 25
else
    # 纯键盘腿: 等控制台接管完成再送键.
    wait_marker "GfxConsole initialized" 30
fi

send_key_wait "sendkey ctrl-alt-f2" "\[VT\] switch: active=2" 8 5 || {
    echo "Ctrl+Alt+F2 未能激活 VT2" >&2; exit 1;
}
send_key_wait "sendkey ctrl-alt-f1" "\[VT\] switch: active=1" 8 5 || {
    echo "Ctrl+Alt+F1 未能切回 VT1" >&2; exit 1;
}
# Alt+Left/Right 循环: VT1 -> VT2 -> VT3 -> VT2 -> VT1, 覆盖 13..16 同一循环路径.
send_key_wait "sendkey alt-right" "\[VT\] switch: active=2" 8 5 || {
    echo "Alt+Right 未能进入 VT2" >&2; exit 1;
}
send_key_wait "sendkey alt-right" "\[VT\] switch: active=3" 8 5 || {
    echo "Alt+Right 未能进入 VT3" >&2; exit 1;
}
send_key_wait "sendkey alt-left" "\[VT\] switch: active=2" 8 5 || {
    echo "Alt+Left 未能回到 VT2" >&2; exit 1;
}
send_key_wait "sendkey alt-left" "\[VT\] switch: active=1" 8 5 || {
    echo "Alt+Left 未能回到 VT1" >&2; exit 1;
}

sleep 1
if ! grep -q "\[VT\] switch: active=2" "$LOG" \
    || ! grep -q "\[VT\] switch: active=3" "$LOG" \
    || ! grep -q "\[VT\] switch: active=1" "$LOG"; then
    echo "VT 切换判据失败:" >&2
    grep -a "\[VT\]" "$LOG" >&2 || true
    exit 1
fi
if [ "$USER_PROBE" = 1 ]; then
    if ! grep -q "\[STDIO\] PASS" "$LOG"; then
        echo "标准流安装判据失败:" >&2
        grep -a "\[STDIO\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JC\] getfg rc=0 ok=1" "$LOG"; then
        echo "作业控制前台组初值判据失败:" >&2
        grep -a "\[JC\] getfg" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JC\] bg n=-4 exp=-4 sig=1" "$LOG"; then
        echo "后台读 SIGTTIN/EINTR 判据失败:" >&2
        grep -a "\[JC\] bg" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JC\] setfg rc=0" "$LOG"; then
        echo "前台组移交判据失败:" >&2
        grep -a "\[JC\] setfg" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JC\] fg n2=1 ch=j" "$LOG"; then
        echo "前台读按键判据失败:" >&2
        grep -a "\[JC\]" "$LOG" >&2 || true
        exit 1
    fi
    # C2b1: 真停止态. `st=4991` = (19<<8)|0x7f —— WIFSTOPPED 且 WSTOPSIG==SIGSTOP;
    # `tick frozen=1` 证明子进程在停止期间真的没在跑 (不只是状态字改成 T);
    # `cont st=65535` 是 Linux 的 WIFCONTINUED 编码.
    if ! grep -q "\[JS\] stop r=[0-9]* st=4991 sig=19 ok=1" "$LOG"; then
        echo "停止态 SIGSTOP/WUNTRACED 判据失败:" >&2
        grep -a "\[JS\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JS\] tick before=[0-9]* after=[0-9]* frozen=1" "$LOG"; then
        echo "停止态未真正停止 (计数仍在增长):" >&2
        grep -a "\[JS\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JS\] nohang r=0 st=-1 ok=1" "$LOG"; then
        echo "停止期间 WNOHANG 误报判据失败:" >&2
        grep -a "\[JS\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JS\] cont r=[0-9]* st=65535 ok=1" "$LOG"; then
        echo "继续态 SIGCONT/WCONTINUED 判据失败:" >&2
        grep -a "\[JS\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[JS\] kill r=[0-9]* .* ok=1" "$LOG"; then
        echo "停止态可终止判据失败:" >&2
        grep -a "\[JS\]" "$LOG" >&2 || true
        exit 1
    fi
    # C3 起探针的数值行经 `userlib::line` **单次 write** 发出 (行原子), 不再被内核
    # printk 从段间穿入; 故恢复同行判定 —— 比旧的 -A3 更严 (ok=1 必须与 sid 同行).
    if ! grep -q "\[CT\] setsid sid=[0-9]* ok=1" "$LOG"; then
        echo "子进程 setsid 未成功:" >&2
        grep -a "\[CT\] setsid" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[CT\] ctty rc=0.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] ctty2 rc=0.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] ttyfg fd=[0-9]*.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] ttin n=-11.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] ttou rc=0.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] xsess rc=-3.*ok=1" "$LOG" \
        || ! grep -q "\[CT\] ctty_x sid=[0-9]*.*ok=1" "$LOG"; then
        echo "会话↔终端绑定 / SIG_IGN 放行判据失败:" >&2
        grep -a "\[CT\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[KBD-IN\] n=1 ch=h" "$LOG"; then
        echo "键盘输入判据失败:" >&2
        grep -a "\[KBD-IN\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[DEVMNT\] PASS" "$LOG"; then
        echo "生产 /dev 挂载判据失败:" >&2
        grep -a "\[DEVMNT\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[VT-USER\] PASS" "$LOG" \
        || ! grep -q "\[VT-USER\] activate(1)=0" "$LOG" \
        || ! grep -q "\[VT-USER\] activate(2)=-6" "$LOG" \
        || ! grep -q "\[VT-USER\] no-ct open=-6 (expect -6)" "$LOG"; then
        echo "VT 用户态 tty/ioctl 判据失败:" >&2
        grep -a "\[VT-USER\]" "$LOG" >&2 || true
        exit 1
    fi
    # 写路径分流 (/dev/tty vs /dev/console 的 Linux 归属):
    # - console 写必须落串口 ⇒ CONOUT-OK 出现在日志里;
    # - tty 写只进绑定 VT ⇒ TTYBG-SECRET 必须**不在**串口日志里 (负判据).
    # TIOCGWINSZ 必须报**真实网格**: rc=0 且行列数非零. 具体列数取决于本次
    # 引导拿到的扫描模式 (本机 QEMU 为 800x600/8x16 ⇒ 100 列 37 行), 把分辨率
    # 写死在门禁里等于制造第二个会漂移的真相源, 故只钉"成功 + 合理量级".
    if ! grep -qE "\[VT-GEO\] rc=0 cols=([4-9][0-9]|[1-9][0-9]{2,}) rows=([1-9][0-9])" "$LOG"; then
        echo "TIOCGWINSZ 真实几何判据失败:" >&2
        grep -a "\[VT-GEO\]" "$LOG" >&2 || true
        exit 1
    fi
    if ! grep -q "\[VT-WR\] PASS" "$LOG" \
        || ! grep -q "CONOUT-OK" "$LOG" \
        || grep -q "TTYBG-SECRET" "$LOG"; then
        echo "console/tty 写路径判据失败:" >&2
        grep -a "\[VT-WR\]\|CONOUT-OK\|TTYBG-SECRET" "$LOG" >&2 || true
        exit 1
    fi
    echo "✓ VT 用户态 tty/ioctl 通过: no-ct=ENXIO → TIOCSCTTY → open VT2 → activate(1) → close-reap → activate(2)=ENXIO"
    echo "✓ console/tty 写路径分流通过: console→串口+active VT, tty→绑定 VT (串口无泄漏)"
    echo "✓ 标准流与输入通过: fd 0/1/2 → /dev/console, sendkey h → read(0) 取到 'h'"
    echo "✓ 作业控制通过: 后台读 SIGTTIN→EINTR, 移交前台后 read(0) 取到 'j'"
    echo "✓ 停止态通过: SIGSTOP→WUNTRACED(T,19), 停止中计数不涨, SIGCONT→WCONTINUED(0xffff)"
    echo "✓ 会话↔终端通过: setsid→TIOCSCTTY 绑定, /dev/tty 跟随控制终端, 异会话 EPERM"
fi

echo "✓ VT 键盘切换通过: Ctrl+Alt+F2/F1 + Alt+Right/Left 循环"
