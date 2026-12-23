// SPDX-License-Identifier: MPL-2.0
// RF-5 回归锁: FHS 目标根 / initramfs 最小启动树 / 文档口径三方对账.
//
// 本文件只判源码与文档形状; cpio 布局的功能性自测由
// `scripts/make_initramfs_cpio.py --self-test` 与宿主结构测试承担, QEMU 真跑
// 由既有七门槛承担.

use std::fs;

const MAKE_INITRAMFS: &str = "../scripts/make_initramfs_cpio.py";
const INSTALL_CONFIG: &str = "../src/user/install/src/wizard/config.rs";
const INSTALL_DEPLOY: &str = "../src/user/install/src/wizard/deploy.rs";
const INSTALL_FINISH: &str = "../src/user/install/src/wizard/finish.rs";
const INSTALL_MOD: &str = "../src/user/install/src/wizard/mod.rs";
const REF_NAMING: &str = "../docs/explain/ref-naming.md";
const GUIDE_BOOT: &str = "../docs/explain/guide-hardware-boot.md";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn archive_entries<'a>(cpio: &'a str, kind: &str) -> Vec<&'a str> {
    let start = cpio
        .find("ARCHIVE_LAYOUT")
        .unwrap_or_else(|| panic!("cpio 脚本缺 ARCHIVE_LAYOUT"));
    let body = &cpio[start..];
    let end = body
        .find("\n)\n")
        .unwrap_or_else(|| panic!("ARCHIVE_LAYOUT 结束位置缺失"));
    let suffix = format!(", \"{kind}\"");
    body[..end]
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("(\"")?;
            let (name, tail) = rest.split_once('"')?;
            tail.starts_with(&suffix).then_some(name)
        })
        .collect()
}

#[test]
fn initramfs_layout_locks_fhs_and_test_namespace() {
    let cpio = read(MAKE_INITRAMFS);
    let mut dirs = archive_entries(&cpio, "dir");
    dirs.sort_unstable();
    let expected_dirs = vec![
        ".",
        "bin",
        "dev",
        "etc",
        "lib",
        "lib64",
        "opt",
        "opt/edgine-test",
        "opt/edgine-test/bin",
        "opt/edgine-test/share",
        "opt/lc1d",
        "opt/lc1d/override",
        "opt/lc2d",
        "opt/lc2d/cachelib",
        "opt/lc2d/override",
        "opt/lc2d/runpath",
        "run",
        "usr",
        "usr/bin",
        "usr/lib",
        "usr/lib/python3.13",
        "usr/lib/python3.13/collections",
        "usr/lib/python3.13/encodings",
        "usr/lib/python3.13/json",
        "usr/lib/python3.13/lib-dynload",
        "usr/lib/python3.13/re",
        "usr/share",
        "var",
        "var/log",
        "var/tmp",
    ];
    assert_eq!(
        dirs, expected_dirs,
        "initramfs 目录清单漂移，需同步契约测试"
    );

    let mut layout_bin: Vec<&str> = archive_entries(&cpio, "file")
        .into_iter()
        .filter(|name| name.starts_with("bin/"))
        .collect();
    layout_bin.sort_unstable();
    let expected_bin = vec![
        "bin/eash",
        "bin/fbterm",
        "bin/httpsrv",
        "bin/install",
        "bin/wasmrun",
    ];
    assert_eq!(
        layout_bin, expected_bin,
        "/bin 只允许五个生产入口，测试载荷必须留在 /opt/edgine-test"
    );

    for needle in [
        "(\"run\", \"dir\", \"\")",
        "(\"var\", \"dir\", \"\")",
        "(\"var/log\", \"dir\", \"\")",
        "(\"var/tmp\", \"dir\", \"\")",
        "(\"usr/share\", \"dir\", \"\")",
        "(\"opt/edgine-test\", \"dir\", \"\")",
        "(\"opt/edgine-test/bin\", \"dir\", \"\")",
        "(\"opt/edgine-test/share\", \"dir\", \"\")",
        "(\"opt/edgine-test/bin/init-test\", \"file\", \"init-test.bin\")",
        "opt/edgine-test/share/selftest",
        "(\"bin/eash\", \"file\", \"eash.bin\")",
        "(\"bin/install\", \"file\", \"install.bin\")",
        "(\"bin/fbterm\", \"file\", \"fbterm.bin\")",
        "(\"bin/httpsrv\", \"file\", \"httpsrv.bin\")",
        "(\"bin/wasmrun\", \"file\", \"wasmrun.bin\")",
    ] {
        assert!(cpio.contains(needle), "cpio 布局缺 FHS 锁定项: {needle}");
    }

    for needle in [
        "PRODUCTION_DIRS",
        "PRODUCTION_FILES",
        "INSTALL_MEDIA_LAYOUT",
        "--install-media",
        "boot/esp/EFI/Linux/edgine.efi",
    ] {
        assert!(
            cpio.contains(needle),
            "cpio 缺少生产/安装介质门控项: {needle}"
        );
    }

    for forbidden in [
        "(\"bin/init-test\"",
        "(\"bin/selftest\"",
        "(\"bin/hello.wasm\"",
        "(\"bin/wasi_p3.wasm\"",
        "(\"bin/glibc_true\"",
        "(\"bench.dat\", \"file\"",
    ] {
        assert!(
            !cpio.contains(forbidden),
            "测试载荷又混入 /bin 或根级路径: {forbidden}"
        );
    }
}

