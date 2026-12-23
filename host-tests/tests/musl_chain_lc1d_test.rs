// SPDX-License-Identifier: MPL-2.0
//! LC-1-d: musl 多级 NEEDED 链夹具与门禁接线回归锁.
//!
//! 本项不修改内核 loader：QEMU 侧由真实 musl loader 在 `/lib`、`/usr/lib`
//! 与 `LD_LIBRARY_PATH` 之间解析，宿主侧锁定夹具 ELF 形态与门禁接线，避免
//! 预编译产物与脚本漂移后只剩串口假绿。

use std::fs;
use std::path::{Path, PathBuf};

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

fn le_i64(bytes: &[u8], off: usize) -> i64 {
    i64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
}

fn c_str(bytes: &[u8], off: usize) -> String {
    let rest = &bytes[off..];
    let end = rest
        .iter()
        .position(|&b| b == 0)
        .expect("字符串表项须以 NUL 结尾");
    String::from_utf8(rest[..end].to_vec()).expect("动态字符串应为 UTF-8")
}

struct ElfDyn {
    machine: u16,
    interp: Option<String>,
    needed: Vec<String>,
    soname: Option<String>,
}

/// 读取 ELF64 小端夹具的 `PT_INTERP` 与 `SHT_DYNAMIC` 的 `NEEDED`/`SONAME`.
fn parse_elf_dyn(bytes: &[u8]) -> ElfDyn {
    assert!(bytes.len() >= 64, "ELF 头长度不足");
    assert_eq!(&bytes[..4], b"\x7FELF", "ELF magic 不匹配");
    assert_eq!(bytes[4], 2, "夹具须为 ELF64");
    assert_eq!(bytes[5], 1, "夹具须为小端");
    let machine = le_u16(bytes, 18);
    let phoff = usize::try_from(le_u64(bytes, 32)).unwrap();
    let shoff = usize::try_from(le_u64(bytes, 40)).unwrap();
    let phentsize = usize::from(le_u16(bytes, 54));
    let phnum = usize::from(le_u16(bytes, 56));
    let shentsize = usize::from(le_u16(bytes, 58));
    let shnum = usize::from(le_u16(bytes, 60));

    let mut interp = None;
    for i in 0..phnum {
        let base = phoff + i * phentsize;
        if le_u32(bytes, base) == 3 {
            let off = usize::try_from(le_u64(bytes, base + 8)).unwrap();
            let filesz = usize::try_from(le_u64(bytes, base + 32)).unwrap();
            let raw = &bytes[off..off + filesz];
            let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
            interp = Some(String::from_utf8(raw[..end].to_vec()).unwrap());
        }
    }

    let mut needed = Vec::new();
    let mut soname = None;
    for i in 0..shnum {
        let base = shoff + i * shentsize;
        if le_u32(bytes, base + 4) != 6 {
            continue; // SHT_DYNAMIC
        }
        let dyn_off = usize::try_from(le_u64(bytes, base + 24)).unwrap();
        let dyn_size = usize::try_from(le_u64(bytes, base + 32)).unwrap();
        let str_sh = usize::try_from(le_u32(bytes, base + 40)).unwrap();
        let str_base = shoff + str_sh * shentsize;
        let str_off = usize::try_from(le_u64(bytes, str_base + 24)).unwrap();
        let mut pos = dyn_off;
        while pos + 16 <= dyn_off + dyn_size {
            let tag = le_i64(bytes, pos);
            let val = usize::try_from(le_u64(bytes, pos + 8)).unwrap();
            match tag {
                0 => break,
                1 => needed.push(c_str(bytes, str_off + val)),
                14 => soname = Some(c_str(bytes, str_off + val)),
                _ => {}
            }
            pos += 16;
        }
    }

    ElfDyn {
        machine,
        interp,
        needed,
        soname,
    }
}

