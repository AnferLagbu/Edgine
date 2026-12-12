//! `/proc` Linux 风格接口测试 — 直接调用真实渲染入口，不再断言写死的字面量.

use edgine::kernel::functions::fs::procfs_core::ProcfsData;

/// 读取整个伪文件并按 UTF-8 解码
fn read(name: &str) -> String {
    let mut buf = [0u8; 16 * 1024];
    let rc = ProcfsData::read(name, &mut buf);
    assert!(rc >= 0, "{name} 读取失败: {rc}");
    let len = usize::try_from(rc).expect("非负长度");
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

#[test]
fn test_procfs_cpuinfo_format() {
    let cpuinfo = read("cpuinfo");
    assert!(cpuinfo.contains("processor"), "实际 {cpuinfo:?}");
    assert!(cpuinfo.contains("model name"), "实际 {cpuinfo:?}");
    assert!(!cpuinfo.contains("cpu family"), "不得写死 CPU family");
    assert!(!cpuinfo.contains("stepping"), "不得写死 stepping");
}

#[test]
fn test_procfs_version_format() {
    let version = read("version");
    assert!(version.starts_with("Edgine version "), "实际 {version:?}");
    assert!(
        version.contains(env!("CARGO_PKG_VERSION")),
        "实际 {version:?}"
    );
    assert!(!version.contains("rustc 1.78.0"), "不得写死 rustc 版本");
}

#[test]
fn test_procfs_uptime_format() {
    let uptime = read("uptime");
    let first = uptime.lines().next().expect("uptime 至少一行");
    assert!(first.parse::<f64>().is_ok(), "实际 {uptime:?}");
    assert!(
        uptime.contains("idle seconds not collected"),
        "未采集的 idle 必须标注，实际 {uptime:?}"
    );
}

#[test]
fn test_procfs_stat_format() {
    let stat = read("stat");
    assert!(
        !stat.contains("btime 0"),
        "不得用 btime 0 冒充启动时间，实际 {stat:?}"
    );
    assert!(
        !stat.contains("cpu  0 0"),
        "不得输出整排 0 的 CPU 时间，实际 {stat:?}"
    );
    assert!(
        stat.contains("not collected"),
        "未采集的统计量必须标注，实际 {stat:?}"
    );
}

#[test]
fn test_procfs_mounts_format() {
    let mounts = read("mounts");
    assert!(
        !mounts.contains("nosuid") && !mounts.contains("nodev"),
        "不得复制未建模的挂载选项，实际 {mounts:?}"
    );
}
