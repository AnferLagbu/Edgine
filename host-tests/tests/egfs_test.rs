//! EGFS 综合集成测试 (EGFS Comprehensive Integration Tests)
//!
//! 验证 EGFS 端到端 API 在典型工作负载下的正确性:
//! - 文件 / 目录 CRUD
//! - seek / read / write 边界
//! - 错误码 (`NotFound` / `AlreadyExists` / `NotDirectory` 等)
//! - 高级特性 (symlink / hardlink / xattr / chmod / chown)
//! - Snapshot & Clone
//! - FD 管理 (`O_APPEND` / 重复 close / 越界读)
//!
//! ## B08-14 迁移 (2026-09-06)
//! 改引内核 `functions::fs::egfs::egfs_data` 真实实现 (host-test feature 暴露), 消除
//! 平行实现依赖. 主要差异:
//! - pwm 参数必须是已注册身份 (`identity::get_table().create(..., 0)` 返回哈希,
//!   creator=0 得最高特权级), 所有硬编码 pwm=1 替换为 `test_pwm()`.
//! - 错误码走内核 `KernelError::as_i32()` (负 errno): InvalidArgument=-22 /
//!   AlreadyExists=-17 / FileNotFound=-2 / Io=-5, 与测试版 mock 的裸 -1/-4 不同.
//! - 内核 write 推进 fd offset (真实 POSIX 语义); `O_APPEND` (0x0400) open 后
//!   fd offset 初始化为文件末尾.
//!
//! ## 测试组织
//! 集成测试置于 `tests/` 目录, 由 Cargo 自动发现. 通过
//! `use edgine::kernel::functions::fs::egfs::entry::get_egfs` 访问内核
//! 暴露的 EGFS API.

use edgine::kernel::functions::fs::SubjectId;
use edgine::kernel::functions::fs::egfs::dataset::EgfsDataset;
use edgine::kernel::functions::fs::egfs::egfs_data::EgfsData;
use edgine::kernel::functions::fs::egfs::entry::get_egfs;
use edgine::kernel::privileged::error::KernelError;
use edgine::kernel::privileged::sgeg::identity;
use std::sync::{Mutex, Once, OnceLock};

// 5 个 #[test] 并行共享 get_egfs() 全局单例 (fd 表/文件状态), 需串行化
// 消除并行竞争 (偶发 seek/fd EINVAL flaky)。文件内锁, 不影响其他测试文件。
static EGFS_TEST_LOCK: Mutex<()> = Mutex::new(());

static EGFS_TEST_INIT: Once = Once::new();

fn ensure_egfs_init() {
    EGFS_TEST_INIT.call_once(|| {
        get_egfs().init();
    });
}

/// 注册并缓存一个测试身份 (creator=0 → 最高特权级), 供所有用例作为 pwm 参数.
fn test_pwm() -> u64 {
    static PWM: OnceLock<u64> = OnceLock::new();
    *PWM.get_or_init(|| {
        identity::get_table()
            .create("test-pw", "egfs-test", 0)
            .expect("注册测试身份失败")
    })
}

macro_rules! test {
    ($name:ident, $body:block) => {
        print!("  {} ... ", stringify!($name));
        $body
        println!("PASS");
    };
}

macro_rules! assert_eq_egfs {
    ($left:expr, $right:expr, $msg:expr) => {
        let l = $left;
        let r = $right;
        if l != r {
            panic!("{} FAIL: expected {:?}, got {:?}", $msg, r, l);
        }
    };
}

#[test]
fn egfs_comprehensive() {
    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    println!("\n=== EGFS Standalone Test Suite ===\n");

    let egfs = get_egfs();

    comprehensive_crud(egfs);
    comprehensive_mutation(egfs);
    comprehensive_bulk(egfs);

    println!("\n=== All 10 EGFS Tests Passed ===\n");
}

