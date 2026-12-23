// SPDX-License-Identifier: MPL-2.0
//! LC-2-d: glibc 多库与 loader 搜索链夹具、ELF 搜索标签与门禁接线回归锁.
//!
//! 锁定双架构 `glibc_search`/`glibc_runpath`/`glibc_rpath`/`glibc_cache` 与
//! `libm`/`libz`、三级 NEEDED 链、三份同 SONAME 判别副本和 `ld.so.cache` 的
//! 字节特征；同时校验 cpio/Makefile/init-test/qemu_boot_test.sh 接线与 fail-closed
//! 标记计数，防止只靠进程存活误判成功.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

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
    rpath: Option<String>,
    runpath: Option<String>,
}

/// 读取 ELF64 小端夹具的 `PT_INTERP`、动态段 NEEDED/SONAME/RPATH/RUNPATH.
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
    let mut rpath = None;
    let mut runpath = None;
    for i in 0..shnum {
        let base = shoff + i * shentsize;
        if le_u32(bytes, base + 4) != 6 {
            continue;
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
                15 => rpath = Some(c_str(bytes, str_off + val)),
                29 => runpath = Some(c_str(bytes, str_off + val)),
                _ => {}
            }
            pos += 16;
        }
    }

    ElfDyn {
        machine,
        etype,
        interp,
        needed,
        soname,
        rpath,
        runpath,
    }
}

fn contains(items: &[String], name: &str) -> bool {
    items.iter().any(|s| s == name)
}

fn assert_single_needed(elf: &ElfDyn, name: &str, tag: &str) {
    assert_eq!(
        elf.needed.len(),
        1,
        "{tag} NEEDED 数量漂移: {:?}",
        elf.needed
    );
    assert_eq!(elf.needed[0], name, "{tag} NEEDED 漂移");
}

fn assert_probe_binaries(arch: &str, machine: u16, interp: &str) {
    let dir = format!("scripts/fixtures/dynamic-glibc-{arch}");

    let search = parse_elf_dyn(&read_bytes(&format!("{dir}/glibc_search")));
    assert_eq!(
        search.machine, machine,
        "{arch} glibc_search e_machine 漂移"
    );
    assert_eq!(search.etype, 3, "{arch} glibc_search 须为 ET_DYN");
    assert_eq!(
        search.interp.as_deref(),
        Some(interp),
        "{arch} glibc_search PT_INTERP 漂移"
    );
    let search_needed: BTreeSet<&str> = search.needed.iter().map(String::as_str).collect();
    let expected: BTreeSet<&str> = ["libc.so.6", "libm.so.6", "libz.so.1", "liblc2d_top.so"]
        .into_iter()
        .collect();
    assert_eq!(search_needed, expected, "{arch} glibc_search NEEDED 漂移");
    assert_eq!(search.rpath, None, "{arch} glibc_search 不得带 RPATH");
    assert_eq!(search.runpath, None, "{arch} glibc_search 不得带 RUNPATH");

    let runpath = parse_elf_dyn(&read_bytes(&format!("{dir}/glibc_runpath")));
    assert_eq!(runpath.machine, machine);
    assert_eq!(runpath.etype, 3);
    assert_eq!(runpath.interp.as_deref(), Some(interp));
    assert!(contains(&runpath.needed, "liblc2d_route.so"));
    assert!(contains(&runpath.needed, "libc.so.6"));
    assert_eq!(runpath.runpath.as_deref(), Some("/opt/lc2d/runpath"));
    assert_eq!(runpath.rpath, None, "{arch} RUNPATH 探针不得混入 RPATH");

    let rpath = parse_elf_dyn(&read_bytes(&format!("{dir}/glibc_rpath")));
    assert_eq!(rpath.machine, machine);
    assert_eq!(rpath.etype, 3);
    assert_eq!(rpath.interp.as_deref(), Some(interp));
    assert!(contains(&rpath.needed, "liblc2d_route.so"));
    assert_eq!(rpath.rpath.as_deref(), Some("/opt/lc2d/runpath"));
    assert_eq!(rpath.runpath, None, "{arch} RPATH 探针不得混入 RUNPATH");

    let cache = parse_elf_dyn(&read_bytes(&format!("{dir}/glibc_cache")));
    assert_eq!(cache.machine, machine);
    assert_eq!(cache.etype, 3);
    assert_eq!(cache.interp.as_deref(), Some(interp));
    assert!(contains(&cache.needed, "liblc2d_cache.so"));
    assert!(contains(&cache.needed, "libc.so.6"));
    assert_eq!(cache.rpath, None, "{arch} cache 探针不得带 RPATH");
    assert_eq!(cache.runpath, None, "{arch} cache 探针不得带 RUNPATH");
}

