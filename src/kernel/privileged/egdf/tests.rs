use super::driver::DriverObject;

use super::super::driver::DriverError;
use super::*;

/// 注册表类用例的互斥锁.
///
/// 用例共享全局 `EGDF_DEVICES`, 且普遍以 `clear()` 开场并按返回的下标
/// (`idx`) 回查设备; 并行 test runner 下清表/注册会互相错位下标, 造成偶发
/// 失败 (2026-09-24 UT-06, 口径同 privileged/timer/tick.rs 的 FREQ_TEST_LOCK).
static EGDF_TEST_LOCK: crate::privileged::sync::IrqSpinLock<()> =
    crate::privileged::sync::IrqSpinLock::new(());

struct TestDriver {
    name: &'static str,
    /// init() 被调用的观测标志.
    ///
    /// 不能再用 `driver_as_ref::<TestDriver>()` 读自身字段: `driver_data`
    /// 现存的是一次 `Box<DriverObject>` 包装 (见 `egdf_register_driver`),
    /// 按具体驱动类型解引用是类型混淆 (2026-09-24 UT-06 实测修正).
    init_called: &'static core::sync::atomic::AtomicBool,
}

impl Driver for TestDriver {
    fn name(&self) -> &'static str {
        self.name
    }
    fn device_type(&self) -> super::super::driver::DeviceType {
        super::super::driver::DeviceType::Other
    }

    fn init(&mut self) -> core::result::Result<(), DriverError> {
        self.init_called
            .store(true, core::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    fn shutdown(&mut self) -> core::result::Result<(), DriverError> {
        Ok(())
    }
}

#[test]
fn test_proto_as_str() {
    assert_eq!(EGDFProto::Block.as_str(), "block");
    assert_eq!(EGDFProto::Net.as_str(), "net");
}

#[test]
fn test_device_state() {
    assert_eq!(DeviceState::Uninit as u8, DeviceState::Uninit as u8);
    assert_ne!(DeviceState::Ready as u8, DeviceState::Failed as u8);
}

#[test]
fn test_register_and_find() {
    let _lock = EGDF_TEST_LOCK.lock();
    let dummy: Box<u32> = Box::new(42u32);
    let raw = box_to_raw(dummy);

    let id = egdf_register("test_dev", EGDFProto::Other, None, None, raw);
    assert!(id > 0);

    assert!(egdf_find_by_name("test_dev").is_some());
    assert_eq!(egdf_count(), 1);

    EGDF_DEVICES.lock().clear();
    // SAFETY: `raw` 由上方 `box_to_raw(Box::new(42u32))` 产生, 本用例是唯一所有者;
    // 清表后按原类型 u32 归还 Box.
    unsafe {
        drop(Box::from_raw(raw as *mut u32));
    }
}

#[test]
fn test_register_driver_auto_init() {
    let _lock = EGDF_TEST_LOCK.lock();
    static AUTO_INIT_CALLED: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    let driver = Box::new(TestDriver {
        name: "test",
        init_called: &AUTO_INIT_CALLED,
    });
    let id = egdf_register_driver("test_drv", EGDFProto::Other, None, None, driver);
    assert!(id > 0);

    egdf_with_device(id, |dev| {
        assert_eq!(dev.state, DeviceState::Ready);
    });
    // 注册即自动 init (见 egdf_register_driver 内的 driver.init() 调用)
    assert!(AUTO_INIT_CALLED.load(core::sync::atomic::Ordering::Relaxed));

    let ptr = egdf_unregister(id).unwrap();
    // SAFETY: `egdf_register_driver` 存入的是 Box<DriverObject> 包装,
    // 其 Drop 负责释放内部 Box<dyn Driver> (详见实现).
    unsafe {
        drop(Box::from_raw(ptr as *mut DriverObject));
    }
}

#[test]
fn test_rust_ffi() {
    assert!(alloc::format!("{:?}", EGDFProto::Char).contains("Char"));
    assert_eq!(EGDFProto::Input.as_str(), "input");
}

#[test]
fn test_blk_read_invalid_drive() {
    let mut buf = [0u8; 512];
    // 越界 drive 返回 -EIO (KernelError::Io), 非裸 -1;
    // 与 test_t4_1_drive_oob_via_trait 的既有断言口径一致 (UT-06 实测修正).
    assert_eq!(egdf_blk_read(255, 0, &mut buf), -5);
}

// NetOps 字段类型是 `extern "C" fn` 指针, 闭包不能强转为 C fn, 故用具名函数.
extern "C" fn mock_net_send(_: *mut u8, _: *const u8, _: u32) -> i32 {
    0
}
extern "C" fn mock_net_try_receive(_: *mut u8, _: *mut u8, _: u32) -> i32 {
    0
}
extern "C" fn mock_net_get_mac(_: *mut u8, _: *mut [u8; 6]) {}
extern "C" fn mock_net_handle_irq(_: *mut u8) {}

#[test]
fn test_register_with_ops() {
    let _lock = EGDF_TEST_LOCK.lock();
    let dummy: Box<u8> = Box::new(0u8);
    let raw = box_to_raw(dummy);
    let id = egdf_register_with_ops(
        "mock_net",
        EGDFProto::Net,
        None,
        None,
        raw,
        // 使用 Net 变体替代已移除的 Block 变体
        EGDFOps::Net(&crate::privileged::egdf::proto_net::NetOps {
            send: mock_net_send,
            try_receive: mock_net_try_receive,
            get_mac: mock_net_get_mac,
            handle_irq: Some(mock_net_handle_irq),
        }),
    );
    assert!(id > 0);
    let mut devices = EGDF_DEVICES.lock();
    assert!(devices.iter().any(|d| d.id == id && d.ops.is_some()));
    // 复用同一 guard 内 clear: EGDF_DEVICES 为非重入 Mutex,
    // 原写法「guard 存活期间再次 lock()」为自死锁 (guard 的 drop 作用域至函数末尾).
    devices.clear();
    // SAFETY: `raw` 由本用例 `box_to_raw(Box::new(0u8))` 产生且是唯一所有者;
    // 清表后按原类型 u8 归还 Box.
    unsafe {
        drop(Box::from_raw(raw as *mut u8));
    }
}

// ==========================================================================
// BlockDevice trait 注册路径测试
// ==========================================================================
//
// 验证: register_block_device + egdf_register_block_dev 走 trait dispatch
// 这些测试用 MockBlockDevice (本地 struct) 验证
// BlockDevice trait 直接被 egdf_blk_read/write 调用.

struct MockBlockDevice {
    counter: u64,
    last_sector: u64,
    last_written: [u8; 16],
}

impl MockBlockDevice {
    const fn new() -> Self {
        Self {
            counter: 0,
            last_sector: 0,
            last_written: [0u8; 16],
        }
    }
}

impl BlockDevice for MockBlockDevice {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        self.counter += 1;
        self.last_sector = sector;
        if buf.len() < 512 {
            return -1;
        }
        // 写一个 magic 模式, 测试用
        for i in 0..16 {
            buf[i] = b'T'; // 标识 "通过 trait 来的数据"
        }
        buf[16] = (sector & 0xFF) as u8;
        0
    }
    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        self.counter += 1;
        self.last_sector = sector;
        for i in 0..16.min(buf.len()) {
            self.last_written[i] = buf[i];
        }
        0
    }
    fn blk_is_present(&self) -> bool {
        true
    }
    fn blk_total_sectors(&self) -> u64 {
        2048
    }
}