/// CRUD 基线: init / 创建 / 读写 / 目录
fn comprehensive_crud(egfs: &EgfsData) {
    test!(init, {
        ensure_egfs_init();
        assert!(egfs.is_initialized(), "EGFS should be initialized");
    });

    test!(create_and_stat, {
        let fd = egfs.open("/test.txt", 0x0102, test_pwm()).unwrap();
        assert!(fd >= 0, "open should succeed, got {fd}");
        egfs.close(fd.cast_unsigned());
        let stat = egfs.stat("/test.txt", test_pwm());
        assert!(stat.is_some(), "stat should find test.txt");
    });

    test!(write_and_read, {
        let fd = egfs.open("/test.txt", 0x0102, test_pwm()).unwrap();
        let data = b"Hello, Edgine EGFS!";
        let written = egfs.write(
            fd.cast_unsigned(),
            data,
            u32::try_from(data.len()).expect("测试值必须能无损收窄"),
        );
        assert_eq_egfs!(
            written,
            i32::try_from(data.len()).expect("测试值必须能无损收窄"),
            "write count"
        );
        egfs.close(fd.cast_unsigned());

        // read 用新 open 的 0x0001 fd, offset 从 0 开始, 无需 seek
        let fd = egfs.open("/test.txt", 0x0001, test_pwm()).unwrap();
        let mut buf = [0u8; 64];
        let read = egfs.read(fd.cast_unsigned(), &mut buf, 64);
        assert!(read > 0, "read should return > 0, got {read}");
        let read_str =
            core::str::from_utf8(&buf[..usize::try_from(read).expect("测试值必须为非负")]).unwrap();
        assert_eq_egfs!(read_str, "Hello, Edgine EGFS!", "file content");
        egfs.close(fd.cast_unsigned());
    });

    test!(mkdir, {
        let result = egfs.mkdir("/mydir", test_pwm());
        // 契约是「成功返回 0」: 曾返回新对象号, 被 fs_mkdir 适配器读成失败,
        // 而目录其实已建 ⇒ 查返回码的调用方 (init 切根前建 put_old) 恒判失败.
        assert_eq_egfs!(result, 0, "mkdir should return 0 on success");
        let stat = egfs.stat("/mydir", test_pwm());
        assert!(stat.is_some(), "stat should find mydir");
        let obj = stat.unwrap();
        assert!(obj.obj_type as u8 == 2, "mydir should be directory type");
        // 平坦命名空间无 "" 键, 但挂载根必须可 stat (pivot_root 判新根是否目录).
        let root = egfs.stat("/", test_pwm());
        assert!(
            root.is_some(),
            "stat / should find the root directory object"
        );
        assert!(
            root.unwrap().obj_type as u8 == 2,
            "root should be directory type"
        );
    });

    test!(create_file_in_dir, {
        let fd = egfs.open("/mydir/nested.txt", 0x0102, test_pwm()).unwrap();
        let data = b"nested content";
        let w = egfs.write(
            fd.cast_unsigned(),
            data,
            u32::try_from(data.len()).expect("测试值必须能无损收窄"),
        );
        assert_eq_egfs!(
            w,
            i32::try_from(data.len()).expect("测试值必须能无损收窄"),
            "nested write count"
        );
        egfs.close(fd.cast_unsigned());
    });

    test!(read_nested, {
        let fd = egfs.open("/mydir/nested.txt", 0x0001, test_pwm()).unwrap();
        let mut buf = [0u8; 64];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 64);
        assert!(r > 0, "nested read should return > 0");
        let s =
            core::str::from_utf8(&buf[..usize::try_from(r).expect("测试值必须为非负")]).unwrap();
        assert_eq_egfs!(s, "nested content", "nested file content");
        egfs.close(fd.cast_unsigned());
    });
}

