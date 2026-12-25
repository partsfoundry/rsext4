#![cfg_attr(not(feature = "host"), no_std)]
#![cfg_attr(not(feature = "host"), no_main)]

extern crate alloc;

mod app;
mod block_device;

#[cfg(not(feature = "host"))]
mod allocator;
#[cfg(not(feature = "host"))]
mod platform;
#[cfg(not(feature = "host"))]
mod startup;

#[cfg(feature = "host")]
fn main() {
    app::exercise_filesystem();
    println!("RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED");
}

#[cfg(not(feature = "host"))]
#[unsafe(no_mangle)]
pub extern "C" fn fixture_main() -> ! {
    app::exercise_filesystem();
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_PASSED\n");
    platform::qemu_exit(true)
}

#[cfg(not(feature = "host"))]
#[panic_handler]
fn fixture_panic(_panic_info: &core::panic::PanicInfo<'_>) -> ! {
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_FAILED\n");
    platform::qemu_exit(false)
}