/// 记录 EGDF 分块调用的批量块设备桩.
struct ChunkMockBlockDevice {
    max_sectors: u16,
    calls: usize,
    starts: [u64; 32],
    counts: [u16; 32],
    write_calls: usize,
}

impl ChunkMockBlockDevice {
    const fn new(max_sectors: u16) -> Self {
        Self {
            max_sectors,
            calls: 0,
            starts: [0; 32],
            counts: [0; 32],
            write_calls: 0,
        }
    }

    fn record(&mut self, sector: u64, buf: &[u8]) -> i32 {
        if buf.len() % 512 != 0 || self.calls >= self.starts.len() {
            return -1;
        }
        self.starts[self.calls] = sector;
        self.counts[self.calls] = crate::privileged::glue::low_u16_from_usize(buf.len() / 512);
        self.calls += 1;
        0
    }
}

impl BlockDevice for ChunkMockBlockDevice {
    fn blk_read(&mut self, _sector: u64, _buf: &mut [u8]) -> i32 {
        0
    }

    fn blk_write(&mut self, _sector: u64, _buf: &[u8]) -> i32 {
        self.write_calls += 1;
        0
    }

    fn blk_max_sectors(&self) -> u16 {
        self.max_sectors
    }

    fn blk_read_multi(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        self.record(sector, buf)
    }

    fn blk_write_multi(&mut self, sector: u64, buf: &[u8]) -> i32 {
        let rc = self.record(sector, buf);
        if rc == 0 {
            self.write_calls += 1;
        }
        rc
    }