#[test]
fn installer_uses_fhs_target_layout() {
    let config = read(INSTALL_CONFIG);
    let deploy = read(INSTALL_DEPLOY);
    let finish = read(INSTALL_FINISH);
    let wizard = read(INSTALL_MOD);

    for legacy in ["/mnt/cfg", "/mnt/app", "/mnt/data", "/mnt/gui", "/mnt/temp"] {
        assert!(!config.contains(legacy), "安装器仍创建旧目录 {legacy}");
    }
    for dir in [
        "/mnt/bin",
        "/mnt/boot",
        "/mnt/boot/efi",
        "/mnt/dev",
        "/mnt/etc",
        "/mnt/home",
        "/mnt/lib",
        "/mnt/lib/modules",
        "/mnt/media",
        "/mnt/mnt",
        "/mnt/opt",
        "/mnt/proc",
        "/mnt/root",
        "/mnt/run",
        "/mnt/sbin",
        "/mnt/srv",
        "/mnt/sys",
        "/mnt/tmp",
        "/mnt/usr",
        "/mnt/usr/bin",
        "/mnt/usr/lib",
        "/mnt/usr/sbin",
        "/mnt/usr/share",
        "/mnt/usr/share/backgrounds",
        "/mnt/usr/share/fonts",
        "/mnt/usr/share/icons",
        "/mnt/usr/share/themes",
        "/mnt/var",
        "/mnt/var/cache",
        "/mnt/var/lib",
        "/mnt/var/lib/edgine",
        "/mnt/var/log",
        "/mnt/var/tmp",
    ] {
        assert!(config.contains(dir), "安装器目录树缺 FHS 目标目录: {dir}");
    }
    assert!(
        config.contains("/mnt/etc/hostname") && config.contains("/mnt/etc/fstab"),
        "hostname/fstab 必须写入 /mnt/etc"
    );
    assert!(
        config.contains("/tmp      ramfs")
            && config.contains("/boot/efi vfat")
            && config.contains("LABEL=EDGINE_ESP /boot/efi"),
        "fstab 必须把 /temp 迁到 /tmp、列出 /boot/efi 并使用真实 FAT 卷标"
    );
    assert!(
        !config.contains("/temp   ramfs") && !config.contains("none    /boot/efi"),
        "fstab 仍含旧 /temp 挂载点或 /boot/efi none 占位"
    );

    assert!(
        deploy.contains("dst_rel: b\"boot/kernel.bin\\0\"")
            && deploy.contains("dst_rel: b\"bin/init\\0\"")
            && deploy.contains("dst_rel: b\"bin/eash\\0\"")
            && deploy.contains("dst_rel: b\"bin/installguide\\0\""),
        "部署清单必须使用 FHS 目标路径"
    );
    for legacy in ["cfg/", "app/", "data/", "gui/", "temp/"] {
        assert!(!deploy.contains(legacy), "部署清单仍含旧相对路径 {legacy}");
    }
    assert!(
        finish.contains("/mnt/var/lib/edgine/installed")
            && !finish.contains("/mnt/.edgine_installed"),
        "安装标记必须落在 /var/lib/edgine"
    );

    let tree = wizard
        .find("config::directory_tree()")
        .unwrap_or_else(|| panic!("wizard 未调用 directory_tree"));
    let deploy_at = wizard
        .find("deploy::deploy_all()")
        .unwrap_or_else(|| panic!("wizard 未调用 deploy_all"));
    let hostname_at = wizard
        .find("config::hostname()")
        .unwrap_or_else(|| panic!("wizard 未调用 hostname"));
    assert!(
        tree < deploy_at && tree < hostname_at,
        "directory_tree 必须先于部署与 hostname/fstab 执行"
    );
}

#[test]
fn explain_docs_match_fhs_layout() {
    let naming = read(REF_NAMING);
    assert!(
        naming.contains("安装后的目标根由安装器按 FHS 3.0 建立"),
        "ref-naming 未同步安装后目标根 FHS 口径"
    );
    assert!(
        naming.contains("/boot/efi") && naming.contains("/opt/edgine-test"),
        "ref-naming 缺 /boot/efi 或测试载荷例外说明"
    );
    for stale in ["安装器仍使用", "cfg/app/data/gui/temp"] {
        assert!(!naming.contains(stale), "ref-naming 仍含过期现状: {stale}");
    }

    let guide = read(GUIDE_BOOT);
    assert!(
        guide.contains("fstab 的 `/boot/efi` 行使用 `LABEL=EDGINE_ESP`")
            && guide.contains("make install-media` 生成带 `/boot/kernel.bin` 与 `/boot/esp`"),
        "guide-hardware-boot 未同步安装器 FHS/ESP 边界"
    );
    assert!(
        !guide.contains("安装器仍走自有部署路径"),
        "guide-hardware-boot 仍宣称安装器走旧路径"
    );
}
