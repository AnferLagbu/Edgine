// SPDX-License-Identifier: MPL-2.0
// G7 回归锁: `rdinit=` 启动策略与生产 init 净化的**接线**契约.
//
// 背景:
//   D3 乙 把探针拆到 `init-test` 后, 生产 init 仍保留三行 `/opt/edgine-test/share/selftest` +
//   `execve` 交棒. G7 把选择上移到内核 `rdinit=`, 生产 init 不再认识任何测试
//   产物名. 本文件钉住三件事, 防止后续改动把测试钩子又塞回生产入口:
//   1. 生产 init 源码零 `/opt/edgine-test/share/selftest` / `/opt/edgine-test/bin/init-test` / `proc_exec` / `[INIT] FAIL`;
//   2. 内核 boot 解析 `rdinit=`, PID 1 装载按 `BootInfo.init_path` 取路径;
//   3. 测试载荷仍由 `SELFTEST_PAYLOAD=1` 显式传 `rdinit=/opt/edgine-test/bin/init-test`.
//
// 运行期正负腿由 `initramfs_boot_test.sh` / `qemu_boot_test.sh` 承担; 本文件只做
// 源码形状锁, 不重复真构建.

use std::fs;

const PROD_INIT: &str = "../src/user/init/src/main.rs";
const BOOT: &str = "../src/kernel/privileged/boot/mod.rs";
const LOADER: &str = "../src/kernel/functions/init.rs";
const BOOT_MODULE: &str = "../scripts/boot_module.sh";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

/// 只判代码形态, 不禁止文档注释里解释 `rdinit=/opt/edgine-test/bin/init-test` 的来历.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn production_init_has_no_test_symbols() {
    let init = code_only(&read(PROD_INIT));
    for forbidden in [
        "/opt/edgine-test/share/selftest",
        "/opt/edgine-test/bin/init-test",
        "proc_exec",
        "[INIT] FAIL",
    ] {
        assert!(
            !init.contains(forbidden),
            "生产 init 又出现测试符号 {forbidden:?} —— G7 要求生产入口零测试知识"
        );
    }
    for primitive in [
        "switch_root_probe",
        "dev_mount",
        "install_stdio",
        "idle_reap",
    ] {
        assert!(
            init.contains(primitive),
            "生产 init 缺启动原语 {primitive:?}"
        );
    }
}

#[test]
fn boot_parses_rdinit_and_loader_uses_init_path() {
    let boot = read(BOOT);
    assert!(boot.contains("\"rdinit=\""), "boot 不再解析 rdinit= 键");
    assert!(
        boot.contains("parse_cmdline"),
        "boot 缺 InitPath 命令行解析"
    );
    assert!(
        boot.contains("pub init_path: InitPath"),
        "BootInfo 缺 init_path 字段"
    );

    let loader = read(LOADER);
    assert!(
        loader.contains("init_path: &str"),
        "load_init_from_initramfs 未接收 init_path"
    );
    assert!(
        loader.contains("get_boot_info().init_path.as_str()"),
        "PID 1 装载未消费 BootInfo.init_path"
    );
    assert!(
        loader.contains("falling back to /init"),
        "rdinit 装载失败缺 /init 回退"
    );
}

#[test]
fn selftest_payload_passes_rdinit_to_bootloader() {
    let boot_module = read(BOOT_MODULE);
    assert!(
        boot_module.contains("rdinit=/opt/edgine-test/bin/init-test"),
        "测试载荷 helper 未传 rdinit=/opt/edgine-test/bin/init-test"
    );
    assert!(
        boot_module.contains("SELFTEST_PAYLOAD"),
        "测试载荷 helper 丢了 SELFTEST_PAYLOAD 门控"
    );
}
