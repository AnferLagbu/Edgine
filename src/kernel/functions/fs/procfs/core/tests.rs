use super::*;
use crate::privileged::mm::PageFlags;
use crate::privileged::mm::api::VmaInfo;
use crate::privileged::proc::proc_mm::PidSnapshot;

/// 收集某个父节点的直接子项名
fn child_names(data: &ProcfsData, parent: u32) -> alloc::vec::Vec<alloc::string::String> {
    let mut names = alloc::vec::Vec::new();
    let mut index = 0usize;
    while let Some((name, _, _)) = data.readdir(parent, index) {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        names.push(alloc::string::String::from_utf8_lossy(&name[..end]).into_owned());
        index += 1;
        assert!(index <= PROCFS_MAX_ENTRIES, "目录游标不得死循环");
    }
    names
}

#[test]
fn static_table_is_a_parented_tree() {
    let data = ProcfsData::new();
    assert_eq!(data.mount("/proc"), 0);
    assert_eq!(data.entry_count(), 26);

    let root = child_names(&data, 1);
    assert_eq!(
        root,
        alloc::vec![
            "sys",
            "fs",
            "current",
            "cpuinfo",
            "meminfo",
            "version",
            "uptime",
            "stat",
            "mounts",
            "slabinfo",
            "self",
            "filesystems",
            "cmdline",
        ]
    );

    assert_eq!(
        child_names(&data, 2),
        alloc::vec!["klog", "cpu", "memory", "config", "config.json", "kernel"]
    );
    assert_eq!(child_names(&data, 3), alloc::vec!["dcache", "egfs"]);
    assert_eq!(child_names(&data, 4), alloc::vec!["sinks", "sinks.json"]);
    assert_eq!(
        child_names(&data, 32),
        alloc::vec!["hostname", "domainname"]
    );
    assert!(
        child_names(&data, 0).is_empty(),
        "根条目不能被当成自己的子项"
    );
}

#[test]
fn render_mounts_lists_only_used_slots() {
    let mut mounts = [VfsMount::new(), VfsMount::new()];
    mounts[0].set_path("/");
    mounts[0].set_fs_type("ramfs");
    mounts[0].used = true;
    mounts[1].set_path("/dev");
    mounts[1].set_fs_type("devfs");
    mounts[1].used = true;

    let mut buf = [0u8; 256];
    let rc = ProcfsData::render_mounts(&mounts, "/", &mut buf);
    assert!(rc > 0);
    let text = core::str::from_utf8(&buf[..crate::functions::intcast::usize_from_i32(rc)])
        .expect("mounts 输出应为 UTF-8");
    assert_eq!(text, "ramfs / ramfs - 0 0\ndevfs /dev devfs - 0 0\n");
    assert!(!text.contains("/tmp"), "不得伪造 /tmp 挂载");
    assert!(!text.contains("nosuid"), "未建模的选项不能复制默认值");
}

#[test]
fn render_mounts_strips_current_root_prefix() {
    let mut mounts = [VfsMount::new(), VfsMount::new(), VfsMount::new()];
    mounts[0].set_path("/disk");
    mounts[0].set_fs_type("egfs");
    mounts[0].used = true;
    mounts[1].set_path("/disk/dev");
    mounts[1].set_fs_type("devfs");
    mounts[1].used = true;
    mounts[2].set_path("/disk/proc");
    mounts[2].set_fs_type("procfs");
    mounts[2].used = true;

    let mut buf = [0u8; 256];
    let rc = ProcfsData::render_mounts(&mounts, "/disk", &mut buf);
    let text = core::str::from_utf8(&buf[..crate::functions::intcast::usize_from_i32(rc)])
        .expect("mounts 输出应为 UTF-8");
    assert_eq!(
        text,
        "egfs / egfs - 0 0\ndevfs /dev devfs - 0 0\nprocfs /proc procfs - 0 0\n"
    );
    assert_eq!(ProcfsData::mount_view_path("/disk2/x", "/disk"), "/disk2/x");
}

