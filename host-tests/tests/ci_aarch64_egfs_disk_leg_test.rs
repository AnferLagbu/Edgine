// SPDX-License-Identifier: MPL-2.0
// 直根边界回归锁(临时 CI接入版): aarch64 EGFS 空盘真跑腿的接线契约.
//
// 背景:
//   内核 boot 不再把空盘根格式化/安装; 空盘/无有效 uberblock 时只打印
//   disks untouched 并回落 ramfs 救援/安装介质环境. 已安装盘直根启动仍需
//   用户态安装器写出的盘镜像, 属受控环境单独验证.
//
// 验收 (八条, 缺一即红):
//   1. 判据串与产出方同源 (改名即判据空转).
//   2. 三相判据各有红分支, 硬零/精确计数判据经 `count_of` 取数 (非十进制即红).
//   3. 空盘只新建一次, 两启复用同盘; SHA-256 前后一致证明内核未写盘.
//   4. 负控制: 相 3 摘盘后 memory mode 与 ramfs 挂载必须在, 直根行硬零.
//   5. 判据落在真启动产物上: boot-module 载体 + 串口日志 + 架构自检早于启动;
//      x86_64 显式拒绝; 恰挂 1 块盘.
//   6. `ci/audit.sh` full 档步骤 4 真调用本脚本, 失败走 `err`, 有独立取证日志.
//   7. 空盘不写盘边界: boot 走 init_existing_only, init 缺 /init 只报错不安装;
//      脚本对格式化/安装/直根安装标记硬零.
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

const DISK_ROOT_PREFIX: &str = "EGFS mounted at /";
const ROOT_MEM: &str = "EGFS: running in memory mode (no disk)";
const BLANK_MEM: &str = "EGFS: running in memory mode (no valid installed root; disks untouched)";
const UNTOUCHED: &str = "leaving disks untouched (installer required)";
const MOUNT_FAIL: &str = "EGFS mount failed";
const FORMAT_DONE: &str = "[EGFS] FORMAT: Complete";
const FORMAT_FIRST: &str = "formatting first drive";
const BLK_TIMEOUT: &str = "virtio-blk: 请求超时";
const BLK_REGISTERED: &str = "virtio-blk: 1 device(s) registered";
const EL0: &str = "Entering EL0";
const DIRECT_BOOT: &str = "root is EGFS (direct boot), skip ramfs mount";
const ROOT_PRESENT: &str = "EGFS root present";
const ROOT_INSTALLED: &str = "EGFS root installed:";
const ROOT_MISSING: &str = "EGFS root missing /init";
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