    fn blk_is_present(&self) -> bool {
        true
    }

    fn blk_total_sectors(&self) -> u64 {
        4096
    }
}

/// 1. 注册路径: register_block_device + egdf_register_block_dev
#[test]
fn test_t4_1_register_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    let idx = egdf_register_block_dev("trait_blk", None, None, mock);
    assert_eq!(egdf_count_by_proto(EGDFProto::Block), 1);
    let mut devices = EGDF_DEVICES.lock();
    {
        let dev = &devices[idx as usize];
        assert!(dev.block.is_some(), "block 句柄应被设置");
        assert!(dev.ops.is_none(), "Block 字段应为空 (block 句柄已替代)");
    }
    // 复用同一 guard 内 clear: EGDF_DEVICES 为非重入 Mutex,
    // 原写法「guard 存活期间再次 lock()」为自死锁.
    devices.clear();
}

/// trait dispatch: egdf_blk_read 调 MockBlockDevice.blk_read
#[test]
fn test_t4_1_egdf_blk_read_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    // 以裸指针持有泄漏对象: 注册表取走 `&'static mut` 后仍需读回 mock 的观测字段.
    let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("trait_blk_read", None, None, unsafe { &mut *mock_ptr });

    let mut buf = [0u8; 512];
    let r = egdf_blk_read(idx as u8, 7, &mut buf);
    assert_eq!(r, 0, "egdf_blk_read 应成功");
    assert_eq!(buf[0], b'T', "数据应来自 MockBlockDevice (trait)");
    assert_eq!(buf[16], 7, "sector 7 应被传到 trait");
    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let (counter, last_sector) = unsafe { ((*mock_ptr).counter, (*mock_ptr).last_sector) };
    assert_eq!(counter, 1, "MockBlockDevice.blk_read 应被调用 1 次");
    assert_eq!(last_sector, 7);

    EGDF_DEVICES.lock().clear();
}

/// 3. trait dispatch: egdf_blk_write 调 MockBlockDevice.blk_write
#[test]
fn test_t4_1_egdf_blk_write_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    // 理由同 test_t4_1_egdf_blk_read_via_trait.
    let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("trait_blk_write", None, None, unsafe { &mut *mock_ptr });

    let buf = [b'X'; 512];
    let r = egdf_blk_write(idx as u8, 99, &buf);
    assert_eq!(r, 0, "egdf_blk_write 应成功");
    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let (last_sector, first_written) =
        unsafe { ((*mock_ptr).last_sector, (*mock_ptr).last_written[0]) };
    assert_eq!(last_sector, 99);
    assert_eq!(first_written, b'X', "数据应传到 MockBlockDevice");

    EGDF_DEVICES.lock().clear();
}

/// 4. trait 分发: egdf_blk_is_present / total_sectors
#[test]
fn test_t4_1_egdf_blk_metadata_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    let idx = egdf_register_block_dev("trait_blk_meta", None, None, mock);

    assert!(egdf_blk_is_present(idx as u8));
    assert_eq!(egdf_blk_total_sectors(idx as u8), 2048);

    EGDF_DEVICES.lock().clear();
}

/// 优先级: block_dev 路径
#[test]
fn test_t4_1_block_dev_takes_priority() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock: &'static mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    let idx = egdf_register_block_dev("priority_blk", None, None, mock);

    let mut buf = [0u8; 512];
    egdf_blk_read(idx as u8, 1, &mut buf);
    assert_eq!(buf[0], b'T', "block_dev 路径应返回 'T'");
    EGDF_DEVICES.lock().clear();
}

/// 7. 边界: buf.len() < 512 应返回 -EINVAL (无论 block_dev 路径)
#[test]
fn test_t4_1_buf_too_small_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    // 理由同 test_t4_1_egdf_blk_read_via_trait.
    let mock_ptr: *mut MockBlockDevice = Box::leak(Box::new(MockBlockDevice::new()));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("small_buf_blk", None, None, unsafe { &mut *mock_ptr });

    let mut small = [0u8; 256];
    let r = egdf_blk_read(idx as u8, 0, &mut small);
    assert_eq!(r, -22); // -EINVAL
    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let counter = unsafe { (*mock_ptr).counter };
    assert_eq!(counter, 0, "Mock 不应被调用 (校验前置)");

    EGDF_DEVICES.lock().clear();
}

