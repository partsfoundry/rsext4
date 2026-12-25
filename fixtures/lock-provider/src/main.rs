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
use core::fmt::Write as _;

#[cfg(not(feature = "host"))]
struct SerialWriter;

#[cfg(not(feature = "host"))]
impl core::fmt::Write for SerialWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        platform::uart_write(s.as_bytes());
        Ok(())
    }
}

#[cfg(not(feature = "host"))]
#[panic_handler]
fn fixture_panic(panic_info: &core::panic::PanicInfo<'_>) -> ! {
    platform::uart_write(b"RSEXT4_LOCK_PROVIDER_MOUNT_AND_INODE_READ_FAILED\n");
    let mut writer = SerialWriter;
    let _ = writeln!(writer, "{panic_info}");
    platform::qemu_exit(false)
}