/// PF-12: maps 行的列宽与 perms 映射逐字节钉死.
///
/// 这几处最容易「看起来对」: 地址少补一个零、inode 少补一位、`NX` 判反,
/// 在 QEMU 探针里都只表现为「像一行十六进制」, 抓不出来.
#[test]
fn maps_lines_pin_columns_and_perms() {
    let vmas = [
        VmaInfo {
            start: 0x1000,
            end: 0x2000,
            flags_bits: (PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::NX).bits(),
            kind: 0,
            offset: 0,
            inode_id: None,
            shared: false,
        },
        VmaInfo {
            start: 0x4000,
            end: 0x6000,
            flags_bits: (PageFlags::PRESENT | PageFlags::NX).bits(),
            kind: 1,
            offset: 0x1200,
            inode_id: Some(42),
            shared: true,
        },
    ];
    let mut buf = [0u8; 256];
    let n = ProcfsData::write_maps_window(&vmas, 0, &mut buf);
    let text = core::str::from_utf8(&buf[..n]).expect("maps 行必须是 ASCII");
    assert_eq!(
        text,
        "00001000-00002000 rw-p 00000000     0 [anon]\n\
                   00004000-00006000 r--s 00001200    42 [file]\n"
    );
}

/// 单行最坏长度必须真的落在暂存区里.
///
/// 这个上限是「整行原子渲染」的前提: 行超出暂存区会被静默截半行, 读者
/// 看到的是列错位。
#[test]
fn maps_line_fits_within_scratch() {
    let mut line = [0u8; MAPS_LINE_MAX];
    for kind in 0u8..=8 {
        let vma = VmaInfo {
            start: u64::MAX,
            end: u64::MAX,
            flags_bits: u64::MAX,
            kind,
            offset: u64::MAX,
            inode_id: Some(u32::MAX),
            shared: true,
        };
        let n = ProcfsData::render_maps_line(&vma, &mut line);
        assert!(n < MAPS_LINE_MAX, "maps 单行 {n} 字节超出暂存区");
    }
}

/// 构造 n 条互不相同的匿名映射，地址按 0x1000 递增.
fn sample_vmas(count: usize) -> alloc::vec::Vec<VmaInfo> {
    let mut vmas = alloc::vec::Vec::with_capacity(count);
    for i in 0..count {
        let base = 0x1000u64.saturating_mul(i as u64);
        vmas.push(VmaInfo {
            start: base,
            end: base.saturating_add(0x1000),
            flags_bits: (PageFlags::PRESENT | PageFlags::NX).bits(),
            kind: 0,
            offset: 0,
            inode_id: None,
            shared: false,
        });
    }
    vmas
}

/// 任意分块大小下，连续 `read` 拼出来的字节必须等于一次性渲染的全文.
///
/// 这是 `offset` 语义的全部内容：按字节窗口渲染不许丢字节、不许重复、
/// 不许重排序。分块取 1 / 3 / 7 / 16 / 64 / 4096 —— 1 字节必然在每一行
/// 中间续读，64 恰好等于单行暂存区，4096 远大于单行，四种情形各测一遍。
#[test]
fn maps_windows_concatenate_to_full_document() {
    let vmas = sample_vmas(40);
    let mut full = alloc::vec![0u8; 4096];
    let total = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), 0, &mut full);
    assert!(total > 0, "样例快照不该渲染出 0 字节");
    for chunk in [1usize, 3, 7, 16, 64, 4096] {
        let mut got = alloc::vec::Vec::new();
        let mut offset = 0usize;
        let mut buf = alloc::vec![0u8; chunk];
        loop {
            let n =
                ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), offset, &mut buf);
            assert!(n <= chunk, "单次读 {n} 字节超出缓冲 {chunk}");
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
            offset += n;
            assert!(offset <= full.len(), "分块 {chunk} 读出了超出全文的字节");
        }
        assert_eq!(got.len(), total, "分块 {chunk} 读出的总长与全文不符");
        assert!(got == full[..total], "分块 {chunk} 拼接结果与全文不一致");
    }
}