#[test]
fn test_boot_markers_are_derived_from_kernel_producers() {
    let script = read(BOOT_SCRIPT);
    for (marker, producer, path) in [
        (DISK_ROOT_PREFIX, LIB, "boot.rs"),
        (ROOT_MEM, LIB, "boot.rs"),
        (BLANK_MEM, LIB, "boot.rs"),
        (UNTOUCHED, EGFS_SERVICE, "egfs_service.rs"),
        (MOUNT_FAIL, LIB, "boot.rs"),
        (FORMAT_DONE, EGFS_DATA, "egfs_data.rs"),
        (FORMAT_FIRST, EGFS_SERVICE, "egfs_service.rs"),
        (BLK_TIMEOUT, VIRTIO_BLK, "blk.rs"),
        (EL0, INIT, "init.rs"),
        (DIRECT_BOOT, INIT, "init.rs"),
        (ROOT_PRESENT, INIT, "init.rs"),
        (ROOT_MISSING, INIT, "init.rs"),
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
        } else if marker == UNTOUCHED {
            "leaving disks untouched (installer required)"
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
    assert!(
        script.contains(&format!("ROOT_INSTALLED='{ROOT_INSTALLED}'")),
        "脚本缺少旧 root installed 标记的硬零常量"
    );
}

#[test]
fn test_disk_boot_is_strict_no_write_rescue() {
    let lib = read(LIB);
    assert!(
        lib.contains("egfs.init_existing_only();"),
        "boot.rs 必须走严格入口 init_existing_only"
    );
    assert!(
        !lib.contains("egfs.init();"),
        "boot.rs 不得调用旧 auto-format 入口 egfs.init()"
    );
    assert!(
        lib.contains(BLANK_MEM),
        "boot.rs 缺有盘无有效根的 memory mode 救援日志"
    );
    assert!(
        !lib.contains("EGFS mounted at /disk")
            && !lib.contains("vfs_mount_safe(\"/disk\", \"egfs\")"),
        "boot.rs 仍保留 /disk 双树拓扑"
    );
    assert!(
        read(INIT).contains("vfs_is_mount_point_safe(\"/\")"),
        "init.rs 未以 / 是否已挂载选择直根/ramfs 路径"
    );
}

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
        "日志含 NUL, 计数与匹配都必须带 -a"
    );
    for needle in [
        "$BLANK_NO_UBER",
        "$BLANK_MEM",
        "$RAMFS_BOOT",
        "$MILESTONE",
        "$MSYNC_PASS",
        "$DEVMNT_PASS",
        "$PROCFS_PASS",
    ] {
        assert!(
            script.contains(&format!("need \"$P1_LOG\" \"{needle}\" ")),
            "相 1 缺正向判据 {needle:?}"
        );
    }
    assert!(
        script.contains("count_eq \"$P1_LOG\" \"$CPIO_BLOB\" 1 "),
        "相 1 未锁救援载体恰解包一次"
    );
    for needle in [
        "$FORMAT_FIRST",
        "$FORMAT_DONE",
        "$DIRECT_BOOT",
        "$ROOT_PRESENT",
        "$ROOT_INSTALLED",
    ] {
        assert!(
            script.contains(&format!("forbid \"$P1_LOG\" \"{needle}\" ")),
            "相 1 缺硬零判据 {needle:?}"
        );
    }
    assert!(
        script.contains("forbid \"$P1_LOG\" \"${DISK_ROOT_PREFIX} (disk)\" "),
        "相 1 未禁 EGFS 直根挂载行"
    );
    assert!(
        script.contains("sha256sum")
            && script.contains("P1_SHA_BEFORE")
            && script.contains("P1_SHA_AFTER"),
        "相 1 缺空白盘 SHA-256 未变判据"
    );
    assert!(
        script.contains(&format!("forbid \"$P1_LOG\" \"{BLK_TIMEOUT}\" ")),
        "相 1 未禁 virtio-blk 超时"
    );
    assert!(
        script.contains(&format!("forbid \"$P1_LOG\" \"{MOUNT_FAIL}\" ")),
        "相 1 未禁挂载失败"
    );
}

#[test]
fn test_two_boots_reuse_same_blank_disk_and_keep_it_untouched() {
    let script = read(BOOT_SCRIPT);
    assert_eq!(
        script.matches("dd if=/dev/zero of=\"$DISK\"").count(),
        1,
        "空白盘新建必须恰一次 —— 相 2 前再重置盘会让未写盘判据恒真"
    );
    assert_before(
        &script,
        "dd if=/dev/zero of=\"$DISK\"",
        "boot_once \"$P1_LOG\"",
    );
    assert_before(&script, "boot_once \"$P1_LOG\"", "boot_once \"$P2_LOG\"");
    for needle in ["$BLANK_NO_UBER", "$BLANK_MEM", "$RAMFS_BOOT", "$MILESTONE"] {
        assert!(
            script.contains(&format!("need \"$P2_LOG\" \"{needle}\" ")),
            "相 2 缺正向判据 {needle:?}"
        );
    }
    assert!(
        script.contains("count_eq \"$P2_LOG\" \"$CPIO_BLOB\" 1 "),
        "相 2 未锁救援载体恰解包一次"
    );
    for needle in [
        "$FORMAT_FIRST",
        "$FORMAT_DONE",
        "$DIRECT_BOOT",
        "$ROOT_INSTALLED",
    ] {
        assert!(
            script.contains(&format!("forbid \"$P2_LOG\" \"{needle}\" ")),
            "相 2 缺硬零判据 {needle:?}"
        );
    }
    assert!(
        script.contains("P2_SHA_BEFORE") && script.contains("P2_SHA_AFTER"),
        "相 2 缺空白盘 SHA-256 未变判据"
    );
}

