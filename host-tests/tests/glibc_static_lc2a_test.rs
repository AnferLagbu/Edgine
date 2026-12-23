// SPDX-License-Identifier: MPL-2.0
//! LC-2-a: 静态 glibc 夹具、ELF 形态与门禁接线回归锁.
//!
//! 静态 glibc 不走解释器：宿主侧锁定双架构夹具无 `PT_INTERP`/`PT_DYNAMIC`/
//! `SHT_DYNAMIC`、为 `ET_EXEC` 且小于内核 `1 MiB` 载入上限，并校验清单哈希与
//! initramfs/QEMU/init 探针接线，避免预编译产物替换后只剩串口假绿.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("host-tests 应有仓库父目录")
        .to_path_buf()
}

fn read_bytes(rel: &str) -> Vec<u8> {
    let path = repo_root().join(rel);
    fs::read(&path).unwrap_or_else(|e| panic!("无法读取 {}: {e}", path.display()))
}

fn read_text(rel: &str) -> String {
    String::from_utf8(read_bytes(rel)).expect("测试读取的文本文件应为 UTF-8")
}

fn le_u16(bytes: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap())
}

fn le_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn le_u64(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
}

fn sha256_file(rel: &str) -> String {
    let path = repo_root().join(rel);
    let out = Command::new("python3")
        .args([
            "-c",
            "import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], 'rb').read()).hexdigest())",
        ])
        .arg(&path)
        .output()
        .expect("应能启动 python3 计算夹具 SHA-256");
    assert!(
        out.status.success(),
        "python3 计算 {} SHA-256 失败: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn static_glibc_fixture_is_fully_static_on_both_architectures() {
    for (arch, machine) in [("x86_64", 62u16), ("aarch64", 183u16)] {
        let dir = format!("scripts/fixtures/dynamic-glibc-{arch}");
        let path = format!("{dir}/glibc_static");
        let bytes = read_bytes(&path);
        assert!(bytes.len() >= 64, "{arch} glibc_static 头部长度不足");
        assert_eq!(
            &bytes[..4],
            b"\x7FELF",
            "{arch} glibc_static ELF magic 漂移"
        );
        assert_eq!(bytes[4], 2, "{arch} glibc_static 须为 ELF64");
        assert_eq!(bytes[5], 1, "{arch} glibc_static 须为小端");
        assert_eq!(le_u16(&bytes, 16), 2, "{arch} glibc_static 须为 ET_EXEC");
        assert_eq!(
            le_u16(&bytes, 18),
            machine,
            "{arch} glibc_static e_machine 漂移"
        );
        assert!(
            bytes.len() < 1024 * 1024,
            "{arch} glibc_static 超过内核 ELF_MAX_SIZE=1 MiB 上限: {}",
            bytes.len()
        );

        let phoff = usize::try_from(le_u64(&bytes, 32)).unwrap();
        let phentsize = usize::from(le_u16(&bytes, 54));
        let phnum = usize::from(le_u16(&bytes, 56));
        assert!(phnum > 0, "{arch} glibc_static 缺少程序头");
        let mut load_count = 0usize;
        for i in 0..phnum {
            let base = phoff + i * phentsize;
            let p_type = le_u32(&bytes, base);
            assert_ne!(p_type, 2, "{arch} glibc_static 不得含 PT_DYNAMIC");
            assert_ne!(p_type, 3, "{arch} glibc_static 不得含 PT_INTERP");
            if p_type == 1 {
                load_count += 1;
            }
        }
        assert!(load_count > 0, "{arch} glibc_static 缺少 PT_LOAD");

        let shoff = usize::try_from(le_u64(&bytes, 40)).unwrap();
        let shentsize = usize::from(le_u16(&bytes, 58));
        let shnum = usize::from(le_u16(&bytes, 60));
        assert!(shnum > 0, "{arch} glibc_static 缺少节头");
        for i in 0..shnum {
            let base = shoff + i * shentsize;
            assert_ne!(
                le_u32(&bytes, base + 4),
                6,
                "{arch} glibc_static 不得含 SHT_DYNAMIC"
            );
        }

        let sums = read_text(&format!("{dir}/SHA256SUMS"));
        let actual = sha256_file(&path);
        let entry = sums
            .lines()
            .find(|line| line.ends_with("  glibc_static"))
            .unwrap_or_else(|| panic!("{arch} SHA256SUMS 缺少 glibc_static"));
        assert_eq!(
            entry.split_whitespace().next(),
            Some(actual.as_str()),
            "{arch} glibc_static 与 SHA256SUMS 不一致"
        );
    }
}

#[test]
fn initramfs_layout_qemu_gates_and_init_wire_static_glibc() {
    let cpio = read_text("scripts/make_initramfs_cpio.py");
    assert!(
        cpio.contains("(\"opt/edgine-test/bin/glibc_static\", \"file\", \"glibc_static.bin\")")
    );

    let makefile = read_text("Makefile");
    assert!(makefile.contains("$(USER_GLIBC_STATIC): $(GLIBC_FIXTURE_DIR)/glibc_static"));
    assert!(makefile.contains("USER_GLIBC_STATIC = $(USER_BUILD_DIR)/glibc_static.bin"));

    let qemu = read_text("scripts/qemu_boot_test.sh");
    for marker in [
        "\\[STATIC\\] TLS PASS",
        "\\[STATIC\\] BRK PASS",
        "\\[STATIC\\] STDIO PASS",
        "\\[STATIC\\] GETRANDOM PASS",
        "\\[STATIC\\] PASS",
        "\\[COMPAT\\] GLIBC STATIC PASS",
        "\\[GLIBC\\] STATIC PASS",
    ] {
        assert_eq!(
            qemu.matches(marker).count(),
            2,
            "双架构门禁都须断言 {marker}"
        );
    }
    for marker in [
        "\\[STATIC\\].*FAIL",
        "\\[COMPAT\\] GLIBC STATIC FAIL",
        "\\[GLIBC\\] STATIC FAIL",
    ] {
        assert_eq!(
            qemu.matches(marker).count(),
            2,
            "双架构门禁都须拒绝 {marker}"
        );
    }

    let init = read_text("src/user/init-test/src/main.rs");
    assert!(init.contains("probe_if_selftest!(selftest, glibc_static_probe(););"));
    assert!(init.contains("GLIBC_STATIC_PATH: &[u8] = b\"/opt/edgine-test/bin/glibc_static\\0\""));
    assert!(init.contains("[GLIBC] STATIC PASS"));
    assert!(init.contains("[GLIBC] STATIC FAIL"));
    assert!(
        repo_root()
            .join("scripts/fixtures/build_glibc_static.sh")
            .is_file()
    );
}
