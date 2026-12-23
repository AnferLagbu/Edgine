//! Edgine 双架构 UEFI UKI stub 入口.
//!
//! 编译目标分别是 `x86_64-unknown-uefi` / `aarch64-unknown-uefi`; 共享
//! `common.rs` 中的 UEFI ABI 与 PE/ELF 解析, 架构差异只留在 `x86_64.rs`
//! (MB2 交接) 与 `aarch64.rs` (DTB 交接) 两个适配模块中.

#![no_std]
#![no_main]

mod common;
#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "x86_64")]
mod x86_64;

use core::ffi::c_void;

/// UEFI 应用入口: 由固件按 EFIAPI 调用, 第二个参数是 EFI_SYSTEM_TABLE.
#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(handle: *mut c_void, st_ptr: *mut c_void) -> usize {
    if st_ptr.is_null() {
        return 1;
    }
    // SAFETY: 固件按 UEFI 规范传入非空系统表指针; 其在本次 EFI 应用运行期间有效.
    let st = unsafe { &*(st_ptr.cast::<common::SystemTable>()) };
    #[cfg(target_arch = "x86_64")]
    {
        x86_64::run(handle, st)
    }
    #[cfg(target_arch = "aarch64")]
    {
        aarch64::run(handle, st)
    }
}

/// 无标准库环境下不 panic 的最小处理器: 固件应用出现不可恢复错误时死循环.
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}