// SPDX-License-Identifier: MPL-2.0
// D5 回归锁: aarch64 EGFS 磁盘直根真跑腿的**接线**契约.
//
// 背景:
//   磁盘首启不再把引导根固定为 ramfs、EGFS 只挂 /disk, 而是把 EGFS 直接挂到 "/":
//   空盘首启在 EGFS 根上只解包一次 boot-module cpio 并回读 /init; 已安装盘二启直接
//   读盘上 /init 跳过安装, 不再有双根并存或二次解包. 无盘 memory mode / 安装器介质
//   仍走 ramfs 引导根. 本文件把脚本判据与源码产出方钉在一起, 不重复真构建真启动.
//
// 验收 (八条, 缺一即红):
//   1. 判据串与产出方同源 (改名即判据空转).
//   2. 三相判据各有红分支, 硬零/精确计数判据经 `count_of` 取数 (非十进制即红).
//   3. 持久化判据非恒真: 空白盘只新建一次, 相 2 复用同盘并禁格式化/重装/解包.
//   4. 负控制: 相 3 摘盘后 memory mode 与 ramfs 挂载必须在, 直根行必须硬零.
//   5. 判据落在真启动产物上: boot-module 载体 + 串口日志 + 架构自检早于启动;
//      x86_64 显式拒绝; 恰挂 1 块盘.
//   6. `ci/audit.sh` full 档步骤 4 真调用本脚本, 失败走 `err`, 有独立取证日志.
//   7. 空盘首启直根安装: boot.rs 在有盘分支直接把 egfs 挂 "/", init.rs 在已挂载根
//      缺 /init 时只解包一次并回读 /init; 源码形状与三相判据同时锁住.
//   8. 用户态旧 switch_root_probe 已退役, 生产输出零旧标记; 终态等 DEVMNT/PROCFS.

mod common;

const BOOT_SCRIPT: &str = "../scripts/aarch64_egfs_disk_boot_test.sh";
const AUDIT_SCRIPT: &str = "../ci/audit.sh";
const LIB: &str = "../src/kernel/boot.rs";
const EGFS_DATA: &str = "../src/kernel/functions/fs/egfs/core/egfs_data";
const EGFS_SERVICE: &str = "../src/kernel/functions/fs/egfs/adapter/egfs_service.rs";
const VIRTIO_BLK: &str = "../src/kernel/functions/driver/virtio/blk.rs";
const VIRTIO_MOD: &str = "../src/kernel/functions/driver/virtio/mod.rs";
const INIT: &str = "../src/kernel/functions/init.rs";
const USER_INIT_COMMON: &str = "../src/user/init-common/src/lib.rs";
const USER_INIT_TEST: &str = "../src/user/init-test/src/main.rs";

const DISK_ROOT: &str = "EGFS mounted at / (disk)";
const DISK_ROOT_PREFIX: &str = "EGFS mounted at /";
const OLD_DISK_MOUNT: &str = "EGFS mounted at /disk";
const ROOT_MEM: &str = "EGFS: running in memory mode (no disk)";
const MOUNT_FAIL: &str = "EGFS mount failed";
const FORMAT_DONE: &str = "[EGFS] FORMAT: Complete";
const FORMAT_FIRST: &str = "formatting first drive";
const BLK_TIMEOUT: &str = "virtio-blk: 请求超时";
const BLK_REGISTERED: &str = "virtio-blk: 1 device(s) registered";
const EL0: &str = "Entering EL0";
const DIRECT_BOOT: &str = "root is EGFS (direct boot), skip ramfs mount";
const ROOT_PRESENT: &str = "EGFS root present (skip install)";
const ROOT_INSTALLED: &str = "EGFS root installed:";
const ROOT_READBACK: &str = "/init read back";
const ROOT_INCOMPLETE: &str = "EGFS root install incomplete";
const RAMFS_BOOT: &str = "ramfs mount result=0";
const CPIO_BLOB: &str = "initramfs from boot module";
const MSYNC_PASS: &str = "[MSYNC] PASS";
const MSYNC_FAIL: &str = "[MSYNC] FAIL";
const DEVMNT_PASS: &str = "[DEVMNT] PASS";
const DEVMNT_FAIL: &str = "[DEVMNT] FAIL";
const PROCFS_PASS: &str = "[PROCFS] PASS: /proc procfs mounted";
const PROCFS_FAIL: &str = "[PROCFS] FAIL";

