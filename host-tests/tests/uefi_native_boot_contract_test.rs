// SPDX-License-Identifier: MPL-2.0
// R3-4 结构锁：本文件读取引导脚本/构建配方/固件清单做形状断言，行为面由
// `scripts/uefi_native_test.sh` 双架构 QEMU 真跑腿与脚本负例 CLI 测试承担。
//
// UB 回归锁: 原生 UEFI (EFI stub + UKI 直接启动) 工程的交付面契约.
//
// 锁定内容:
//   1. 正式 stub 源码 (无 std/无 alloc 基准) 与两架构独立实现存在;
//   2. Makefile 的 uki/esp/uefi-disk 目标确实串起 make_uki.py、make_uefi_dtb.py
//      与 make_uefi_disk.sh, 且 rust-toolchain 声明两个 UEFI target;
//   3. GPT+ESP 镜像脚本只写标准 EFI System Partition GUID, 写入
//      /EFI/BOOT/BOOTX64.EFI、/EFI/BOOT/BOOTAA64.EFI、/EFI/Linux/edgine.efi
//      与 /loader/entries/edgine.conf, 不依赖 mkfs.vfat/root 挂载;
//   4. 原生 UEFI 门禁脚本双架构判据齐全、aarch64 用 AAVMF、x86_64 用 OVMF,
//      且 ci/audit.sh 以 --probe 三态接入;
//   5. 打包/DTB/磁盘脚本的负例输入返回非零 (不是"出错也照写镜像").

use std::fs;
use std::process::Command;

const MAKEFILE: &str = "../Makefile";
const TOOLCHAIN: &str = "../rust-toolchain.toml";
const STUB_MAIN: &str = "../src/boot/uefi/main.rs";
const STUB_COMMON: &str = "../src/boot/uefi/common.rs";
const STUB_X86: &str = "../src/boot/uefi/x86_64.rs";
const STUB_A64: &str = "../src/boot/uefi/aarch64.rs";
const MAKE_UKI: &str = "../scripts/make_uki.py";
const MAKE_DTB: &str = "../scripts/make_uefi_dtb.py";
const MAKE_DISK_SH: &str = "../scripts/make_uefi_disk.sh";
const MAKE_DISK_PY: &str = "../scripts/make_uefi_disk.py";
const NATIVE_TEST: &str = "../scripts/uefi_native_test.sh";
const AUDIT: &str = "../ci/audit.sh";

fn read(p: &str) -> String {
    fs::read_to_string(p).unwrap_or_else(|e| panic!("read {p}: {e}"))
}

#[test]
fn test_stub_sources_and_uefi_targets_declared() {
    let main = read(STUB_MAIN);
    assert!(main.contains("#![no_std]"), "UEFI stub 必须 #![no_std]");
    assert!(main.contains("efi_main"), "UEFI stub 缺 efi_main 入口");
    assert!(
        main.contains("panic_handler"),
        "UEFI stub 缺 panic_handler; 固件链接时会缺符号"
    );
    let common = read(STUB_COMMON);
    assert!(
        common.contains("EFI_BOOT_SERVICES"),
        "缺 UEFI BootServices ABI 定义"
    );
    assert!(
        common.contains("ExitBootServices"),
        "缺 ExitBootServices 封装"
    );
    let x86 = read(STUB_X86);
    assert!(
        x86.contains("mod_tag_size"),
        "x86 MB2 module tag 必须使用对齐后的完整长度"
    );
    assert!(
        x86.contains("entry_imm_off"),
        "x86 必须按 ELF e_entry 回填跳板入口"
    );
    assert!(
        x86.contains("RSDP found") || x86.contains("read_rsdp"),
        "x86 必须交付 ACPI RSDP"
    );
    let a64 = read(STUB_A64);
    assert!(
        a64.contains("from_be_bytes"),
        "aarch64 DTB 头 totalsize 为大端, 必须按大端解析"
    );
    assert!(
        a64.contains("KERNEL_MIN"),
        "aarch64 必须校验 0x40080000 内核基址"
    );
    assert!(
        a64.contains("dtbmeta"),
        "aarch64 必须按 .dtbmeta 偏移回填 initrd 区间"
    );
    assert!(
        a64.contains("ic iallu"),
        "aarch64 ExitBootServices 后必须清指令缓存"
    );

    let tc = read(TOOLCHAIN);
    assert!(
        tc.contains("x86_64-unknown-uefi"),
        "rust-toolchain 缺 x86_64-unknown-uefi target"
    );
    assert!(
        tc.contains("aarch64-unknown-uefi"),
        "rust-toolchain 缺 aarch64-unknown-uefi target"
    );
}

