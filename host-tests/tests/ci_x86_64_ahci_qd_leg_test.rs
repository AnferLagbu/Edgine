// SPDX-License-Identifier: MPL-2.0
// 直根边界回归锁(临时 CI接入版): x86_64 AHCI devmnt 腿的空盘不写盘判据.
//
// 内核 boot 不再对空盘格式化/安装; devmnt 腿验证空盘两启都只走 ramfs 救援且
// 盘内容不变. 已安装盘诊断腿(ncq/ncq-off/wake/bench)必须显式提供已安装镜像.

mod common;

const AHCI_SCRIPT: &str = "../scripts/x86_64_ahci_qd_boot_test.sh";
const AUDIT_SCRIPT: &str = "../ci/audit.sh";
const BOOT_RS: &str = "../src/kernel/boot.rs";
const EGFS_SERVICE_RS: &str = "../src/kernel/functions/fs/egfs/adapter/egfs_service.rs";

fn read(rel: &str) -> String {
    common::read_source_tree(std::path::Path::new(rel))
}

#[test]
fn devmnt_judges_blank_disk_rescue_without_writes() {
    let script = read(AHCI_SCRIPT);
    let lib = read(BOOT_RS);
    let svc = read(EGFS_SERVICE_RS);
    assert!(
        lib.contains("EGFS: running in memory mode (no valid installed root; disks untouched)")
    );
    assert!(svc.contains("leaving disks untouched (installer required)"));
    assert!(script.contains(
        r"'No valid uberblock on 1 disk\(s\); leaving disks untouched \(installer required\)'"
    ));
    assert!(
        script.contains(
            r"'EGFS: running in memory mode \(no valid installed root; disks untouched\)'"
        )
    );
    for needle in [
        "ramfs mount result=0",
        "\\[MSYNC\\] PASS",
        "\\[DEVMNT\\] PASS",
        "\\[PROCFS\\] PASS: /proc procfs mounted",
    ] {
        assert!(script.contains(needle), "devmnt 缺判据 {needle}");
    }
    let block = script
        .split("# devmnt: 出货默认镜像")
        .nth(1)
        .expect("devmnt 注释块")
        .split("# 第一启")
        .next()
        .expect("devmnt 块边界");
    for tag in ["LOG1", "LOG2"] {
        assert!(
            block.contains(&format!("forbid \"${tag}\""))
                || block.contains(&format!("forbid \"${tag}\" ")),
            "{tag} 缺 forbid 判据"
        );
    }
    for needle in [
        "formatting first drive",
        "FORMAT: Complete",
        "EGFS mounted at /",
        "EGFS root present",
        "EGFS root installed:",
    ] {
        assert!(block.contains(needle), "devmnt 未禁 {needle:?}");
    }
    assert!(
        script.contains("DEV_SHA_BEFORE")
            && script.contains("DEV_SHA_AFTER")
            && script.contains("sha256sum"),
        "devmnt 缺两启后空盘 SHA-256 未变判据"
    );
    assert!(
        script.contains("dd if=/dev/zero of=\"$IMG\" bs=1M count=128 status=none")
            && script.matches("dd if=/dev/zero of=\"$IMG\"").count() == 1,
        "devmnt 必须只新建一次空白盘"
    );
}

#[test]
fn diagnostic_modes_require_installed_disk_and_expect_installed_root() {
    let script = read(AHCI_SCRIPT);
    assert!(
        script.contains("requires AHCI_QD_INSTALLED_IMG (installed EGFS disk image)"),
        "非 devmnt 诊断腿必须拒绝无已安装盘的运行"
    );
    assert!(
        script.contains("cp \"$AHCI_QD_INSTALLED_IMG\" \"$IMG\""),
        "诊断腿应从 AHCI_QD_INSTALLED_IMG 克隆已安装盘"
    );
    assert!(
        script.contains(r"'EGFS root present \(installed root\)'"),
        "诊断腿首启必须断言已安装根标记"
    );
    assert!(
        !script.contains("skip install"),
        "诊断腿仍保留旧 skip install 判据"
    );
    assert_eq!(
        script.matches("EGFS root installed:").count(),
        3,
        "EGFS root installed 只能出现在 devmnt 两相与 installed 腿的 forbid 判据中, 不得再被 need 要求"
    );
    assert!(
        script.contains("installed)\n") && script.contains("judge_installed_log()"),
        "x86 脚本缺少受控已安装盘直根两启模式"
    );
}

#[test]
fn audit_full_still_runs_x86_devmnt_leg() {
    let audit = read(AUDIT_SCRIPT);
    assert!(audit.contains("\"$PROJECT_ROOT/scripts/x86_64_ahci_qd_boot_test.sh\" devmnt 2>&1"));
    assert!(audit.contains("disks untouched"));
    assert!(audit.contains("EGFS 空盘边界"));
    assert!(
        audit.contains("AHCI_QD_INSTALLED_IMG=\"$EGFS_INSTALLED_IMG_X86_64\" \"$PROJECT_ROOT/scripts/x86_64_ahci_qd_boot_test.sh\" installed 2>&1"),
        "audit 未接线受控已安装盘 x86_64 直根两启腿"
    );
    assert!(
        audit.contains("skip_leg \"x86_64_egfs_installed\""),
        "未提供已安装盘镜像时必须记入未执行腿台账"
    );
}
