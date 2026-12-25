// SPDX-License-Identifier: MPL-2.0
//! LC-2-c: glibc 小型用户态夹具、内核兼容修复与 fail-closed 门禁回归锁.
//!
//! 锁定双架构 Debian glibc 载荷 (`coreutils` 五件 + `bash` + `python3.13` 最小
//! stdlib 子集) 的 ELF/NEDED/大小前提、`SHA256SUMS` 实际字节校验、cpio/Makefile/
//! init-test/qemu_boot_test 接线，以及本次 LC-2-c 暴露的三个内核前提:
//! ramfs 容量、page cache 几何、uaccess 按需补页与 statx 类型位.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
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
    rpath: Option<String>,
    runpath: Option<String>,
}

/// 读取 ELF64 小端夹具的 `PT_INTERP` 与动态段 NEEDED/RPATH/RUNPATH.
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
        rpath,
        runpath,
    }
}

fn contains(items: &[String], name: &str) -> bool {
    items.iter().any(|s| s == name)
}

const PY_STDLIB_FILES: [&str; 22] = [
    "collections/__init__.py",
    "copyreg.py",
    "encodings/aliases.py",
    "encodings/__init__.py",
    "encodings/utf_8.py",
    "enum.py",
    "functools.py",
    "json/decoder.py",
    "json/encoder.py",
    "json/__init__.py",
    "json/scanner.py",
    "keyword.py",
    "linecache.py",
    "operator.py",
    "os.py",
    "reprlib.py",
    "re/_casefix.py",
    "re/_compiler.py",
    "re/_constants.py",
    "re/__init__.py",
    "re/_parser.py",
    "types.py",
];

const EXTRA_LIBS: [&str; 7] = [
    "libselinux.so.1",
    "libcap.so.2",
    "libacl.so.1",
    "libattr.so.1",
    "libpcre2-8.so.0",
    "libtinfo.so.6",
    "libexpat.so.1",
];

const COREUTILS: [&str; 6] = ["ls", "cat", "cp", "mv", "rm", "bash"];

fn assert_coreutils_and_bash(dir: &str, arch: &str, machine: u16, interp: &str) {
    let budget = 1024 * 1024;
    for name in COREUTILS {
        let rel = format!("{dir}/bin/{name}");
        let bytes = read_bytes(&rel);
        let meta = fs::metadata(repo_root().join(&rel)).unwrap();
        assert!(
            meta.permissions().mode() & 0o111 != 0,
            "{arch} bin/{name} 须可执行"
        );
        let elf = parse_elf_dyn(&bytes);
        assert_eq!(elf.machine, machine, "{arch} bin/{name} e_machine 漂移");
        assert_eq!(elf.etype, 3, "{arch} bin/{name} 须为 PIE (ET_DYN)");
        assert_eq!(
            elf.interp.as_deref(),
            Some(interp),
            "{arch} bin/{name} PT_INTERP 漂移"
        );
        assert!(
            contains(&elf.needed, "libc.so.6"),
            "{arch} bin/{name} 须依赖 libc.so.6"
        );
        assert_eq!(elf.rpath, None, "{arch} bin/{name} 不得带 RPATH");
        assert_eq!(elf.runpath, None, "{arch} bin/{name} 不得带 RUNPATH");
        if name == "ls" {
            assert!(contains(&elf.needed, "libselinux.so.1"));
            assert!(contains(&elf.needed, "libcap.so.2"));
        }
        if name == "bash" {
            assert!(contains(&elf.needed, "libtinfo.so.6"));
            assert!(
                bytes.len() > budget,
                "{arch} opt/edgine-test/bin/bash 应大于 1 MiB 前缀预算，以锁住显式 loader 路线"
            );
        } else {
            assert!(
                bytes.len() < budget,
                "{arch} bin/{name} 应小于 1 MiB，以覆盖直接 PT_INTERP exec 路线"
            );
        }
    }
}