#[test]
fn test_makefile_chains_uki_esp_disk_targets() {
    let mk = read(MAKEFILE);
    for needle in [
        "UEFI_STUB",
        "UKI_IMAGE",
        "scripts/make_uki.py",
        "scripts/make_uefi_dtb.py",
        "scripts/make_uefi_disk.sh",
        "uki:",
        "esp:",
        "uefi-disk:",
        "install-media:",
        "--install-media",
        "BOOTX64.EFI",
        "BOOTAA64.EFI",
        "/EFI/Linux/edgine.efi",
        "/loader/entries/edgine.conf",
    ] {
        assert!(mk.contains(needle), "Makefile 缺 UEFI 打包接线: {needle}");
    }
    assert!(
        mk.contains("--section .linux=")
            && mk.contains("--section .initrd=")
            && mk.contains("--section .cmdline="),
        "UKI 打包必须传 .linux/.initrd/.cmdline 三个 section"
    );
    assert!(
        mk.contains("--section .dtb=") && mk.contains("--section .dtbmeta="),
        "aarch64 UKI 必须带 .dtb/.dtbmeta"
    );
}

#[test]
fn test_uki_packer_and_dtb_tool_contract() {
    let uki = read(MAKE_UKI);
    assert!(uki.contains("PE\\0\\0"), "make_uki.py 必须识别 PE32+ 头");
    assert!(
        uki.contains("SectionAlignment")
            || uki.contains("sect_align")
            || uki.contains("section_align"),
        "make_uki.py 必须处理 section 对齐"
    );
    for s in [".linux", ".initrd", ".cmdline"] {
        assert!(uki.contains(s), "make_uki.py 必须强制 {s} section");
    }
    assert!(
        uki.contains("SizeOfImage") && uki.contains("_set_u16(out, coff + 2"),
        "make_uki.py 必须回写 SizeOfImage/NumberOfSections"
    );
    let dtb = read(MAKE_DTB);
    assert!(
        dtb.contains("d00dfeed")
            || dtb.contains("0xD00DFEED")
            || dtb.contains("D00DFEED")
            || dtb.contains("0xd00dfeed"),
        "make_uefi_dtb.py 必须产出 FDT magic"
    );
    assert!(
        dtb.contains("initrd-start") && dtb.contains("initrd-end"),
        "make_uefi_dtb.py 必须输出 initrd 回填元数据"
    );
    assert!(
        dtb.contains("dtbmeta"),
        "make_uefi_dtb.py 必须生成 .dtbmeta 偏移表"
    );
}

#[test]
fn test_uefi_disk_script_is_standard_gpt_esp_without_mkfs() {
    let py = read(MAKE_DISK_PY);
    let sh = read(MAKE_DISK_SH);
    for needle in [
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
        "EFI PART",
        "FAT32   ",
        "BOOTX64 EFI",
        "BOOTAA64EFI",
        "EDGINE  EFI",
        "EDGINE~1CON",
        "lfn_entries",
        "edgine.conf",
        "EFI/Linux/edgine.efi",
        "loader/entries/edgine.conf",
        "verify: bad GPT signature",
    ] {
        assert!(
            py.contains(needle),
            "make_uefi_disk.py 缺标准布局/校验: {needle}"
        );
    }
    assert!(
        !sh.contains("mkfs.vfat") && !sh.contains("mount ") && !sh.contains("sudo "),
        "make_uefi_disk.sh 不得依赖 mkfs.vfat/root 挂载 (CI 无特权)"
    );
    assert!(
        sh.contains("x86_64|aarch64"),
        "make_uefi_disk.sh 必须按架构分派"
    );
    assert!(
        py.contains("unsupported arch") || sh.contains("unsupported arch"),
        "磁盘脚本必须拒绝未知架构"
    );
}