#[test]
fn test_no_disk_negative_control_is_present() {
    let script = read(BOOT_SCRIPT);
    assert_before(&script, "boot_once \"$P2_LOG\"", "boot_once \"$P3_LOG\"");
    assert!(
        script.contains("boot_once \"$P3_LOG\" \"$PROCFS_PASS\"\n"),
        "相 3 必须不带盘启动且等到 /proc 挂载终态"
    );
    assert!(
        script.contains("need \"$P3_LOG\" \"EGFS: running in memory mode (no disk)\" "),
        "相 3 未判 memory mode"
    );
    assert!(
        script.contains("need \"$P3_LOG\" \"$RAMFS_BOOT\" "),
        "相 3 未判 ramfs 引导根挂上"
    );
    assert!(
        script.contains("forbid \"$P3_LOG\" \"${DISK_ROOT_PREFIX} (disk)\" "),
        "相 3 未禁直根挂载行"
    );
    assert!(
        script.contains("forbid \"$P3_LOG\" \"$ROOT_INSTALLED\" "),
        "相 3 未禁磁盘根安装行"
    );
}

#[test]
fn test_leg_runs_on_real_aarch64_boot_with_one_disk() {
    let script = read(BOOT_SCRIPT);
    assert!(
        script.contains("boot_module_build aarch64")
            && script.contains("boot_module_carrier_args aarch64"),
        "D4 载体: 必须构建出货默认核并经 boot-module 交付 cpio"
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
        script.contains("本腿判据对象是 aarch64 EGFS 空盘边界"),
        "x86_64 必须显式拒绝 (红), 不能静默跳过"
    );
    let installed = script
        .split("# ── 受控已安装盘直根两启")
        .nth(1)
        .expect("已安装盘分支")
        .split("# ── 相 1: 空白盘首启")
        .next()
        .expect("已安装盘分支边界");
    let blank = script
        .split("# ── 相 1: 空白盘首启")
        .nth(1)
        .expect("空盘分支");
    assert_eq!(
        installed
            .matches("-device virtio-blk-device,drive=vd0")
            .count(),
        1,
        "已安装盘分支恰挂 1 块盘, 注册数判据的 \"1\" 才有依据"
    );
    assert_eq!(
        blank.matches("-device virtio-blk-device,drive=vd0").count(),
        0,
        "空盘分支复用顶层 DISK_ARGS, 不得再另挂第二块盘"
    );
}

#[test]
fn test_audit_full_invokes_egfs_disk_leg_with_err_on_fail() {
    let audit = read(AUDIT_SCRIPT);
    assert!(
        audit.contains("scripts/aarch64_egfs_disk_boot_test.sh\" aarch64 2>&1"),
        "ci/audit.sh 未真调用本腿脚本"
    );
    assert_eq!(
        audit.matches("aarch64_egfs_disk_boot_test.sh").count(),
        3,
        "本腿在 audit 里应有「注释点名脚本 + 空盘调用 + 受控已安装盘调用」三处"
    );
    assert!(
        audit.contains("AARCH64_EGFS_INSTALLED_IMG=\"$EGFS_INSTALLED_IMG_AARCH64\" \"$PROJECT_ROOT/scripts/aarch64_egfs_disk_boot_test.sh\" aarch64 2>&1"),
        "audit 未接线受控已安装盘 aarch64 直根两启腿"
    );
    assert!(
        audit.contains("skip_leg \"aarch64_egfs_installed\""),
        "未提供已安装盘镜像时必须记入未执行腿台账"
    );
    assert_before(
        &audit,
        "step \"4/6 QEMU 双架构真实启动测试\"",
        "aarch64_egfs_disk_boot_test.sh\" aarch64 2>&1",
    );
    assert!(
        audit.contains("err \"aarch64 EGFS 空盘边界真跑腿失败"),
        "本腿失败必须走 err (audit.sh 的 err 内建 exit 1)"
    );
    assert!(
        audit.contains("audit_aarch64_egfs_disk_boot.log"),
        "本腿必须有独立取证日志"
    );
}