/// 8. 批量入口按驱动上限分块.
#[test]
fn test_t4_1_multi_sector_chunks_by_driver_limit() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock_ptr: *mut ChunkMockBlockDevice = Box::leak(Box::new(ChunkMockBlockDevice::new(4)));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("chunk_blk", None, None, unsafe { &mut *mock_ptr });

    let mut buf = alloc::vec![0u8; 10 * 512];
    assert_eq!(egdf_blk_read_sectors(idx as u8, 100, 10, &mut buf), Ok(()));
    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let mock = unsafe { &mut *mock_ptr };
    assert_eq!(mock.calls, 3, "10 扇区 / 上限 4 应分成 3 块");
    assert_eq!(mock.starts[..3], [100, 104, 108]);
    assert_eq!(mock.counts[..3], [4, 4, 2]);

    assert_eq!(egdf_blk_write_sectors(idx as u8, 200, 10, &buf), Ok(()));
    assert_eq!(mock.calls, 6);
    assert_eq!(mock.starts[3..6], [200, 204, 208]);
    assert_eq!(mock.counts[3..6], [4, 4, 2]);
    assert_eq!(mock.write_calls, 3);

    EGDF_DEVICES.lock().clear();
}

/// 9. 1 MiB 顺序读写按 128 扇区上限分块, 命令数从 2048 降到 16.
#[test]
fn test_t4_1_one_mib_uses_batch_chunks() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock_ptr: *mut ChunkMockBlockDevice = Box::leak(Box::new(ChunkMockBlockDevice::new(128)));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("mib_blk", None, None, unsafe { &mut *mock_ptr });

    let mut buf = alloc::vec![0u8; 1024 * 1024];
    assert_eq!(egdf_blk_read_sectors(idx as u8, 0, 2048, &mut buf), Ok(()));
    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let mock = unsafe { &mut *mock_ptr };
    assert_eq!(mock.calls, 16, "1 MiB / 128 扇区 = 16 次批量命令");
    assert!(mock.counts[..16].iter().all(|&count| count == 128));

    assert_eq!(egdf_blk_write_sectors(idx as u8, 4096, 2048, &buf), Ok(()));
    assert_eq!(mock.calls, 32);
    assert!(mock.counts[16..32].iter().all(|&count| count == 128));

    EGDF_DEVICES.lock().clear();
}

/// 10. 批量入口的零长度/非 512 倍数/零扇区错误, 单扇区入口只接受恰好 512 字节.
#[test]
fn test_t4_1_multi_sector_rejects_invalid_length() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mock_ptr: *mut ChunkMockBlockDevice = Box::leak(Box::new(ChunkMockBlockDevice::new(4)));
    // SAFETY: mock_ptr 由 Box::leak 产生, 在测试进程生命周期内始终有效且独占.
    let idx = egdf_register_block_dev("bad_len_blk", None, None, unsafe { &mut *mock_ptr });

    let mut odd = alloc::vec![0u8; 513];
    let mut wide = alloc::vec![0u8; 1024];
    assert_eq!(
        egdf_blk_read_sectors(idx as u8, 0, 1, &mut odd),
        Err(KernelError::InvalidArgument)
    );
    assert_eq!(
        egdf_blk_write_sectors(idx as u8, 0, 1, &odd),
        Err(KernelError::InvalidArgument)
    );
    assert_eq!(
        egdf_blk_read_sectors(idx as u8, 0, 0, &mut []),
        Err(KernelError::InvalidArgument)
    );
    // 单扇区入口拒绝非 512 与超过 512 的缓冲区.
    assert_eq!(egdf_blk_read(idx as u8, 0, &mut odd), -22);
    assert_eq!(egdf_blk_write(idx as u8, 0, &odd), -22);
    assert_eq!(egdf_blk_read(idx as u8, 0, &mut wide), -22);
    assert_eq!(egdf_blk_write(idx as u8, 0, &wide), -22);

    // SAFETY: 同上述; 注册表只持有该对象的可变引用, 此处无并发访问.
    let mock = unsafe { &mut *mock_ptr };
    assert_eq!(mock.calls, 0, "校验失败不得进入驱动");

    EGDF_DEVICES.lock().clear();
}

/// 8. 边界: drive OOB 应返回 -EIO (无 panic)
#[test]
fn test_t4_1_drive_oob_via_trait() {
    let _lock = EGDF_TEST_LOCK.lock();
    EGDF_DEVICES.lock().clear();
    let mut buf = [0u8; 512];
    assert_eq!(egdf_blk_read(255, 0, &mut buf), -5); // -EIO
    assert_eq!(egdf_blk_write(255, 0, &buf), -5);
    assert!(!egdf_blk_is_present(255));
    assert_eq!(egdf_blk_total_sectors(255), 0);
}