fn read(p: &str) -> String {
    common::read_source_tree(std::path::Path::new(p))
}

fn assert_before(hay: &str, a: &str, b: &str) {
    let ia = hay.find(a).unwrap_or_else(|| panic!("{a:?} 未找到"));
    let ib = hay.find(b).unwrap_or_else(|| panic!("{b:?} 未找到"));
    assert!(ia < ib, "{a:?} 必须出现在 {b:?} 之前");
}

/// 1. 判据串与产出方同源 (改名即双向脱钩, 判据空转).
#[test]
fn test_boot_markers_are_derived_from_kernel_producers() {
    let script = read(BOOT_SCRIPT);
    for (marker, producer, path) in [
        (DISK_ROOT, LIB, "boot.rs"),
        (ROOT_MEM, LIB, "boot.rs"),
        (MOUNT_FAIL, LIB, "boot.rs"),
        (FORMAT_DONE, EGFS_DATA, "egfs_data.rs"),
        (FORMAT_FIRST, EGFS_SERVICE, "egfs_service.rs"),
        (BLK_TIMEOUT, VIRTIO_BLK, "blk.rs"),
        (EL0, INIT, "init.rs"),
        (DIRECT_BOOT, INIT, "init.rs"),
        (ROOT_PRESENT, INIT, "init.rs"),
        (ROOT_INSTALLED, INIT, "init.rs"),
        (ROOT_READBACK, INIT, "init.rs"),
        (ROOT_INCOMPLETE, INIT, "init.rs"),
        (RAMFS_BOOT, INIT, "init.rs"),
        (CPIO_BLOB, INIT, "init.rs"),
        (MSYNC_PASS, USER_INIT_TEST, "init-test/main.rs"),
        (MSYNC_FAIL, USER_INIT_TEST, "init-test/main.rs"),
        (DEVMNT_PASS, USER_INIT_COMMON, "init-common/lib.rs"),
        (DEVMNT_FAIL, USER_INIT_COMMON, "init-common/lib.rs"),
        (PROCFS_PASS, USER_INIT_COMMON, "init-common/lib.rs"),
        (PROCFS_FAIL, USER_INIT_COMMON, "init-common/lib.rs"),
    ] {
        let producer_marker = if marker == RAMFS_BOOT {
            "ramfs mount result={}"
        } else {
            marker
        };
        assert!(
            read(producer).contains(producer_marker),
            "{path} 不再打印 {marker:?} —— 须同步改 {BOOT_SCRIPT} 的判据串"
        );
        assert!(
            script.contains(marker),
            "脚本判据串 {marker:?} 与产出方脱钩 (读不到即恒红/恒绿的假判据)"
        );
    }
    assert!(
        read(VIRTIO_MOD).contains("device(s) registered (functions 权威)"),
        "virtio/mod.rs 的注册打印模板漂移 ⇒ 脚本的设备发现判据空转"
    );
    assert!(script.contains(BLK_REGISTERED));
}

/// 1b. 有盘直根挂 "/" 的两形态与无盘分支同在; 不得残留 /disk 挂载.
#[test]
fn test_disk_mount_is_direct_root_and_old_disk_mount_is_gone() {
    let lib = read(LIB);
    assert!(
        lib.contains("EGFS mounted at / ({} drives)") && lib.contains(DISK_ROOT),
        "boot.rs 的直根挂载打印只剩一种形态 ⇒ 本腿的单盘判据与真机读数会静默脱钩"
    );
    assert!(
        lib.contains("if n_drives > 1"),
        "挂载形态的驱动数据判据被改 ⇒ 挂 1 块盘时不再走 (disk) 形态"
    );
    assert!(
        lib.contains("vfs_mount_safe(\"/\", \"egfs\")"),
        "boot.rs 未把 EGFS 直接挂到 / ⇒ 回到双根/切根旧拓扑"
    );
    assert!(
        !lib.contains(OLD_DISK_MOUNT) && !lib.contains("vfs_mount_safe(\"/disk\", \"egfs\")"),
        "boot.rs 仍保留 /disk 挂载 ⇒ 双树拓扑残留"
    );
    assert!(
        read(INIT).contains("vfs_is_mount_point_safe(\"/\")"),
        "init.rs 未以 / 是否已挂载选择直根/ramfs 路径"
    );
}