#[test]
fn test_strict_boot_boundary_is_wired_and_judged() {
    let script = read(BOOT_SCRIPT);
    let init = read(INIT);
    let svc = read(EGFS_SERVICE);
    assert!(
        svc.contains("pub fn init_existing_only(&self)")
            && svc.contains("self.init_with_policy(false)")
            && svc.contains("if !mounted_any && !allow_format"),
        "EgfsService 严格启动入口缺失"
    );
    let install = init
        .split("fn load_init_from_egfs_root(init_path: &str)")
        .nth(1)
        .expect("load_init_from_egfs_root 定义")
        .split("/// 从已解包的根装载一个 ELF")
        .next()
        .expect("load_init_from_egfs_root 函数体");
    assert!(
        install.contains("EGFS root present (installed root)"),
        "直根读取路径不再打 installed root 标记"
    );
    assert!(
        install.contains("EGFS root missing /init (kernel install disabled; run installer)"),
        "直根缺 init 时必须明确失败并指向安装器"
    );
    assert!(
        !install.contains("unpack_boot_initramfs"),
        "EGFS 直根路径不得再解包 boot-module"
    );
    assert!(!install.contains("vfs_sync()"), "EGFS 直根路径不再安装同步");
    assert!(
        !install.contains("read_file_kernel"),
        "EGFS 直根路径不再做安装回读"
    );
    for (phase, kind, needle) in [
        ("$P1_LOG", "need", "$BLANK_NO_UBER"),
        ("$P1_LOG", "need", "$BLANK_MEM"),
        ("$P1_LOG", "forbid", "$FORMAT_FIRST"),
        ("$P1_LOG", "forbid", "$ROOT_INSTALLED"),
        ("$P2_LOG", "need", "$BLANK_NO_UBER"),
        ("$P2_LOG", "forbid", "$FORMAT_FIRST"),
        ("$P2_LOG", "forbid", "$ROOT_INSTALLED"),
        ("$P3_LOG", "forbid", "$ROOT_INSTALLED"),
    ] {
        assert!(
            script.contains(&format!("{kind} \"{phase}\" \"{needle}\" ")),
            "{phase} 缺 {kind} 判据 {needle:?}"
        );
    }
}

#[test]
fn test_old_switch_root_probe_retired_and_terminal_markers_kept() {
    let script = read(BOOT_SCRIPT);
    let user_init = read(USER_INIT_COMMON);
    assert!(
        !user_init.contains("switch_root_probe"),
        "init-common 仍保留 switch_root_probe"
    );
    for (var, marker) in [
        ("DEVMNT_PASS", DEVMNT_PASS),
        ("DEVMNT_FAIL", DEVMNT_FAIL),
        ("PROCFS_PASS", PROCFS_PASS),
        ("PROCFS_FAIL", PROCFS_FAIL),
    ] {
        assert!(
            user_init.contains(marker),
            "用户态 init 不再产出 {marker:?}"
        );
        assert!(
            script.contains(&format!("{var}='{marker}'")),
            "腿侧 {var} 定义与用户态产出串不同源"
        );
    }
    assert!(
        script.contains("grep -qaF \"$until\" \"$log\""),
        "收机条件未等本相终态"
    );
    assert!(
        script.contains("grep -qaF \"$DEVMNT_FAIL\" \"$log\"")
            && script.contains("grep -qaF \"$PROCFS_FAIL\" \"$log\""),
        "挂载失败未纳入提前收尾"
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
