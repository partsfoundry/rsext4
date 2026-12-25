#[cfg(target_arch = "riscv64")]
pub(crate) fn uart_write(bytes: &[u8]) {
    for &byte in bytes {
        // SAFETY: the QEMU virt machine maps the transmit register of the 16550 serial port at
        // the physical address 0x1000_0000, so this write reaches the serial output device.
        unsafe {
            core::ptr::write_volatile(0x1000_0000 as *mut u8, byte);
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn uart_write(bytes: &[u8]) {
    for &byte in bytes {
        // SAFETY: the fixture runs in ring 0 with no other user of COM1, so it may read the line
        // status port 0x3fd and write the transmit port 0x3f8. Neither access touches memory.
        unsafe {
            loop {
                let status: u8;
                core::arch::asm!(
                    "in al, dx",
                    in("dx") 0x3fdu16,
                    out("al") status,
                    options(nomem, nostack, preserves_flags),
                );
                if status & 0x20 != 0 {
                    break;
                }
            }
            core::arch::asm!(
                "out dx, al",
                in("dx") 0x3f8u16,
                in("al") byte,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn qemu_exit(success: bool) -> ! {
    let value: u32 = if success { 0x5555 } else { 0x1_3333 };
    // SAFETY: the QEMU virt machine maps the SiFive test device finish register at the physical
    // address 0x0010_0000, and a write of 0x5555 or 0x1_3333 asks QEMU to exit with that status.
    unsafe {
        core::ptr::write_volatile(0x0010_0000 as *mut u32, value);
    }
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) fn qemu_exit(success: bool) -> ! {
    let value: u8 = if success { 0x10 } else { 0x11 };
    // SAFETY: the x86_64 QEMU debug exit device accepts a byte written to port 0x00f4, and the
    // value selects its exit status.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") 0x00f4u16,
            in("al") value,
            options(nostack, preserves_flags),
        );
    }
    loop {
        core::hint::spin_loop();
    }
}