fn assert_search_libraries(arch: &str, machine: u16) {
    let dir = format!("scripts/fixtures/dynamic-glibc-{arch}");

    let leaf = parse_elf_dyn(&read_bytes(&format!("{dir}/liblc2d_leaf.so")));
    assert_eq!(leaf.machine, machine);
    assert_eq!(leaf.soname.as_deref(), Some("liblc2d_leaf.so"));
    assert_eq!(leaf.needed.len(), 0, "{arch} leaf 不应有 NEEDED");

    let mid = parse_elf_dyn(&read_bytes(&format!("{dir}/liblc2d_mid.so")));
    assert_eq!(mid.machine, machine);
    assert_eq!(mid.soname.as_deref(), Some("liblc2d_mid.so"));
    assert_single_needed(&mid, "liblc2d_leaf.so", &format!("{arch} mid"));

    let top = parse_elf_dyn(&read_bytes(&format!("{dir}/liblc2d_top.so")));
    assert_eq!(top.machine, machine);
    assert_eq!(top.soname.as_deref(), Some("liblc2d_top.so"));
    assert_single_needed(&top, "liblc2d_mid.so", &format!("{arch} top"));

    for route in [
        "liblc2d_route.so",
        "liblc2d_route_runpath.so",
        "liblc2d_route_override.so",
    ] {
        let elf = parse_elf_dyn(&read_bytes(&format!("{dir}/{route}")));
        assert_eq!(elf.machine, machine);
        assert_eq!(
            elf.soname.as_deref(),
            Some("liblc2d_route.so"),
            "{arch} {route} SONAME 须相同以便搜索路径判别"
        );
        assert_eq!(elf.needed.len(), 0, "{arch} {route} 不应有 NEEDED");
    }

    let cache_lib = parse_elf_dyn(&read_bytes(&format!("{dir}/liblc2d_cache.so")));
    assert_eq!(cache_lib.machine, machine);
    assert_eq!(cache_lib.soname.as_deref(), Some("liblc2d_cache.so"));
    assert_eq!(cache_lib.needed.len(), 0, "{arch} cache 库不应有 NEEDED");

    let math_elf = parse_elf_dyn(&read_bytes(&format!("{dir}/libm.so.6")));
    assert_eq!(math_elf.machine, machine);
    assert!(
        contains(&math_elf.needed, "libc.so.6"),
        "{arch} libm 应依赖 libc"
    );
    let compression_elf = parse_elf_dyn(&read_bytes(&format!("{dir}/libz.so.1")));
    assert_eq!(compression_elf.machine, machine);
    assert!(
        contains(&compression_elf.needed, "libc.so.6"),
        "{arch} libz 应依赖 libc"
    );
}

