// GFX-5: 最小 UAPI 收口、用户态探针与旧 fb 直通退役契约锁
//
// 验收:
//   1. userlib 只做 DRM/KMS legacy UAPI 薄封装，常量与布局复用 edgine-abi；
//   2. 测试探针覆盖输入/光标/VT/owner kill/panic 全链路，并只随 selftest
//      cpio 载荷交付；
//   3. fbterm 已迁移到 /dev/dri/card0，旧 SYS_FB_* 与物理 scanout 直通链路
//      在源码和 ABI 测试中零残留；
//   4. gfx-panic-probe 是默认关闭的测试 feature，QEMU 腿负责构建/恢复默认
//      内核并接入 ci/audit.sh full.
//
// 注: 静态契约扫描, 不进内核态.

use std::fs;
use std::path::Path;

fn read(path: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join(path);
    fs::read_to_string(&p).unwrap_or_else(|_| panic!("读 {path}"))
}

#[test]
fn test_userlib_drm_is_thin_legacy_uapi_wrapper() {
    let drm = read("src/user/lib/src/sys/drm.rs");
    assert!(
        drm.contains("pub use edgine_abi::drm::*;"),
        "userlib DRM 模块必须直接重导出 edgine-abi 的常量与结构定义"
    );
    assert!(
        drm.contains("pub const DRM_CARD_PATH: &[u8] = b\"/dev/dri/card0\\0\";"),
        "薄封装必须固定 /dev/dri/card0 路径"
    );
    for needle in [
        "pub const fn aligned_map_size",
        "pub fn open_card",
        "pub fn close_card",
        "pub fn drm_version",
        "pub fn get_cap",
        "pub fn set_master",
        "pub fn drop_master",
        "pub fn get_resources",
        "pub fn get_connector",
        "pub fn create_dumb",
        "pub fn map_dumb",
        "pub fn destroy_dumb",
        "pub struct Addfb2",
        "pub fn addfb2",
        "pub fn rmfb",
        "pub fn set_crtc",
        "pub fn page_flip",
        "pub fn wait_vblank",
        "pub fn read_event",
        "pub fn decode_vblank_event",
    ] {
        assert!(drm.contains(needle), "userlib DRM 薄封装缺少 {needle}");
    }
    let sys_mod = read("src/user/lib/src/sys/mod.rs");
    assert!(
        sys_mod.contains("pub mod drm;") && !sys_mod.contains("pub use edgine_abi::drm;"),
        "sys/mod.rs 必须导出薄封装模块 drm，而不是直接暴露裸 ABI 模块"
    );
}

#[test]
fn test_gfx_probe_covers_all_ownership_scenarios_and_selftest_packaging() {
    let probe = read("src/user/gfx-probe/src/main.rs");
    for needle in [
        "INPUT-READY",
        "CURSOR x=",
        "VT-READY",
        "VT-REACQUIRED",
        "OWNER-READY",
        "OWNER-KILLED",
        "PANIC-READY",
        "PANIC-TRIGGER",
        "VBLANK-UNSUPPORTED",
        "DROP",
        "EXIT",
        "drm::open_card",
        "drm::page_flip",
        "drm::wait_vblank",
        "evdev::eviocgbits",
        "userlib::sys::kgdb_enter",
    ] {
        assert!(probe.contains(needle), "GFX-5 探针缺少场景/接口 {needle}");
    }
    let init_test = read("src/user/init-test/src/main.rs");
    assert!(
        init_test.contains("gfx_uapi_probe") && init_test.contains("gfx-uapi"),
        "init-test 必须按 gfx-uapi 标记门控启动探针"
    );
    assert!(
        init_test.contains("[GFX5] PASS: drm_uapi_probe"),
        "init-test 必须输出 GFX-5 成功标记"
    );
    let cpio = read("scripts/make_initramfs_cpio.py");
    for needle in [
        "opt/edgine-test/share/gfx-uapi",
        "gfx-uapi.flag",
        "opt/edgine-test/share/gfx-panic",
        "gfx-panic.flag",
        "opt/edgine-test/bin/gfx-probe",
        "gfx-probe.bin",
    ] {
        assert!(cpio.contains(needle), "测试打包器缺少 GFX-5 条目 {needle}");
    }
    let makefile = read("Makefile");
    assert!(
        makefile.contains("USER_GFX_PROBE_ELF") && makefile.contains("gfx-probe.bin"),
        "Makefile 必须把 gfx-probe 纳入用户态构建与 cpio 载荷"
    );
}