/// 2. 三相判据各有红分支, 硬零/精确计数判据经 `count_of` 取数.
#[test]
fn test_every_judgement_has_a_red_branch() {
    let script = read(BOOT_SCRIPT);
    assert!(
        script.contains("need() {")
            && script.contains("forbid() {")
            && script.contains("count_eq() {"),
        "正/反/精确计数判据 helper 缺失 ⇒ 判据可能只打印不判红"
    );
    assert_before(&script, "need() {", "forbid() {");
    assert!(script.contains("count_eq() {"), "缺精确计数判据 helper");
    assert!(
        script.contains("FAILED=$((FAILED + 1))") && script.contains("if [ \"$FAILED\" -ne 0 ]"),
        "失败计数未汇总到退出码 ⇒ 判红被吞"
    );
    assert!(
        script.contains("'' | *[!0-9]*) return 1 ;;") && script.contains("取数失败"),
        "硬零判据把「测不出」读成「零条」⇒ 日志不可读时恒绿"
    );
    assert!(
        script.contains("grep -caF") && script.contains("grep -qaF"),
        "日志含 NUL, 计数与匹配都必须带 -a (否则按二进制处理时读数为 0)"
    );
    for needle in [
        "$ROOT_DISK",
        "$DIRECT_BOOT",
        "[EGFS] FORMAT: Complete",
        "formatting first drive",
        "virtio-blk: 1 device(s) registered",
        "$ROOT_INSTALLED",
        "$ROOT_READBACK",
        "$MSYNC_PASS",
    ] {
        assert!(
            script.contains(&format!("need \"$P1_LOG\" \"{needle}\" ")),
            "相 1 缺正向判据 {needle:?}"
        );
    }
    assert!(
        script.contains("count_eq \"$P1_LOG\" \"$CPIO_BLOB\" 1 "),
        "相 1 未锁引导载体只解包一次 (D5 直根关键代价判据)"
    );
    assert!(
        script.contains("MILESTONE='Entering EL0'")
            && script.contains("need \"$P1_LOG\" \"$MILESTONE\" "),
        "相 1 未判进 EL0 ⇒ 磁盘挂上但用户态没跑也算绿"
    );
    assert!(
        script.contains("forbid \"$P1_LOG\" \"$RAMFS_BOOT\" "),
        "相 1 未禁 ramfs 挂载 ⇒ 回归双根拓扑无锁"
    );
    assert!(
        script.contains(&format!("forbid \"$P1_LOG\" \"{BLK_TIMEOUT}\" ")),
        "相 1 未禁 virtio-blk 超时 ⇒ D5-PR legacy 初始化序回归无锁"
    );
    assert!(
        script.contains(&format!("forbid \"$P1_LOG\" \"{MOUNT_FAIL}\" ")),
        "相 1 未禁挂载失败 ⇒ NUL 终止 bug 回归无锁"
    );
}

/// 3. 持久化判据非恒真: 空白盘只新建一次, 相 2 复用同盘并禁重新格式化/重装/解包.
#[test]
fn test_second_boot_reuses_the_same_disk() {
    let script = read(BOOT_SCRIPT);
    assert_eq!(
        script.matches("dd if=/dev/zero of=\"$DISK\"").count(),
        1,
        "空白盘新建必须恰一次 —— 相 2 前再重置盘会让持久化判据恒真"
    );
    assert_before(
        &script,
        "dd if=/dev/zero of=\"$DISK\"",
        "boot_once \"$P1_LOG\"",
    );
    assert_before(&script, "boot_once \"$P1_LOG\"", "boot_once \"$P2_LOG\"");
    assert!(
        script.contains("need \"$P2_LOG\" \"$ROOT_PRESENT\" "),
        "相 2 未判盘上 /init 仍在并跳过安装"
    );
    assert!(
        script.contains("forbid \"$P2_LOG\" \"formatting first drive\" "),
        "相 2 未禁重新格式化 ⇒ uberblock 写盘丢失与写盘成功读数一样"
    );
    assert!(
        script.contains("forbid \"$P2_LOG\" \"$ROOT_INSTALLED\" "),
        "相 2 未禁重装磁盘根 ⇒ 覆盖用户改动也全绿"
    );
    assert!(
        script.contains("count_eq \"$P2_LOG\" \"$CPIO_BLOB\" 0 "),
        "相 2 未锁引导载体解包次数为 0 ⇒ 二启重复解包无判据"
    );
    assert!(
        script.contains("need \"$P2_LOG\" \"$ROOT_DISK\" "),
        "相 2 未判 EGFS 仍直接挂到 /"
    );
}