/// `offset` 落在行中间时，返回的必须是该行对应位置起的字节，不能重新
/// 从行首开始（那会让读者重复读取一行）也不能跳过该行剩余部分.
#[test]
fn maps_window_resumes_mid_line() {
    let vmas = sample_vmas(3);
    let mut full = alloc::vec![0u8; 1024];
    let total = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), 0, &mut full);
    // 表头之后第 10 个字节：必然落在第一行内部.
    let offset = MAPS_HEADER.len() + 10;
    let mut buf = [0u8; 32];
    let n = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas), offset, &mut buf);
    assert_eq!(n, 32, "缓冲足够时应写满");
    assert!(
        buf[..n] == full[offset..offset + n],
        "行中间续读必须逐字节等于全文对应位置"
    );
    assert!(
        buf[..n] != full[MAPS_HEADER.len()..MAPS_HEADER.len() + n],
        "行中间续读不能退回行首重读"
    );
    // 末尾之后：返回 0，由调用方读成 EOF.
    let mut tail = [0u8; 32];
    assert_eq!(
        ProcfsData::render_process_maps(PidSnapshot::Vmas(sample_vmas(3)), total, &mut tail),
        0,
        "offset == 文档长度时必须返回 0"
    );
    assert_eq!(
        ProcfsData::render_process_maps(PidSnapshot::Vmas(sample_vmas(3)), total + 4096, &mut tail),
        0,
        "offset 越过末尾时必须返回 0"
    );
}

/// 文档长度不受定长读上限约束：1600 条 VMA（约 72 KiB）必须整份可达.
///
/// 回归锚点：改动前 `maps` 走「整份渲染进 `PROCFS_READ_MAX` scratch」的
/// 路径，第 64 KiB 之后的内容被截断标记顶替，这条用例根本读不全 ——
/// 只要有人把上限加回来，行数或总长立刻对不上。
#[test]
fn maps_document_longer_than_read_cap_is_fully_reachable() {
    let count = 1600usize;
    let vmas = sample_vmas(count);
    let mut got = alloc::vec::Vec::new();
    let mut offset = 0usize;
    let mut buf = [0u8; 4096];
    loop {
        let n = ProcfsData::render_process_maps(PidSnapshot::Vmas(vmas.clone()), offset, &mut buf);
        if n == 0 {
            break;
        }
        got.extend_from_slice(&buf[..n]);
        offset += n;
        assert!(offset < 1 << 24, "读取没有收敛，疑似窗口不推进 offset");
    }
    assert!(
        got.len() > PROCFS_READ_MAX,
        "本例必须超过定长读上限才有判别力，实际只有 {} 字节",
        got.len()
    );
    let text = core::str::from_utf8(&got).expect("maps 行必须是 ASCII");
    assert!(!text.contains("# 截断"), "流式渲染不该再出现截断标记");
    assert!(text.ends_with('\n'), "末行必须完整");
    let rows = text.lines().count();
    assert_eq!(rows, count + 1, "行数应为表头 + {count} 条 VMA");
    // 最后一条 VMA 必须在场：这是「整份可达」的直接证据.
    let last = 0x1000u64.saturating_mul((count - 1) as u64);
    assert!(
        text.contains(&alloc::format!("{last:08x}-")),
        "末条 VMA {last:08x} 未出现在全文里"
    );
}

/// 空快照渲染出 0 字节: 「有表头无数据行」由调用方判, 渲染器不自己编一行.
#[test]
fn maps_lines_empty_snapshot_writes_nothing() {
    let mut buf = [0u8; 64];
    assert_eq!(ProcfsData::write_maps_window(&[], 0, &mut buf), 0);
    assert_eq!(
        ProcfsData::write_maps_window(&[], 8, &mut buf),
        0,
        "空正文无论 offset 多大都只有 0 字节"
    );
}