/// 变更路径: rename / unlink / 大块写读
fn comprehensive_mutation(egfs: &EgfsData) {
    test!(rename, {
        let r = egfs.rename("/test.txt", "/renamed.txt", test_pwm());
        assert_eq_egfs!(r, 0, "rename should succeed");

        let fd = egfs.open("/renamed.txt", 0x0001, test_pwm()).unwrap();
        let mut buf = [0u8; 64];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 64);
        assert!(r > 0, "renamed file should have content");
        egfs.close(fd.cast_unsigned());

        match egfs.open("/test.txt", 0x0001, test_pwm()) {
            Err(_) => {}
            Ok(fd) => {
                egfs.close(fd.cast_unsigned());
                panic!("old name should not exist after rename");
            }
        }
    });

    test!(delete, {
        let r = egfs.unlink("/renamed.txt", test_pwm());
        assert_eq_egfs!(r, 0, "unlink should succeed");
        match egfs.open("/renamed.txt", 0x0001, test_pwm()) {
            Err(_) => {}
            Ok(fd) => {
                egfs.close(fd.cast_unsigned());
                panic!("deleted file should not be openable");
            }
        }
    });

    test!(large_write, {
        let fd = egfs.open("/large.bin", 0x0102, test_pwm()).unwrap();
        let pattern: Vec<u8> = (0..1024u16).flat_map(u16::to_le_bytes).collect();
        let written = egfs.write(
            fd.cast_unsigned(),
            &pattern,
            u32::try_from(pattern.len()).expect("测试值必须能无损收窄"),
        );
        assert_eq_egfs!(
            written,
            i32::try_from(pattern.len()).expect("测试值必须能无损收窄"),
            "large write count"
        );
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/large.bin", 0x0001, test_pwm()).unwrap();
        let mut read_buf = vec![0u8; pattern.len()];
        let buf_len = read_buf.len();
        let r = egfs.read(
            fd.cast_unsigned(),
            &mut read_buf,
            u32::try_from(buf_len).expect("测试值必须能无损收窄"),
        );
        assert_eq_egfs!(
            r,
            i32::try_from(pattern.len()).expect("测试值必须能无损收窄"),
            "large read count"
        );
        assert_eq_egfs!(&read_buf[..], &pattern[..], "large file content");
        egfs.close(fd.cast_unsigned());
    });
}

/// 批量与覆盖: 多文件 / overwrite / 不存在路径
fn comprehensive_bulk(egfs: &EgfsData) {
    test!(multiple_files, {
        for i in 0..10 {
            let name = format!("/multi_{i}");
            let fd = egfs.open(&name, 0x0102, test_pwm()).unwrap();
            let content = format!("file number {i}");
            let w = egfs.write(
                fd.cast_unsigned(),
                content.as_bytes(),
                u32::try_from(content.len()).expect("测试值必须能无损收窄"),
            );
            let msg = format!("write multi_{i}");
            assert_eq_egfs!(
                w,
                i32::try_from(content.len()).expect("测试值必须能无损收窄"),
                msg
            );
            egfs.close(fd.cast_unsigned());
        }
        for i in 0..10 {
            let name = format!("/multi_{i}");
            let stat = egfs.stat(&name, test_pwm());
            assert!(stat.is_some(), "should find multi_{i}");
        }
    });

    test!(overwrite, {
        let fd = egfs.open("/overwrite.txt", 0x0102, test_pwm()).unwrap();
        let d1 = b"first version";
        egfs.write(
            fd.cast_unsigned(),
            d1,
            u32::try_from(d1.len()).expect("测试值必须能无损收窄"),
        );
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/overwrite.txt", 0x0102, test_pwm()).unwrap();
        let d2 = b"second version - longer content!";
        egfs.write(
            fd.cast_unsigned(),
            d2,
            u32::try_from(d2.len()).expect("测试值必须能无损收窄"),
        );
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/overwrite.txt", 0x0001, test_pwm()).unwrap();
        let mut buf = [0u8; 64];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 64);
        let s =
            core::str::from_utf8(&buf[..usize::try_from(r).expect("测试值必须为非负")]).unwrap();
        assert_eq_egfs!(s, "second version - longer content!", "overwrite content");
        egfs.close(fd.cast_unsigned());
    });

    test!(open_nonexistent, {
        match egfs.open("/nonexistent", 0x0001, test_pwm()) {
            Err(_) => {}
            Ok(fd) => {
                egfs.close(fd.cast_unsigned());
                panic!("open nonexistent should fail");
            }
        }
    });

    test!(stat_nonexistent, {
        let stat = egfs.stat("/nonexistent", test_pwm());
        assert!(stat.is_none(), "stat nonexistent should return None");
    });
}

#[test]
fn egfs_error_paths() {
    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    println!("\n=== EGFS Error Path Tests ===\n");

    let egfs = get_egfs();
    ensure_egfs_init();

    error_paths_lookup(egfs);
    error_paths_seek(egfs);

    println!("\n=== EGFS Error Path Tests Passed ===\n");
}