fn assert_python_payload(dir: &str, arch: &str, machine: u16, interp: &str) {
    let py_rel = format!("{dir}/usr/bin/python3.13");
    let py_bytes = read_bytes(&py_rel);
    let py_meta = fs::metadata(repo_root().join(&py_rel)).unwrap();
    assert!(
        py_meta.permissions().mode() & 0o111 != 0,
        "{arch} python3.13 须可执行"
    );
    let py = parse_elf_dyn(&py_bytes);
    assert_eq!(py.machine, machine, "{arch} python3.13 e_machine 漂移");
    assert_eq!(py.etype, 2, "{arch} python3.13 须为 ET_EXEC");
    assert_eq!(
        py.interp.as_deref(),
        Some(interp),
        "{arch} python3.13 PT_INTERP 漂移"
    );
    for need in ["libc.so.6", "libm.so.6", "libz.so.1", "libexpat.so.1"] {
        assert!(
            contains(&py.needed, need),
            "{arch} python3.13 缺少 NEEDED {need}"
        );
    }
    assert_eq!(py.rpath, None, "{arch} python3.13 不得带 RPATH");
    assert_eq!(py.runpath, None, "{arch} python3.13 不得带 RUNPATH");
    assert!(
        py_bytes.len() > 1024 * 1024,
        "{arch} python3.13 应大于 1 MiB 前缀预算，以锁住显式 loader 路线"
    );
}

fn assert_python_stdlib(dir: &str, arch: &str) {
    for rel in PY_STDLIB_FILES {
        let path = repo_root().join(dir).join("usr/lib/python3.13").join(rel);
        assert!(path.is_file(), "{arch} 缺少 Python stdlib 文件 {rel}");
        assert!(
            fs::metadata(&path).unwrap().len() > 0,
            "{arch} Python stdlib 文件 {rel} 不应为空"
        );
    }
}

fn assert_extra_libs(dir: &str, arch: &str, machine: u16, libdir: &str) {
    for lib in EXTRA_LIBS {
        let rel = format!("{dir}/{libdir}/{lib}");
        let bytes = read_bytes(&rel);
        let elf = parse_elf_dyn(&bytes);
        assert_eq!(elf.machine, machine, "{arch} {lib} e_machine 漂移");
        assert!(bytes.len() > 64, "{arch} 依赖库 {lib} 须为完整 ELF 对象");
    }
}

fn assert_sha256_manifest(dir: &str, arch: &str, libdir: &str) {
    let sums_path = repo_root().join(dir).join("SHA256SUMS");
    let sums = fs::read_to_string(&sums_path).unwrap();
    assert_eq!(
        sums.lines().count(),
        36,
        "{arch} SHA256SUMS 应登记 6 coreutils/bash + python + 22 stdlib + 7 库 = 36 项"
    );
    for name in [
        "bin/ls",
        "bin/cat",
        "bin/cp",
        "bin/mv",
        "bin/rm",
        "bin/bash",
        "usr/bin/python3.13",
    ] {
        assert!(
            sums.lines()
                .any(|line| line.ends_with(&format!("  {name}"))),
            "{arch} SHA256SUMS 缺少 {name}"
        );
    }
    for rel in PY_STDLIB_FILES {
        let name = format!("usr/lib/python3.13/{rel}");
        assert!(
            sums.lines()
                .any(|line| line.ends_with(&format!("  {name}"))),
            "{arch} SHA256SUMS 缺少 {name}"
        );
    }
    for lib in EXTRA_LIBS {
        let name = format!("{libdir}/{lib}");
        assert!(
            sums.lines()
                .any(|line| line.ends_with(&format!("  {name}"))),
            "{arch} SHA256SUMS 缺少 {name}"
        );
    }
    let output = Command::new("sha256sum")
        .args(["--status", "-c", "SHA256SUMS"])
        .current_dir(repo_root().join(dir))
        .output()
        .expect("运行 sha256sum -c 失败");
    assert!(
        output.status.success(),
        "{arch} 夹具 SHA256SUMS 字节校验失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_fixture_arch(arch: &str, machine: u16, interp: &str, libdir: &str) {
    let dir = format!("scripts/fixtures/lc2c-glibc-{arch}");
    assert_coreutils_and_bash(&dir, arch, machine, interp);
    assert_python_payload(&dir, arch, machine, interp);
    assert_python_stdlib(&dir, arch);
    assert_extra_libs(&dir, arch, machine, libdir);
    assert_sha256_manifest(&dir, arch, libdir);
}

#[test]
fn fixtures_and_hashes_match_both_architectures() {
    for (arch, machine, interp, libdir) in [
        ("x86_64", 62u16, "/lib64/ld-linux-x86-64.so.2", "lib64"),
        ("aarch64", 183u16, "/lib/ld-linux-aarch64.so.1", "lib"),
    ] {
        assert_fixture_arch(arch, machine, interp, libdir);
    }
}

fn parse_cpio_string_tuple(text: &str, name: &str) -> BTreeSet<String> {
    let start = text
        .find(&format!("{name} = ("))
        .unwrap_or_else(|| panic!("cpio 缺少 {name}"));
    let body = &text[start..];
    let end = body.find(")\n").expect("cpio 常量应有闭合括号");
    let mut out = BTreeSet::new();
    for line in body[..end].lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('"') {
            let value = rest.split('"').next().unwrap();
            out.insert(value.to_string());
        }
    }
    out
}