#[test]
fn test_gfx_probe_qemu_legs_and_ci_registration() {
    let script = read("scripts/qemu_gfx_probe_test.sh");
    for needle in [
        "drm_uapi_probe",
        "gfx-panic-probe",
        "KERNEL_FEATURES= all",
        "x86-bochs",
        "x86-panic",
        "x86-simpledrm",
        "aarch64-simpledrm",
        "sendkey ctrl-alt-f2",
        "sendkey ctrl-alt-f1",
        "send_hmp \"mouse_move",
        "check_ppm_pixel",
        "check_raw_pixel",
        "pmemsave 0x5f800000",
        "180,0,0",
    ] {
        assert!(script.contains(needle), "GFX-5 QEMU 腿缺少判据 {needle}");
    }
    assert!(
        script.contains("GFX5\\] FAIL"),
        "GFX-5 QEMU 腿必须把探针失败判据作为立即失败条件"
    );
    let audit = read("ci/audit.sh");
    assert!(
        audit.contains("scripts/qemu_gfx_probe_test.sh") && audit.contains("GFX5_EVIDENCE"),
        "ci/audit.sh full 必须注册 GFX-5 QEMU 腿与证据文件"
    );
}

#[test]
fn test_fbterm_migrated_to_drm_and_legacy_fb_syscalls_retired() {
    let fbterm = read("src/user/fbterm/src/main.rs");
    for needle in [
        "drm::open_card",
        "drm::set_master",
        "drm::create_dumb",
        "drm::map_dumb",
        "drm::addfb2",
        "drm::set_crtc",
        "drm::page_flip",
    ] {
        assert!(fbterm.contains(needle), "fbterm 迁移链路缺少 {needle}");
    }
    let legacy: Vec<String> = ["OPEN", "MMAP", "RELEASE"]
        .iter()
        .map(|suffix| format!("SYS_FB_{suffix}"))
        .collect();
    for path in [
        "src/kernel/functions/syscall/dispatch/other.rs",
        "src/kernel/privileged/syscall/dispatch.rs",
        "src/kernel/privileged/syscall/types.rs",
        "src/rust/edgine-abi/src/linux_syscall/private.rs",
        "src/user/lib/src/sys/mod.rs",
        "src/user/lib/src/sys/system.rs",
        "src/user/fbterm/src/main.rs",
        "host-tests/tests/syscall_abi_boundary_test.rs",
    ] {
        let src = read(path);
        for name in &legacy {
            assert!(!src.contains(name), "{path} 仍残留旧帧缓冲直通符号 {name}");
        }
    }
    for path in [
        "src/kernel/privileged/syscall/dispatch.rs",
        "src/kernel/functions/driver/mod.rs",
        "src/user/lib/src/sys/system.rs",
    ] {
        let src = read(path);
        assert!(
            !src.contains("FB_MAP_RECORD") && !src.contains("fn fb_mmap"),
            "{path} 仍残留旧物理 scanout 映射链路"
        );
    }
}

#[test]
fn test_gfx_panic_probe_feature_is_test_only_and_wired() {
    let features = read("config/features.toml");
    assert!(
        features.contains(
            "gfx-panic-probe = { kind = \"test\", owner = \"display\", default = false, in_p62 = false"
        ),
        "config/features.toml 必须把 gfx-panic-probe 登记为默认关闭的 test feature"
    );
    let kernel_cargo = read("src/kernel/Cargo.toml");
    assert!(
        kernel_cargo.contains("gfx-panic-probe = [\"kernel-functions/gfx-panic-probe\"]"),
        "kernel feature 必须转发到 kernel-functions"
    );
    let functions_cargo = read("src/kernel/functions/Cargo.toml");
    assert!(
        functions_cargo.contains("gfx-panic-probe = []"),
        "kernel-functions 必须声明 gfx-panic-probe feature"
    );
    let ftrace = read("src/kernel/functions/syscall/ftrace.rs");
    assert!(
        ftrace.contains("#[cfg(feature = \"gfx-panic-probe\")]")
            && ftrace.contains("GFX-5 test-triggered kernel panic"),
        "sys_kgdb_enter 必须在 gfx-panic-probe 下转为受控 panic"
    );
}