#[test]
fn test_native_uefi_gate_and_audit_wiring() {
    let script = read(NATIVE_TEST);
    for needle in [
        "--probe",
        "x86_64",
        "aarch64",
        "uefi_native_test.sh",
        "OVMF_CODE",
        "AAVMF_CODE",
        r"\[UEFI\] Edgine UKI stub x86_64",
        r"\[UEFI\] Edgine UKI stub aarch64",
        r"\[SCHED\] SNAP END",
        "conserve=ok",
        r"\[UEFI\] FAIL:",
    ] {
        assert!(
            script.contains(needle),
            "原生 UEFI 门禁脚本缺判据/固件接线: {needle}"
        );
    }
    assert!(
        script.contains("-nic none"),
        "原生 UEFI 腿不应隐式启用 QEMU 默认网卡, 避免把网络就绪混入引导判据"
    );
    assert!(
        script.contains(
            "make ARCH=\"$arch\" SELFTEST_PAYLOAD=1 KERNEL_FEATURES=kernel_selftest uefi-disk"
        ),
        "原生 UEFI 腿必须走与门禁一致的自测构建 + uefi-disk 目标"
    );
    let audit = read(AUDIT);
    assert!(
        audit.contains("scripts/uefi_native_test.sh\" --probe 2>&1"),
        "ci/audit.sh 未用 --probe 做原生 UEFI 三态接入"
    );
    assert!(
        audit.contains("scripts/uefi_native_test.sh\" all 2>&1"),
        "ci/audit.sh 未真调用双架构原生 UEFI 腿"
    );
    assert!(
        audit.contains("audit_uefi_native_boot.log"),
        "原生 UEFI 腿缺独立取证日志"
    );
    assert!(
        audit.contains("skip_leg \"uefi_native\""),
        "原生 UEFI 固件缺失必须走 skip_leg 三态"
    );
    assert!(
        !audit.contains("AAVMF_CODE.fd") && !audit.contains("OVMF_CODE.fd"),
        "ci/audit.sh 不得另抄固件候选路径 (发现单源在脚本 --probe)"
    );
}

#[test]
fn test_uefi_boot_manifest_locks_fhs_and_esp_contract() {
    let py = read(MAKE_DISK_PY);
    assert!(
        py.contains("def boot_manifest("),
        "make_uefi_disk.py 必须导出 installer 共享的 boot_manifest"
    );
    let script = "import json,sys; sys.path.insert(0, '../scripts'); \
        import make_uefi_disk as m; \
        print(json.dumps({a: m.boot_manifest(a, 123, 456) for a in ('x86_64', 'aarch64')}, sort_keys=True))";
    let out = Command::new("python3")
        .args(["-c", script])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("spawn python3 manifest dump");
    assert!(out.status.success(), "boot_manifest 必须可独立导出 JSON");
    let text = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "\"/boot/efi\"",
        "\"/boot/efi/EFI/Linux/edgine.efi\"",
        "\"/boot/efi/loader/entries/edgine.conf\"",
        "\"/EFI/BOOT/BOOTX64.EFI\"",
        "\"/EFI/BOOT/BOOTAA64.EFI\"",
        "\"/EFI/Linux/edgine.efi\"",
        "\"/loader/entries/edgine.conf\"",
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
        "0fc63daf-8483-4772-8e79-3d69d8477de4",
        "\"install_esp_sectors\": 73728",
        "\"egfs_start_lba\": 75776",
    ] {
        assert!(
            text.contains(needle),
            "boot_manifest 缺 UB-5/FHS 契约: {needle}"
        );
    }
}

#[test]
fn test_tooling_negative_inputs_fail_closed() {
    let root = env!("CARGO_MANIFEST_DIR");
    let run = |args: &[&str]| {
        Command::new("python3")
            .args(args)
            .current_dir(root)
            .output()
            .expect("spawn python3")
    };
    let out = run(&["../scripts/make_uefi_disk.py", "bogus-arch"]);
    assert!(!out.status.success(), "未知架构必须非零退出");
    let out = run(&["../scripts/make_uki.py"]);
    assert!(
        !out.status.success(),
        "缺少必填 section 的 make_uki 必须非零退出"
    );
    let out = run(&["../scripts/make_uefi_dtb.py", "--help"]);
    assert!(out.status.success(), "make_uefi_dtb.py --help 应可用");
    let _ = read(MAKE_DISK_SH);
}