#[test]
fn build_script_cpio_and_makefile_share_single_source() {
    let script = read_text("scripts/fixtures/build_glibc_lc2c.sh");
    let py_start = script
        .find("PY_STDLIB_FILES='")
        .expect("构建脚本缺少 PY_STDLIB_FILES");
    let py_rest = &script[py_start + "PY_STDLIB_FILES='".len()..];
    let py_end = py_rest.find('\'').expect("PY_STDLIB_FILES 未闭合");
    let script_stdlib: BTreeSet<String> = py_rest[..py_end]
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let expected_stdlib: BTreeSet<String> =
        PY_STDLIB_FILES.into_iter().map(str::to_string).collect();
    assert_eq!(
        script_stdlib, expected_stdlib,
        "构建脚本 Python stdlib 列表漂移"
    );

    let lib_start = script
        .find("EXTRA_LIBS='")
        .expect("构建脚本缺少 EXTRA_LIBS");
    let lib_rest = &script[lib_start + "EXTRA_LIBS='".len()..];
    let lib_end = lib_rest.find('\'').expect("EXTRA_LIBS 未闭合");
    let script_libs: BTreeSet<String> = lib_rest[..lib_end]
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let expected_libs: BTreeSet<String> = EXTRA_LIBS.into_iter().map(str::to_string).collect();
    assert_eq!(script_libs, expected_libs, "构建脚本闭包依赖列表漂移");
    for pkg in [
        "coreutils",
        "bash",
        "python3.13-minimal",
        "libpython3.13-minimal",
        "libpython3.13-stdlib",
    ] {
        assert!(script.contains(pkg), "构建脚本缺少 Debian 包 {pkg}");
    }

    let cpio = read_text("scripts/make_initramfs_cpio.py");
    assert_eq!(
        parse_cpio_string_tuple(&cpio, "LC2C_PY_STDLIB_FILES"),
        expected_stdlib,
        "cpio Python stdlib 列表与构建脚本不同源"
    );
    assert_eq!(
        parse_cpio_string_tuple(&cpio, "LC2C_GLIBC_EXTRA_LIBS"),
        expected_libs,
        "cpio 闭包依赖列表与构建脚本不同源"
    );
    for line in [
        "(\"opt/edgine-test/bin/ls\", \"file\", \"lc2c/bin/ls\")",
        "(\"opt/edgine-test/bin/cat\", \"file\", \"lc2c/bin/cat\")",
        "(\"opt/edgine-test/bin/cp\", \"file\", \"lc2c/bin/cp\")",
        "(\"opt/edgine-test/bin/mv\", \"file\", \"lc2c/bin/mv\")",
        "(\"opt/edgine-test/bin/rm\", \"file\", \"lc2c/bin/rm\")",
        "(\"opt/edgine-test/bin/bash\", \"file\", \"lc2c/bin/bash\")",
        "(\"usr/bin/python3.13\", \"file\", \"lc2c/usr/bin/python3.13\")",
        "(\"usr/lib/python3.13\", \"dir\", \"\")",
    ] {
        assert!(cpio.contains(line), "cpio 布局缺少: {line}");
    }
    assert!(cpio.contains("(f\"lib64/{lib}\", \"file\", f\"lc2c/lib64/{lib}\")"));
    assert!(cpio.contains("(f\"lib/{lib}\", \"file\", f\"lc2c/lib/{lib}\")"));
    assert!(
        cpio.contains(
            "(f\"usr/lib/python3.13/{rel}\", \"file\", f\"lc2c/usr/lib/python3.13/{rel}\")"
        )
    );

    let makefile = read_text("Makefile");
    for marker in [
        "LC2C_FIXTURE_DIR = scripts/fixtures/lc2c-glibc-$(ARCH)",
        "LC2C_FIXTURE_FILES := $(shell find $(LC2C_FIXTURE_DIR) -type f",
        "USER_LC2C_STAMP = $(USER_BUILD_DIR)/lc2c/.copied",
        "LC2C_CPIO_DEPS = $(USER_LC2C_STAMP)",
        "cp -a $(LC2C_FIXTURE_DIR)/. $(USER_BUILD_DIR)/lc2c/",
    ] {
        assert!(
            makefile.contains(marker),
            "Makefile 缺少 LC-2-c 接线: {marker}"
        );
    }
    assert!(makefile.matches("LC2C_CPIO_DEPS").count() >= 3);
    assert!(makefile.contains("$(LC2C_CPIO_DEPS) $(MK_CPIO_PY)"));
}