fn assert_cache_and_sums(arch: &str) {
    let dir = format!("scripts/fixtures/dynamic-glibc-{arch}");
    let cache_bytes = read_bytes(&format!("{dir}/ld.so.cache"));
    assert!(
        cache_bytes.starts_with(b"glibc-ld.so.cache1.1"),
        "{arch} ld.so.cache 魔数不符"
    );
    let cache_text = String::from_utf8_lossy(&cache_bytes);
    assert!(
        cache_text.contains("/opt/lc2d/cachelib/liblc2d_cache.so"),
        "{arch} ld.so.cache 未登记 cache-only 库"
    );
    for absent in ["liblc2d_route", "liblc2d_top", "libm.so.6", "libz.so.1"] {
        assert!(
            !cache_text.contains(absent),
            "{arch} ld.so.cache 不得登记默认/RUNPATH 判别库 {absent}"
        );
    }

    let sums = read_text(&format!("{dir}/SHA256SUMS"));
    for name in [
        "glibc_search",
        "glibc_runpath",
        "glibc_rpath",
        "glibc_cache",
        "libm.so.6",
        "libz.so.1",
        "liblc2d_leaf.so",
        "liblc2d_mid.so",
        "liblc2d_top.so",
        "liblc2d_route.so",
        "liblc2d_route_runpath.so",
        "liblc2d_route_override.so",
        "liblc2d_cache.so",
        "ld.so.cache",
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

#[test]
fn fixture_elf_and_cache_match_both_architectures() {
    for (arch, machine, interp) in [
        ("x86_64", 62u16, "/lib64/ld-linux-x86-64.so.2"),
        ("aarch64", 183u16, "/lib/ld-linux-aarch64.so.1"),
    ] {
        assert_probe_binaries(arch, machine, interp);
        assert_search_libraries(arch, machine);
        assert_cache_and_sums(arch);
    }
}

fn assert_cpio_and_makefile_wiring() {
    let cpio = read_text("scripts/make_initramfs_cpio.py");
    assert!(cpio.contains("LC2D_GLIBC_DEFAULT_LIBS"));
    assert!(cpio.contains("other_arch_paths"));
    for line in [
        "(\"etc\", \"dir\", \"\")",
        "(\"etc/ld.so.cache\", \"file\", \"ld.so.cache\")",
        "(\"opt/edgine-test/bin/glibc_search\", \"file\", \"glibc_search.bin\")",
        "(\"opt/edgine-test/bin/glibc_runpath\", \"file\", \"glibc_runpath.bin\")",
        "(\"opt/edgine-test/bin/glibc_rpath\", \"file\", \"glibc_rpath.bin\")",
        "(\"opt/edgine-test/bin/glibc_cache\", \"file\", \"glibc_cache.bin\")",
        "(\"opt/lc2d/cachelib/liblc2d_cache.so\", \"file\", \"liblc2d_cache.so\")",
        "(\"opt/lc2d/runpath/liblc2d_route.so\", \"file\", \"liblc2d_route_runpath.so\")",
        "(\"opt/lc2d/override/liblc2d_route.so\", \"file\", \"liblc2d_route_override.so\")",
    ] {
        assert!(cpio.contains(line), "cpio 布局缺少: {line}");
    }
    for name in [
        "libm.so.6",
        "libz.so.1",
        "liblc2d_leaf.so",
        "liblc2d_mid.so",
        "liblc2d_top.so",
        "liblc2d_route.so",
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

    let makefile = read_text("Makefile");
    for var in [
        "USER_GLIBC_SEARCH",
        "USER_GLIBC_RUNPATH",
        "USER_GLIBC_RPATH",
        "USER_GLIBC_CACHE",
        "USER_GLIBC_LIBM",
        "USER_GLIBC_LIBZ",
        "USER_LIBLC2D_LEAF",
        "USER_LIBLC2D_MID",
        "USER_LIBLC2D_TOP",
        "USER_LIBLC2D_ROUTE",
        "USER_LIBLC2D_ROUTE_RUNPATH",
        "USER_LIBLC2D_ROUTE_OVERRIDE",
        "USER_LIBLC2D_CACHE",
        "USER_GLIBC_LD_CACHE",
    ] {
        assert!(makefile.contains(var), "Makefile 缺少 {var}");
        assert!(
            makefile.matches(var).count() >= 3,
            "Makefile 中 {var} 未完成定义/依赖/复制规则接线"
        );
    }
    assert!(makefile.contains("GLIBC_CPIO_DEPS"));
}

fn assert_init_and_qemu_wiring() {
    let init = read_text("src/user/init-test/src/main.rs");
    assert!(init.contains("glibc_search_probe();"));
    assert!(init.contains("fn glibc_search_probe()"));
    assert!(init.contains("glibc_loader_inhibit_cache_run"));
    assert!(init.contains("LC2D_INHIBIT_CACHE"));
    assert!(init.contains("GLIBC_LOADER_EXEC_PATH"));
    for path in [
        "/opt/edgine-test/bin/glibc_search",
        "/opt/edgine-test/bin/glibc_runpath",
        "/opt/edgine-test/bin/glibc_rpath",
        "/opt/edgine-test/bin/glibc_cache",
        "/opt/lc2d/override",
    ] {
        assert!(init.contains(path), "init-test 缺少路径 {path}");
    }

    let qemu = read_text("scripts/qemu_boot_test.sh");
    for case in [
        "DEFAULT",
        "LIBM_Z",
        "MULTI_NEEDED",
        "RUNPATH",
        "LD_LIBRARY_PATH",
        "RPATH",
        "RPATH_PRECEDENCE",
        "CACHE",
    ] {
        let marker = format!("\\[COMPAT\\] GLIBC SEARCH {case} PASS");
        assert_eq!(
            qemu.matches(&marker).count(),
            2,
            "双架构门禁都须断言 {case} PASS"
        );
    }
    for marker in [
        "\\[GLIBC\\] SEARCH CACHE_MISSING PASS",
        "\\[GLIBC\\] SEARCH PASS",
        "\\[COMPAT\\] GLIBC SEARCH .* FAIL",
        "\\[GLIBC\\] SEARCH FAIL",
    ] {
        assert_eq!(
            qemu.matches(marker).count(),
            2,
            "双架构门禁标记计数漂移: {marker}"
        );
    }
}

fn assert_gitignore_and_build_script() {
    let gitignore = read_text(".gitignore");
    for arch in ["x86_64", "aarch64"] {
        for lib in [
            "liblc2d_leaf.so",
            "liblc2d_mid.so",
            "liblc2d_top.so",
            "liblc2d_route.so",
            "liblc2d_route_runpath.so",
            "liblc2d_route_override.so",
            "liblc2d_cache.so",
        ] {
            assert!(
                gitignore.contains(&format!("!scripts/fixtures/dynamic-glibc-{arch}/{lib}")),
                ".gitignore 缺少 {arch}/{lib} 例外"
            );
        }
    }
    assert!(
        repo_root()
            .join("scripts/fixtures/build_glibc_search.sh")
            .is_file()
    );
}

#[test]
fn initramfs_layout_and_gates_wire_lc2d() {
    assert_cpio_and_makefile_wiring();
    assert_init_and_qemu_wiring();
    assert_gitignore_and_build_script();
}
