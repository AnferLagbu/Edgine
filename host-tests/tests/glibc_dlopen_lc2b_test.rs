// SPDX-License-Identifier: MPL-2.0
//! LC-2-b: glibc dlopen 广度夹具、ELF 依赖关系与门禁接线回归锁.
//!
//! 宿主侧锁定双架构 `glibc_dlopen` 与八个共享对象的 `PT_INTERP`、`NEEDED`、
//! `SONAME`、导出/未定义符号以及 `SHA256SUMS`，并校验 cpio/Makefile/QEMU 接线。
//! 重点锁住五个场景的前提：consumer 不声明 provider 的 NEEDED、ctor 依赖顺序、
//! TLS 符号形态、缺失依赖桩不进入仓库/initramfs、双向 NEEDED 闭环。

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
    etype: u16,
    interp: Option<String>,
    needed: Vec<String>,
    soname: Option<String>,
    exports: Vec<String>,
    imports: Vec<String>,
}

/// 读取 ELF64 小端夹具的 `PT_INTERP`、动态段及动态符号表.
fn parse_elf_dyn(bytes: &[u8]) -> ElfDyn {
    assert!(bytes.len() >= 64, "ELF 头长度不足");
    assert_eq!(&bytes[..4], b"\x7FELF", "ELF magic 不匹配");
    assert_eq!(bytes[4], 2, "夹具须为 ELF64");
    assert_eq!(bytes[5], 1, "夹具须为小端");
    let etype = le_u16(bytes, 16);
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
    let mut exports = Vec::new();
    let mut imports = Vec::new();
    for i in 0..shnum {
        let base = shoff + i * shentsize;
        let sh_type = le_u32(bytes, base + 4);
        if sh_type == 6 {
            // SHT_DYNAMIC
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
        } else if sh_type == 11 {
            // SHT_DYNSYM
            let sym_off = usize::try_from(le_u64(bytes, base + 24)).unwrap();
            let sym_size = usize::try_from(le_u64(bytes, base + 32)).unwrap();
            let ent = usize::try_from(le_u64(bytes, base + 56)).unwrap();
            assert!(ent >= 24, "动态符号项长度异常: {ent}");
            let str_sh = usize::try_from(le_u32(bytes, base + 40)).unwrap();
            let str_base = shoff + str_sh * shentsize;
            let str_off = usize::try_from(le_u64(bytes, str_base + 24)).unwrap();
            let mut pos = sym_off;
            while pos + ent <= sym_off + sym_size {
                let name_off = usize::try_from(le_u32(bytes, pos)).unwrap();
                let shndx = le_u16(bytes, pos + 6);
                let name = if name_off == 0 {
                    String::new()
                } else {
                    c_str(bytes, str_off + name_off)
                };
                if !name.is_empty() {
                    if shndx == 0 {
                        imports.push(name);
                    } else {
                        exports.push(name);
                    }
                }
                pos += ent;
            }
        }
    }

    ElfDyn {
        machine,
        etype,
        interp,
        needed,
        soname,
        exports,
        imports,
    }
}

fn has(items: &[String], name: &str) -> bool {
    items.iter().any(|s| s == name)
}

#[test]
fn fixture_elf_relations_match_both_architectures() {
    for (arch, machine, interp) in [
        ("x86_64", 62u16, "/lib64/ld-linux-x86-64.so.2"),
        ("aarch64", 183u16, "/lib/ld-linux-aarch64.so.1"),
    ] {
        let dir = format!("scripts/fixtures/dynamic-glibc-{arch}");

        let main = parse_elf_dyn(&read_bytes(&format!("{dir}/glibc_dlopen")));
        assert_eq!(main.machine, machine, "{arch} 主程序 e_machine 漂移");
        assert_eq!(main.etype, 3, "{arch} 主程序须为 ET_DYN");
        assert_eq!(
            main.interp.as_deref(),
            Some(interp),
            "{arch} PT_INTERP 漂移"
        );
        assert_eq!(main.needed, vec!["libc.so.6".to_string()]);
        for sym in ["dlprobe_append", "dlprobe_ctor_log", "dlprobe_ctor_log_len"] {
            assert!(
                has(&main.exports, sym),
                "{arch} glibc_dlopen 缺少导出 {sym}（--export-dynamic 丢了吗？）"
            );
        }

        let global = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlglobal.so")));
        assert_eq!(global.machine, machine);
        assert_eq!(global.etype, 3);
        assert_eq!(global.soname.as_deref(), Some("libdlglobal.so"));
        assert_eq!(global.needed.len(), 0, "{arch} provider 不应依赖其他库");
        assert!(has(&global.exports, "probe_global_value"));

        let consumer = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlconsumer.so")));
        assert_eq!(consumer.machine, machine);
        assert_eq!(consumer.soname.as_deref(), Some("libdlconsumer.so"));
        assert!(
            consumer.needed.is_empty(),
            "{arch} consumer 不得声明 provider 的 NEEDED，否则 GLOBAL 场景失去意义"
        );
        assert!(has(&consumer.imports, "probe_global_value"));

        let dep = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlctor_dep.so")));
        assert_eq!(dep.machine, machine);
        assert_eq!(dep.soname.as_deref(), Some("libdlctor_dep.so"));
        assert_eq!(dep.needed.len(), 0);
        assert!(has(&dep.imports, "dlprobe_append"));
        assert!(has(&dep.exports, "probe_dep_value"));

        let ctor = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlctor.so")));
        assert_eq!(ctor.machine, machine);
        assert_eq!(ctor.soname.as_deref(), Some("libdlctor.so"));
        assert_eq!(ctor.needed, vec!["libdlctor_dep.so".to_string()]);
        assert!(has(&ctor.exports, "probe_ctor_sum"));

        let tls = parse_elf_dyn(&read_bytes(&format!("{dir}/libdltls.so")));
        assert_eq!(tls.machine, machine);
        assert_eq!(tls.soname.as_deref(), Some("libdltls.so"));
        assert_eq!(tls.needed.len(), 0, "{arch} TLS 对象须保持无 libc 依赖");
        assert!(has(&tls.exports, "probe_tls_get"));
        assert!(has(&tls.exports, "probe_tls_add"));

        let missing = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlmissing.so")));
        assert_eq!(missing.machine, machine);
        assert_eq!(missing.soname.as_deref(), Some("libdlmissing.so"));
        assert_eq!(
            missing.needed,
            vec!["libdlmissingdep.so.1".to_string()],
            "{arch} missing 对象必须显式依赖缺失桩"
        );
        assert!(has(&missing.imports, "probe_fake_dep"));

        let mutual_a = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlmutuala.so")));
        assert_eq!(mutual_a.machine, machine);
        assert_eq!(mutual_a.soname.as_deref(), Some("libdlmutuala.so"));
        assert_eq!(mutual_a.needed, vec!["libdlmutualb.so".to_string()]);
        assert!(has(&mutual_a.exports, "probe_mutual_a"));
        assert!(has(&mutual_a.exports, "probe_mutual_a_base"));

        let mutual_b = parse_elf_dyn(&read_bytes(&format!("{dir}/libdlmutualb.so")));
        assert_eq!(mutual_b.machine, machine);
        assert_eq!(mutual_b.soname.as_deref(), Some("libdlmutualb.so"));
        assert_eq!(mutual_b.needed, vec!["libdlmutuala.so".to_string()]);
        assert!(has(&mutual_b.exports, "probe_mutual_b"));

        let sums = read_text(&format!("{dir}/SHA256SUMS"));
        for name in [
            "glibc_dlopen",
            "libdlglobal.so",
            "libdlconsumer.so",
            "libdlctor_dep.so",
            "libdlctor.so",
            "libdltls.so",
            "libdlmissing.so",
            "libdlmutuala.so",
            "libdlmutualb.so",
        ] {
            assert!(
                sums.lines()
                    .any(|line| line.ends_with(&format!("  {name}"))),
                "{arch} SHA256SUMS 缺少 {name}"
            );
            assert!(
                repo_root().join(&dir).join(name).is_file(),
                "{arch} 缺少夹具 {name}"
            );
        }
    }
}