#[test]
fn init_probe_and_qemu_gate_are_fail_closed() {
    let init = read_text("src/user/init-test/src/main.rs");
    for marker in [
        "lc2c_real_probe();",
        "fn lc2c_real_probe()",
        "fn lc2c_loader_run(",
        "b\"/opt/edgine-test/bin/ls\\0\"",
        "b\"/opt/edgine-test/bin/cat\\0\"",
        "b\"/opt/edgine-test/bin/cp\\0\"",
        "b\"/opt/edgine-test/bin/mv\\0\"",
        "b\"/opt/edgine-test/bin/rm\\0\"",
        "b\"/opt/edgine-test/bin/bash\\0\"",
        "b\"/usr/bin/python3.13\\0\"",
        "b\"x=lc2c; n=$((20+22)); echo \\\"$x-$n\\\" > /tmp/lc2c/bash.out\\0\"",
        "b\"lc2c-42\\n\"",
        "b\"LC2C-PY 12 {\\\"k\\\": 10} 1\\n\"",
        "[COMPAT] LC2C ",
        " PASS",
        " FAIL rc=",
        "LC2C PASS: coreutils bash python3",
        "LC2C FAIL: setup",
        "LC2C SKIP: no carrier",
    ] {
        assert!(
            init.contains(marker),
            "init-test 缺少 LC-2-c 标记: {marker}"
        );
    }

    let lc2c_at = init
        .find("lc2c_real_probe();")
        .expect("init-test 缺少 LC-2-c 探针调用");
    for earlier in ["wasm_probe();", "wasmi_probe();", "wasi_p3_probe();"] {
        let probe_at = init
            .find(earlier)
            .unwrap_or_else(|| panic!("init-test 缺少 {earlier} 调用"));
        assert!(
            probe_at < lc2c_at,
            "{earlier} 必须排在 lc2c_real_probe() 之前，避免 90s 的 wasmi 专项门禁被 Python 耗时拖超时"
        );
    }
    assert!(
        lc2c_at
            < init
                .find("runtime_probes(selftest);")
                .expect("缺少 runtime_probes"),
        "lc2c_real_probe() 必须在 runtime_probes 的忙等子进程 fork 之前完成"
    );

    let gate = read_text("scripts/qemu_boot_test.sh");
    assert!(
        gate.contains("TIMEOUT_QEMU=\"${TIMEOUT_QEMU:-120}\""),
        "LC-2-c 真实程序会增加 x86_64 串口总时长，默认启动超时不得回退到 60s"
    );
    assert_eq!(
        gate.matches("for lc2c_app in LS CAT CP MV RM BASH PY; do")
            .count(),
        2,
        "x86_64/aarch64 均须逐应用计数"
    );
    assert_eq!(
        gate.matches("LC2C $lc2c_app PASS").count(),
        2,
        "双架构均须检查逐应用 PASS"
    );
    assert_eq!(
        gate.matches("LC2C PASS: coreutils bash python3").count(),
        2,
        "双架构均须检查汇总 PASS"
    );
    assert_eq!(
        gate.matches("LC2C .*FAIL").count(),
        2,
        "双架构均须 fail-closed 排除任意 LC2C FAIL"
    );
    assert_eq!(
        gate.matches("\"$lc2c_pass\" -eq 7").count(),
        2,
        "双架构均须要求 7/7"
    );
    assert!(
        gate.matches("[ \"$FAIL_OK\" = \"0\" ] && RESULT=1").count() >= 2,
        "LC2C 失败须使门禁非零"
    );
    assert!(
        gate.matches("LC-2-c").count() >= 4,
        "门禁缺少 LC-2-c 诊断标签"
    );
}

