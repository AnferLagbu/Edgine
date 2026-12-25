// SPDX-License-Identifier: MPL-2.0
// 受控已安装 EGFS 盘直根两启腿的 CI 接线契约.
//
// 盘镜像必须由用户态安装器产出并通过环境变量提供; CI 腿只消费外部镜像,
// 不在脚本内新建/格式化目标盘. 未提供镜像时必须记入 skip_leg 台账, 不得假绿.

mod common;

const AARCH64_SCRIPT: &str = "../scripts/aarch64_egfs_disk_boot_test.sh";
const X86_SCRIPT: &str = "../scripts/x86_64_ahci_qd_boot_test.sh";
const AUDIT_SCRIPT: &str = "../ci/audit.sh";
const BOOT_RS: &str = "../src/kernel/boot.rs";
const INIT_RS: &str = "../src/kernel/functions/init.rs";

fn read(rel: &str) -> String {
    common::read_source_tree(std::path::Path::new(rel))
}

#[test]
fn aarch64_script_consumes_external_installed_image_and_judges_direct_root() {
    let script = read(AARCH64_SCRIPT);
    let boot = read(BOOT_RS);
    let init = read(INIT_RS);
    assert!(boot.contains("EGFS mounted at / (disk)"));
    assert!(init.contains("EGFS root present (installed root)"));
    assert!(script.contains("AARCH64_EGFS_INSTALLED_IMG"));
    assert!(
        script.contains(r#"cp "$AARCH64_EGFS_INSTALLED_IMG" "$DISK""#),
        "已安装盘分支必须只复制外部镜像, 不得自造盘"
    );
    let installed = script
        .split("# ── 受控已安装盘直根两启")
        .nth(1)
        .expect("已安装盘分支注释")
        .split("# ── 相 1: 空白盘首启")
        .next()
        .expect("已安装盘分支边界");
    assert!(
        !installed.contains("dd if=/dev/zero"),
        "已安装盘分支不得新建空盘"
    );
    for needle in [
        r#"need "$log" "${DISK_ROOT_PREFIX} (disk)""#,
        r#"need "$log" "$DIRECT_BOOT""#,
        r#"need "$log" "$INSTALLED_PRESENT""#,
        r#"count_eq "$log" "$CPIO_BLOB" 0"#,
        r#"forbid "$log" "$FORMAT_FIRST""#,
        r#"forbid "$log" "$FORMAT_DONE""#,
        r#"forbid "$log" "$ROOT_INSTALLED""#,
        r#"forbid "$log" "$RAMFS_BOOT""#,
    ] {
        assert!(
            installed.contains(needle),
            "aarch64 已安装盘判据缺失: {needle}"
        );
    }
    assert!(
        !installed.contains(r#"need "$log" "$MSYNC_PASS""#),
        "aarch64 已安装盘根是生产 init, 不跑 init-test 的 MSYNC 探针"
    );
    assert_eq!(
        installed.matches(r#"boot_once "$I"#).count(),
        2,
        "已安装盘必须同一镜像连续两启"
    );
    assert!(installed.contains(r#"judge_installed_boot "$I1_LOG""#));
    assert!(installed.contains(r#"judge_installed_boot "$I2_LOG""#));
}

#[test]
fn x86_script_adds_installed_mode_with_two_boots() {
    let script = read(X86_SCRIPT);
    assert!(
        script.contains("    installed)\n") && script.contains(r#"FEATURES="""#),
        "x86 缺少 installed 生产默认镜像模式"
    );
    let branch = script
        .split("# installed: 受控已安装盘 + 默认镜像直根两启.")
        .nth(1)
        .expect("installed 分支注释")
        .split("# 第一启(已安装盘)")
        .next()
        .expect("installed 分支边界");
    for needle in [
        "judge_installed_log()",
        r"EGFS mounted at / \(disk\)",
        r"root is EGFS \(direct boot\), skip ramfs mount",
        r"EGFS root present \(installed root\)",
        r"\[DEVMNT\] PASS",
        r"\[PROCFS\] PASS: /proc procfs mounted",
        "formatting first drive",
        "FORMAT: Complete",
        "EGFS root installed:",
        "ramfs mount result=0",
        "initramfs from boot module",
    ] {
        assert!(branch.contains(needle), "x86 installed 判据缺失: {needle}");
    }
    assert!(
        !branch.contains(r"\[MSYNC\] PASS"),
        "已安装盘根是安装器部署的生产 init, 不跑 init-test 的 MSYNC 探针"
    );
    assert_eq!(
        branch.matches("run_until installed_").count(),
        2,
        "x86 installed 必须同一盘两启"
    );
}

#[test]
fn audit_full_wires_both_installed_legs_with_env_and_skip_ledger() {
    let audit = read(AUDIT_SCRIPT);
    assert!(audit.contains(r#"AHCI_QD_INSTALLED_IMG="$EGFS_INSTALLED_IMG_X86_64""#));
    assert!(
        audit.contains(r#""$PROJECT_ROOT/scripts/x86_64_ahci_qd_boot_test.sh" installed 2>&1"#)
    );
    assert!(audit.contains(r#"AARCH64_EGFS_INSTALLED_IMG="$EGFS_INSTALLED_IMG_AARCH64""#));
    assert!(
        audit.contains(r#""$PROJECT_ROOT/scripts/aarch64_egfs_disk_boot_test.sh" aarch64 2>&1"#)
    );
    assert!(audit.contains("audit_x86_64_installed_root.log"));
    assert!(audit.contains("audit_aarch64_installed_root.log"));
    assert!(audit.contains(r#"skip_leg "x86_64_egfs_installed""#));
    assert!(audit.contains(r#"skip_leg "aarch64_egfs_installed""#));
    let inst_x86 = audit
        .find(r#"AHCI_QD_INSTALLED_IMG="$EGFS_INSTALLED_IMG_X86_64""#)
        .expect("x86 installed 调用");
    let inst_arm = audit
        .find(r#"AARCH64_EGFS_INSTALLED_IMG="$EGFS_INSTALLED_IMG_AARCH64""#)
        .expect("aarch64 installed 调用");
    let reboot = audit.find("# R3: reboot 双路径真重启腿").expect("R3 锚点");
    assert!(
        inst_x86 < reboot && inst_arm < reboot,
        "受控已安装盘腿必须排在 R3 之前、QEMU 步骤内"
    );
}

#[test]
fn installed_leg_scripts_do_not_format_or_install_disk() {
    let arm = read(AARCH64_SCRIPT);
    let x86 = read(X86_SCRIPT);
    let arm_branch = arm
        .split("# ── 受控已安装盘直根两启")
        .nth(1)
        .expect("aarch64 已安装分支")
        .split("# ── 相 1: 空白盘首启")
        .next()
        .expect("aarch64 已安装分支边界");
    assert!(!arm_branch.contains("dd if=/dev/zero"));
    assert!(!arm_branch.contains("mkfs"));
    let x86_branch = x86
        .split("# installed: 受控已安装盘 + 默认镜像直根两启.")
        .nth(1)
        .expect("x86 installed 分支")
        .split("# 第一启(已安装盘)")
        .next()
        .expect("x86 installed 分支边界");
    assert!(x86_branch.contains("forbid"));
    assert!(!x86_branch.contains("dd if=/dev/zero"));
    assert!(!x86_branch.contains("mkfs"));
}