/// 查找/打开/关闭类错误码
fn error_paths_lookup(egfs: &EgfsData) {
    test!(open_without_create_flag_returns_not_found, {
        match egfs.open("/no_such_file.txt", 0x0001, test_pwm()) {
            Err(KernelError::FileNotFound) => {}
            Err(e) => panic!("expected FileNotFound, got {e:?}"),
            Ok(fd) => {
                egfs.close(fd.cast_unsigned());
                panic!("should fail with FileNotFound");
            }
        }
    });

    test!(open_with_create_flag_succeeds, {
        match egfs.open("/new_file.txt", 0x0102, test_pwm()) {
            Ok(fd) => {
                egfs.close(fd.cast_unsigned());
            }
            Err(e) => panic!("open with O_CREAT should succeed, got {e:?}"),
        }
    });

    test!(close_invalid_fd, {
        // 内核差异: invalid fd 返回 InvalidArgument (-22, EINVAL), 测试版 mock 为 -1
        let r = egfs.close(9999);
        assert_eq_egfs!(
            r,
            -22,
            "close invalid fd should return -22 (InvalidArgument)"
        );
    });

    test!(read_invalid_fd, {
        // 内核差异: invalid fd 返回 InvalidArgument (-22, EINVAL), 测试版 mock 为 -1
        let mut buf = [0u8; 64];
        let r = egfs.read(9999, &mut buf, 64);
        assert_eq_egfs!(
            r,
            -22,
            "read invalid fd should return -22 (InvalidArgument)"
        );
    });

    test!(write_invalid_fd, {
        // 内核差异: invalid fd 返回 InvalidArgument (-22, EINVAL), 测试版 mock 为 -1
        let data = b"test";
        let r = egfs.write(
            9999,
            data,
            u32::try_from(data.len()).expect("测试值必须能无损收窄"),
        );
        assert_eq_egfs!(
            r,
            -22,
            "write invalid fd should return -22 (InvalidArgument)"
        );
    });

    test!(unlink_nonexistent, {
        let r = egfs.unlink("/no_such_file", test_pwm());
        assert_eq_egfs!(r, -2, "unlink nonexistent should return -2");
    });

    test!(stat_nonexistent_returns_none, {
        let s = egfs.stat("/definitely_not_here", test_pwm());
        assert!(s.is_none(), "stat nonexistent should return None");
    });

    test!(rename_source_not_found, {
        let r = egfs.rename("/missing_src", "/dst", test_pwm());
        assert_eq_egfs!(r, -2, "rename missing source should return -2");
    });

    test!(rename_target_exists, {
        let fd1 = egfs.open("/rename_src.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd1.cast_unsigned(), b"src", 3);
        egfs.close(fd1.cast_unsigned());
        let fd2 = egfs.open("/rename_dst.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd2.cast_unsigned(), b"dst", 3);
        egfs.close(fd2.cast_unsigned());
        // 内核差异: rename 目标已存在返回 AlreadyExists (-17, EEXIST), 测试版 mock 为 -4
        let r = egfs.rename("/rename_src.txt", "/rename_dst.txt", test_pwm());
        assert_eq_egfs!(
            r,
            -17,
            "rename to existing target should return -17 (AlreadyExists)"
        );
    });
}

/// seek 语义与越界 fd
fn error_paths_seek(egfs: &EgfsData) {
    test!(seek_invalid_fd, {
        // 内核差异: invalid fd 返回 InvalidArgument (-22, EINVAL), 测试版 mock 为 -1
        let r = egfs.seek(9999, 0, 0);
        assert_eq_egfs!(
            r,
            -22,
            "seek invalid fd should return -22 (InvalidArgument)"
        );
    });

    test!(seek_set, {
        let fd = egfs.open("/seek_test.txt", 0x0102, test_pwm()).unwrap();
        let data = b"0123456789ABCDEF";
        egfs.write(
            fd.cast_unsigned(),
            data,
            u32::try_from(data.len()).expect("测试值必须能无损收窄"),
        );
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/seek_test.txt", 0x0001, test_pwm()).unwrap();
        let pos = egfs.seek(fd.cast_unsigned(), 4, 0);
        assert_eq_egfs!(pos, 4, "seek SET to 4");
        let mut buf = [0u8; 4];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 4);
        assert!(r > 0, "read after seek should succeed");
        assert_eq_egfs!(
            &buf[..usize::try_from(r).expect("测试值必须为非负")],
            b"4567",
            "read after seek content"
        );
        egfs.close(fd.cast_unsigned());
    });

    test!(seek_cur, {
        let fd = egfs.open("/seek_cur_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"ABCDEFGHIJ", 10);
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/seek_cur_test.txt", 0x0001, test_pwm()).unwrap();
        egfs.seek(fd.cast_unsigned(), 2, 0);
        let pos = egfs.seek(fd.cast_unsigned(), 3, 1);
        assert_eq_egfs!(pos, 5, "seek CUR from 2 + 3 = 5");
        let mut buf = [0u8; 3];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 3);
        assert!(r > 0);
        assert_eq_egfs!(
            &buf[..usize::try_from(r).expect("测试值必须为非负")],
            b"FGH",
            "read after seek CUR"
        );
        egfs.close(fd.cast_unsigned());
    });

    test!(seek_end, {
        let fd = egfs.open("/seek_end_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"HELLO", 5);
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/seek_end_test.txt", 0x0001, test_pwm()).unwrap();
        let pos = egfs.seek(fd.cast_unsigned(), -2i64, 2);
        assert_eq_egfs!(pos, 3, "seek END - 2 = 3");
        let mut buf = [0u8; 4];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 4);
        assert!(r > 0);
        assert_eq_egfs!(
            &buf[..usize::try_from(r).expect("测试值必须为非负")],
            b"LO",
            "read after seek END"
        );
        egfs.close(fd.cast_unsigned());
    });
}

#[test]
fn egfs_advanced_features() {
    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    println!("\n=== EGFS Advanced Feature Tests ===\n");

    let egfs = get_egfs();
    ensure_egfs_init();

    advanced_links(egfs);
    advanced_meta(egfs);

    println!("\n=== EGFS Advanced Feature Tests Passed ===\n");
}

/// 链接与扩展属性
fn advanced_links(egfs: &EgfsData) {
    test!(symlink_create_and_readlink, {
        let fd = egfs.open("/link_target.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"target data", 11);
        egfs.close(fd.cast_unsigned());

        let r = egfs.symlink("/link_target.txt", "/my_symlink", test_pwm());
        assert!(r >= 0, "symlink should succeed, got {r}");
    });

    test!(hardlink_create, {
        let fd = egfs.open("/hardlink_src.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"hardlink data", 13);
        egfs.close(fd.cast_unsigned());

        let r = egfs.link("/hardlink_src.txt", "/hardlink_dst.txt", test_pwm());
        assert_eq_egfs!(r, 0, "hardlink should succeed");
    });

    test!(hardlink_target_exists, {
        let fd = egfs.open("/hl_exist_src.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"src", 3);
        egfs.close(fd.cast_unsigned());
        let fd2 = egfs.open("/hl_exist_dst.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd2.cast_unsigned(), b"dst", 3);
        egfs.close(fd2.cast_unsigned());

        // 内核差异: hardlink 目标已存在返回 AlreadyExists (-17, EEXIST), 测试版 mock 为 -4
        let r = egfs.link("/hl_exist_src.txt", "/hl_exist_dst.txt", test_pwm());
        assert_eq_egfs!(
            r,
            -17,
            "hardlink to existing target should return -17 (AlreadyExists)"
        );
    });

    test!(hardlink_source_not_found, {
        let r = egfs.link("/no_such_src", "/hl_dst.txt", test_pwm());
        assert_eq_egfs!(r, -2, "hardlink missing source should return -2");
    });

    test!(xattr_set_get_remove, {
        let fd = egfs.open("/xattr_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"xattr content", 13);
        egfs.close(fd.cast_unsigned());

        let r = egfs.setxattr(
            "/xattr_test.txt",
            "user.comment",
            b"hello world",
            test_pwm(),
        );
        assert!(r >= 0, "setxattr should succeed, got {r}");

        let mut buf = [0u8; 64];
        let r = egfs.getxattr("/xattr_test.txt", "user.comment", &mut buf, test_pwm());
        assert!(r > 0, "getxattr should return data, got {r}");

        let r = egfs.removexattr("/xattr_test.txt", "user.comment", test_pwm());
        assert_eq_egfs!(r, 0, "removexattr should succeed");
    });

    test!(xattr_nonexistent_file, {
        let r = egfs.setxattr("/no_xattr_file", "user.test", b"val", test_pwm());
        assert_eq_egfs!(r, -2, "setxattr on nonexistent should return -2");
    });

    test!(xattr_list, {
        let fd = egfs.open("/xattr_list.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"list test", 9);
        egfs.close(fd.cast_unsigned());

        egfs.setxattr("/xattr_list.txt", "user.attr0", b"v0", test_pwm());
        egfs.setxattr("/xattr_list.txt", "user.attr1", b"v1", test_pwm());

        let mut buf = [0u8; 256];
        let r = egfs.listxattr("/xattr_list.txt", &mut buf, test_pwm());
        assert!(r > 0, "listxattr should return data, got {r}");
    });
}

/// 权限/属主/sync/统计
fn advanced_meta(egfs: &EgfsData) {
    test!(chmod_basic, {
        let fd = egfs.open("/chmod_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"chmod", 5);
        egfs.close(fd.cast_unsigned());

        let r = egfs.chmod("/chmod_test.txt", 0o755, test_pwm());
        assert_eq_egfs!(r, 0, "chmod should succeed");

        let stat = egfs.stat("/chmod_test.txt", test_pwm());
        assert!(stat.is_some());
        assert_eq_egfs!(stat.unwrap().access_bits, 0o755u16, "chmod value");
    });

    test!(chmod_nonexistent, {
        // 内核差异: chmod 不存在文件返回 FileNotFound (-2, ENOENT), 测试版 mock 为 -1
        let r = egfs.chmod("/no_chmod_file", 0o755, test_pwm());
        assert_eq_egfs!(r, -2, "chmod nonexistent should return -2 (FileNotFound)");
    });

    test!(chown_basic, {
        let fd = egfs.open("/chown_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"chown", 5);
        egfs.close(fd.cast_unsigned());

        let r = egfs.chown("/chown_test.txt", 42, test_pwm());
        assert_eq_egfs!(r, 0, "chown should succeed");

        let stat = egfs.stat("/chown_test.txt", test_pwm());
        assert!(stat.is_some());
        assert_eq_egfs!(stat.unwrap().owner_subject, 42, "chown value");
    });

    test!(chown_nonexistent, {
        // 内核差异: chown 不存在文件返回 FileNotFound (-2, ENOENT), 测试版 mock 为 -1
        let r = egfs.chown("/no_chown_file", 42, test_pwm());
        assert_eq_egfs!(r, -2, "chown nonexistent should return -2 (FileNotFound)");
    });

    test!(sync_operation, {
        let fd = egfs.open("/sync_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"sync data", 9);
        egfs.close(fd.cast_unsigned());

        let r = egfs.sync();
        assert_eq_egfs!(r, 0, "sync should succeed");
    });

    test!(get_stats, {
        let (allocs, _frees, reads, writes) = egfs.get_stats();
        assert!(
            allocs > 0 || reads > 0 || writes > 0,
            "stats should reflect activity"
        );
    });
}

#[test]
fn egfs_snapshot_clone() {
    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    println!("\n=== EGFS Snapshot & Clone Tests ===\n");

    let egfs = get_egfs();
    ensure_egfs_init();

    test!(snapshot_create, {
        let fd = egfs.open("/snap_file.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"snapshot data", 13);
        egfs.close(fd.cast_unsigned());

        let r = egfs.snapshot_create("snap1");
        assert!(r >= 0, "snapshot_create should succeed, got {r}");
    });

    test!(snapshot_list, {
        let snap_mgr = &egfs.snap_mgr;
        let count = snap_mgr.snapshot_count();
        assert!(count >= 1, "should have at least 1 snapshot, got {count}");
    });

    test!(snapshot_get, {
        let snap_mgr = &egfs.snap_mgr;
        let snaps = snap_mgr.list_snapshots(0);
        assert!(!snaps.is_empty(), "should list snapshots for ds_id=0");
        let snap = snap_mgr.get_snapshot(snaps[0].snap_id);
        assert!(snap.is_some(), "should get snapshot by id");
        let snap = snap.unwrap();
        assert_eq_egfs!(snap.get_name(), "snap1", "snapshot name");
    });

    test!(snapshot_rollback, {
        let fd = egfs
            .open("/post_snap_file.txt", 0x0102, test_pwm())
            .unwrap();
        egfs.write(fd.cast_unsigned(), b"after snapshot", 14);
        egfs.close(fd.cast_unsigned());

        let snap_mgr = &egfs.snap_mgr;
        let snaps = snap_mgr.list_snapshots(0);
        let snap_id = snaps[0].snap_id;

        let r = egfs.snapshot_rollback(snap_id);
        assert_eq_egfs!(r, 0, "rollback should succeed");
    });

    test!(snapshot_destroy, {
        let _ = egfs.snapshot_create("snap_to_destroy");
        let snap_mgr = &egfs.snap_mgr;
        let snaps = snap_mgr.list_snapshots(0);
        let target = snaps.iter().find(|s| s.get_name() == "snap_to_destroy");
        assert!(target.is_some(), "should find snap_to_destroy");
        let snap_id = target.unwrap().snap_id;

        let r = egfs.snapshot_destroy(snap_id);
        assert_eq_egfs!(r, 0, "destroy should succeed");
    });

    test!(snapshot_destroy_nonexistent, {
        // 内核差异: 销毁不存在的快照返回 FileNotFound (-2, ENOENT), 测试版 mock 为 -1
        let r = egfs.snapshot_destroy(99999);
        assert_eq_egfs!(r, -2, "destroy nonexistent should return -2 (FileNotFound)");
    });

    test!(snapshot_rollback_wrong_ds, {
        let snap_mgr = &egfs.snap_mgr;
        let snaps = snap_mgr.list_snapshots(0);
        if !snaps.is_empty() {
            let snap_id = snaps[0].snap_id;
            let fake_ds = EgfsDataset::new(999, "fake", 0);
            let r = snap_mgr.rollback(snap_id, &fake_ds);
            assert_eq_egfs!(r, false, "rollback with wrong ds_id should fail");
        }
    });

    test!(clone_from_snapshot, {
        let _ = egfs.snapshot_create("clone_source");
        let snap_mgr = &egfs.snap_mgr;
        let snaps = snap_mgr.list_snapshots(0);
        let source = snaps.iter().find(|s| s.get_name() == "clone_source");
        if let Some(snap) = source {
            let r = egfs.clone_create(snap.snap_id, "cloned_ds");
            assert!(r >= 0, "clone_create should succeed, got {r}");
        }
    });

    test!(clone_from_nonexistent_snapshot, {
        // 快照控制面错误码统一: 不存在的源快照返回 FileNotFound (-2, ENOENT)
        let r = egfs.clone_create(99999, "bad_clone");
        assert_eq_egfs!(
            r,
            -2,
            "clone from nonexistent snapshot should fail with -2 (ENOENT)"
        );
    });

    println!("\n=== EGFS Snapshot & Clone Tests Passed ===\n");
}

#[test]
fn egfs_fd_management() {
    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    println!("\n=== EGFS FD Management Tests ===\n");

    let egfs = get_egfs();
    ensure_egfs_init();

    test!(open_append_flag, {
        let fd = egfs.open("/append_test.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"first", 5);
        egfs.close(fd.cast_unsigned());

        // 内核差异: O_APPEND (0x0400) open 后 fd offset 初始化为文件末尾 (真实 POSIX
        // 语义), 直接 read 返回 0 (offset == size)。seek(0) 后可读全文。
        let fd = egfs
            .open("/append_test.txt", 0x0100 | 0x0400, test_pwm())
            .unwrap();
        let mut buf = [0u8; 32];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 32);
        assert_eq_egfs!(
            r,
            0,
            "append mode open 后 offset 在文件末尾 (内核 POSIX 语义)"
        );
        let pos = egfs.seek(fd.cast_unsigned(), 0, 0);
        assert_eq_egfs!(pos, 0, "seek back to 0");
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 32);
        assert_eq_egfs!(r, 5, "seek 后应读到 5 字节");
        assert_eq_egfs!(&buf[..5], b"first", "append 文件内容");
        egfs.close(fd.cast_unsigned());
    });

    test!(open_existing_with_create, {
        let fd = egfs.open("/existing.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"original", 8);
        egfs.close(fd.cast_unsigned());

        let fd2 = egfs.open("/existing.txt", 0x0102, test_pwm());
        assert!(fd2.is_ok(), "open existing with O_CREAT should succeed");
        egfs.close(fd2.unwrap().cast_unsigned());
    });

    test!(close_twice, {
        let fd = egfs.open("/double_close.txt", 0x0102, test_pwm()).unwrap();
        egfs.close(fd.cast_unsigned());
        // 内核差异: 重复 close 返回 InvalidArgument (-22, EINVAL), 测试版 mock 为 -1
        let r = egfs.close(fd.cast_unsigned());
        assert_eq_egfs!(
            r,
            -22,
            "closing already-closed fd should return -22 (InvalidArgument)"
        );
    });

    test!(read_write_zero_bytes, {
        let fd = egfs.open("/zero_rw.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"data", 4);
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/zero_rw.txt", 0x0001, test_pwm()).unwrap();
        let mut buf = [0u8; 4];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 0);
        assert_eq_egfs!(r, 0, "read 0 bytes should return 0");
        egfs.close(fd.cast_unsigned());

        // 内核差异: write 的权限检查先于 0 字节短路 — 只读 fd 上 0 字节 write 返回
        // PermissionDenied (-1)。在可写 fd 上 0 字节 write 返回 0。
        let fd = egfs.open("/zero_rw.txt", 0x0102, test_pwm()).unwrap();
        let w = egfs.write(fd.cast_unsigned(), b"", 0);
        assert_eq_egfs!(w, 0, "write 0 bytes should return 0");
        egfs.close(fd.cast_unsigned());
    });

    test!(read_past_end, {
        let fd = egfs.open("/short_file.txt", 0x0102, test_pwm()).unwrap();
        egfs.write(fd.cast_unsigned(), b"hi", 2);
        egfs.close(fd.cast_unsigned());

        let fd = egfs.open("/short_file.txt", 0x0001, test_pwm()).unwrap();
        egfs.seek(fd.cast_unsigned(), 100, 0);
        let mut buf = [0u8; 10];
        let r = egfs.read(fd.cast_unsigned(), &mut buf, 10);
        assert_eq_egfs!(r, 0, "read past end should return 0");
        egfs.close(fd.cast_unsigned());
    });

    println!("\n=== EGFS FD Management Tests Passed ===\n");
}

/// C1/T6-④ 时间戳写回: `FileSystem::fs_utimensat` → DMU 对象落库 → `fs_stat` 可观测
///
/// 验收 (utimensat POSIX 语义):
///   1. 显式 atime/mtime → `fs_stat` 读回同一值 (证明确实写回, 而非只填元数据)
///   2. `u64::MAX` (= `UTIME_OMIT`) → 该字段保持原值
///   3. 路径不存在 → 返回错误
#[test]
fn egfs_utimensat_writes_back_times() {
    use edgine::kernel::functions::fs::FileSystem;

    const PATH: &str = "/times_utimensat.txt";
    const ATIME: u64 = 1_700_000_000;
    const MTIME: u64 = 1_700_000_123;

    let _guard = EGFS_TEST_LOCK.lock().unwrap();
    ensure_egfs_init();
    let egfs = get_egfs();
    let pwm = test_pwm();

    let fd = egfs.open(PATH, 0x0102, pwm).unwrap();
    egfs.close(fd.cast_unsigned());

    egfs.fs_utimensat(PATH, ATIME, MTIME, SubjectId::new(pwm))
        .expect("fs_utimensat on existing file must succeed");

    let st = egfs
        .fs_stat(PATH, SubjectId::new(pwm))
        .expect("fs_stat must find file");
    assert_eq!(st.atime, ATIME, "atime 必须写回");
    assert_eq!(st.mtime, MTIME, "mtime 必须写回");

    // UTIME_OMIT: atime 保持不变, mtime 更新
    egfs.fs_utimensat(PATH, u64::MAX, MTIME + 5, SubjectId::new(pwm))
        .expect("UTIME_OMIT for atime must succeed");
    let st = egfs
        .fs_stat(PATH, SubjectId::new(pwm))
        .expect("fs_stat must find file");
    assert_eq!(st.atime, ATIME, "UTIME_OMIT 必须保持 atime 原值");
    assert_eq!(st.mtime, MTIME + 5, "mtime 必须更新");

    assert!(
        egfs.fs_utimensat("/no_such_file_utimensat.txt", 1, 1, SubjectId::new(pwm))
            .is_err(),
        "不存在的路径必须报错"
    );
}