#[test]
fn kernel_compat_invariants_locked() {
    // ramfs 数据区必须按需增长, 不得再保留固定 RAMFS_MAX_BLOCKS 上限
    // (aarch64 安装介质 36 MiB 已证明固定容量会截断 payload).
    for rel in [
        "src/kernel/functions/fs/ramfs/mod.rs",
        "src/kernel/functions/fs/ramfs/core/mod.rs",
    ] {
        let text = read_text(rel);
        assert!(
            !text.contains("RAMFS_MAX_BLOCKS"),
            "{rel} ramfs 不得再设固定块数上限"
        );
        assert!(
            !text.contains("RAMFS_MAX_NODES"),
            "{rel} ramfs 不得再设固定节点数上限"
        );
        assert!(
            text.contains("RAMFS_INITIAL_NODES: usize = 256;"),
            "{rel} ramfs 节点表初始容量基线漂移"
        );
        assert!(
            text.contains("RAMFS_NODE_GROW_STEP: usize = 64;"),
            "{rel} ramfs 节点表扩容步长漂移"
        );
    }
    let arena = read_text("src/kernel/privileged/mm/lazy_arena.rs");
    assert!(
        arena.contains("slots: Vec<usize>"),
        "LazyPageArena 槽表须动态增长"
    );

    // page cache 几何必须容纳 Python 单文件约 6.6 MiB 加 loader/glibc/库.
    let pcache = read_text("src/kernel/privileged/mm/pcache.rs");
    assert!(pcache.contains("const PCACHE_HASH_BUCKETS: usize = 128;"));
    assert!(pcache.contains("const PCACHE_BUCKET_CAPACITY: usize = 64;"));
    assert!(
        pcache.contains("entries: [const { PageCacheEntry::empty() }; PCACHE_BUCKET_CAPACITY]")
    );

    // uaccess 读/写方向按需补页: 匿名 mmap 与 brk 堆缓冲须按 present 位判缺页.
    let page_fault = read_text("src/kernel/privileged/mm/page_fault.rs");
    for marker in [
        "pub fn prepare_user_read_range(ptr: u64, len: usize) -> bool",
        "pub fn prepare_user_write_range(ptr: u64, len: usize) -> bool",
        "fn ensure_user_page_present_or_fault(addr: u64, write: bool) -> bool",
        "VmaType::Anonymous | VmaType::Heap",
        "fn pte_present(",
        "prepare_user_write_range(ptr, len_usize)",
    ] {
        assert!(
            page_fault.contains(marker),
            "page_fault 缺少按需补页契约: {marker}"
        );
    }
    let userptr = read_text("src/kernel/privileged/userptr.rs");
    assert!(
        userptr.contains("prepare_user_read_range(start, len)"),
        "user_range_mapped 须走读方向按需补页"
    );
    assert!(
        userptr.contains("page_fault::validate_user_writable(ptr, len)"),
        "userptr 写校验须委托 page_fault 的写方向按需补页"
    );

    // statx 类型位必须与 stat 共源, 不得直接透传仅含权限位的 VfsStat.mode.
    let stat = read_text("src/kernel/functions/fs/stat.rs");
    assert!(stat.contains("fn linux_mode_from_vfs(s: &VfsStat) -> u32"));
    assert!(stat.contains("mode: u16::try_from(linux_mode_from_vfs(s))"));
    assert!(stat.contains("let mode = linux_mode_from_vfs(s);"));
    assert!(stat.contains("fn statx_mode_carries_file_type_bits()"));
    assert!(
        stat.matches("linux_mode_from_vfs(").count() >= 3,
        "stat 与 statx 须共用 linux_mode_from_vfs"
    );

    // 不抬高 ELF 1 MiB 可加载前缀预算: bash/python 必须继续走显式 loader.
    let exec_rs = read_text("src/kernel/functions/proc/exec.rs");
    assert!(
        exec_rs.contains("pub(crate) const ELF_MAX_SIZE: usize = 1024 * 1024;"),
        "ELF 1 MiB 可加载前缀预算不得被 LC-2-c 抬高"
    );
}