/// 4. 负控制在: 相 3 摘盘后 memory mode 与 ramfs 挂载在, 直根行硬零.
#[test]
fn test_no_disk_negative_control_is_present() {
    let script = read(BOOT_SCRIPT);
    assert_before(&script, "boot_once \"$P2_LOG\"", "boot_once \"$P3_LOG\"");
    assert!(
        script.contains("boot_once \"$P3_LOG\" \"$PROCFS_PASS\"\n"),
        "相 3 必须不带盘启动且等到 /proc 挂载终态 (追加盘参数即负控制失效)"
    );
    assert!(
        script.contains("need \"$P3_LOG\" \"EGFS: running in memory mode (no disk)\" "),
        "相 3 未判 memory mode ⇒ 摘盘负控制不成立"
    );
    assert!(
        script.contains("need \"$P3_LOG\" \"$RAMFS_BOOT\" "),
        "相 3 未判 ramfs 引导根挂上 ⇒ 无盘安装器介质路径无锁"
    );
    assert!(
        script.contains(&format!("forbid \"$P3_LOG\" \"{DISK_ROOT_PREFIX}\" ")),
        "相 3 未禁直根挂载行 ⇒ 磁盘分支被无条件接管也能全绿"
    );
    assert!(
        script.contains("forbid \"$P3_LOG\" \"$ROOT_INSTALLED\" "),
        "相 3 未禁磁盘根安装行 ⇒ 无盘却写根也全绿"
    );
}

/// 5. 判据落在真启动产物上; 架构自检早于启动; x86_64 显式拒绝; 恰挂 1 块盘.
#[test]
fn test_leg_runs_on_real_aarch64_boot_with_one_disk() {
    let script = read(BOOT_SCRIPT);
    assert!(
        script.contains("boot_module_build aarch64")
            && script.contains("boot_module_carrier_args aarch64"),
        "D4 载体: 必须构建出货默认核并经 boot-module 交付 cpio (不嵌入内核)"
    );
    assert!(
        script.contains("-serial \"file:$log\""),
        "判据必须来自本架构真启动的串口日志"
    );
    assert_before(
        &script,
        "verify_image_arch.py --arch aarch64",
        "-serial \"file:$log\"",
    );
    assert_before(&script, "x86_64)", "exit 1");
    assert!(
        script.contains("本腿判据对象是 aarch64 EGFS 直根"),
        "x86_64 必须显式拒绝 (红), 不能静默跳过 —— 静默跳过在 full 档读起来和通过一样"
    );
    assert_eq!(
        script
            .matches("-device virtio-blk-device,drive=vd0")
            .count(),
        1,
        "恰挂 1 块盘, 注册数判据的 \"1\" 才有依据"
    );
}

/// 6. full 档步骤 4 真调用本脚本, 失败即 err, 且有独立取证日志.
#[test]
fn test_audit_full_invokes_egfs_disk_leg_with_err_on_fail() {
    let audit = read(AUDIT_SCRIPT);
    assert!(
        audit.contains("scripts/aarch64_egfs_disk_boot_test.sh\" aarch64 2>&1"),
        "ci/audit.sh 未真调用本腿脚本 (缺调用即本腿空转)"
    );
    assert_eq!(
        audit.matches("aarch64_egfs_disk_boot_test.sh").count(),
        2,
        "本腿在 audit 里应只有「注释点名脚本 + 真调用」两处"
    );
    assert_before(
        &audit,
        "step \"4/6 QEMU 双架构真实启动测试\"",
        "aarch64_egfs_disk_boot_test.sh\" aarch64 2>&1",
    );
    assert!(
        audit.contains("err \"aarch64 EGFS 磁盘挂载真跑腿失败"),
        "本腿失败必须走 err (audit.sh 的 err 内建 exit 1, 判红不被吞)"
    );
    assert!(
        audit.contains("audit_aarch64_egfs_disk_boot.log"),
        "本腿必须有独立取证日志 —— 偶发红要靠完整判定链归因"
    );
}