#[test]
fn fixture_elf_chain_matches_both_architectures() {
    for (arch, machine) in [("x86_64", 62u16), ("aarch64", 183u16)] {
        let dir = format!("scripts/fixtures/dynamic-musl-{arch}");
        let libc = format!("libc.musl-{arch}.so.1");

        let main = parse_elf_dyn(&read_bytes(&format!("{dir}/musl_chain")));
        assert_eq!(main.machine, machine, "{arch} 主程序 e_machine 漂移");
        assert_eq!(
            main.interp,
            Some(format!("/lib/ld-musl-{arch}.so.1")),
            "{arch} 主程序 PT_INTERP 漂移"
        );
        assert_eq!(main.needed, vec![libc.clone(), "libone.so".to_string()]);

        for (name, base) in [
            ("libone.so", "libone.so"),
            ("libone_override.so", "libone.so"),
        ] {
            let lib = parse_elf_dyn(&read_bytes(&format!("{dir}/{name}")));
            assert_eq!(lib.machine, machine, "{arch} {name} e_machine 漂移");
            assert_eq!(
                lib.soname.as_deref(),
                Some(base),
                "{arch} {name} SONAME 漂移"
            );
            assert_eq!(lib.needed, vec!["libtwo.so".to_string()]);
        }

        for (name, base) in [
            ("libtwo.so", "libtwo.so"),
            ("libtwo_override.so", "libtwo.so"),
        ] {
            let lib = parse_elf_dyn(&read_bytes(&format!("{dir}/{name}")));
            assert_eq!(lib.machine, machine, "{arch} {name} e_machine 漂移");
            assert_eq!(
                lib.soname.as_deref(),
                Some(base),
                "{arch} {name} SONAME 漂移"
            );
            assert_eq!(lib.needed, vec![libc.clone()]);
        }

        let sums = read_text(&format!("{dir}/SHA256SUMS"));
        for name in [
            "musl_chain",
            "libone.so",
            "libtwo.so",
            "libone_override.so",
            "libtwo_override.so",
        ] {
            assert!(
                sums.lines()
                    .any(|line| line.ends_with(&format!("  {name}"))),
                "{arch} SHA256SUMS 缺少 {name}"
            );
        }
    }
}

#[test]
fn initramfs_layout_and_qemu_gates_wire_chain_probe() {
    let cpio = read_text("scripts/make_initramfs_cpio.py");
    for entry in [
        "(\"opt/edgine-test/bin/musl_chain\", \"file\", \"musl_chain.bin\")",
        "(\"lib/libone.so\", \"file\", \"libone-musl.so\")",
        "(\"usr/lib/libtwo.so\", \"file\", \"libtwo-musl.so\")",
        "(\"opt/lc1d/override/libone.so\", \"file\", \"libone-override-musl.so\")",
        "(\"opt/lc1d/override/libtwo.so\", \"file\", \"libtwo-override-musl.so\")",
        "(\"usr/lib\", \"dir\", \"\")",
        "(\"opt/lc1d/override\", \"dir\", \"\")",
    ] {
        assert!(cpio.contains(entry), "cpio 布局缺少 {entry}");
    }

    let qemu = read_text("scripts/qemu_boot_test.sh");
    assert_eq!(
        qemu.matches("\\[COMPAT\\] MUSL CHAIN default PASS").count(),
        2,
        "双架构门禁都须断言默认链 COMPAT PASS"
    );
    assert_eq!(
        qemu.matches("\\[COMPAT\\] MUSL CHAIN override PASS")
            .count(),
        2,
        "双架构门禁都须断言覆盖链 COMPAT PASS"
    );
    assert_eq!(
        qemu.matches("\\[MUSL\\] CHAIN PASS").count(),
        2,
        "双架构门禁都须断言父进程 MUSL CHAIN PASS"
    );
    assert_eq!(
        qemu.matches("COMPAT\\] MUSL CHAIN FAIL").count(),
        2,
        "双架构门禁都须拒绝子进程 COMPAT FAIL"
    );
    assert_eq!(
        qemu.matches("\\[MUSL\\] CHAIN FAIL").count(),
        2,
        "双架构门禁都须拒绝父进程 MUSL FAIL"
    );

    let init = read_text("src/user/init-test/src/main.rs");
    assert!(init.contains("probe_if_selftest!(selftest, musl_chain_probe(););"));
    assert!(init.contains("LD_LIBRARY_PATH=/opt/lc1d/override"));
    assert!(init.contains("MUSL_CHAIN_PATH"));
    assert!(Path::new(&repo_root().join("scripts/fixtures/build_musl_chain.sh")).is_file());
}