#[test]
fn initramfs_layout_and_qemu_gates_wire_lc2b() {
    let cpio = read_text("scripts/make_initramfs_cpio.py");
    assert!(cpio.contains("LC2B_GLIBC_LIBS"));
    for name in [
        "libdlglobal.so",
        "libdlconsumer.so",
        "libdlctor_dep.so",
        "libdlctor.so",
        "libdltls.so",
        "libdlmissing.so",
        "libdlmutuala.so",
        "libdlmutualb.so",
    ] {
        assert!(
            cpio.contains(&format!("(\"lib64/{name}\", \"file\", \"{name}\")")),
            "x86_64 cpio 布局缺少 {name}"
        );
        assert!(
            cpio.contains(&format!("(\"lib/{name}\", \"file\", \"{name}\")")),
            "aarch64 cpio 布局缺少 {name}"
        );
    }
    assert!(
        !cpio.contains("libdlmissingdep"),
        "缺失依赖桩不得进入 initramfs"
    );
    assert!(
        !repo_root()
            .join("scripts/fixtures/dynamic-glibc-x86_64/libdlmissingdep.so.1")
            .exists()
            && !repo_root()
                .join("scripts/fixtures/dynamic-glibc-aarch64/libdlmissingdep.so.1")
                .exists(),
        "缺失依赖桩不得落入任一 fixture 目录"
    );
    assert!(
        cpio.contains("other_arch_paths")
            && cpio.contains("f\"lib/{name}\"")
            && cpio.contains("f\"lib64/{name}\""),
        "cpio 须按架构互斥过滤 lib/lib64 的 LC-2-b 共享对象"
    );

    let makefile = read_text("Makefile");
    for var in [
        "USER_LIBDLGLOBAL",
        "USER_LIBDLCONSUMER",
        "USER_LIBDLCTOR_DEP",
        "USER_LIBDLCTOR",
        "USER_LIBDLTLS",
        "USER_LIBDLMISSING",
        "USER_LIBDLMUTUALA",
        "USER_LIBDLMUTUALB",
    ] {
        assert!(makefile.contains(var), "Makefile 缺少 {var}");
        assert!(
            makefile.matches(var).count() >= 3,
            "Makefile 中 {var} 未完成定义/依赖/复制规则接线"
        );
    }
    assert!(makefile.contains("GLIBC_CPIO_DEPS"));

    let qemu = read_text("scripts/qemu_boot_test.sh");
    for case in ["GLOBAL", "CTOR_DTOR", "TLS_UNLOAD", "MISSING_DEP", "MUTUAL"] {
        let marker = format!("\\[COMPAT\\] GLIBC DLOPEN {case} PASS");
        assert_eq!(
            qemu.matches(&marker).count(),
            2,
            "双架构门禁都须断言 {case} PASS"
        );
    }
    assert_eq!(
        qemu.matches("\\[COMPAT\\] GLIBC DLOPEN .* FAIL").count(),
        2,
        "双架构门禁都须拒绝任意 COMPAT GLIBC DLOPEN FAIL"
    );

    assert!(
        repo_root()
            .join("scripts/fixtures/build_glibc_dlopen.sh")
            .is_file()
    );
    assert!(
        Path::new(&repo_root().join("scripts/fixtures/dynamic-glibc-x86_64/glibc_dlopen.c"))
            .is_file()
    );
}