/// 7. 直根首启安装: boot.rs 直挂 root, init.rs 幂等跳过 + 单次解包 + 回读 /init.
#[test]
fn test_direct_root_install_is_wired_idempotent_and_judged() {
    let script = read(BOOT_SCRIPT);
    let lib = read(LIB);
    let init = read(INIT);
    assert!(
        lib.contains("vfs_mount_safe(\"/\", \"egfs\")"),
        "boot.rs 未直挂 EGFS 到 /"
    );
    assert_before(
        &lib,
        "vfs_mount_safe(\"/\", \"egfs\")",
        "crate::functions::init::launch_first_user_process();",
    );
    let install = init
        .split("fn load_init_from_egfs_root(init_path: &str)")
        .nth(1)
        .expect("load_init_from_egfs_root 定义")
        .split("// ====")
        .next()
        .expect("load_init_from_egfs_root 函数体");
    assert!(
        install.contains("vfs_stat_safe(c\"/init\".as_ptr().cast(), 0).is_some()"),
        "直根安装失去幂等跳过 ⇒ 二启重装会覆盖用户改动"
    );
    assert!(
        install.contains("unpack_boot_initramfs(\"/\")"),
        "安装必须把归档解到 / (解到别处等于没装)"
    );
    assert!(
        install.contains("vfs_sync()"),
        "安装后未 sync ⇒ 回读可能命中缓存而非盘上字节"
    );
    assert!(
        install.contains("read_file_kernel("),
        "直根安装未回读 /init ⇒ 写路径静默丢数据无判据"
    );
    assert!(
        install.contains("EGFS root present (skip install)"),
        "直根安装函数不再打跳过串"
    );
    for (phase, kind, needle) in [
        ("$P1_LOG", "need", "$ROOT_INSTALLED"),
        ("$P1_LOG", "need", "$ROOT_READBACK"),
        ("$P1_LOG", "forbid", "$ROOT_INCOMPLETE"),
        ("$P2_LOG", "need", "$ROOT_PRESENT"),
        ("$P2_LOG", "forbid", "$ROOT_INSTALLED"),
        ("$P3_LOG", "forbid", "$ROOT_INSTALLED"),
        ("$P3_LOG", "forbid", "$ROOT_INCOMPLETE"),
    ] {
        assert!(
            script.contains(&format!("{kind} \"{phase}\" \"{needle}\" ")),
            "{phase} 缺 {kind} 判据 {needle:?}"
        );
    }
}

/// 8. 用户态旧 `switch_root_probe` 退役; 用户态判据仍等 dev/proc 终态.
#[test]
fn test_old_switch_root_probe_retired_and_terminal_markers_kept() {
    let script = read(BOOT_SCRIPT);
    let user_init = read(USER_INIT_COMMON);
    assert!(
        !user_init.contains("switch_root_probe"),
        "init-common 仍保留 switch_root_probe ⇒ 旧切根路径未退役"
    );
    for (var, marker) in [
        ("DEVMNT_PASS", DEVMNT_PASS),
        ("DEVMNT_FAIL", DEVMNT_FAIL),
        ("PROCFS_PASS", PROCFS_PASS),
        ("PROCFS_FAIL", PROCFS_FAIL),
    ] {
        assert!(
            user_init.contains(marker),
            "用户态 init 不再产出 {marker:?} ⇒ dev/proc 挂载判据与产出方脱钩"
        );
        assert!(
            script.contains(&format!("{var}='{marker}'")),
            "腿侧 {var} 定义与用户态产出串不同源 ⇒ 判据空转"
        );
    }
    assert!(
        script.contains("grep -qaF \"$until\" \"$log\""),
        "收机条件未等本相终态"
    );
    assert!(
        script.contains("grep -qaF \"$DEVMNT_FAIL\" \"$log\"")
            && script.contains("grep -qaF \"$PROCFS_FAIL\" \"$log\""),
        "挂载失败未纳入提前收尾 ⇒ 失败归因被拖慢"
    );
    for phase in ["$P1_LOG", "$P2_LOG"] {
        assert!(
            script.contains(&format!(
                "boot_once \"{phase}\" \"$PROCFS_PASS\" \"${{DISK_ARGS[@]}}\""
            )),
            "{phase} 必须以 /proc 挂载终态为终态且带盘"
        );
    }
}
