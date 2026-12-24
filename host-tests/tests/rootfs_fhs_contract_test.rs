// SPDX-License-Identifier: MPL-2.0
// RF-5 回归锁: FHS 目标根 / initramfs 最小启动树 / 文档口径三方对账.
//
// 本文件只判源码与文档形状; cpio 布局的功能性自测由
// `scripts/make_initramfs_cpio.py --self-test` 与宿主结构测试承担, QEMU 真跑
// 由既有七门槛承担.

use std::fs;

const MAKE_INITRAMFS: &str = "../scripts/make_initramfs_cpio.py";
const INSTALL_FLOW: &str = "../src/user/install/src/flow.rs";
const INSTALL_MANIFEST: &str = "../src/user/install/src/manifest.rs";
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

fn quoted_block<'a>(src: &'a str, start: &str) -> Vec<&'a str> {
    let at = src.find(start).unwrap_or_else(|| panic!("缺少 {start}"));
    let rest = &src[at..];
    let end = rest
        .find("})")
        .or_else(|| rest.find('}'))
        .unwrap_or(rest.len());
    rest[..end]
        .split('"')
        .enumerate()
        .filter_map(|(i, s)| (i % 2 == 1).then_some(s))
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
        "INSTALL_ROOT_LAYOUT",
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
fn installer_target_dirs_cover_fhs() {
    let cpio = read(MAKE_INITRAMFS);
    // 目标根目录树由安装介质清单的 D 条目建立: 解析两组目录集合并断言 FHS 目录.
    let mut target_dirs: Vec<&str> = quoted_block(&cpio, "PRODUCTION_DIRS = frozenset({")
        .into_iter()
        .chain(quoted_block(
            &cpio,
            "INSTALL_TARGET_EXTRA_DIRS = frozenset({",
        ))
        .filter(|d| *d != ".")
        .collect();
    target_dirs.sort_unstable();
    target_dirs.dedup();
    for dir in [
        "bin",
        "boot",
        "boot/efi",
        "boot/esp",
        "dev",
        "etc",
        "etc/edgine",
        "home",
        "lib",
        "lib/modules",
        "media",
        "mnt",
        "opt",
        "proc",
        "root",
        "run",
        "sbin",
        "srv",
        "sys",
        "tmp",
        "usr",
        "usr/bin",
        "usr/lib",
        "usr/sbin",
        "usr/share",
        "usr/share/backgrounds",
        "usr/share/fonts",
        "usr/share/icons",
        "usr/share/themes",
        "var",
        "var/cache",
        "var/lib",
        "var/lib/edgine",
        "var/log",
        "var/tmp",
    ] {
        assert!(
            target_dirs.contains(&dir),
            "安装器目标根目录树缺 FHS 目录: {dir}"
        );
    }
}

#[test]
fn installer_uses_fhs_target_layout() {
    let flow = read(INSTALL_FLOW);
    let manifest = read(INSTALL_MANIFEST);
    let cpio = read(MAKE_INITRAMFS);

    for legacy in ["/mnt/cfg", "/mnt/app", "/mnt/data", "/mnt/gui", "/mnt/temp"] {
        assert!(
            !flow.contains(legacy) && !manifest.contains(legacy),
            "安装器仍创建旧目录 {legacy}"
        );
    }

    assert!(
        flow.contains("none /tmp ramfs")
            && flow.contains("/boot/efi vfat")
            && flow.contains("LABEL=EDGINE_ESP /boot/efi"),
        "fstab 必须把 /temp 迁到 /tmp、列出 /boot/efi 并使用真实 FAT 卷标"
    );
    assert!(
        !flow.contains("/temp   ramfs") && !flow.contains("none    /boot/efi"),
        "fstab 仍含旧 /temp 挂载点或 /boot/efi none 占位"
    );

    // 目标文件清单与部署前缀: 清单条目相对目标根, 部署到 /mnt.
    for rel in [
        "\"init\": \"init.bin\"",
        "\"bin/eash\": \"eash.bin\"",
        "\"bin/fbterm\": \"fbterm.bin\"",
        "\"bin/httpsrv\": \"httpsrv.bin\"",
        "\"bin/wasmrun\": \"wasmrun.bin\"",
        "\"boot/kernel.bin\": \"boot/kernel.bin\"",
    ] {
        assert!(cpio.contains(rel), "安装目标根清单缺 FHS 目标路径: {rel}");
    }
    assert!(
        manifest.contains("const MOUNT_PREFIX: &[u8] = b\"/mnt\";"),
        "manifest 部署前缀必须是 /mnt"
    );

    assert!(
        flow.contains("/mnt/var/lib/edgine/install.complete")
            && flow.contains("/mnt/var/lib/edgine/installing")
            && !flow.contains("/mnt/.edgine_installed"),
        "安装标记必须落在 /var/lib/edgine (未完成标记与完成标记)"
    );

    let verify_at = flow
        .find("manifest.preflight()?")
        .expect("flow 未调用 manifest.preflight");
    let apply_at = flow
        .find("apply_install(&manifest")
        .expect("flow 未调用 apply_install");
    assert!(verify_at < apply_at, "载荷预检必须先于擦盘与部署");
    let deploy_at = flow
        .find("manifest.deploy()?")
        .expect("flow 未调用 manifest.deploy");
    let marker_at = flow.find("installing").expect("flow 未写未完成标记");
    assert!(deploy_at < marker_at, "必须先部署目标根再写未完成标记");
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
